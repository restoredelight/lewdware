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
    fs::{self},
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc,
    },
    thread::sleep,
    time::{Duration, Instant},
};

use crate::pack::SqliteConnectionManager;
use anyhow::{anyhow, bail, Result};
use r2d2::Pool;
use rayon::prelude::*;
use rusqlite::{
    backup::{Backup, StepResult},
    params,
    types::Value,
    vtab::array::Array,
    OpenFlags, TransactionBehavior,
};
use shared::pack::{check_index, Header, Metadata, ReadError, Trailer, HEADER_SIZE, TRAILER_SIZE};

use super::failpoints::{self, Step};
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    task::spawn_blocking,
};
use uuid::Uuid;

use crate::editor_db;
use super::working_copy::{self, Commit};

impl MediaPack {
    pub(super) async fn create_save_snapshot(&self) -> Result<SaveSnapshot> {
        let snapshot_started = Instant::now();
        let staging = tempfile::Builder::new()
            .prefix("pack-editor-save-")
            .tempdir_in(&self.dir)?;
        let db_path = staging.path().join("index.db");
        let runtime_path = staging.path().join("runtime.db");
        let save_id = Uuid::new_v4().to_string();
        let generation_id = Uuid::new_v4().to_string();

        // Establish the SQLite and in-memory parts of the snapshot at one precise
        // mutation boundary. The open read transaction pins the current WAL view,
        // so the expensive backup can continue after this application lock is
        // released without preventing other pooled connections from writing.
        let _mutation_guard = self.saving.write().await;
        let session_pool = self.db_pool.clone();
        let save_id_for_session = save_id.clone();
        let generation_for_session = generation_id.clone();
        let (editor_state_id, pending_history) =
            spawn_blocking(move || -> Result<(String, bool)> {
                let mut connection = session_pool.get()?;
                let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let snapshot_state: String = tx.query_row(
                    "SELECT current_state_id FROM editor_state WHERE singleton = 1",
                    [],
                    |row| row.get(0),
                )?;
                let pending_history: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM history_entries WHERE status = 'pending')",
                    [],
                    |row| row.get(0),
                )?;
                tx.execute(
                    "INSERT INTO save_sessions(id, generation_id, editor_state_id)
                 VALUES (?, ?, ?)",
                    params![save_id_for_session, generation_for_session, snapshot_state],
                )?;
                tx.execute(
                    "INSERT INTO snapshot_media(save_id, media_id)
                 SELECT ?, id FROM media WHERE deleted = FALSE",
                    [&save_id_for_session],
                )?;
                tx.commit()?;
                Ok((snapshot_state, pending_history))
            })
            .await??;
        log_save_phase("snapshot_register_media", snapshot_started);
        let backup_started = Instant::now();
        let live_db_path = self.db_path.clone();
        let source = spawn_blocking(move || -> Result<_> {
            // This must not come from r2d2: if establishing or copying the
            // snapshot fails, closing this dedicated connection reliably rolls
            // back its transaction instead of returning transaction state to the
            // live pool.
            let conn = rusqlite::Connection::open_with_flags(
                live_db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY,
            )?;
            conn.busy_timeout(Duration::from_millis(5000))?;
            conn.execute_batch("BEGIN DEFERRED")?;
            let _: String = conn.query_row(
                "SELECT current_state_id FROM editor_state WHERE singleton = 1",
                [],
                |row| row.get(0),
            )?;
            Ok(conn)
        })
        .await??;
        let revision = self.revision.load(Ordering::SeqCst);
        drop(_mutation_guard);

        let destination = db_path.clone();
        spawn_blocking(move || -> Result<()> {
            let mut destination = rusqlite::Connection::open(destination)?;
            destination.busy_timeout(Duration::from_millis(5000))?;
            let backup = Backup::new(&source, &mut destination)?;
            loop {
                match backup.step(256)? {
                    StepResult::Done => break,
                    StepResult::More => std::thread::yield_now(),
                    StepResult::Busy | StepResult::Locked => sleep(Duration::from_millis(1)),
                    _ => sleep(Duration::from_millis(1)),
                }
            }
            // Release the pinned WAL snapshot before vacuuming the private copy.
            // On any earlier error or panic, normal RAII cleanup does the same.
            drop(backup);
            drop(source);
            // Journal mode is stored in the database and is copied by the backup.
            // Keep WAL on the live working DB, but make this self-contained snapshot
            // use a rollback journal: later offset updates must land in index.db
            // itself because that single file is what gets embedded in the pack.
            destination.pragma_update(None, "journal_mode", "DELETE")?;
            destination.execute_batch("VACUUM")?;
            Ok(())
        })
        .await??;
        log_save_phase("snapshot_backup_and_vacuum", backup_started);

        let db_pool = Pool::builder().build(sqlite_connection_manager(&db_path))?;
        Ok(SaveSnapshot {
            save_id,
            revision,
            generation_id,
            editor_state_id,
            pending_history,
            runtime_path,
            db_path,
            db_pool,
            _staging: staging,
        })
    }

    pub(super) async fn reconcile_save_snapshot(
        &self,
        snapshot: &SaveSnapshot,
        committed_seq: u64,
        mark_snapshot_saved: bool,
    ) -> Result<bool> {
        let reconcile_started = Instant::now();
        let live_db_path = self.db_path.clone();
        let snapshot_db_path = snapshot.db_path.clone();
        let generation_id = snapshot.generation_id.clone();
        let editor_state_id = snapshot.editor_state_id.clone();
        let snapshot_is_current = self.revision.load(Ordering::SeqCst) == snapshot.revision;
        let saved_state_id =
            if !mark_snapshot_saved || (snapshot.pending_history && !snapshot_is_current) {
                None
            } else {
                Some(editor_state_id)
            };
        let media_count = spawn_blocking(move || -> Result<u64> {
            // A dedicated connection guarantees that ATTACH state is discarded on every error.
            let mut conn = rusqlite::Connection::open(live_db_path)?;
            conn.busy_timeout(Duration::from_millis(5000))?;
            conn.pragma_update(None, "foreign_keys", true)?;
            conn.execute(
                "ATTACH DATABASE ? AS save_snapshot",
                [snapshot_db_path.to_string_lossy().as_ref()],
            )?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let media_count: u64 = tx.query_row(
                "SELECT COUNT(*) FROM save_snapshot.media m
                 JOIN save_snapshot.pack_media p ON p.media_id = m.id
                 JOIN main.media live ON live.id = m.id AND live.hash = m.hash
                 WHERE m.deleted = FALSE",
                [],
                |row| row.get(0),
            )?;
            tx.execute(
                "INSERT INTO pack_media(media_id, generation_id, \"offset\", length)
                 SELECT snapshot.id, ?1, packed.\"offset\", packed.length
                 FROM save_snapshot.media snapshot
                 JOIN save_snapshot.pack_media packed ON packed.media_id = snapshot.id
                 JOIN main.media live ON live.id = snapshot.id AND live.hash = snapshot.hash
                 WHERE snapshot.deleted = FALSE
                 ON CONFLICT(media_id) DO UPDATE SET
                   generation_id = excluded.generation_id,
                   \"offset\" = excluded.\"offset\", length = excluded.length",
                [&generation_id],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO pending_file_deletions(path)
                 SELECT loose.path FROM loose_media loose
                 JOIN pack_media packed ON packed.media_id = loose.media_id
                 WHERE packed.generation_id = ?",
                [&generation_id],
            )?;
            tx.execute(
                "DELETE FROM loose_media WHERE media_id IN
                 (SELECT media_id FROM pack_media WHERE generation_id = ?)",
                [&generation_id],
            )?;
            // Everything the pack held is still where it was, including deleted media that undo can
            // bring back, so those rows stay valid. They're now part of this generation: it's the
            // same file, with more appended.
            tx.execute("UPDATE pack_media SET generation_id = ?", [&generation_id])?;
            tx.execute(
                "UPDATE editor_state SET archive_generation = ?, saved_state_id = ?
                 WHERE singleton = 1",
                params![generation_id, saved_state_id],
            )?;
            working_copy::advance_base(
                &tx,
                &Commit {
                    seq: committed_seq,
                    generation: Some(generation_id.clone()),
                },
            )?;
            tx.commit()?;
            // This is a dedicated connection. Closing it below reliably discards the attachment;
            // a fallible DETACH after commit must not turn a durable save into a reported failure.
            Ok(media_count)
        })
        .await??;
        tracing::info!(
            phase = "reconcile_live_database",
            elapsed_ms = reconcile_started.elapsed().as_secs_f64() * 1000.0,
            media_count,
            "save phase completed"
        );
        self.schedule_pending_file_deletions();
        Ok(snapshot_is_current)
    }

    pub(super) async fn clear_save_session(&self, save_id: &str) -> Result<()> {
        let pool = self.db_pool.clone();
        let save_id = save_id.to_string();
        spawn_blocking(move || -> Result<()> {
            pool.get()?
                .execute("DELETE FROM save_sessions WHERE id = ?", [&save_id])?;
            Ok(())
        })
        .await??;
        Ok(())
    }

    pub(super) async fn write_snapshot_tail(
        &self,
        snapshot: &SaveSnapshot,
        archive_path: &Path,
        offset: u64,
    ) -> Result<(Header, garbage::RangeSet)> {
        let export_started = Instant::now();
        let snapshot_pool = snapshot.db_pool.clone();
        let runtime_path = snapshot.runtime_path.clone();
        spawn_blocking(move || -> Result<()> {
            let connection = snapshot_pool.get()?;
            editor_db::export_runtime(&connection, &runtime_path)?;
            Ok(())
        })
        .await??;
        log_save_phase("export_runtime_database", export_started);

        let committed = spawn_blocking({
            let runtime_path = snapshot.runtime_path.clone();
            move || garbage::index_file_media_ranges(&runtime_path)
        })
        .await??;
        let tail_started = Instant::now();
        let index = tokio::fs::read(&snapshot.runtime_path).await?;
        let mut file = OpenOptions::new().write(true).open(archive_path).await?;
        let previous = self.header.read().unwrap().clone();
        self.record_pending(Commit {
            seq: previous.seq + 1,
            generation: Some(snapshot.generation_id.clone()),
        })
        .await?;
        let pack = self
            .path
            .clone()
            .unwrap_or_else(|| archive_path.to_path_buf());
        let header = commit_index(&mut file, &previous, offset, &index, &pack).await?;
        log_save_phase("commit_index_and_header", tail_started);
        Ok((header, committed))
    }

    /// Notes in the working copy that `pending` is about to be committed (see
    /// [`working_copy::record_pending`]). Must succeed before the commit's header is written.
    pub(super) async fn record_pending(&self, pending: Commit) -> Result<()> {
        let pool = self.db_pool.clone();
        spawn_blocking(move || working_copy::record_pending(&*pool.get()?, &pending)).await?
    }

    /// Appends the snapshot's new media and index to the live pack and commits them.
    async fn append(
        &self,
        snapshot: &SaveSnapshot,
        on_progress: Arc<dyn Fn(usize, usize) + Send + Sync>,
    ) -> Result<()> {
        let pack = self
            .path
            .clone()
            .ok_or_else(|| anyhow!("pack has not been assigned a save location"))?;
        let start = committed_end(&self.header.read().unwrap());
        let (committed, ranges) = async {
            let write_started = Instant::now();
            let offset = self
                .write_files_from(
                    snapshot.db_pool.clone(),
                    Destination::Append { start },
                    snapshot.generation_id.clone(),
                    Some((self.db_pool.clone(), snapshot.save_id.clone())),
                    on_progress,
                )
                .await?;
            log_save_phase("append_media_files", write_started);
            failpoints::hit(&pack, Step::MediaWritten)?;
            self.write_snapshot_tail(snapshot, &pack, offset).await
        }
        .await?;

        let _mutation_guard = self.saving.write().await;
        let seq = committed.seq;
        *self.header.write().unwrap() = committed;
        self.note_committed(Some(ranges), false);
        if self.reconcile_save_snapshot(snapshot, seq, true).await? {
            self.mark_saved().await?;
        }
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
        // landed, the one before if not.
        let pool = self.db_pool.clone();
        spawn_blocking(move || -> Result<()> {
            let connection = pool.get()?;
            let record = working_copy::Record::read(&connection)?;
            let base = if landed { record.pending } else { record.base };
            if let Some(base) = base {
                working_copy::advance_base(&connection, &base)?;
            }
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
        let on_progress: Arc<dyn Fn(usize, usize) + Send + Sync> = Arc::new(on_progress);
        let snapshot = self.create_save_snapshot().await?;
        let result = self.append(&snapshot, on_progress).await;
        if result.is_ok() {
            self.clear_garbage().await;
        } else if let Err(error) = self.resync_header().await {
            tracing::error!("could not re-read the pack header after a failed save: {error:#}");
        }
        if let Err(cleanup) = self.clear_save_session(&snapshot.save_id).await {
            if result.is_ok() {
                return Err(cleanup);
            }
            tracing::error!("could not clear failed save session: {cleanup}");
        }
        tracing::info!(
            phase = "save_total",
            elapsed_ms = save_started.elapsed().as_secs_f64() * 1000.0,
            success = result.is_ok(),
            "save completed"
        );
        result
    }

    /// Writes the working copy's live media into a fresh pack at `to_path`, for "Save as".
    pub(super) async fn write_files(
        &self,
        to_path: PathBuf,
        on_progress: Arc<dyn Fn(usize, usize) + Send + Sync>,
    ) -> Result<u64> {
        self.write_files_from(
            self.db_pool.clone(),
            Destination::Rewrite(to_path),
            Uuid::new_v4().to_string(),
            None,
            on_progress,
        )
        .await
    }

    /// Writes media to `destination` and records where each file now is in `db_pool`'s
    /// `pack_media`, returning the offset just past the last file (where the index goes).
    ///
    /// For an append that's only the staged (loose) files, from the committed end. For a rewrite
    /// it's every live file, embedded ones copied out of the current pack, contiguously from the
    /// header.
    pub(super) async fn write_files_from(
        &self,
        db_pool: Pool<SqliteConnectionManager>,
        destination: Destination,
        generation_id: String,
        snapshot_tracking: Option<(Pool<SqliteConnectionManager>, String)>,
        on_progress: Arc<dyn Fn(usize, usize) + Send + Sync>,
    ) -> Result<u64> {
        let dir = self.dir.clone();
        let path = self.path.clone();
        spawn_blocking(move || -> Result<u64> {
            let mut conn = db_pool.get()?;
            let (out_path, mut offset, rewrite) = match destination {
                Destination::Append { start } => (
                    path.clone()
                        .ok_or_else(|| anyhow!("pack has not been assigned a save location"))?,
                    start,
                    false,
                ),
                Destination::Rewrite(to_path) => (to_path, HEADER_SIZE as u64, true),
            };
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

            // An append leaves every embedded file where it is. A rewrite copies them all,
            // merging neighbours that stay neighbours into one run.
            let mut embedded_offsets = Vec::new();
            let mut runs: Vec<CopyRun> = Vec::new();
            let mut unchanged_ids = Vec::new();
            for media in embedded {
                if !rewrite {
                    unchanged_ids.push(media.id);
                    continue;
                }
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

            if let Some((pool, save_id)) = &snapshot_tracking {
                release_snapshot_media(pool, save_id, &unchanged_ids)?;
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
                        if let Some((live_pool, _)) = &snapshot_tracking {
                            let mut live = live_pool.get()?;
                            let tx = live.transaction_with_behavior(TransactionBehavior::Immediate)?;
                            // The active item can no longer be saved, but its row and associations
                            // may still be required by an older history entry. Soft-delete it first,
                            // then physically collect it only when no history/save snapshot retains
                            // it, matching every other media GC path.
                            tx.execute(
                                "UPDATE media SET deleted = TRUE WHERE id = ?
                                 AND NOT EXISTS (SELECT 1 FROM pack_media WHERE media_id = media.id)
                                 AND EXISTS (SELECT 1 FROM loose_media WHERE media_id = media.id AND path = ?)",
                                params![id, media_path],
                            )?;
                            tx.execute(
                                "DELETE FROM media WHERE id = ? AND deleted = TRUE
                                 AND NOT EXISTS (SELECT 1 FROM snapshot_media s WHERE s.media_id = media.id)
                                 AND NOT EXISTS (SELECT 1 FROM history_media_refs h WHERE h.media_id = media.id)",
                                [id],
                            )?;
                            tx.commit()?;
                        }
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

            let total = runs.iter().map(|run| run.media_ids.len()).sum::<usize>() + new_jobs.len();
            let completed = AtomicUsize::new(0);
            if !runs.is_empty() {
                let source_path = path
                    .as_ref()
                    .ok_or_else(|| anyhow!("embedded media requires a source pack"))?;
                let copy_run = |run: &CopyRun| -> Result<()> {
                    let mut source = fs::File::open(source_path)?;
                    let mut destination = fs::OpenOptions::new().write(true).open(&out_path)?;
                    let mut buffer = vec![0; 4 * 1024 * 1024];
                    copy_range_forward(&mut source, &mut destination, run, &mut buffer)?;
                    if let Some((pool, save_id)) = &snapshot_tracking {
                        release_snapshot_media(pool, save_id, &run.media_ids)?;
                    }
                    let done = completed.fetch_add(run.media_ids.len(), Ordering::Relaxed)
                        + run.media_ids.len();
                    on_progress(done, total);
                    Ok(())
                };
                runs.par_iter().try_for_each(copy_run)?;
            }

            // For an append this also drops anything a failed save left past the committed end.
            fs::OpenOptions::new()
                .write(true)
                .open(&out_path)?
                .set_len(offset)?;
            // Releasing snapshot reachability opens and commits a live-database
            // transaction. Doing that once per small staged file makes SQLite the
            // bottleneck even though the byte copies themselves run in parallel.
            // Use several batches per Rayon worker so releases remain progressive
            // during long saves without paying one transaction per file.
            let target_batches = rayon::current_num_threads().saturating_mul(4).max(1);
            let target_batch_files = new_jobs.len().div_ceil(target_batches).max(1);
            const MAX_STAGED_BATCH_BYTES: u64 = 64 * 1024 * 1024;
            let mut staged_batches = Vec::new();
            let mut batch_start = 0;
            let mut batch_bytes = 0u64;
            for (index, job) in new_jobs.iter().enumerate() {
                let exceeds_file_target = index - batch_start >= target_batch_files;
                let exceeds_byte_limit = index > batch_start
                    && batch_bytes.saturating_add(job.expected_length) > MAX_STAGED_BATCH_BYTES;
                if exceeds_file_target || exceeds_byte_limit {
                    staged_batches.push((batch_start, index));
                    batch_start = index;
                    batch_bytes = 0;
                }
                batch_bytes = batch_bytes.saturating_add(job.expected_length);
            }
            if batch_start < new_jobs.len() {
                staged_batches.push((batch_start, new_jobs.len()));
            }
            let staged_started = Instant::now();
            let batch_count = AtomicUsize::new(0);
            let copy_micros = AtomicU64::new(0);
            let max_copy_micros = AtomicU64::new(0);
            let release_micros = AtomicU64::new(0);
            let max_release_micros = AtomicU64::new(0);
            let staged_bytes = new_jobs
                .iter()
                .map(|job| job.expected_length)
                .sum::<u64>();
            staged_batches
                .par_iter()
                .try_for_each(|&(start, end)| -> Result<()> {
                    let jobs = &new_jobs[start..end];
                    let batch_number = batch_count.fetch_add(1, Ordering::Relaxed) + 1;
                    let batch_bytes = jobs
                        .iter()
                        .map(|job| job.expected_length)
                        .sum::<u64>();
                    let copy_started = Instant::now();
                    let mut copied_ids = Vec::with_capacity(jobs.len());
                    // Every job in a batch writes into disjoint ranges of the same out_path,
                    // sequentially on this worker - reopening the destination per file was
                    // costing an extra open()/close() pair per staged file for no benefit.
                    let mut destination = fs::OpenOptions::new().write(true).open(&out_path)?;
                    for job in jobs {
                        let source = fs::File::open(&job.full_path).map_err(|error| {
                            anyhow!(
                                "could not open staged media {}: {error}",
                                job.full_path.display()
                            )
                        })?;
                        destination.seek(SeekFrom::Start(job.dest_offset))?;
                        let copied =
                            io::copy(&mut source.take(job.expected_length), &mut destination)?;
                        if copied != job.expected_length {
                            bail!(
                                "staged media changed size while saving: {}",
                                job.full_path.display()
                            );
                        }
                        copied_ids.push(job.id);
                    }
                    let copied_micros = copy_started.elapsed().as_micros() as u64;
                    copy_micros.fetch_add(copied_micros, Ordering::Relaxed);
                    max_copy_micros.fetch_max(copied_micros, Ordering::Relaxed);

                    let release_started = Instant::now();
                    if let Some((pool, save_id)) = &snapshot_tracking {
                        release_snapshot_media(pool, save_id, &copied_ids)?;
                    }
                    let released_micros = release_started.elapsed().as_micros() as u64;
                    release_micros.fetch_add(released_micros, Ordering::Relaxed);
                    max_release_micros.fetch_max(released_micros, Ordering::Relaxed);
                    tracing::debug!(
                        phase = "write_staged_media_batch",
                        batch_number,
                        files = jobs.len(),
                        bytes = batch_bytes,
                        copy_ms = copied_micros as f64 / 1000.0,
                        snapshot_release_ms = released_micros as f64 / 1000.0,
                        "staged-media batch completed"
                    );
                    let done = completed.fetch_add(jobs.len(), Ordering::Relaxed) + jobs.len();
                    on_progress(done, total);
                    Ok(())
                })?;
            tracing::info!(
                phase = "write_staged_media_batches",
                elapsed_ms = staged_started.elapsed().as_secs_f64() * 1000.0,
                files = new_jobs.len(),
                bytes = staged_bytes,
                batches = batch_count.load(Ordering::Relaxed),
                copy_worker_ms = copy_micros.load(Ordering::Relaxed) as f64 / 1000.0,
                max_copy_batch_ms = max_copy_micros.load(Ordering::Relaxed) as f64 / 1000.0,
                snapshot_release_worker_ms = release_micros.load(Ordering::Relaxed) as f64
                    / 1000.0,
                max_snapshot_release_batch_ms =
                    max_release_micros.load(Ordering::Relaxed) as f64 / 1000.0,
                "save phase completed"
            );

            let offsets_started = Instant::now();
            let embedded_file_count = embedded_offsets.len();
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
            tracing::info!(
                phase = "record_snapshot_offsets",
                elapsed_ms = offsets_started.elapsed().as_secs_f64() * 1000.0,
                embedded_files = embedded_file_count,
                staged_files = new_jobs.len(),
                "save phase completed"
            );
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
        if self.path.as_deref().is_some_and(|current| same_file(current, path)) {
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

pub(super) fn release_snapshot_media(
    pool: &Pool<SqliteConnectionManager>,
    save_id: &str,
    ids: &[i64],
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let selected: Array = Rc::new(ids.iter().copied().map(Value::Integer).collect());
    let mut connection = pool.get()?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    release_snapshot_media_tx(&tx, save_id, &selected)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn release_snapshot_media_tx(
    tx: &rusqlite::Transaction<'_>,
    save_id: &str,
    selected: &Array,
) -> Result<()> {
    tx.execute(
        "DELETE FROM snapshot_media
         WHERE save_id = ?1 AND media_id IN (SELECT value FROM rarray(?2))",
        params![save_id, selected],
    )?;
    tx.execute(
        "INSERT OR IGNORE INTO pending_file_deletions(path)
         SELECT l.path FROM loose_media l JOIN media m ON m.id = l.media_id
         WHERE m.deleted = TRUE AND m.id IN (SELECT value FROM rarray(?1))
           AND NOT EXISTS (SELECT 1 FROM snapshot_media s WHERE s.media_id = m.id)
           AND NOT EXISTS (SELECT 1 FROM history_media_refs h WHERE h.media_id = m.id)",
        params![selected],
    )?;
    tx.execute(
        "DELETE FROM media WHERE deleted = TRUE
         AND id IN (SELECT value FROM rarray(?1))
         AND NOT EXISTS (SELECT 1 FROM snapshot_media s WHERE s.media_id = media.id)
         AND NOT EXISTS (SELECT 1 FROM history_media_refs h WHERE h.media_id = media.id)",
        params![selected],
    )?;
    Ok(())
}
