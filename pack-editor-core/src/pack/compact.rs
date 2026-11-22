//! Compaction: rewriting the pack without its garbage (`design/pack-storage.md`, "Compaction").
//!
//! Saves only append, so every save leaves garbage behind: the index it replaced, and whatever
//! media was deleted. Clearing (`garbage.rs`) removes its content, but not its size, and a pack is
//! made once and downloaded many times, so the size matters. Compaction writes what the committed
//! index references into a fresh file beside the pack, commits the same index (with the media's
//! new offsets) there, and renames it over the pack.
//!
//! It works from the **committed** pack, not the working copy: unsaved edits stay unsaved, and
//! the pack says exactly what it said before, only smaller. Media the working copy has that isn't
//! committed (imports since the last save, deleted media undo can bring back) is carried into the
//! new file after the committed media, still uncommitted. That makes it optional in the
//! strongest sense. It never runs inside a save, a save cancels it rather than wait for it, and if
//! it fails or is cancelled, the pack is the last save, untouched.

use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    sync::atomic::Ordering,
};

use rusqlite::OpenFlags;
use shared::pack::{check_index, HEADER_SIZE, TRAILER_SIZE};

use super::failpoints::{self, Step};
use super::file::{PackFile, Writer};
use super::garbage::{index_media_ranges, RangeSet};
use super::save::{commit_index, committed_end, index_icon};
use super::*;

/// What a compaction is for, which decides how much garbage it takes to be worth one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactWhen {
    /// While the editor is idle with the pack open. Only once garbage is a big share of the
    /// file: every compaction writes the whole pack, and a long session saves many times.
    Idle,
    /// After [`MediaPack::close`]. Closing is usually the step before a pack is shared, so this
    /// keeps very little.
    Closing,
    /// Whatever the garbage (`lw pack --rewrite`, and tests).
    Always,
}

/// How a compaction ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compacted {
    /// There wasn't enough garbage to be worth it, or nothing is committed yet.
    NotNeeded,
    /// The pack was rewritten without its garbage.
    Done,
    /// Something cancelled it (a save, or [`MediaPack::cancel_compaction`]). The pack is as it was.
    Cancelled,
}

/// Idle compaction: garbage at least this share of the file...
const IDLE_GARBAGE_PERCENT: u64 = 25;
/// ...or at least this big, whatever its share. A big pack edited a tag at a time would otherwise
/// pile up gigabytes of dead indexes before reaching the percentage.
const IDLE_GARBAGE_BYTES: u64 = 1 << 30;
/// Compaction on close: garbage at least this share of the file...
const CLOSING_GARBAGE_PERCENT: u64 = 1;
/// ...or at least this big. Every user who downloads the pack downloads its garbage too.
const CLOSING_GARBAGE_BYTES: u64 = 64 << 20;

/// What the pack is made of, for [`should_compact`].
#[derive(Debug, Clone, Copy)]
pub(super) struct Footprint {
    /// The committed end of the pack ([`committed_end`]): its logical size.
    pub committed_end: u64,
    /// The bytes of media the committed index references.
    pub live_media: u64,
    /// The bytes of uncommitted media the working copy has before the committed end: compaction
    /// keeps it, so it isn't garbage.
    pub uncommitted: u64,
    /// The committed index's size.
    pub index: u64,
    /// Garbage that's been cleared by punching a hole, so takes no disk space.
    pub punched: u64,
}

impl Footprint {
    /// Everything compaction would drop: the file up to the committed end, less its header, the
    /// media it keeps, the index and the trailer.
    pub fn garbage(&self) -> u64 {
        self.committed_end.saturating_sub(
            HEADER_SIZE as u64
                + self.live_media
                + self.uncommitted
                + self.index
                + TRAILER_SIZE as u64,
        )
    }
}

