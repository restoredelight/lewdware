//! Compaction: rewriting the pack without its garbage (`design/pack-storage.md`, "Compaction").
//!
//! Saves only append, so every save leaves garbage behind: the index it replaced, and whatever
//! media was deleted. Clearing (`garbage.rs`) removes its content, but not its size, and a pack is
//! made once and downloaded many times, so the size matters. Compaction writes what the committed
//! index references into a fresh file beside the pack, commits the same index (with the media's
//! new offsets) there, and renames it over the pack.
//!
//! It works from the **committed** pack, not the working copy: unsaved edits stay unsaved, and
//! the pack says exactly what it said before, only smaller. That makes it optional in the
//! strongest sense. It never runs inside a save, a save cancels it rather than wait for it, and if
//! it fails or is cancelled, the pack is the last save, untouched.

use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    sync::atomic::Ordering,
};

use rusqlite::{OpenFlags, TransactionBehavior};
use shared::pack::{check_index, HEADER_SIZE, TRAILER_SIZE};

use super::failpoints::{self, Step};
use super::garbage::{index_media_ranges, RangeSet};
use super::save::{commit_index, committed_end};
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
    /// The committed index's size.
    pub index: u64,
}

impl Footprint {
    /// Everything compaction would drop: the file, less its header, live media, index and
    /// trailer.
    pub fn garbage(&self) -> u64 {
        self.committed_end
            .saturating_sub(HEADER_SIZE as u64 + self.live_media + self.index + TRAILER_SIZE as u64)
    }
}

/// Whether there's enough garbage for a compaction `when` to be worth it.
pub(super) fn should_compact(footprint: &Footprint, when: CompactWhen) -> bool {
    let garbage = footprint.garbage();
    let (percent, bytes) = match when {
        CompactWhen::Always => return garbage > 0,
        CompactWhen::Idle => (IDLE_GARBAGE_PERCENT, IDLE_GARBAGE_BYTES),
        CompactWhen::Closing => (CLOSING_GARBAGE_PERCENT, CLOSING_GARBAGE_BYTES),
    };
    garbage > 0 && (garbage >= bytes || garbage * 100 >= footprint.committed_end * percent)
}

/// One media file in the committed index.
#[derive(Debug, Clone, Copy)]
struct Committed {
    id: u64,
    offset: u64,
    length: u64,
}

/// The committed index, read out of the pack into a file of its own.
struct CommittedIndex {
    _staging: tempfile::TempDir,
    path: PathBuf,
    media: Vec<Committed>,
}

