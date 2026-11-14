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

use super::view::copy_range_forward;
use super::*;

use std::{
    fs::{self},
    io::{self, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Result};
use rayon::prelude::*;
use rusqlite::{params, TransactionBehavior};
use shared::pack::{check_index, Header, Metadata, Trailer, HEADER_SIZE, TRAILER_SIZE};

use super::failpoints::{self, Step};
use super::garbage::RangeSet;
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    task::spawn_blocking,
};
use uuid::Uuid;

use super::working_copy::{self, Commit};
use crate::editor_db;

impl MediaPack {
    /// Notes in the working copy that `pending` is about to be committed (see
    /// [`working_copy::record_pending`]). Must succeed before the commit's header is written.
    pub(super) async fn record_pending(&self, pending: Commit) -> Result<()> {
        let pool = self.db_pool.clone();
        spawn_blocking(move || working_copy::record_pending(&*pool.get()?, &pending)).await?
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
        let pinned = spawn_blocking(move || -> Result<Pinned> {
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
        .await??;
        log_save_phase("export_runtime_database", started);
        Ok(pinned)
    }

    /// After a commit lands: marks the working copy a draft of the new commit, saved as of the
    /// export. One short transaction; an edit that comes along meanwhile waits for it in
    /// SQLite's busy timeout. Returns whether the working copy is still what was saved.
    async fn reconcile_append(&self, pinned: &Pinned, commit: Commit) -> Result<bool> {
        let started = Instant::now();
        let saved_state_id =
            if pinned.pending_history && self.revision.load(Ordering::SeqCst) != pinned.revision {
                None
            } else {
                Some(pinned.state_id.clone())
            };
        let pool = self.db_pool.clone();
        let generation = commit
            .generation
            .clone()
            .ok_or_else(|| anyhow!("a commit without a generation"))?;
        spawn_blocking(move || -> Result<()> {
            let mut connection = pool.get()?;
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // It's the same file, with more appended: nothing moved.
            working_copy::label_committed(&tx, &generation)?;
            tx.execute(
                "UPDATE editor_state SET saved_state_id = ? WHERE singleton = 1",
                params![saved_state_id],
            )?;
            working_copy::advance_base(&tx, &commit)?;
            tx.commit()?;
            Ok(())
        })
        .await??;
        log_save_phase("reconcile_live_database", started);
        self.mark_saved_if_unchanged(pinned.revision)
    }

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
    pub(super) async fn commit_at_tail(
        &self,
        index: &[u8],
        index_ranges: &RangeSet,
    ) -> Result<Header> {
        let mut tail = self.tail.lock().await;
        let previous = self.header.read().unwrap().clone();
        let reused = self
            .reusable_offset(&previous, *tail, index.len() as u64, index_ranges)
            .await?;
        if let Some(offset) = reused {
            // What was cleared from here on is about to hold this index, or be cut off and
            // appended to again, so it's no longer known to be clear.
            self.forget_cleared_from(offset);
        }
        let result = async {
            let mut file = OpenOptions::new().write(true).open(&self.file).await?;
            match reused {
                None => commit_index(&mut file, &previous, *tail, index, &self.file, true).await,
                Some(offset) => {
                    // A torn header is repaired from the trailer at the end of the file, which
                    // has to be the previous commit's. A crash before an earlier cut can have
                    // left an older index past it.
                    let end = committed_end(&previous);
                    if file.metadata().await?.len() > end {
                        file.set_len(end).await?;
                        file.sync_all().await?;
                    }
                    let committed =
                        commit_index(&mut file, &previous, offset, index, &self.file, false)
                            .await?;
                    // The previous index is garbage now. Unsynced: if a crash undoes this, the
                    // next commit cuts it off (above) or writes over it.
                    file.set_len(committed.index_end()).await?;
                    failpoints::hit(&self.file, Step::CutOff)?;
                    Ok(committed)
                }
            }
        }
        .await;
        match result {
            Ok(committed) => {
                *tail = committed.index_end();
                *self.header.write().unwrap() = committed.clone();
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

    /// Commits the working copy's index to the pack (`design/pack-storage.md`, "An append save").
    async fn append(&self) -> Result<()> {
        let staging = tempfile::Builder::new()
            .prefix("pack-editor-save-")
            .tempdir_in(&self.dir)?;
        let runtime_path = staging.path().join("runtime.db");
        let generation = Uuid::new_v4().to_string();
        let commit = Commit {
            seq: self.header.read().unwrap().seq + 1,
            generation: Some(generation.clone()),
        };
        // Before the header can land: reopening after a crash goes by this to know the commit
        // on disk for its own.
        self.record_pending(commit.clone()).await?;

        let pinned = self.export_pinned(&generation, &runtime_path).await?;
        failpoints::hit(&self.file, Step::MediaWritten)?;

        let ranges = spawn_blocking({
            let runtime_path = runtime_path.clone();
            move || garbage::index_file_media_ranges(&runtime_path)
        })
        .await??;
        let tail_started = Instant::now();
        let index = tokio::fs::read(&runtime_path).await?;
        self.commit_at_tail(&index, &ranges).await?;
        log_save_phase("commit_index_and_header", tail_started);

        self.note_committed(Some(ranges), false);
        self.reconcile_append(&pinned, commit).await?;
        Ok(())
    }

    /// After a commit fails, holding the append lock: makes the in-memory header match the pack
    /// on disk, and cuts off the index the commit wrote past the tail.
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
        let file = self.file.clone();
        let opened = spawn_blocking(move || -> Result<_> {
            let mut file = fs::OpenOptions::new().read(true).write(true).open(&file)?;
            Ok(shared::pack::open_for_writing(&mut file)?)
        })
        .await??;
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
        let (file, cut_at) = (self.file.clone(), *tail);
        spawn_blocking(move || -> io::Result<()> {
            let file = fs::OpenOptions::new().write(true).open(&file)?;
            if file.metadata()?.len() > cut_at {
                file.set_len(cut_at)?;
            }
            Ok(())
        })
        .await??;
        // The working copy is now a draft of whichever commit is on disk: the pending one if it
        // landed, the one before if not.
        let pool = self.db_pool.clone();
        spawn_blocking(move || -> Result<()> {
            let mut connection = pool.get()?;
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let record = working_copy::Record::read(&tx)?;
            let base = if landed { record.pending } else { record.base };
            if let Some(base) = base {
                if let Some(generation) = landed.then_some(base.generation.as_deref()).flatten() {
                    working_copy::label_committed(&tx, generation)?;
                }
                working_copy::advance_base(&tx, &base)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await??;
        Ok(())
    }

    /// Commits the working copy to the pack. Always an append (`design/pack-storage.md`, "An
    /// append save"): the work is proportional to the index, never to the pack's size.
    /// Shedding the garbage appends leave is [`compact`](Self::compact)'s job, and a save cancels
    /// one that's running rather than wait for it.
    ///
    /// `on_progress` is kept for callers; a save no longer has media to copy, so it isn't called.
    pub async fn save(
        &self,
        _on_progress: impl Fn(usize, usize) + Send + Sync + 'static,
    ) -> Result<()> {
        if self.closing.load(Ordering::SeqCst) {
            bail!("pack is closing");
        }
        if self.path.is_none() {
            bail!("pack has not been assigned a save location");
        }
        if self.saved.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.cancel_compaction();
        let _save_guard = self.save_serial.lock().await;
        self.check_offsets_current()?;
        // Another queued save may already have persisted the current revision.
        if self.saved.load(Ordering::Relaxed) {
            return Ok(());
        }
        let save_started = Instant::now();
        let result = self.append().await;
        if result.is_ok() {
            self.clear_garbage().await;
        }
        tracing::info!(
            phase = "save_total",
            elapsed_ms = save_started.elapsed().as_secs_f64() * 1000.0,
            success = result.is_ok(),
            "save completed"
        );
        result
    }

    /// Writes the working copy's live media into a fresh pack at `to_path`, for "Save as",
    /// contiguously from the header. Records where each file now is in the working copy's
    /// `pack_media` (the working copy is reopened on the new file straight after), and returns
    /// the offset just past the last file, where the index goes.
    pub(super) async fn write_files(
        &self,
        to_path: PathBuf,
        on_progress: Arc<dyn Fn(usize, usize) + Send + Sync>,
    ) -> Result<u64> {
        let generation_id = Uuid::new_v4().to_string();
        let db_pool = self.db_pool.clone();
        let source_path = self.file.clone();
        spawn_blocking(move || -> Result<u64> {
            let mut conn = db_pool.get()?;
            let mut offset = HEADER_SIZE as u64;
            let embedded = {
                let mut statement = conn.prepare(
                    "SELECT m.id, p.\"offset\", p.length + COALESCE(p.thumbnail_length, 0) AS length
                     FROM media m
                     JOIN pack_media p ON p.media_id = m.id
                     WHERE m.deleted = FALSE ORDER BY p.\"offset\"",
                )?;
                let rows = statement
                    .query_map([], |row| {
                        Ok(MediaData {
                            id: row.get("id")?,
                            offset: row.get("offset")?,
                            length: row.get("length")?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };

            // Neighbours that stay neighbours are copied as one run.
            let mut embedded_offsets = Vec::new();
            let mut runs: Vec<CopyRun> = Vec::new();
            for media in embedded {
                let destination = offset;
                embedded_offsets.push((media.id, destination));
                if let Some(run) = runs.last_mut().filter(|run| {
                    run.source_offset + run.length == media.offset
                        && run.dest_offset + run.length == destination
                }) {
                    run.length += media.length;
                    run.media_ids.push(media.id);
                } else {
                    runs.push(CopyRun {
                        source_offset: media.offset,
                        dest_offset: destination,
                        length: media.length,
                        media_ids: vec![media.id],
                    });
                }
                offset += media.length;
            }

            fs::OpenOptions::new()
                .write(true)
                .open(&to_path)?
                .set_len(offset)?;
            let total = runs.iter().map(|run| run.media_ids.len()).sum::<usize>();
            let completed = AtomicUsize::new(0);
            runs.par_iter().try_for_each(|run| -> Result<()> {
                let mut source = fs::File::open(&source_path)?;
                let mut destination = fs::OpenOptions::new().write(true).open(&to_path)?;
                let mut buffer = vec![0; 4 * 1024 * 1024];
                copy_range_forward(&mut source, &mut destination, run, &mut buffer)?;
                let done = completed.fetch_add(run.media_ids.len(), Ordering::Relaxed)
                    + run.media_ids.len();
                on_progress(done, total);
                Ok(())
            })?;

            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (id, destination) in embedded_offsets {
                tx.execute(
                    "UPDATE pack_media SET \"offset\" = ?, generation_id = ? WHERE media_id = ?",
                    params![destination, generation_id, id],
                )?;
            }
            tx.execute(
                "UPDATE editor_state SET archive_generation = ? WHERE singleton = 1",
                [&generation_id],
            )?;
            tx.commit()?;
            Ok(offset)
        })
        .await?
    }

    /// An untitled draft's first save: commits its index in the draft's own pack, which already
    /// holds its media, clears what the draft let go of, and moves that pack to `path` (a rename
    /// where it can, a copy across filesystems). The caller holds `save_serial` and `saving`.
    async fn first_save(&self, path: &Path) -> Result<()> {
        let staging = tempfile::Builder::new()
            .prefix("pack-editor-save-as-")
            .tempdir_in(&self.dir)?;
        let runtime_path = staging.path().join("runtime.db");
        let pool = self.db_pool.clone();
        let export = runtime_path.clone();
        let generation = Uuid::new_v4().to_string();
        spawn_blocking(move || -> Result<()> {
            let connection = pool.get()?;
            // A draft's first commit: the index carries a generation from now on.
            working_copy::label_committed(&connection, &generation)?;
            editor_db::export_runtime(&connection, &export)
        })
        .await??;
        let ranges = spawn_blocking({
            let runtime_path = runtime_path.clone();
            move || garbage::index_file_media_ranges(&runtime_path)
        })
        .await??;
        let index = tokio::fs::read(&runtime_path).await?;
        self.commit_at_tail(&index, &ranges).await?;
        self.note_committed(Some(ranges), false);
        // Media the draft imported and then let go of would otherwise leave with the pack.
        self.clear_garbage().await;
        let (from, to) = (self.file.clone(), path.to_path_buf());
        spawn_blocking(move || move_file(&from, &to)).await??;
        self.mark_saved().await
    }

    pub async fn save_as(
        &self,
        path: &Path,
        on_progress: impl Fn(usize, usize) + Send + Sync + 'static,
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
            self.save(on_progress).await?;
            return Ok(None);
        }

        self.cancel_compaction();
        let _save_guard = self.save_serial.lock().await;
        self.check_offsets_current()?;
        let _handle = self.saving.write().await;

        if self.path.is_none() {
            self.first_save(path).await?;
        } else if self.saved.load(Ordering::Relaxed) {
            // Nothing to save, so the copy is the pack as committed, given a new `id`. That's in
            // the trailer too (it's what a torn header is rebuilt from), so both are rewritten.
            let mut file = OpenOptions::new()
                .write(true)
                .truncate(true)
                .create(true)
                .open(path)
                .await?;
            tokio::fs::copy(&self.file, path).await?;
            let header = self.header.read().unwrap().make_clone();
            let trailer_at = header.index_offset + header.index_length;
            file.set_len(header.index_end()).await?;
            file.seek(SeekFrom::Start(trailer_at)).await?;
            let mut trailer = [0u8; TRAILER_SIZE];
            let mut copy = File::open(path).await?;
            copy.seek(SeekFrom::Start(trailer_at)).await?;
            copy.read_exact(&mut trailer).await?;
            let trailer = Trailer::from_buf(&trailer)
                .ok_or_else(|| anyhow!("the pack's index trailer is damaged"))?;
            file.write_all(
                &Trailer {
                    id: header.id,
                    ..trailer
                }
                .to_buf(),
            )
            .await?;
            file.sync_data().await?;
            file.seek(SeekFrom::Start(0)).await?;
            file.write_all(&header.to_buf()).await?;
            file.sync_data().await?;
        } else {
            let mut file = OpenOptions::new()
                .write(true)
                .truncate(true)
                .create(true)
                .open(path)
                .await?;
            let on_progress = Arc::new(on_progress);
            let offset = self.write_files(path.to_path_buf(), on_progress).await?;

            let export = tempfile::Builder::new()
                .prefix("pack-editor-save-as-")
                .tempdir_in(&self.dir)?;
            let runtime_path = export.path().join("runtime.db");
            let pool = self.db_pool.clone();
            let runtime_for_export = runtime_path.clone();
            spawn_blocking(move || -> Result<()> {
                let connection = pool.get()?;
                editor_db::export_runtime(&connection, &runtime_for_export)
            })
            .await??;

            let index = tokio::fs::read(&runtime_path).await?;
            let previous = self.header.read().unwrap().make_clone();
            commit_index(&mut file, &previous, offset, &index, path, true).await?;
            self.mark_saved().await?;
        }

        // The new file gets a working copy of its own (keyed by its path). This one, now saved,
        // goes when it's dropped: for an untitled draft, that's the draft.
        let opened = Self::open_internal(path.to_path_buf(), &self.data_dir, true).await?;
        Ok(Some(opened))
    }

    pub async fn discard_changes(&self) -> Result<Metadata> {
        if self.saved.load(Ordering::Relaxed) {
            return Ok(self.metadata.read().unwrap().clone());
        }

        self.cancel_compaction();
        let _save_guard = self.save_serial.lock().await;
        let _handle = self.saving.write().await;
        let _archive_guard = self.archive_io.write().await;
        let mut file = self.open_read().await?;

        // Extract all header fields before any .await so Ref<Header> doesn't cross await points
        let (not_saved_yet, index_offset, index_length) = {
            let h = self.header.read().unwrap();
            (h.is_default(), h.index_offset, h.index_length)
        };

        if not_saved_yet {
            bail!("cannot discard a pack that has never been saved");
        }
        file.seek(SeekFrom::Start(index_offset)).await?;
        let mut db_data = vec![0u8; index_length as usize + TRAILER_SIZE];
        file.read_exact(&mut db_data).await?;
        let header = self.header.read().unwrap().clone();
        check_index(&header, &db_data)?;
        db_data.truncate(index_length as usize);

        // Restore through SQLite rather than overwriting index.db underneath the
        // live pool. In WAL mode the latter can leave existing connections tied to
        // stale pages or replay an old sidecar over the restored database.
        let staging = tempfile::Builder::new()
            .prefix("pack-editor-restore-")
            .tempdir_in(&self.dir)?;
        let restore_path = staging.path().join("index.db");
        tokio::fs::write(&restore_path, db_data).await?;
        let pool = self.db_pool.clone();
        spawn_blocking(move || -> Result<()> {
            let mut destination = pool.get()?;
            editor_db::replace_from_runtime(&mut destination, &restore_path)?;
            Ok(())
        })
        .await??;

        // What the discarded changes imported is garbage now.
        self.discard_uncommitted_locked(false).await;

        self.reload_metadata_from_db().await?;
        let final_meta = self.metadata.read().unwrap().clone();

        self.mark_saved().await?;
        Ok(final_meta)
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

/// Commits `index` at `offset`, one `seq` after `previous`, and returns the new header: writes the
/// index and its trailer, cuts the file off after them (if `cut`: not when the index goes before
/// the previous one, which has to stay until this header lands), syncs, then writes the header
/// and syncs again. Until that header write lands, the file still commits whatever it did before, and the
/// trailer is what lets a writer repair the header if the write tears
/// (`design/pack-storage.md`, "The model"). `pack` names the pack this is for, for failpoints.
pub(super) async fn commit_index(
    file: &mut File,
    previous: &Header,
    offset: u64,
    index: &[u8],
    pack: &Path,
    cut: bool,
) -> Result<Header> {
    let header = previous.next(offset, index.len() as u64);
    file.seek(SeekFrom::Start(header.index_offset)).await?;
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
/// `needed` byte before it, if `length` bytes of index and its trailer fit before it starts.
/// `None` if they don't, or if anything needed overlaps the previous index.
///
/// That space only holds garbage: the index before, deleted media nothing can bring back.
/// Writing there follows the same rule as appending: never over what a committed header
/// references.
pub(super) fn reuse_offset(previous: &Header, needed: &RangeSet, length: u64) -> Option<u64> {
    let mut start = HEADER_SIZE as u64;
    for &(range_start, range_end) in needed.ranges() {
        if range_start >= previous.index_offset {
            break;
        }
        if range_end > previous.index_offset {
            return None;
        }
        start = start.max(range_end);
    }
    (start + length + TRAILER_SIZE as u64 <= previous.index_offset).then_some(start)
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
