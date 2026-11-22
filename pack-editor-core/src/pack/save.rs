//! The save pipeline: exporting the working database's index and committing it to the pack
//! (`design/pack-storage.md`).
//!
//! Media is already in the pack by the time a save runs: imports append each file as soon as
//! it's encoded (`media.rs`). A save only writes **an index**, then the header that commits it:
//! at the end of the last append, or, when nothing has been appended since the last commit, in
//! the space the index before that one left (see [`reuse_offset`]). Nothing committed is moved
//! or written over, so a crash at any point leaves either the old pack or the new one, and a
//! running session's offsets stay valid. The garbage that leaves behind is cleared after each save (`garbage.rs`) and dropped by
//! compaction (`compact.rs`), which is never part of a save.

use super::*;

use std::{
    fs,
    io::{self, SeekFrom},
    path::Path,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Result};
use rusqlite::{params, TransactionBehavior};
use shared::pack::{Header, HEADER_SIZE, TRAILER_SIZE};

use super::compact;
use super::failpoints::{self, Step};
use super::garbage::RangeSet;
use async_fs::{File, OpenOptions};
use futures_lite::io::{AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

use super::file::{PackFile, Serial};
use super::working_copy::{self, Commit};
use crate::editor_db;

/// The title an untitled draft starts with. A pack still titled this at its first save is
/// titled after its file instead (see [`MediaPack::ensure_name`]).
pub const UNTITLED_TITLE: &str = "Untitled Pack";

impl MediaPack {
    /// Gives a pack with no name its name (`design/identity.md`, "When the name is set"): derived
    /// from its title and author, after first titling it after the file at `path` if its title is
    /// still [`UNTITLED_TITLE`]. Called before every commit, so it takes effect at the first save,
    /// and for a pack from before names, at its next one.
    ///
    /// Not an undo entry: the name is stored once and never derived again. Undo restores only the
    /// columns an entry changed, so undoing an edit to the title or author leaves it alone.
    ///
    /// Returns whether it named the pack, so the caller can tell the views.
    pub(super) async fn ensure_name(&self, path: &Path) -> Result<bool> {
        let mut metadata = self.metadata();
        if metadata.name.is_some() {
            return Ok(false);
        }
        if metadata.title == UNTITLED_TITLE {
            if let Some(stem) = path.file_stem().map(|stem| stem.to_string_lossy()) {
                if !stem.trim().is_empty() {
                    metadata.title = stem.trim().to_string();
                }
            }
        }
        let name = Slug::derive(metadata.creator.as_deref(), &metadata.title).to_string();
        let pool = self.db_pool.clone();
        let title = metadata.title;
        // Conditional, since edits carry on during a save: a title changed since the snapshot
        // above is kept, and so is a name set meanwhile.
        let metadata = blocking::unblock(move || -> Result<Metadata> {
            let connection = pool.get()?;
            connection.execute(
                "UPDATE pack_metadata
                 SET title = CASE WHEN title = ? THEN ? ELSE title END, name = ?
                 WHERE singleton = 1 AND name IS NULL",
                params![UNTITLED_TITLE, title, name],
            )?;
            Ok(Metadata::read(&connection)?)
        })
        .await?;
        *self.metadata.write().unwrap() = metadata;
        Ok(true)
    }

    /// Notes in the working copy that `pending` is about to be committed (see
    /// [`working_copy::record_pending`]). Must succeed before the commit's header is written.
    pub(super) async fn record_pending(&self, pending: Commit) -> Result<()> {
        let pool = self.db_pool.clone();
        blocking::unblock(move || working_copy::record_pending(&*pool.get()?, &pending)).await
    }

    /// Exports the index for this save into `runtime_path`, inside one read transaction on the
    /// working database: WAL keeps that transaction's view fixed while edits carry on, so the
    /// index is exactly the working copy as of one edit (`design/pack-storage.md`, "Autosave").
    /// No lock is taken, and no edit waits for it.
    ///
    /// An import records its file and the file's place in the pack in one transaction, so every
    /// file the export sees is in the pack already.
    async fn export_pinned(&self, generation: &str, runtime_path: &Path) -> Result<Pinned> {
        let revision = self.revision.load(Ordering::SeqCst);
        let db_path = self.db_path.clone();
        let runtime_path = runtime_path.to_path_buf();
        let generation = generation.to_string();
        let started = Instant::now();
        let pinned = blocking::unblock(move || -> Result<Pinned> {
            {
                let _ = fs::remove_file(&runtime_path);
                let mut runtime = rusqlite::Connection::open(&runtime_path)?;
                shared::db::migrate(&mut runtime)?;
            }
            // Not from the pool: closing this connection on any error reliably ends its
            // transaction, and the attachment goes with it.
            let mut connection = rusqlite::Connection::open(&db_path)?;
            connection.busy_timeout(Duration::from_millis(5000))?;
            connection.pragma_update(None, "foreign_keys", true)?;
            connection.execute(
                "ATTACH DATABASE ? AS runtime",
                [runtime_path.to_string_lossy().as_ref()],
            )?;
            let tx = connection.transaction()?;
            // The first read of the working database fixes the transaction's view of it.
            let state_id: String = tx.query_row(
                "SELECT current_state_id FROM main.editor_state WHERE singleton = 1",
                [],
                |row| row.get(0),
            )?;
            let pending_history: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.history_entries WHERE status = 'pending')",
                [],
                |row| row.get(0),
            )?;
            editor_db::copy_to_runtime(&tx, "main", "runtime", &generation)?;
            tx.commit()?;
            Ok(Pinned {
                revision,
                state_id,
                pending_history,
            })
        })
        .await?;
        log_save_phase("export_runtime_database", started);
        Ok(pinned)
    }

    /// After a commit lands: marks the working copy a draft of the new commit, saved as of the
    /// export. One short transaction; an edit that comes along meanwhile waits for it in
    /// SQLite's busy timeout.
    ///
    /// The database is only marked saved when no import was in progress at the export: an
    /// import adds files under one history state, so that state doesn't say which of them the
    /// commit has. Then a crash leaves the working copy with work to commit, and autosave
    /// commits it again, which is harmless.
    async fn reconcile_append(&self, pinned: &Pinned, commit: Commit) -> Result<()> {
        let started = Instant::now();
        let saved_state_id = (!pinned.pending_history).then(|| pinned.state_id.clone());
        let pool = self.db_pool.clone();
        blocking::unblock(move || -> Result<()> {
            let mut connection = pool.get()?;
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE editor_state SET saved_state_id = COALESCE(?, saved_state_id)
                 WHERE singleton = 1",
                params![saved_state_id],
            )?;
            working_copy::advance_base(&tx, &commit)?;
            tx.commit()?;
            Ok(())
        })
        .await?;
        log_save_phase("reconcile_live_database", started);
        self.mark_saved_at(pinned.revision);
        Ok(())
    }

    /// Commits the working copy's index to the pack (`design/pack-storage.md`, "An append save").
    async fn append(&self, serial: &Serial<'_>) -> Result<()> {
        let staging = tempfile::Builder::new()
            .prefix("pack-editor-save-")
            .tempdir_in(&self.dir)?;
        let runtime_path = staging.path().join("runtime.db");
        let generation = Uuid::new_v4().to_string();
        let previous = self.file.header();
        let commit = Commit {
            seq: previous.seq + 1,
            generation: Some(generation.clone()),
        };
        // Before the header can land: reopening after a crash goes by this to know the commit
        // on disk for its own.
        self.record_pending(commit.clone()).await?;

        let pinned = self.export_pinned(&generation, &runtime_path).await?;
        failpoints::hit(self.file.path(), Step::MediaWritten)?;

        let ranges = blocking::unblock({
            let runtime_path = runtime_path.clone();
            move || garbage::index_file_media_ranges(&runtime_path)
        })
        .await?;
        let tail_started = Instant::now();
        let index = async_fs::read(&runtime_path).await?;
        if let Err(error) = self.file.commit(serial, &index, &ranges).await {
            let landed = self.file.header() != previous;
            if let Err(settle) = self.settle_failed_commit(landed).await {
                tracing::error!(
                    "could not settle the working copy after a failed commit: {settle:#}"
                );
            }
            return Err(error);
        }
        log_save_phase("commit_index_and_header", tail_started);

        self.reconcile_append(&pinned, commit).await?;
        Ok(())
    }

    /// After a commit fails: the working copy is a draft of whichever commit is on disk, the
    /// pending one if it `landed`, the one before if not.
    async fn settle_failed_commit(&self, landed: bool) -> Result<()> {
        let pool = self.db_pool.clone();
        blocking::unblock(move || -> Result<()> {
            let mut connection = pool.get()?;
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let record = working_copy::Record::read(&tx)?;
            let base = if landed { record.pending } else { record.base };
            if let Some(base) = base {
                working_copy::advance_base(&tx, &base)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Commits the working copy to the pack. Always an append (`design/pack-storage.md`, "An
    /// append save"): the work is proportional to the index, never to the pack's size.
    /// Shedding the garbage appends leave is [`compact`](Self::compact)'s job, and a save cancels
    /// one that's running rather than wait for it. Edits carry on throughout.
    pub async fn save(&self) -> Result<()> {
        if self.closing.load(Ordering::SeqCst) {
            bail!("pack is closing");
        }
        if self.path.is_none() {
            bail!("pack has not been assigned a save location");
        }
        if self.is_saved() {
            return Ok(());
        }
        self.file.cancel_compaction();
        let serial = self.file.serial().await;
        self.file.check_offsets_current()?;
        // Another queued save may already have persisted the current revision.
        if self.is_saved() {
            return Ok(());
        }
        let path = self.path.clone().expect("checked above");
        self.ensure_name(&path).await?;
        let save_started = Instant::now();
        let result = self.append(&serial).await;
        if result.is_ok() {
            self.file.clear_garbage(&serial).await;
        }
        tracing::info!(
            phase = "save_total",
            elapsed_ms = save_started.elapsed().as_secs_f64() * 1000.0,
            success = result.is_ok(),
            "save completed"
        );
        result
    }

    /// An untitled draft's first save: commits its index in the draft's own pack, which already
    /// holds its media, clears what the draft let go of, and moves that pack to `path` (a rename
    /// where it can, a copy across filesystems).
    async fn first_save(&self, serial: &Serial<'_>, path: &Path) -> Result<()> {
        self.ensure_name(path).await?;
        self.append(serial).await?;
        // Media the draft imported and then let go of would otherwise leave with the pack.
        self.file.clear_garbage(serial).await;
        let (from, to) = (self.file.path().to_path_buf(), path.to_path_buf());
        blocking::unblock(move || move_file(&from, &to)).await?;
        Ok(())
    }

    /// Writes the working copy, as it is now, to a fresh pack at `path`, its own `seq` from 1:
    /// exports its index in a pinned read (as a save does), copies the media that index has into
    /// the new file back to back, and commits the index there with the media's new offsets. The
    /// pack this one is of isn't touched. `on_progress` gets bytes copied and bytes to copy.
    /// Holding `serial`, so nothing moves or clears the media being copied.
    async fn write_copy(
        &self,
        _serial: &Serial<'_>,
        path: &Path,
        on_progress: impl Fn(u64, u64) + Send + Sync + 'static,
    ) -> Result<()> {
        let staging = tempfile::Builder::new()
            .prefix("pack-editor-save-as-")
            .tempdir_in(&self.dir)?;
        let runtime_path = staging.path().join("runtime.db");
        let generation = Uuid::new_v4().to_string();
        // A pack from before names gets one here, so the copy has the same one. (A plain copy:
        // `design/identity.md`, "Save as".)
        self.ensure_name(path).await?;
        self.export_pinned(&generation, &runtime_path).await?;

        let (from, to) = (self.file.path().to_path_buf(), path.to_path_buf());
        let (file, index, index_offset) = blocking::unblock(move || -> Result<_> {
            let media = compact::index_media(&runtime_path)?;
            let ranges: Vec<(u64, u64)> = media
                .iter()
                .map(|file| (file.offset, file.length))
                .collect();
            let file = rewrite_file(&to, &from)?;
            let (moved, index_offset) =
                compact::copy_media(&from, file.path(), &ranges, &|| false, &on_progress)?
                    .ok_or_else(|| anyhow!("copying the media was cancelled"))?;
            let (index, _) = compact::move_index_media(&runtime_path, &media, &moved, &generation)?;
            Ok((file, index, index_offset))
        })
        .await?;
        // Its own `seq` from 1. The same name: "Save as" is a plain copy.
        let mut out = File::from(fs::OpenOptions::new().write(true).open(file.path())?);
        let icon = index_icon(&index)?;
        commit_index(
            &mut out,
            &Header::new(),
            index_offset,
            &icon,
            &index,
            path,
            true,
        )
        .await?;
        drop(out);
        let to = path.to_path_buf();
        blocking::unblock(move || -> Result<()> {
            replace_file(file, &to)?;
            sync_parent_directory(&to)?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    /// Saves the pack to `path`, which then gets a working copy of its own, and returns it
    /// opened there. An untitled draft's pack moves there (see `first_save`). A saved pack is
    /// written there afresh, as its working copy is now, and the file it was opened from stays
    /// as its last commit left it. `None` when `path` is the pack's own file, which just saves.
    ///
    /// The working copy isn't locked against edits: an edit made while this runs goes to this
    /// pack's working copy, not the new file's, so the caller stops editing until it's done.
    pub async fn save_as(
        &self,
        path: &Path,
        on_progress: impl Fn(u64, u64) + Send + Sync + 'static,
    ) -> Result<Option<Self>> {
        if self.closing.load(Ordering::SeqCst) {
            bail!("pack is closing");
        }
        let same_file = |a: &Path, b: &Path| match (fs::canonicalize(a), fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a == b,
            _ => a == b,
        };
        if self
            .path
            .as_deref()
            .is_some_and(|current| same_file(current, path))
        {
            self.save().await?;
            return Ok(None);
        }

        self.file.cancel_compaction();
        {
            let serial = self.file.serial().await;
            self.file.check_offsets_current()?;
            if self.path.is_none() {
                self.first_save(&serial, path).await?;
                // Moved away: the draft's folder goes when this is dropped.
                self.working_copy.delete.store(true, Ordering::SeqCst);
            } else {
                self.write_copy(&serial, path, on_progress).await?;
            }
        }
        let opened = Self::open_internal(path.to_path_buf(), &self.data_dir, true).await?;
        Ok(Some(opened))
    }
}

impl PackFile {
    /// Commits `index` (whose media is `index_ranges`), one `seq` after the header in memory, and
    /// makes the result the header in memory. Under the append lock, so nothing is appended
    /// between the index and its header, which is what lets a torn header be rebuilt from the
    /// trailer at the end of the file.
    ///
    /// The index goes in the space before the current index when it fits there and nothing has
    /// been appended since ([`reuse_offset`]), and the file is cut off after it once its header
    /// is durable. Otherwise it goes at the tail.
    ///
    /// If it fails, the file is cut off at the tail before the lock goes, so an import can't
    /// append over an index whose header may have landed (see [`resync`](Self::resync)).
    ///
    /// On success, `index_ranges` are what's committed, for clearing garbage. The caller holds
    /// [`serial`](Self::serial).
    pub(super) async fn commit(
        &self,
        _serial: &Serial<'_>,
        index: &[u8],
        index_ranges: &RangeSet,
    ) -> Result<Header> {
        self.check_offsets_current()?;
        let icon = index_icon(index)?;
        let mut tail = self.tail.lock().await;
        let previous = self.header.read().unwrap().clone();
        let reused = self
            .reusable_offset(
                &previous,
                *tail,
                (icon.len() + index.len()) as u64,
                index_ranges,
            )
            .await?;
        if let Some(offset) = reused {
            // What was cleared from here on is about to hold this index, or be cut off and
            // appended to again, so it's no longer known to be clear.
            self.forget_cleared_from(offset);
        }
        let result = async {
            let mut file = OpenOptions::new().write(true).open(&self.path).await?;
            match reused {
                None => {
                    commit_index(&mut file, &previous, *tail, &icon, index, &self.path, true).await
                }
                Some(offset) => {
                    // A torn header is repaired from the trailer at the end of the file, which
                    // has to be the previous commit's. A crash before an earlier cut can have
                    // left an older index past it.
                    let end = committed_end(&previous);
                    if file.metadata().await?.len() > end {
                        file.set_len(end).await?;
                        file.sync_all().await?;
                    }
                    let committed = commit_index(
                        &mut file, &previous, offset, &icon, index, &self.path, false,
                    )
                    .await?;
                    // The previous index is garbage now. Unsynced: if a crash undoes this, the
                    // next commit cuts it off (above) or writes over it.
                    file.set_len(committed.index_end()).await?;
                    failpoints::hit(&self.path, Step::CutOff)?;
                    Ok(committed)
                }
            }
        }
        .await;
        match result {
            Ok(committed) => {
                *tail = committed.index_end();
                *self.header.write().unwrap() = committed.clone();
                self.note_committed(Some(index_ranges.clone()), false);
                Ok(committed)
            }
            Err(error) => {
                if let Err(resync) = self.resync(&mut tail, reused.is_some()).await {
                    tracing::error!(
                        "could not re-read the pack header after a failed commit: {resync:#}"
                    );
                }
                Err(error)
            }
        }
    }

    /// After a commit fails, holding the append lock: makes the in-memory header match the pack
    /// on disk, and cuts off the index the commit wrote past the tail. Whether the commit landed
    /// is whether the header changed.
    ///
    /// A failure before the header write leaves the previous commit in force, and the new index
    /// as garbage after the tail. One during or after the header write may have committed: then
    /// the committed end is past the tail, and becomes the tail. Media appended before the
    /// commit, committed or not, lies before the tail and is left alone.
    ///
    /// `reused`: the commit put its index before the previous one. If it landed, nothing past
    /// its trailer is needed (that's what let it go there), so that's the new tail. If not, the
    /// previous index is still at the end of the file, untouched.
    async fn resync(&self, tail: &mut u64, reused: bool) -> Result<()> {
        let file = self.path.clone();
        let opened = blocking::unblock(move || -> Result<_> {
            let mut file = fs::OpenOptions::new().read(true).write(true).open(&file)?;
            Ok(shared::pack::open_for_writing(&mut file)?)
        })
        .await?;
        let landed = {
            let mut header = self.header.write().unwrap();
            let landed = *header != opened.header;
            if landed {
                tracing::warn!(
                    "a failed save's commit reached the disk; continuing from seq {}",
                    opened.header.seq
                );
                // What that commit references isn't known here, so clearing waits for the next
                // one.
                self.note_committed(None, false);
            }
            *header = opened.header.clone();
            landed
        };
        *tail = if landed && reused {
            committed_end(&opened.header)
        } else {
            (*tail).max(committed_end(&opened.header))
        };
        let (file, cut_at) = (self.path.clone(), *tail);
        blocking::unblock(move || -> io::Result<()> {
            let file = fs::OpenOptions::new().write(true).open(&file)?;
            if file.metadata()?.len() > cut_at {
                file.set_len(cut_at)?;
            }
            Ok(())
        })
        .await?;
        Ok(())
    }
}

/// Moves the pack at `from` to `to`: a rename on the same filesystem, otherwise a copy into a
/// temporary file beside `to`, synced and renamed over it.
fn move_file(from: &Path, to: &Path) -> Result<()> {
    match fs::rename(from, to) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            let parent = to
                .parent()
                .ok_or_else(|| anyhow!("pack destination has no parent directory"))?;
            let temporary = tempfile::Builder::new()
                .prefix(&rewrite_prefix(to))
                .tempfile_in(parent)?;
            fs::copy(from, temporary.path())?;
            temporary.as_file().sync_all()?;
            replace_file(temporary, to)?;
            let _ = fs::remove_file(from);
        }
        Err(error) => return Err(error.into()),
    }
    sync_parent_directory(to)?;
    Ok(())
}

/// The icon `index` (a runtime index's bytes) records, which its commit writes before it
/// (`design/pack-icons.md`). Empty for none.
pub(super) fn index_icon(index: &[u8]) -> Result<Vec<u8>> {
    let mut connection = rusqlite::Connection::open_in_memory()?;
    connection.deserialize_read_exact(rusqlite::MAIN_DB, index, index.len(), true)?;
    Ok(shared::pack::index_icon(&connection)?.unwrap_or_default())
}

/// Commits `icon` (empty for none: see [`index_icon`]) and `index` at `offset`, one `seq` after
/// `previous`, and returns the new header: writes the icon, the index and its trailer, cuts the
/// file off after them (if `cut`: not when they go before the previous index, which has to stay
/// until this header lands), syncs, then writes the header and syncs again. Until that header
/// write lands, the file still commits whatever it did before, and the trailer is what lets a
/// writer repair the header if the write tears (`design/pack-storage.md`, "The model"). `pack`
/// names the pack this is for, for failpoints.
pub(super) async fn commit_index(
    file: &mut File,
    previous: &Header,
    offset: u64,
    icon: &[u8],
    index: &[u8],
    pack: &Path,
    cut: bool,
) -> Result<Header> {
    let header = previous.next_commit(offset, icon.len() as u64, index.len() as u64);
    file.seek(SeekFrom::Start(header.commit_start())).await?;
    file.write_all(icon).await?;
    file.write_all(index).await?;
    file.write_all(&header.trailer(index).to_buf()).await?;
    file.flush().await?;
    if cut {
        file.set_len(header.index_end()).await?;
    }
    failpoints::hit(pack, Step::IndexWritten)?;
    file.sync_data().await?;
    failpoints::hit(pack, Step::IndexSynced)?;
    let buf = header.to_buf();
    file.seek(SeekFrom::Start(0)).await?;
    if failpoints::is_armed(pack, Step::HeaderTorn) {
        file.write_all(&buf[..HEADER_SIZE / 2]).await?;
        file.flush().await?;
        file.sync_data().await?;
        failpoints::hit(pack, Step::HeaderTorn)?;
    }
    file.write_all(&buf).await?;
    file.flush().await?;
    file.sync_data().await?;
    failpoints::hit(pack, Step::HeaderWritten)?;
    Ok(header)
}

/// Where a commit's index can go in the space before the previous index, `previous`
/// (`design/pack-storage.md`, "Reusing the previous index's space"): straight after the last
/// `needed` byte before it, if `length` bytes of icon and index, and its trailer, fit before
/// what `previous` commits (its icon, then its index) starts.
/// `None` if they don't, or if anything needed overlaps the previous index.
///
/// That space only holds garbage: the index before, deleted media nothing can bring back.
/// Writing there follows the same rule as appending: never over what a committed header
/// references.
pub(super) fn reuse_offset(previous: &Header, needed: &RangeSet, length: u64) -> Option<u64> {
    let previous_start = previous.commit_start();
    let mut start = HEADER_SIZE as u64;
    for &(range_start, range_end) in needed.ranges() {
        if range_start >= previous_start {
            break;
        }
        if range_end > previous_start {
            return None;
        }
        start = start.max(range_end);
    }
    (start + length + TRAILER_SIZE as u64 <= previous_start).then_some(start)
}

/// Where the next append goes: straight after the committed index's trailer, or after the header
/// for a pack with nothing committed. Nothing committed lies beyond it.
pub(super) fn committed_end(header: &Header) -> u64 {
    if header.is_default() {
        HEADER_SIZE as u64
    } else {
        header.index_end()
    }
}

/// The working copy as a save's export saw it.
struct Pinned {
    /// [`MediaPack::revision`] then: an edit since bumps it.
    revision: u64,
    state_id: String,
    pending_history: bool,
}