impl MediaPack {
    /// Fails if a compaction's rename landed but the working copy couldn't catch up with it.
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
    /// gets bytes copied and bytes to copy.
    ///
    /// Runs alongside edits (it never touches the working copy's content) and after
    /// [`close`](Self::close). Saves, "Save as" and discarding changes cancel it.
    pub async fn compact(
        &self,
        when: CompactWhen,
        on_progress: impl Fn(u64, u64) + Send + Sync + 'static,
    ) -> Result<Compacted> {
        let Some(pack) = self.path.clone() else {
            return Ok(Compacted::NotNeeded);
        };
        if when == CompactWhen::Idle && self.closing.load(Ordering::SeqCst) {
            return Ok(Compacted::NotNeeded);
        }
        let epoch = self.compaction_epoch.load(Ordering::SeqCst);
        let cancelled = {
            let current = self.compaction_epoch.clone();
            move || current.load(Ordering::SeqCst) != epoch
        };
        let _save_guard = self.save_serial.lock().await;
        if cancelled() {
            return Ok(Compacted::Cancelled);
        }
        self.check_offsets_current()?;
        let header = self.header.read().unwrap().clone();
        if header.is_default() {
            return Ok(Compacted::NotNeeded);
        }
        let started = Instant::now();

        let index = spawn_blocking({
            let (pack, dir, header) = (pack.clone(), self.dir.clone(), header.clone());
            move || read_committed_index(&pack, &dir, &header)
        })
        .await??;
        let footprint = Footprint {
            committed_end: committed_end(&header),
            live_media: index.media.iter().map(|media| media.length).sum(),
            index: header.index_length,
        };
        let wanted = should_compact(&footprint, when);
        tracing::info!(?footprint, ?when, wanted, "considered compacting");
        if !wanted {
            return Ok(Compacted::NotNeeded);
        }

        // Media the working copy points at in the pack that the committed index doesn't
        // reference won't be in the new file, so it's copied out to the working copy first.
        self.materialize_uncommitted_media(&index.media).await?;
        if cancelled() {
            return Ok(Compacted::Cancelled);
        }

        let file = spawn_blocking({
            let pack = pack.clone();
            move || rewrite_file(&pack)
        })
        .await??;
        let generation = Uuid::new_v4().to_string();
        let copied = spawn_blocking({
            let pack = pack.clone();
            let rewrite_path = file.path().to_path_buf();
            let media = index.media.clone();
            let cancelled = cancelled.clone();
            move || copy_media(&pack, &rewrite_path, &media, &cancelled, &on_progress)
        })
        .await??;
        let Some(moved) = copied else {
            return Ok(Compacted::Cancelled);
        };
        failpoints::hit(&pack, Step::MediaWritten)?;

        // The committed index, with the media where it now is.
        let (index_bytes, ranges) = spawn_blocking({
            let (path, moved, generation) = (index.path.clone(), moved.clone(), generation.clone());
            move || -> Result<(Vec<u8>, RangeSet)> {
                let mut connection = rusqlite::Connection::open(&path)?;
                connection.pragma_update(None, "journal_mode", "DELETE")?;
                let tx = connection.transaction()?;
                for (id, (_, offset)) in &moved {
                    tx.execute(
                        "UPDATE media SET \"offset\" = ? WHERE id = ?",
                        params![offset, id],
                    )?;
                }
                editor_db::set_runtime_generation(&tx, &generation)?;
                tx.commit()?;
                let ranges = index_media_ranges(&connection)?;
                drop(connection);
                Ok((fs::read(&path)?, ranges))
            }
        })
        .await??;
        // Before the rename can make it the pack: a crash after that has to find the working
        // copy a draft of the compacted pack.
        self.record_pending(Commit {
            seq: header.seq + 1,
            generation: Some(generation.clone()),
        })
        .await?;
        let index_offset = HEADER_SIZE as u64 + footprint.live_media;
        let mut out = File::from_std(fs::OpenOptions::new().write(true).open(file.path())?);
        let new_header = commit_index(&mut out, &header, index_offset, &index_bytes, &pack).await?;
        drop(out);
        if cancelled() {
            return Ok(Compacted::Cancelled);
        }

        // The rename, and the working copy catching up with it, under the archive lock: a preview
        // looks up an offset and opens the pack under the same lock, so it sees both old or both
        // new.
        let _archive_guard = self.archive_io.write().await;
        let synced = spawn_blocking({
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
        .await??;
        let new_seq = new_header.seq;
        *self.header.write().unwrap() = new_header;
        self.note_committed(Some(ranges), true);
        let pool = self.db_pool.clone();
        let caught_up = spawn_blocking(move || -> Result<()> {
            let mut connection = pool.get()?;
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (id, (old, new)) in &moved {
                tx.execute(
                    "UPDATE pack_media SET \"offset\" = ?, generation_id = ?
                     WHERE media_id = ? AND \"offset\" = ?",
                    params![new, generation, id, old],
                )?;
            }
            // What's left was copied out to loose files before the rename.
            tx.execute(
                "DELETE FROM pack_media WHERE generation_id <> ?",
                [&generation],
            )?;
            tx.execute(
                "UPDATE editor_state SET archive_generation = ? WHERE singleton = 1",
                [&generation],
            )?;
            working_copy::advance_base(
                &tx,
                &Commit {
                    seq: new_seq,
                    generation: Some(generation.clone()),
                },
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
        if let Err(error) = caught_up {
            // The pack is fine, but the working copy's offsets are the old file's. Saving from
            // them would commit an index pointing at the wrong bytes, so nothing more is written
            // until a reopen rebuilds them from the new index (its generation won't match).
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

    /// Copies media the working copy points at in the pack, but that the committed index
    /// doesn't reference, out to loose files: deleted media that undo can restore, and media
    /// that undo restored but isn't saved yet. Compaction leaves it out of the new file.
    async fn materialize_uncommitted_media(&self, committed: &[Committed]) -> Result<()> {
        let Some(pack) = self.path.clone() else {
            return Ok(());
        };
        let committed: HashMap<u64, (u64, u64)> = committed
            .iter()
            .map(|media| (media.id, (media.offset, media.length)))
            .collect();
        let pool = self.db_pool.clone();
        let media_dir = self.dir.join("media");
        spawn_blocking(move || -> Result<()> {
            let rows = {
                let connection = pool.get()?;
                let mut statement = connection.prepare(
                    "SELECT m.id, m.hash, p.\"offset\", p.length
                     FROM media m JOIN pack_media p ON p.media_id = m.id
                     LEFT JOIN loose_media l ON l.media_id = m.id
                     WHERE l.media_id IS NULL",
                )?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, u64>(0)?,
                            row.get::<_, Vec<u8>>(1)?,
                            row.get::<_, u64>(2)?,
                            row.get::<_, u64>(3)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            let mut source = None;
            for (id, hash, offset, length) in rows {
                if committed.get(&id) == Some(&(offset, length)) {
                    continue;
                }
                let source = match &mut source {
                    Some(source) => source,
                    None => source.insert(fs::File::open(&pack)?),
                };
                let stored = format!("history-{}", Uuid::new_v4());
                let full_path = media_dir.join(&stored);
                let mut destination = fs::File::create(&full_path)?;
                source.seek(SeekFrom::Start(offset))?;
                io::copy(&mut (&mut *source).take(length), &mut destination)?;
                destination.sync_data()?;

                let mut live = pool.get()?;
                let tx = live.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM media WHERE id = ? AND hash = ?)",
                    params![id, hash],
                    |row| row.get(0),
                )?;
                if exists {
                    tx.execute(
                        "INSERT INTO loose_media(media_id, path, length) VALUES (?, ?, ?)
                         ON CONFLICT(media_id) DO NOTHING",
                        params![id, stored, length],
                    )?;
                } else {
                    tx.execute(
                        "INSERT OR IGNORE INTO pending_file_deletions(path) VALUES (?)",
                        [&stored],
                    )?;
                }
                tx.commit()?;
            }
            Ok(())
        })
        .await??;
        Ok(())
    }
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
    let media = {
        let connection =
            rusqlite::Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut statement =
            connection.prepare("SELECT id, \"offset\", length FROM media ORDER BY \"offset\"")?;
        let media = statement
            .query_map([], |row| {
                Ok(Committed {
                    id: row.get(0)?,
                    offset: row.get(1)?,
                    length: row.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        media
    };
    Ok(CommittedIndex {
        _staging: staging,
        path,
        media,
    })
}

/// Copies `media` from `pack` into `out`, contiguously from the header, and returns each one's
/// old and new offset. `None` if cancelled part-way.
fn copy_media(
    pack: &Path,
    out: &Path,
    media: &[Committed],
    cancelled: &impl Fn() -> bool,
    on_progress: &impl Fn(u64, u64),
) -> Result<Option<HashMap<u64, (u64, u64)>>> {
    const CHUNK: usize = 4 * 1024 * 1024;
    let total: u64 = media.iter().map(|media| media.length).sum();
    let mut source = fs::File::open(pack)?;
    let mut destination = fs::OpenOptions::new().write(true).open(out)?;
    // The header goes in last, when the index is committed.
    destination.seek(SeekFrom::Start(HEADER_SIZE as u64))?;
    let mut buffer = vec![0u8; CHUNK];
    let mut moved = HashMap::with_capacity(media.len());
    let mut at = HEADER_SIZE as u64;
    let mut done = 0u64;
    on_progress(0, total);
    for item in media {
        source.seek(SeekFrom::Start(item.offset))?;
        let mut remaining = item.length;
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
        moved.insert(item.id, (item.offset, at));
        at += item.length;
    }
    destination.flush()?;
    Ok(Some(moved))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn footprint(committed_end: u64, live_media: u64) -> Footprint {
        Footprint {
            committed_end,
            live_media,
            index: 1000,
        }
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