/// Whether there's enough garbage for a compaction `when` to be worth it.
///
/// While editing, garbage that's been punched out is left alone: it costs no disk space, and
/// autosave would otherwise rewrite a big pack every few dozen commits. Closing goes by the
/// file's logical size, punched or not, because that's what an upload or a download sends.
pub(super) fn should_compact(footprint: &Footprint, when: CompactWhen) -> bool {
    let garbage = match when {
        CompactWhen::Idle => footprint.garbage().saturating_sub(footprint.punched),
        CompactWhen::Closing | CompactWhen::Always => footprint.garbage(),
    };
    let (percent, bytes) = match when {
        CompactWhen::Always => return garbage > 0,
        CompactWhen::Idle => (IDLE_GARBAGE_PERCENT, IDLE_GARBAGE_BYTES),
        CompactWhen::Closing => (CLOSING_GARBAGE_PERCENT, CLOSING_GARBAGE_BYTES),
    };
    garbage > 0 && (garbage >= bytes || garbage * 100 >= footprint.committed_end * percent)
}

/// One media file in an index.
#[derive(Debug, Clone, Copy)]
pub(super) struct IndexedMedia {
    pub id: u64,
    pub offset: u64,
    /// The file's bytes and the thumbnail after them, which move together.
    pub length: u64,
}

/// The committed index, read out of the pack into a file of its own.
struct CommittedIndex {
    _staging: tempfile::TempDir,
    path: PathBuf,
    media: Vec<IndexedMedia>,
}

impl MediaPack {
    /// Cancels a running compaction (and one that's waiting to start). It stops at its next check,
    /// within one chunk of copying, and leaves the pack as it was.
    pub fn cancel_compaction(&self) {
        self.file.cancel_compaction();
    }

    /// Rewrites the pack without its garbage, if there's enough of it for `when`. `on_progress`
    /// gets bytes copied and bytes to copy.
    ///
    /// Runs alongside edits (it never touches the working copy's content) and after
    /// [`close`](Self::close). Saves, "Save as" and discarding changes cancel it.
    pub async fn compact(
        &self,
        when: CompactWhen,
        on_progress: impl Fn(u64, u64) + Send + Sync + 'static,
    ) -> Result<Compacted> {
        if self.path.is_none() {
            return Ok(Compacted::NotNeeded);
        }
        if when == CompactWhen::Idle && self.closing.load(Ordering::SeqCst) {
            return Ok(Compacted::NotNeeded);
        }
        self.file.compact(when, on_progress).await
    }
}

impl PackFile {
    /// Fails if a compaction's rename landed but the writer couldn't catch up with it.
    pub(super) fn check_offsets_current(&self) -> Result<()> {
        if self.stale_offsets.load(Ordering::SeqCst) {
            bail!("the pack was compacted but the editor couldn't catch up; close and reopen it");
        }
        Ok(())
    }

