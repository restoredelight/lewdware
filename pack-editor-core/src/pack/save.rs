//! The save pipeline: snapshotting the working database, appending media and a new index, and
//! committing the result (`design/pack-storage.md`).
//!
//! A save always **appends**: new media goes after the committed end of the pack, then the index
//! and its trailer, then the header that commits them. Nothing committed is moved or written
//! over, so a crash at any point leaves either the old pack or the new one, and a running
//! session's offsets stay valid. The garbage that leaves behind is cleared after each save
//! (`garbage.rs`) and dropped by compaction (`compact.rs`), which is never part of a save.

use super::view::copy_range_forward;
use super::*;

use std::{
    collections::HashSet,
    fs::{self},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use crate::pack::SqliteConnectionManager;
use anyhow::{anyhow, bail, Result};
use r2d2::Pool;
use rayon::prelude::*;
use rusqlite::{params, types::Value, vtab::array::Array, TransactionBehavior};
use shared::pack::{check_index, Header, Metadata, ReadError, Trailer, HEADER_SIZE, TRAILER_SIZE};

use super::failpoints::{self, Step};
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

    /// Live files that are still loose (staged, not in the pack), leaving out `exclude`: the ones
    /// this save has already appended or dropped.
    fn staged_files(
        connection: &rusqlite::Connection,
        exclude: &HashSet<i64>,
    ) -> Result<Vec<Staged>> {
        let mut statement = connection.prepare(
            "SELECT m.id, m.hash, l.path, l.length FROM media m
             JOIN loose_media l ON l.media_id = m.id
             LEFT JOIN pack_media p ON p.media_id = m.id
             WHERE m.deleted = FALSE AND p.media_id IS NULL",
        )?;
        let staged = statement
            .query_map([], |row| {
                Ok(Staged {
                    id: row.get(0)?,
                    hash: row.get(1)?,
                    path: row.get(2)?,
                    length: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(staged
            .into_iter()
            .filter(|file| !exclude.contains(&file.id))
            .collect())
    }

    /// Appends the staged files this save hasn't handled yet to the pack from `end`, records
    /// where each went in the working copy's `pack_media` (labelled with the save's
    /// `generation`), and returns the new end. A staged file whose loose file has gone is
    /// soft-deleted and left out.
    ///
    /// The rows describe the working copy whether or not the commit lands. Until it does, the
    /// files also keep their loose copies; a save that fails removes the rows again
    /// ([`resync_header`](Self::resync_header)), and so does reopening after a crash
    /// (`open_internal`).
    async fn append_staged(
        &self,
        pack: &Path,
        end: u64,
        generation: &str,
        handled: &mut HashSet<i64>,
        on_progress: &Arc<dyn Fn(usize, usize) + Send + Sync>,
    ) -> Result<u64> {
        let pool = self.db_pool.clone();
        let exclude = handled.clone();
        let media_dir = self.dir.join("media");
        let pack = pack.to_path_buf();
        let on_progress = on_progress.clone();
        let generation = generation.to_string();
        let (end, now_handled) = spawn_blocking(move || -> Result<_> {
            let staged = Self::staged_files(&*pool.get()?, &exclude)?;
            let mut jobs = Vec::with_capacity(staged.len());
            let mut now_handled = Vec::with_capacity(staged.len());
            let mut offset = end;
            for file in staged {
                now_handled.push(file.id);
                let full_path = media_dir.join(&file.path);
                match fs::metadata(&full_path) {
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        tracing::warn!(
                            "dropping staged media {} because {} no longer exists",
                            file.id,
                            full_path.display()
                        );
                        // It can't be saved, but an older history entry may still need its row,
                        // so it's soft-deleted like any other removal.
                        pool.get()?.execute(
                            "UPDATE media SET deleted = TRUE WHERE id = ?
                             AND NOT EXISTS (SELECT 1 FROM pack_media WHERE media_id = media.id)
                             AND EXISTS (SELECT 1 FROM loose_media
                                         WHERE media_id = media.id AND path = ?)",
                            params![file.id, file.path],
                        )?;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
                jobs.push((
                    NewFileJob {
                        id: file.id,
                        full_path,
                        dest_offset: offset,
                        expected_length: file.length,
                    },
                    file.hash,
                ));
                offset += file.length;
            }
            if jobs.is_empty() {
                return Ok((end, now_handled));
            }
            // The first pass also cuts off anything a failed save left past the committed end.
            fs::OpenOptions::new()
                .write(true)
                .open(&pack)?
                .set_len(offset)?;
            let copy_jobs: Vec<&NewFileJob> = jobs.iter().map(|(job, _)| job).collect();
            copy_staged(&pack, &copy_jobs, &*on_progress)?;
            let mut connection = pool.get()?;
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (job, hash) in &jobs {
                // Matched on the hash too: a file removed for good while it was being copied
                // could have had its id reused.
                tx.execute(
                    "INSERT INTO pack_media(media_id, generation_id, \"offset\", length)
                     SELECT id, ?, ?, ? FROM media WHERE id = ? AND hash = ?",
                    params![
                        generation,
                        job.dest_offset,
                        job.expected_length,
                        job.id,
                        hash
                    ],
                )?;
            }
            tx.commit()?;
            Ok((offset, now_handled))
        })
        .await??;
        handled.extend(now_handled);
        Ok(end)
    }

    /// Exports the index for this save into `runtime_path`, inside one read transaction on the
    /// working database: WAL keeps that transaction's view fixed while edits carry on, so the
    /// index is exactly the working copy as of one edit (`design/pack-storage.md`, "Autosave").
    /// No lock is taken, and no edit waits for it.
    ///
    /// Something staged after the last append would be left out of the index, so the export
    /// checks first: if there is, it returns `None` for the caller to append it, unless
    /// `last_try`, when it exports without it and says the working copy isn't wholly saved.
    async fn export_pinned(
        &self,
        handled: &HashSet<i64>,
        generation: &str,
        runtime_path: &Path,
        last_try: bool,
    ) -> Result<Option<Pinned>> {
        let revision = self.revision.load(Ordering::SeqCst);
        let db_path = self.db_path.clone();
        let runtime_path = runtime_path.to_path_buf();
        let generation = generation.to_string();
        let handled = handled.clone();
        let started = Instant::now();
        let pinned = spawn_blocking(move || -> Result<Option<Pinned>> {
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
            let complete = Self::staged_files(&tx, &handled)?.is_empty();
            if !complete && !last_try {
                return Ok(None);
            }
            let pending_history: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM main.history_entries WHERE status = 'pending')",
                [],
                |row| row.get(0),
            )?;
            editor_db::copy_to_runtime(&tx, "main", "runtime", &generation)?;
            tx.commit()?;
            Ok(Some(Pinned {
                revision,
                state_id,
                pending_history,
                complete,
            }))
        })
        .await??;
        if pinned.is_some() {
            log_save_phase("export_runtime_database", started);
        }
        Ok(pinned)
    }

    /// After a commit lands: lets the loose copies of files now in the pack go, and marks the
    /// working copy a draft of the new commit, saved as of the export. One short transaction;
    /// an edit that comes along meanwhile waits for it in SQLite's busy timeout. Returns whether
    /// the working copy is still what was saved.
    async fn reconcile_append(&self, pinned: &Pinned, commit: Commit) -> Result<bool> {
        let started = Instant::now();
        let saved_state_id = if !pinned.complete
            || (pinned.pending_history && self.revision.load(Ordering::SeqCst) != pinned.revision)
        {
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
            // Every file with a place in the pack is committed now (live or not: deleted media
            // undo can bring back stays where it was), so none needs its loose copy.
            tx.execute(
                "INSERT OR IGNORE INTO pending_file_deletions(path)
                 SELECT loose.path FROM loose_media loose
                 JOIN pack_media packed ON packed.media_id = loose.media_id",
                [],
            )?;
            tx.execute(
                "DELETE FROM loose_media WHERE media_id IN (SELECT media_id FROM pack_media)",
                [],
            )?;
            // It's the same file, with more appended.
            tx.execute("UPDATE pack_media SET generation_id = ?", [&generation])?;
            tx.execute(
                "UPDATE editor_state SET archive_generation = ?, saved_state_id = ?
                 WHERE singleton = 1",
                params![generation, saved_state_id],
            )?;
            working_copy::advance_base(&tx, &commit)?;
            tx.commit()?;
            Ok(())
        })
        .await??;
        log_save_phase("reconcile_live_database", started);
        self.schedule_pending_file_deletions();
        Ok(pinned.complete && self.mark_saved_if_unchanged(pinned.revision)?)
    }

    /// Appends the working copy's staged media and a new index to the live pack, and commits
    /// them (`design/pack-storage.md`, "An append save").
    async fn append(&self, on_progress: Arc<dyn Fn(usize, usize) + Send + Sync>) -> Result<()> {
        /// Rounds of "append what's staged, then export" before exporting regardless: each
        /// round only has whatever was imported during the one before to catch up on.
        const ROUNDS: usize = 3;
        let pack = self
            .path
            .clone()
            .ok_or_else(|| anyhow!("pack has not been assigned a save location"))?;
        let staging = tempfile::Builder::new()
            .prefix("pack-editor-save-")
            .tempdir_in(&self.dir)?;
        let runtime_path = staging.path().join("runtime.db");
        let generation = Uuid::new_v4().to_string();
        let previous = self.header.read().unwrap().clone();
        let commit = Commit {
            seq: previous.seq + 1,
            generation: Some(generation.clone()),
        };
        // Before any `pack_media` row is labelled with it: reopening after a crash goes by this
        // to tell rows the commit never landed for.
        self.record_pending(commit.clone()).await?;
        let mut handled = HashSet::new();
        let mut end = committed_end(&previous);

        // Loose files are only read while appending; holding the collector off keeps them there.
        let write_started = Instant::now();
        let pinned = {
            let _loose_files = self.loose_files.read().await;
            let mut round = 1;
            loop {
                end = self
                    .append_staged(&pack, end, &generation, &mut handled, &on_progress)
                    .await?;
                let last_try = round == ROUNDS;
                if let Some(pinned) = self
                    .export_pinned(&handled, &generation, &runtime_path, last_try)
                    .await?
                {
                    break pinned;
                }
                round += 1;
            }
        };
        log_save_phase("append_media_files", write_started);
        failpoints::hit(&pack, Step::MediaWritten)?;

        let ranges = spawn_blocking({
            let runtime_path = runtime_path.clone();
            move || garbage::index_file_media_ranges(&runtime_path)
        })
        .await??;
        let tail_started = Instant::now();
        let index = tokio::fs::read(&runtime_path).await?;
        let mut file = OpenOptions::new().write(true).open(&pack).await?;
        let committed = commit_index(&mut file, &previous, end, &index, &pack).await?;
        log_save_phase("commit_index_and_header", tail_started);

        *self.header.write().unwrap() = committed;
        self.note_committed(Some(ranges), false);
        self.reconcile_append(&pinned, commit).await?;
        Ok(())
    }

    /// After a save fails: makes the in-memory header match the pack on disk, and cuts off
    /// whatever the save appended past the committed end.
    ///
    /// A failure before the header write leaves the previous commit in force, with the new media
    /// and index as garbage after it. One during or after the header write may have committed.
    /// Either way, the next append starts at the committed end, so the header it works that out
    /// from has to be the one on disk: an append that started from a stale header would write over
    /// the index the disk's header names.
    async fn resync_header(&self) -> Result<()> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        let opened = spawn_blocking(move || -> Result<_> {
            let mut file = fs::OpenOptions::new().read(true).write(true).open(&path)?;
            let opened = shared::pack::open_for_writing(&mut file)?;
            if matches!(opened.index, Ok(_) | Err(ReadError::NeverSaved)) {
                file.set_len(committed_end(&opened.header))?;
            }
            Ok(opened)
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
            *header = opened.header;
            landed
        };
        // The working copy is now a draft of whichever commit is on disk: the pending one if it
        // landed, the one before if not. If not, the offsets the save recorded point past the
        // committed end, which the next save writes over, so they go: those files still have
        // their loose copies.
        let pool = self.db_pool.clone();
        spawn_blocking(move || -> Result<()> {
            let mut connection = pool.get()?;
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let record = working_copy::Record::read(&tx)?;
            if !landed {
                working_copy::drop_uncommitted_offsets(&tx, &record)?;
            }
            let base = if landed { record.pending } else { record.base };
            if let Some(base) = base {
                working_copy::advance_base(&tx, &base)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await??;
        Ok(())
    }

    /// Commits the working copy to the pack. Always an append (`design/pack-storage.md`, "An
    /// append save"): the work is proportional to what changed, never to the pack's size.
    /// Shedding the garbage appends leave is [`compact`](Self::compact)'s job, and a save cancels
    /// one that's running rather than wait for it.
    pub async fn save(
        &self,
        on_progress: impl Fn(usize, usize) + Send + Sync + 'static,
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
        let result = self.append(Arc::new(on_progress)).await;
        if result.is_ok() {
            self.clear_garbage().await;
        } else if let Err(error) = self.resync_header().await {
            tracing::error!("could not re-read the pack header after a failed save: {error:#}");
        }
        tracing::info!(
            phase = "save_total",
            elapsed_ms = save_started.elapsed().as_secs_f64() * 1000.0,
            success = result.is_ok(),
            "save completed"
        );
        result
    }

    /// Writes the working copy's live media into a fresh pack at `to_path`, for "Save as":
    /// embedded files copied out of the current pack and staged ones from their loose files,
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
        let dir = self.dir.clone();
        let path = self.path.clone();
        spawn_blocking(move || -> Result<u64> {
            let mut conn = db_pool.get()?;
            let mut offset = HEADER_SIZE as u64;
            let embedded = {
                let mut statement = conn.prepare(
                    "SELECT m.id, p.\"offset\", p.length FROM media m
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

            let staged = {
                let mut statement = conn.prepare(
                    "SELECT m.id, l.path, l.length FROM media m
                     JOIN loose_media l ON l.media_id = m.id
                     LEFT JOIN pack_media p ON p.media_id = m.id
                     WHERE m.deleted = FALSE AND p.media_id IS NULL",
                )?;
                let rows = statement
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, i64>("id")?,
                            row.get::<_, String>("path")?,
                            row.get::<_, u64>("length")?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            let mut new_jobs = Vec::with_capacity(staged.len());
            for (id, media_path, expected_length) in staged {
                let full_path = dir.join("media").join(&media_path);
                match fs::metadata(&full_path) {
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        tracing::warn!(
                            "dropping staged media {id} because {} no longer exists",
                            full_path.display()
                        );
                        conn.execute("DELETE FROM media WHERE id = ?", [id])?;
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
                new_jobs.push(NewFileJob {
                    id,
                    full_path,
                    dest_offset: offset,
                    expected_length,
                });
                offset += expected_length;
            }

            fs::OpenOptions::new()
                .write(true)
                .open(&to_path)?
                .set_len(offset)?;
            let total = runs.iter().map(|run| run.media_ids.len()).sum::<usize>() + new_jobs.len();
            let completed = AtomicUsize::new(0);
            if !runs.is_empty() {
                let source_path = path
                    .as_ref()
                    .ok_or_else(|| anyhow!("embedded media requires a source pack"))?;
                runs.par_iter().try_for_each(|run| -> Result<()> {
                    let mut source = fs::File::open(source_path)?;
                    let mut destination = fs::OpenOptions::new().write(true).open(&to_path)?;
                    let mut buffer = vec![0; 4 * 1024 * 1024];
                    copy_range_forward(&mut source, &mut destination, run, &mut buffer)?;
                    let done = completed.fetch_add(run.media_ids.len(), Ordering::Relaxed)
                        + run.media_ids.len();
                    on_progress(done, total);
                    Ok(())
                })?;
            }
            let embedded_done = completed.load(Ordering::Relaxed);
            let jobs: Vec<&NewFileJob> = new_jobs.iter().collect();
            copy_staged(&to_path, &jobs, &|done, _| {
                on_progress(embedded_done + done, total)
            })?;

            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for (id, destination) in embedded_offsets {
                tx.execute(
                    "UPDATE pack_media SET \"offset\" = ? WHERE media_id = ?",
                    params![destination, id],
                )?;
            }
            for job in &new_jobs {
                tx.execute(
                    "INSERT INTO pack_media(media_id, generation_id, \"offset\", length)
                     VALUES (?, ?, ?, ?)
                     ON CONFLICT(media_id) DO UPDATE SET generation_id = excluded.generation_id,
                       \"offset\" = excluded.\"offset\", length = excluded.length",
                    params![job.id, generation_id, job.dest_offset, job.expected_length],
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

        let mut file = OpenOptions::new()
            .write(true)
            .truncate(true)
            .create(true)
            .open(path)
            .await?;

        let first_save = self.path.is_none();
        if self.saved.load(Ordering::Relaxed) && !first_save {
            // Nothing to save, so the copy is the pack as committed, given a new `id`. That's in
            // the trailer too (it's what a torn header is rebuilt from), so both are rewritten.
            tokio::fs::copy(self.path.as_ref().unwrap(), path).await?;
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
            let previous = {
                let current = self.header.read().unwrap();
                if first_save {
                    current.clone()
                } else {
                    current.make_clone()
                }
            };
            commit_index(&mut file, &previous, offset, &index, path).await?;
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

        self.sweep_loose_files().await?;

        self.reload_metadata_from_db().await?;
        let final_meta = self.metadata.read().unwrap().clone();

        self.mark_saved().await?;
        Ok(final_meta)
    }
}

/// Commits `index` at `offset`, one `seq` after `previous`, and returns the new header: writes the
/// index and its trailer, cuts the file off after them, syncs, then writes the header and syncs
/// again. Until that header write lands, the file still commits whatever it did before, and the
/// trailer is what lets a writer repair the header if the write tears
/// (`design/pack-storage.md`, "The model"). `pack` names the pack this is for, for failpoints.
pub(super) async fn commit_index(
    file: &mut File,
    previous: &Header,
    offset: u64,
    index: &[u8],
    pack: &Path,
) -> Result<Header> {
    let header = previous.next(offset, index.len() as u64);
    file.seek(SeekFrom::Start(header.index_offset)).await?;
    file.write_all(index).await?;
    file.write_all(&header.trailer(index).to_buf()).await?;
    file.flush().await?;
    file.set_len(header.index_end()).await?;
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

/// Where the next append goes: straight after the committed index's trailer, or after the header
/// for a pack with nothing committed. Nothing committed lies beyond it.
pub(super) fn committed_end(header: &Header) -> u64 {
    if header.is_default() {
        HEADER_SIZE as u64
    } else {
        header.index_end()
    }
}

pub(super) async fn process_pending_file_deletions(
    pool: Pool<SqliteConnectionManager>,
    media_dir: PathBuf,
) -> Result<()> {
    let started = Instant::now();
    let (deleted, failed, scan_time, unlink_time, queue_time) =
        spawn_blocking(move || -> Result<_> {
            let mut conn = pool.get()?;
            let scan_started = Instant::now();
            let paths = {
                let mut statement = conn.prepare("SELECT path FROM pending_file_deletions")?;
                let paths = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                paths
            };
            let scan_time = scan_started.elapsed();
            let unlink_started = Instant::now();
            let mut deleted_paths = Vec::with_capacity(paths.len());
            let mut failed = 0;
            for stored in paths {
                let path = PathBuf::from(&stored);
                let full_path = if path.is_absolute() {
                    path
                } else {
                    media_dir.join(path)
                };
                match fs::remove_file(full_path) {
                    Ok(()) => deleted_paths.push(stored),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        deleted_paths.push(stored)
                    }
                    Err(error) => {
                        failed += 1;
                        tracing::error!("could not delete loose media {stored}: {error}");
                    }
                }
            }
            let unlink_time = unlink_started.elapsed();

            // Keep the durable queue entry until its file has actually gone. Clearing all successful
            // entries in one transaction avoids an fsync-backed SQLite commit for every loose file;
            // after a crash, already-unlinked paths are harmless and are cleared on the next pass.
            let queue_started = Instant::now();
            if !deleted_paths.is_empty() {
                let selected: Array =
                    Rc::new(deleted_paths.iter().cloned().map(Value::Text).collect());
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute(
                    "DELETE FROM pending_file_deletions
                 WHERE path IN (SELECT value FROM rarray(?))",
                    params![&selected],
                )?;
                tx.commit()?;
            }
            let queue_time = queue_started.elapsed();
            Ok((
                deleted_paths.len(),
                failed,
                scan_time,
                unlink_time,
                queue_time,
            ))
        })
        .await??;
    tracing::info!(
        phase = "delete_loose_files",
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        deleted,
        failed,
        scan_ms = scan_time.as_secs_f64() * 1000.0,
        unlink_ms = unlink_time.as_secs_f64() * 1000.0,
        queue_commit_ms = queue_time.as_secs_f64() * 1000.0,
        "save phase completed"
    );
    Ok(())
}

/// A staged file: live, and still a loose file in the working copy.
struct Staged {
    id: i64,
    hash: Vec<u8>,
    path: String,
    length: u64,
}

/// The working copy as a save's export saw it.
struct Pinned {
    /// [`MediaPack::revision`] then: an edit since bumps it.
    revision: u64,
    state_id: String,
    pending_history: bool,
    /// Every live file was in the export. Not when imports kept staging files faster than the
    /// save could append them; the save commits what it has, and the pack stays unsaved.
    complete: bool,
}

/// Copies staged files into `out_path` at their `dest_offset`s, in parallel batches, reporting
/// `(done, total)` as batches finish.
fn copy_staged(
    out_path: &Path,
    jobs: &[&NewFileJob],
    on_progress: &(dyn Fn(usize, usize) + Send + Sync),
) -> Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }
    // Several batches per worker keeps progress moving on a long save; each batch writes its
    // files through one handle, since reopening the destination per small file costs more than
    // the copy.
    let target_batches = rayon::current_num_threads().saturating_mul(4).max(1);
    let target_batch_files = jobs.len().div_ceil(target_batches).max(1);
    const MAX_BATCH_BYTES: u64 = 64 * 1024 * 1024;
    let mut batches = Vec::new();
    let (mut batch_start, mut batch_bytes) = (0, 0u64);
    for (index, job) in jobs.iter().enumerate() {
        let exceeds_file_target = index - batch_start >= target_batch_files;
        let exceeds_byte_limit = index > batch_start
            && batch_bytes.saturating_add(job.expected_length) > MAX_BATCH_BYTES;
        if exceeds_file_target || exceeds_byte_limit {
            batches.push((batch_start, index));
            batch_start = index;
            batch_bytes = 0;
        }
        batch_bytes = batch_bytes.saturating_add(job.expected_length);
    }
    batches.push((batch_start, jobs.len()));

    let started = Instant::now();
    let completed = AtomicUsize::new(0);
    batches
        .par_iter()
        .try_for_each(|&(start, end)| -> Result<()> {
            let mut destination = fs::OpenOptions::new().write(true).open(out_path)?;
            for job in &jobs[start..end] {
                let source = fs::File::open(&job.full_path).map_err(|error| {
                    anyhow!(
                        "could not open staged media {}: {error}",
                        job.full_path.display()
                    )
                })?;
                destination.seek(SeekFrom::Start(job.dest_offset))?;
                let copied = io::copy(&mut source.take(job.expected_length), &mut destination)?;
                if copied != job.expected_length {
                    bail!(
                        "staged media changed size while saving: {}",
                        job.full_path.display()
                    );
                }
            }
            let done = completed.fetch_add(end - start, Ordering::Relaxed) + (end - start);
            on_progress(done, jobs.len());
            Ok(())
        })?;
    tracing::info!(
        phase = "write_staged_media_batches",
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        files = jobs.len(),
        bytes = jobs.iter().map(|job| job.expected_length).sum::<u64>(),
        batches = batches.len(),
        "save phase completed"
    );
    Ok(())
}