    /// Cancels a running compaction (and one that's waiting to start). It stops at its next check,
    /// within one chunk of copying, and leaves the pack as it was.
    pub fn cancel_compaction(&self) {
        self.compaction_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Rewrites the pack without its garbage, if there's enough of it for `when`. `on_progress`
    /// gets bytes copied and bytes to copy. Media the writer has that isn't committed is carried
    /// over, uncommitted, and the writer follows it to its new offsets ([`Writer::compacted`]).
    pub(super) async fn compact(
        &self,
        when: CompactWhen,
        on_progress: impl Fn(u64, u64) + Send + Sync + 'static,
    ) -> Result<Compacted> {
        let pack = self.path.clone();
        let epoch = self.compaction_epoch.load(Ordering::SeqCst);
        let cancelled = {
            let current = self.compaction_epoch.clone();
            move || current.load(Ordering::SeqCst) != epoch
        };
        let _serial = self.serial().await;
        if cancelled() {
            return Ok(Compacted::Cancelled);
        }
        // Held throughout: nothing is appended to the file being copied. An import cancels the
        // compaction before it waits for this.
        let mut tail = self.tail.lock().await;
        if cancelled() {
            return Ok(Compacted::Cancelled);
        }
        self.check_offsets_current()?;
        let header = self.header();
        if header.is_default() {
            return Ok(Compacted::NotNeeded);
        }
        let started = Instant::now();

        let index = blocking::unblock({
            let (pack, dir, header) = (pack.clone(), self.scratch.clone(), header.clone());
            move || read_committed_index(&pack, &dir, &header)
        })
        .await?;
        let uncommitted = {
            let writer = self.writer.clone();
            let committed: HashSet<u64> = index.media.iter().map(|media| media.offset).collect();
            blocking::unblock(move || uncommitted_ranges(&*writer, &committed)).await?
        };
        let end = committed_end(&header);
        let footprint = Footprint {
            committed_end: end,
            live_media: index.media.iter().map(|media| media.length).sum(),
            uncommitted: uncommitted
                .iter()
                .map(|&(offset, length)| (offset + length).min(end).saturating_sub(offset))
                .sum(),
            index: header.index_length + header.icon_length,
            punched: self.punched_before(end),
        };
        let wanted = should_compact(&footprint, when);
        tracing::info!(?footprint, ?when, wanted, "considered compacting");
        if !wanted {
            return Ok(Compacted::NotNeeded);
        }

        let file = blocking::unblock({
            let pack = pack.clone();
            move || rewrite_file(&pack, &pack)
        })
        .await?;
        let generation = Uuid::new_v4().to_string();
        // The committed media first, then the uncommitted, then the index, so the file still
        // ends with the committed index's trailer.
        let ranges_to_copy: Vec<(u64, u64)> = index
            .media
            .iter()
            .map(|media| (media.offset, media.length))
            .chain(uncommitted.iter().copied())
            .collect();
        let copied = blocking::unblock({
            let pack = pack.clone();
            let rewrite_path = file.path().to_path_buf();
            let cancelled = cancelled.clone();
            move || {
                copy_media(
                    &pack,
                    &rewrite_path,
                    &ranges_to_copy,
                    &cancelled,
                    &on_progress,
                )
            }
        })
        .await?;
        let Some((moved, index_offset)) = copied else {
            return Ok(Compacted::Cancelled);
        };
        failpoints::hit(&pack, Step::MediaWritten)?;

        // The committed index, with the media where it now is.
        let (index_bytes, ranges) = blocking::unblock({
            let (path, generation, moved) = (index.path.clone(), generation.clone(), moved.clone());
            let media = index.media.clone();
            move || move_index_media(&path, &media, &moved, &generation)
        })
        .await?;
        // Before the rename can make it the pack: a crash after that has to find the working
        // copy a draft of the compacted pack, with where its media went.
        let pending = Commit {
            seq: header.seq + 1,
            generation: Some(generation.clone()),
        };
        blocking::unblock({
            let (writer, pending, moved) = (self.writer.clone(), pending.clone(), moved.clone());
            move || writer.compaction_pending(&pending, &moved)
        })
        .await?;
        let mut out = File::from(fs::OpenOptions::new().write(true).open(file.path())?);
        let icon = index_icon(&index_bytes)?;
        let new_header = commit_index(
            &mut out,
            &header,
            index_offset,
            &icon,
            &index_bytes,
            &pack,
            true,
        )
        .await?;
        drop(out);
        if cancelled() {
            return Ok(Compacted::Cancelled);
        }

        // The rename, and the working copy catching up with it, under the archive lock: a preview
        // looks up an offset and opens the pack under the same lock, so it sees both old or both
        // new.
        let _archive_guard = self.archive_io.write().await;
        let synced = blocking::unblock({
            let pack = pack.clone();
            move || -> Result<io::Result<()>> {
                replace_file(file, &pack)?;
                // Write access: Windows won't flush a handle opened only for reading.
                let synced = fs::OpenOptions::new()
                    .write(true)
                    .open(&pack)
                    .and_then(|persisted| persisted.sync_all())
                    .and_then(|_| sync_parent_directory(&pack));
                failpoints::hit(&pack, Step::Renamed)?;
                Ok(synced)
            }
        })
        .await?;
        *tail = new_header.index_end();
        *self.header.write().unwrap() = new_header;
        self.note_committed(Some(ranges), true);
        let writer = self.writer.clone();
        let caught_up = blocking::unblock(move || writer.compacted(&pending)).await;
        if let Err(error) = caught_up {
            // The pack is fine, but the writer's offsets are the old file's. Committing from
            // them would commit an index pointing at the wrong bytes, so nothing more is written
            // until a reopen takes in the offsets stashed for it.
            self.stale_offsets.store(true, Ordering::SeqCst);
            return Err(error.context("the pack was compacted, but the editor must reopen it"));
        }
        drop(_archive_guard);
        tracing::info!(
            phase = "compact",
            elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
            garbage = footprint.garbage(),
            "compacted the pack"
        );
        synced?;
        Ok(Compacted::Done)
    }
}

/// The ranges the writer's media has in the pack that the committed index doesn't (by offset,
/// in `committed`): for the editor, imports not saved yet, and deleted media undo can bring back.
/// In pack order.
fn uncommitted_ranges(writer: &dyn Writer, committed: &HashSet<u64>) -> Result<Vec<(u64, u64)>> {
    let mut ranges = writer.media_ranges()?;
    ranges.sort_unstable();
    ranges.dedup();
    ranges.retain(|(offset, _)| !committed.contains(offset));
    Ok(ranges)
}

/// Reads the committed index out of `pack` into a staging folder in the working copy `dir`,
/// checked against its trailer, and lists its media in pack order.
fn read_committed_index(pack: &Path, dir: &Path, header: &Header) -> Result<CommittedIndex> {
    let mut file = fs::File::open(pack)?;
    let mut block = vec![0u8; header.index_length as usize + TRAILER_SIZE];
    file.seek(SeekFrom::Start(header.index_offset))?;
    file.read_exact(&mut block)?;
    check_index(header, &block)?;
    block.truncate(header.index_length as usize);
    let staging = tempfile::Builder::new()
        .prefix("pack-editor-compact-")
        .tempdir_in(dir)?;
    let path = staging.path().join("index.db");
    fs::write(&path, &block)?;
    let media = index_media(&path)?;
    Ok(CommittedIndex {
        _staging: staging,
        path,
        media,
    })
}

/// The media in the runtime index at `path`, in pack order.
pub(super) fn index_media(path: &Path) -> Result<Vec<IndexedMedia>> {
    let connection = rusqlite::Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = connection.prepare(
        "SELECT id, \"offset\", length + COALESCE(thumbnail_length, 0) FROM media
         ORDER BY \"offset\"",
    )?;
    let media = statement
        .query_map([], |row| {
            Ok(IndexedMedia {
                id: row.get(0)?,
                offset: row.get(1)?,
                length: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(media)
}

/// Moves `media` in the runtime index at `path` to where [`copy_media`] put it (`moved`: old
/// offset to new), and gives the index `generation`. Returns the index's bytes and its media
/// ranges, ready to commit.
pub(super) fn move_index_media(
    path: &Path,
    media: &[IndexedMedia],
    moved: &HashMap<u64, u64>,
    generation: &str,
) -> Result<(Vec<u8>, RangeSet)> {
    let mut connection = rusqlite::Connection::open(path)?;
    connection.pragma_update(None, "journal_mode", "DELETE")?;
    let tx = connection.transaction()?;
    for file in media {
        tx.execute(
            "UPDATE media SET \"offset\" = ? WHERE id = ?",
            params![moved[&file.offset], file.id],
        )?;
    }
    editor_db::set_runtime_generation(&tx, generation)?;
    tx.commit()?;
    let ranges = index_media_ranges(&connection)?;
    drop(connection);
    Ok((fs::read(path)?, ranges))
}

/// Copies each `(offset, length)` range from `pack` into `out`, back to back from the header, and
/// returns where each one went (old offset to new) and the end of the last. `None` if cancelled
/// part-way.
pub(super) fn copy_media(
    pack: &Path,
    out: &Path,
    ranges: &[(u64, u64)],
    cancelled: &impl Fn() -> bool,
    on_progress: &impl Fn(u64, u64),
) -> Result<Option<(HashMap<u64, u64>, u64)>> {
    const CHUNK: usize = 4 * 1024 * 1024;
    let total: u64 = ranges.iter().map(|(_, length)| length).sum();
    let mut source = fs::File::open(pack)?;
    let mut destination = fs::OpenOptions::new().write(true).open(out)?;
    // The header goes in last, when the index is committed.
    destination.seek(SeekFrom::Start(HEADER_SIZE as u64))?;
    let mut buffer = vec![0u8; CHUNK];
    let mut moved = HashMap::with_capacity(ranges.len());
    let mut at = HEADER_SIZE as u64;
    let mut done = 0u64;
    on_progress(0, total);
    for &(offset, length) in ranges {
        source.seek(SeekFrom::Start(offset))?;
        let mut remaining = length;
        while remaining > 0 {
            if cancelled() {
                return Ok(None);
            }
            let amount = remaining.min(CHUNK as u64) as usize;
            source.read_exact(&mut buffer[..amount])?;
            destination.write_all(&buffer[..amount])?;
            remaining -= amount as u64;
            done += amount as u64;
            on_progress(done, total);
        }
        moved.insert(offset, at);
        at += length;
    }
    destination.flush()?;
    Ok(Some((moved, at)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn footprint(committed_end: u64, live_media: u64) -> Footprint {
        Footprint {
            committed_end,
            live_media,
            uncommitted: 0,
            index: 1000,
            punched: 0,
        }
    }

    #[test]
    fn idle_compaction_ignores_punched_garbage_and_closing_does_not() {
        let overhead = HEADER_SIZE as u64 + 1000 + TRAILER_SIZE as u64;
        let half_garbage = Footprint {
            punched: 50_000,
            ..footprint(100_000, 50_000 - overhead)
        };
        assert!(!should_compact(&half_garbage, CompactWhen::Idle));
        assert!(should_compact(&half_garbage, CompactWhen::Closing));
        let mostly_punched = Footprint {
            punched: 24_000,
            ..half_garbage
        };
        assert!(should_compact(&mostly_punched, CompactWhen::Idle));
    }

    #[test]
    fn idle_compaction_waits_for_a_quarter_of_the_file_or_a_gigabyte() {
        let overhead = HEADER_SIZE as u64 + 1000 + TRAILER_SIZE as u64;
        let compacts = |end, live| should_compact(&footprint(end, live), CompactWhen::Idle);
        assert!(!compacts(100_000, 100_000 - overhead - 24_000));
        assert!(compacts(100_000, 100_000 - overhead - 25_000));
        // A 40 GB pack with 1 GB of garbage: 2.5%, but a gigabyte.
        assert!(compacts(40 << 30, (39 << 30) - overhead));
        assert!(!compacts(40 << 30, (39 << 30) - overhead + 1));
    }

    #[test]
    fn closing_compacts_at_a_percent_or_64_mb() {
        let overhead = HEADER_SIZE as u64 + 1000 + TRAILER_SIZE as u64;
        let compacts = |end, live| should_compact(&footprint(end, live), CompactWhen::Closing);
        assert!(!compacts(100_000, 100_000 - overhead - 999));
        assert!(compacts(100_000, 100_000 - overhead - 1000));
        // 10 GB: 64 MB comes first.
        assert!(compacts(10 << 30, (10 << 30) - overhead - (64 << 20)));
        assert!(!compacts(10 << 30, (10 << 30) - overhead - (64 << 20) + 1));
    }

    #[test]
    fn nothing_to_drop_is_never_worth_compacting() {
        let overhead = HEADER_SIZE as u64 + 1000 + TRAILER_SIZE as u64;
        for when in [CompactWhen::Idle, CompactWhen::Closing, CompactWhen::Always] {
            assert!(!should_compact(&footprint(10_000, 10_000 - overhead), when));
        }
        assert!(should_compact(
            &footprint(10_000, 10_000 - overhead - 1),
            CompactWhen::Always
        ));
    }
}
