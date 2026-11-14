//! Importing media into the pack, removing it, undo/redo over those edits, and the per-file
//! attributes (title, source URL, popup role, behaviour media slots).

use super::behaviour::{fill_media_slot_tx, slot_label};
use super::labels::apply_tag;
use super::*;

use std::{io, path::Path};

use crate::history;
use anyhow::{anyhow, Result};
use rusqlite::{named_params, params, OptionalExtension, TransactionBehavior};
use shared::behaviour::editor as behaviour_editor;
use shared::{
    behaviour::MediaSlot,
    encode::{EncodedFile, FileInfo, FileInfoParts},
    pack::Metadata,
    tags,
};

impl MediaPack {
    /// Returns `Ok(None)` if `hash` is already present - a DB-level `UNIQUE`
    /// constraint on `media.hash`, not just the caller's own pre-check, so this
    /// is safe even when two uploads with identical content race each other (the
    /// pre-check alone can't catch that: both can see "not present yet" before
    /// either has inserted its row - the constraint is what actually closes it).
    ///
    /// `file_name` is also `UNIQUE`, but a collision there means something different: unlike
    /// identical *content*, a same-named but distinct file should still be added, just under an
    /// adjusted name (`"name (1).ext"`, counting up on repeated collisions -- see
    /// `next_candidate_name`) rather than rejected. The returned `MediaFile.file_name` reflects
    /// whatever name it actually landed on, which callers should use instead of assuming their
    /// requested name was applied verbatim.
    #[cfg(test)]
    pub(super) async fn add_file(
        &self,
        encoded_file: EncodedFile,
        path: &Path,
        hash: blake3::Hash,
    ) -> Result<Option<MediaFile>> {
        Ok(self
            .add_file_to_import(encoded_file, path, hash, None)
            .await?
            .and_then(AddOutcome::into_added))
    }

    pub async fn begin_media_import(&self) -> Result<i64> {
        let _handle = self.saving.read().await;
        self.db_execute(move |connection| history::begin_media_import(&connection))
            .await
    }

    pub async fn finish_media_import(
        &self,
        history_id: i64,
        label: Option<String>,
    ) -> Result<history::Status> {
        let _handle = self.saving.read().await;
        self.db_execute(move |connection| {
            history::finish_media_import(&connection, history_id, label.as_deref())
        })
        .await
    }

    /// Adds an encoded file to the pack: appends it, and its thumbnail straight after it, at the
    /// end of the last append, syncs them, and records the file and its place in the pack in one
    /// transaction (`design/pack-storage.md`, "Imports straight into the pack"). The encoded file
    /// is deleted either way. A file the pack already has (live, or deleted and still in undo
    /// history) isn't appended at all.
    pub async fn add_file_to_import(
        &self,
        encoded_file: EncodedFile,
        path: &Path,
        hash: blake3::Hash,
        history_id: Option<i64>,
    ) -> Result<Option<AddOutcome>> {
        let handle = self.saving.read().await;
        self.note_appended();
        // On a blocking thread from start to finish, so cancelling the upload can't stop it
        // between recording the file and moving the tail past it.
        let adding = Adding {
            pool: self.db_pool.clone(),
            pack: self.file.clone(),
            tail: self.tail.clone(),
            compaction_epoch: self.compaction_epoch.clone(),
            source: encoded_file.path.clone(),
            file_name: file_name(path),
            info: encoded_file.info.clone(),
            thumbnail: encoded_file.thumbnail.clone(),
            source_url: encoded_file.source_url.clone(),
            hash,
            history_id,
        };
        let (add_result, file_name, size) = match spawn_blocking(move || adding.run()).await?? {
            Some(added) => added,
            None => return Ok(None),
        };
        let id = match add_result {
            AddFileResult::Inserted(id) => id,
            AddFileResult::Restored(id) => {
                self.mark_unsaved_now()?;
                drop(handle);
                return self
                    .get_files()
                    .await?
                    .into_iter()
                    .find(|file| file.id == id)
                    .map(|file| Some(AddOutcome::Added(file)))
                    .ok_or_else(|| anyhow!("restored media {id} is not active"));
            }
            AddFileResult::Duplicate(existing) => {
                drop(handle);
                // The bytes are already here under some other name. A bulk import treats that as
                // a skip, but a media slot needs to know *which* file it was so it can point at
                // it -- "add to the slot" and "the pack already has this" are the same answer.
                return Ok(self
                    .get_files()
                    .await?
                    .into_iter()
                    .find(|file| file.id == existing)
                    .map(AddOutcome::Duplicate));
            }
        };
        // Do this synchronously immediately after the database commit. Upload cancellation can
        // drop the async task at its next await; the recovery marker must already exist by then.
        self.mark_unsaved_now()?;
        if !encoded_file.artists.is_empty() {
            self.add_artists(id, encoded_file.artists.clone()).await?;
        }

        let file_info = encoded_file.info.clone();
        Ok(Some(AddOutcome::Added(MediaFile {
            id,
            file_name,
            hash: hash.to_string(),
            tags: vec![],
            artists: encoded_file.artists,
            source_url: encoded_file.source_url,
            size,
            popup_eligible: !matches!(&file_info, FileInfo::Audio { .. }),
            explicit_only: false,
            audio_role: matches!(&file_info, FileInfo::Audio { .. })
                .then(|| "background".to_string()),
            file_info,
        })))
    }
}

/// One encoded file on its way into the pack (see [`MediaPack::add_file_to_import`]).
struct Adding {
    pool: Pool<SqliteConnectionManager>,
    pack: PathBuf,
    tail: Arc<AsyncMutex<u64>>,
    compaction_epoch: Arc<AtomicU64>,
    source: PathBuf,
    file_name: String,
    info: FileInfo,
    thumbnail: Option<Vec<u8>>,
    source_url: Option<String>,
    hash: blake3::Hash,
    history_id: Option<i64>,
}

impl Adding {
    /// Adds the file and deletes the encoded copy. Returns what the add came to, under which
    /// name, and the file's size; `None` if a race let an identical file in first.
    fn run(self) -> Result<Option<(AddFileResult, String, u64)>> {
        let result = self.add();
        match fs::remove_file(&self.source) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                "could not delete encoded file {}: {error}",
                self.source.display()
            ),
        }
        result
    }

    fn add(&self) -> Result<Option<(AddFileResult, String, u64)>> {
        let size = fs::metadata(&self.source)?.len();
        let thumbnail_length = self.thumbnail.as_ref().map(|bytes| bytes.len() as u64);
        let extent = size + thumbnail_length.unwrap_or(0);
        let mut file_name = self.file_name.clone();
        // Held from the append until the file's row is in: the tail only moves past a file the
        // working copy records.
        let mut appended: Option<(tokio::sync::OwnedMutexGuard<u64>, u64)> = None;
        let outcome = loop {
            let offset = appended.as_ref().map(|(_, offset)| *offset);
            match self.record(&file_name, offset, size, thumbnail_length) {
                Ok(Some(result)) => break Ok(Some(result)),
                Ok(None) => {
                    let tail = self.append(size)?;
                    let offset = *tail;
                    appended = Some((tail, offset));
                }
                Err(err) if violates_unique_constraint(&err, "hash") => break Ok(None),
                Err(err) if violates_unique_constraint(&err, "file_name") => {
                    file_name = next_candidate_name(&file_name);
                }
                Err(err) => break Err(err),
            }
        };
        if let Some((mut tail, offset)) = appended {
            if matches!(outcome, Ok(Some(AddFileResult::Inserted(_)))) {
                *tail = offset + extent;
            } else {
                // Nothing records those bytes, and they're past the tail: cut them off.
                let cut = fs::OpenOptions::new()
                    .write(true)
                    .open(&self.pack)
                    .and_then(|file| file.set_len(offset));
                if let Err(error) = cut {
                    tracing::warn!("could not cut off an import that didn't go in: {error}");
                }
            }
        }
        Ok(outcome?.map(|result| (result, file_name, size)))
    }

    /// One try at recording the file: a duplicate or a restore if the pack has its hash,
    /// otherwise a new row at `offset`. `Ok(None)` when it's new and `offset` is `None`: its bytes
    /// have to be appended first.
    fn record(
        &self,
        file_name: &str,
        offset: Option<u64>,
        size: u64,
        thumbnail_length: Option<u64>,
    ) -> Result<Option<AddFileResult>> {
        let FileInfoParts {
            file_type,
            width,
            height,
            transparent,
            duration,
            audio,
        } = self.info.to_parts();
        let hash_bytes = *self.hash.as_bytes();
        let mut conn = self.pool.get()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(u64, bool, u64)> = tx
            .query_row(
                "SELECT m.id, m.deleted, COALESCE(p.length, 0) AS existing_size
                 FROM media m
                 LEFT JOIN pack_media p ON p.media_id = m.id
                 WHERE m.hash = ?",
                [hash_bytes],
                |row| {
                    Ok((
                        row.get("id")?,
                        row.get("deleted")?,
                        row.get("existing_size")?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, deleted, existing_size)) = existing {
            if !deleted {
                tx.commit()?;
                return Ok(Some(AddFileResult::Duplicate(id)));
            }
            tx.execute("UPDATE media SET deleted = FALSE WHERE id = ?", [id])?;
            if let Some(history_id) = self.history_id {
                history::add_imported_media(&tx, history_id, id, existing_size)?;
            }
            tx.commit()?;
            return Ok(Some(AddFileResult::Restored(id)));
        }
        let Some(offset) = offset else {
            return Ok(None);
        };
        let id = tx.query_row(
            "INSERT INTO media (file_name, file_type, width, height, transparent, duration, audio,
                                hash, source_url)
             VALUES (:file_name, :file_type, :width, :height, :transparent, :duration, :audio,
                     :hash, :source_url) RETURNING id",
            named_params! {
                ":file_name": file_name,
                ":file_type": file_type.as_str(),
                ":width": width,
                ":height": height,
                ":transparent": transparent,
                ":duration": duration,
                ":audio": audio,
                ":hash": hash_bytes,
                ":source_url": self.source_url,
            },
            |row| row.get::<_, u64>("id"),
        )?;
        tx.execute(
            "INSERT INTO pack_media(media_id, generation_id, \"offset\", length, thumbnail_length)
             SELECT ?, COALESCE(archive_generation, ''), ?, ?, ?
             FROM editor_state WHERE singleton = 1",
            params![id, offset, size, thumbnail_length],
        )?;
        if let Some(history_id) = self.history_id {
            history::add_imported_media(&tx, history_id, id, size)?;
        }
        tx.commit()?;
        Ok(Some(AddFileResult::Inserted(id)))
    }

    /// Appends the encoded file (`length` bytes) at the tail of the pack, then its thumbnail, and
    /// syncs them. Returns the append lock with the tail where it was, which is where the file
    /// went.
    fn append(&self, length: u64) -> Result<tokio::sync::OwnedMutexGuard<u64>> {
        use std::io::{Read, Seek, SeekFrom};
        // A compaction holds the append lock for as long as it copies.
        self.compaction_epoch.fetch_add(1, Ordering::SeqCst);
        let tail = self.tail.clone().blocking_lock_owned();
        let started = Instant::now();
        let mut input = fs::File::open(&self.source)?;
        let mut output = fs::OpenOptions::new().write(true).open(&self.pack)?;
        output.seek(SeekFrom::Start(*tail))?;
        let copied = io::copy(&mut (&mut input).take(length), &mut output)?;
        if copied != length {
            bail!(
                "{} changed size while it was being added",
                self.source.display()
            );
        }
        if let Some(thumbnail) = &self.thumbnail {
            io::Write::write_all(&mut output, thumbnail)?;
        }
        output.sync_data()?;
        failpoints::hit(&self.pack, failpoints::Step::MediaAppended)?;
        log_save_phase("append_imported_media", started);
        Ok(tail)
    }
}

impl MediaPack {
    /// Appends `content` at the tail of the pack as the bytes of media `id`, which already has a
    /// row but no place in the pack, and `thumbnail` after it, the way an import does. For tests
    /// and the seeding examples, which make media rows directly rather than encode files.
    #[doc(hidden)]
    pub async fn append_raw_media(
        &self,
        id: u64,
        content: Vec<u8>,
        thumbnail: Option<Vec<u8>>,
    ) -> Result<()> {
        self.note_appended();
        let (pool, pack, tail) = (self.db_pool.clone(), self.file.clone(), self.tail.clone());
        self.cancel_compaction();
        spawn_blocking(move || -> Result<()> {
            use std::io::{Seek, SeekFrom, Write};
            let mut tail = tail.blocking_lock_owned();
            let offset = *tail;
            let mut output = fs::OpenOptions::new().write(true).open(&pack)?;
            output.seek(SeekFrom::Start(offset))?;
            output.write_all(&content)?;
            if let Some(thumbnail) = &thumbnail {
                output.write_all(thumbnail)?;
            }
            output.sync_data()?;
            let thumbnail_length = thumbnail.as_ref().map(|bytes| bytes.len() as u64);
            pool.get()?.execute(
                "INSERT INTO pack_media(media_id, generation_id, \"offset\", length, thumbnail_length)
                 SELECT ?, COALESCE(archive_generation, ''), ?, ?, ?
                 FROM editor_state WHERE singleton = 1",
                params![id, offset, content.len() as u64, thumbnail_length],
            )?;
            *tail = offset + content.len() as u64 + thumbnail_length.unwrap_or(0);
            Ok(())
        })
        .await?
    }

    /// The thumbnails stored for `ids` (small WebPs made at import), read from the pack, where
    /// each one follows its media's bytes. Files without one, and ids that don't exist, are left
    /// out.
    ///
    /// Blocking, and not for a tokio worker: it takes the archive lock (as previews do) while it
    /// looks up the ranges and opens the pack, so a compaction's rename can't come between the
    /// two. The open handle then keeps reading the file the ranges are of.
    pub fn thumbnails(&self, ids: &[u64]) -> Result<Vec<(u64, Vec<u8>)>> {
        use std::io::{Read, Seek, SeekFrom};
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let (mut ranges, mut file) = {
            let _archive = self.archive_io.blocking_read();
            let ranges = ops::library::thumbnail_ranges(&*self.db_pool.get()?, ids)?;
            if ranges.is_empty() {
                return Ok(Vec::new());
            }
            (ranges, fs::File::open(&self.file)?)
        };
        ranges.sort_unstable_by_key(|&(_, offset, _)| offset);
        ranges
            .into_iter()
            .map(|(id, offset, length)| {
                let mut bytes = vec![0; length as usize];
                file.seek(SeekFrom::Start(offset))?;
                file.read_exact(&mut bytes)?;
                Ok((id, bytes))
            })
            .collect()
    }

    /// The thumbnail stored for `id`, if it has one. See [`thumbnails`](Self::thumbnails).
    pub fn thumbnail(&self, id: u64) -> Result<Option<Vec<u8>>> {
        Ok(self.thumbnails(&[id])?.pop().map(|(_, bytes)| bytes))
    }

    pub async fn remove_files(&self, ids: Vec<u64>) -> Result<()> {
        let _handle = self.saving.read().await;
        self.db_execute(move |conn| ops::library::remove_files(&conn, &ids))
            .await?;
        self.mark_unsaved().await
    }

    pub async fn history_status(&self) -> Result<history::Status> {
        self.db_execute(move |conn| history::status(&conn)).await
    }

    pub async fn undo(&self) -> Result<history::Status> {
        let _handle = self.saving.read().await;
        let status = self.db_execute(move |conn| history::undo(&conn)).await?;
        self.reload_metadata_from_db().await?;
        if status.at_saved_state {
            self.mark_saved().await?;
        } else {
            self.mark_unsaved().await?;
        }
        Ok(status)
    }

    pub async fn redo(&self) -> Result<history::Status> {
        let _handle = self.saving.read().await;
        let status = self.db_execute(move |conn| history::redo(&conn)).await?;
        self.reload_metadata_from_db().await?;
        if status.at_saved_state {
            self.mark_saved().await?;
        } else {
            self.mark_unsaved().await?;
        }
        Ok(status)
    }

    pub(super) async fn reload_metadata_from_db(&self) -> Result<()> {
        let metadata = self
            .db_execute(move |conn| Metadata::read(&conn).map_err(Into::into))
            .await?;
        *self.metadata.write().unwrap() = metadata;
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn purge_history_files(&self, ids: Vec<u64>) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let _handle = self.saving.read().await;
        let db_ids = ids.clone();
        self.db_execute(move |mut conn| {
            let selected = media_id_array(&db_ids)?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM media WHERE deleted = TRUE
                 AND id IN (SELECT value FROM rarray(?))
                 AND NOT EXISTS (SELECT 1 FROM history_media_refs h WHERE h.media_id = media.id)",
                params![&selected],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await?;
        Ok(())
    }

    pub async fn get_files(&self) -> Result<Vec<MediaFile>> {
        let _handle = self.saving.read().await;
        self.db_execute(move |conn| read_files(&conn, None)).await
    }

    /// Every tag the author owns. Managed tags are filtered out here rather than at each of the
    /// half-dozen pickers this feeds (the Tags tab, `TagPicker`, the content-group pickers), so
    /// there is one place that decides what an author can see -- see `shared::tags`.
    pub async fn get_all_tags(&self) -> Result<Vec<String>> {
        let _handle = self.saving.read().await;
        self.db_execute(move |conn| {
            let mut stmt = conn.prepare("SELECT name FROM tags")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>("name"))?;
            Ok(rows
                .collect::<rusqlite::Result<Vec<String>>>()?
                .into_iter()
                .filter(|tag| !tags::is_managed(tag))
                .collect())
        })
        .await
    }

    pub async fn get_modes(&self) -> Result<Vec<(u64, Vec<u8>)>> {
        let _handle = self.saving.read().await;
        self.db_execute(move |conn| {
            let mut stmt = conn.prepare("SELECT id, file FROM modes ORDER BY id")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, u64>("id")?, row.get::<_, Vec<u8>>("file")?))
            })?;
            rows.collect::<rusqlite::Result<_>>().map_err(Into::into)
        })
        .await
    }

    pub async fn add_mode(&self, file: Vec<u8>) -> Result<u64> {
        let _handle = self.saving.read().await;
        let storage_bytes = file.len() as u64;
        let id = self
            .db_execute(move |connection| {
                history::record(&connection, "Add custom mode", storage_bytes, &[], |tx| {
                    tx.query_row(
                        "INSERT INTO modes (file) VALUES (?) RETURNING id",
                        params![file],
                        |row| row.get(0),
                    )
                    .map_err(Into::into)
                })
            })
            .await?;
        self.mark_unsaved().await?;
        Ok(id)
    }

    pub async fn remove_mode(&self, id: u64) -> Result<()> {
        let _handle = self.saving.read().await;
        self.db_execute(move |connection| {
            let storage_bytes: u64 = connection.query_row(
                "SELECT length(file) FROM modes WHERE id = ?",
                [id],
                |row| row.get(0),
            )?;
            history::record(
                &connection,
                "Remove custom mode",
                storage_bytes,
                &[],
                |tx| {
                    tx.execute("DELETE FROM modes WHERE id = ?", [id])?;
                    Ok(())
                },
            )
        })
        .await?;
        self.mark_unsaved().await
    }

    pub async fn set_source_url(&self, id: u64, url: Option<String>) -> Result<()> {
        let _handle = self.saving.read().await;
        self.db_execute(move |conn| ops::set_source_url(&conn, id, url.as_deref()))
            .await?;
        self.mark_unsaved().await
    }

    /// The active file with these bytes, if the pack already has one. `check_hash`'s answer with
    /// the identity attached, for the slot path -- which points at the existing file rather than
    /// skipping.
    pub async fn file_with_hash(&self, hash: &blake3::Hash) -> Result<Option<MediaFile>> {
        let hash_bytes = *hash.as_bytes();
        let existing: Option<u64> = self
            .db_execute(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT id FROM media WHERE hash = ? AND deleted = FALSE",
                        params![hash_bytes],
                        |row| row.get(0),
                    )
                    .optional()?)
            })
            .await?;
        let Some(id) = existing else {
            return Ok(None);
        };
        // Just this file: reading every file to find it made each duplicate in a bulk import
        // cost a read of the whole pack, under the pack's lock.
        Ok(self
            .db_execute(move |conn| read_files(&conn, Some(&[id])))
            .await?
            .into_iter()
            .next())
    }

    pub async fn check_hash(&self, hash: &blake3::Hash) -> Result<bool> {
        let hash_bytes = *hash.as_bytes();
        self.db_execute(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT 1 FROM media WHERE hash = ? AND deleted = FALSE",
                    params![hash_bytes],
                    |_| Ok(1),
                )
                .optional()?
                .is_some())
        })
        .await
    }

    /// Unlike `add_file`, a name collision here is a deliberate user action (renaming an existing
    /// file to a name they typed), so it's rejected with a clear error rather than silently
    /// adjusted -- auto-renaming would mean the name shown afterwards isn't the one they asked
    /// for, with no indication why.
    /// The behaviour document is deliberately untouched: its media slots hold ids, so a rename
    /// cannot invalidate one. This used to have to rewrite every slot naming the old name and
    /// hand the document back for the front end to adopt -- the round trip that referencing by
    /// id exists to remove (`design/behaviour-storage.md`, step 1).
    pub async fn set_title(&self, id: u64, name: String) -> Result<()> {
        let _handle = self.saving.read().await;
        self.db_execute(move |connection| ops::library::set_file_name(&connection, id, &name))
            .await?;
        self.mark_unsaved().await?;
        Ok(())
    }

    /// Points a media slot at `media_id`, marking that file as scenery rather than popup content
    /// if `new_to_pack` (see [`MediaAddition::new_to_pack`]).
    ///
    /// The two halves are one operation because they mean one thing to the author ("this is the
    /// wallpaper") and because a slot filled without the marker would put the desktop background
    /// in a popup. One history entry, so undo takes both back together.
    pub async fn fill_media_slot(
        &self,
        slot: MediaSlot,
        media_id: u64,
        new_to_pack: bool,
    ) -> Result<Option<u64>> {
        let _handle = self.saving.read().await;
        let (result, changed) = self
            .db_execute(move |conn| {
                history::record_with_media_refs(&conn, slot_label(&slot), 0, |tx| {
                    let deleted = fill_media_slot_tx(tx, &slot, media_id, new_to_pack)?;
                    // The displaced file's bytes have to outlive the entry that dropped it, or undo
                    // would restore a slot pointing at media the collector has taken away.
                    let refs = [Some(media_id), deleted].into_iter().flatten().collect();
                    Ok((deleted, refs))
                })
            })
            .await?;
        if changed {
            self.mark_unsaved().await?;
        }
        Ok(result)
    }

    /// `fill_media_slot` folded into a media import that is still open, so importing the file and
    /// pointing the slot at it land as one undo step -- see `history::record_into_pending`. The
    /// caller finishes the import afterwards, naming the entry for the whole action.
    pub async fn fill_media_slot_during_import(
        &self,
        slot: MediaSlot,
        media_id: u64,
        history_id: i64,
        new_to_pack: bool,
    ) -> Result<Option<u64>> {
        let _handle = self.saving.read().await;
        let result = self
            .db_execute(move |conn| {
                history::record_into_pending(&conn, history_id, |tx| {
                    let deleted = fill_media_slot_tx(tx, &slot, media_id, new_to_pack)?;
                    // The soft delete itself rides in the entry's changeset, but the collector only
                    // spares media some entry names -- and this one is displaced, not imported, so
                    // `add_imported_media` never sees it.
                    if let Some(id) = deleted {
                        history::add_media_ref(tx, history_id, id)?;
                    }
                    Ok(deleted)
                })
            })
            .await?;
        self.mark_unsaved().await?;
        Ok(result)
    }

    /// Empties a media slot, deleting the file it held if that file was only ever scenery.
    ///
    /// A file still carrying `__lewdware-non-popup` exists for this slot and nothing else, so
    /// leaving it behind would litter the pack with images the author can't see in the media grid
    /// as anything but clutter. One that has been un-marked ("show as popup") is real content and
    /// stays. Either way it stays if another slot still references it -- a base wallpaper reused
    /// by a timeline stage is Edgeware's ordinary case, and clearing the stage must not take the
    /// pack's main wallpaper with it.
    ///
    /// Returns the id of the file it deleted, if any.
    pub async fn clear_media_slot(&self, slot: MediaSlot) -> Result<Option<u64>> {
        let _handle = self.saving.read().await;
        let (result, changed) = self
            .db_execute(move |conn| {
                history::record_with_media_refs(&conn, slot_label(&slot), 0, |tx| {
                    let Some(media) = behaviour_editor::slot_value(tx, &slot)? else {
                        return Ok((None, vec![]));
                    };
                    behaviour_editor::set_media_slot(tx, &slot, None)?;
                    // After the slot is emptied, so "still referenced" means what it means once
                    // the slot has let go of it.
                    let deleted = delete_unreferenced_scenery(tx, media)?;
                    let refs = deleted.map(|id| vec![id]).unwrap_or_default();
                    Ok((deleted, refs))
                })
            })
            .await?;
        if changed {
            self.mark_unsaved().await?;
        }
        Ok(result)
    }

    /// Adds or removes `__lewdware-non-popup` on one file -- the "show as popup" toggle.
    ///
    /// Slot media carries the marker by default, and clearing it is how an author says "this is
    /// also real content": the file stays the wallpaper and starts appearing in popups too. The
    /// same toggle keeps any other file out of popups without involving a slot at all.
    pub async fn set_shown_as_popup(&self, id: u64, shown: bool) -> Result<()> {
        let _handle = self.saving.read().await;
        self.db_execute(move |conn| {
            let label = if shown {
                "Show media in popups"
            } else {
                "Hide media from popups"
            };
            history::record(&conn, label, 0, &[id], |tx| {
                if shown {
                    tx.execute(
                        "DELETE FROM media_tags WHERE media_id = ? AND tag_id IN
                         (SELECT id FROM tags WHERE name = ?)",
                        params![id, tags::NON_POPUP_TAG],
                    )?;
                    Ok(())
                } else {
                    apply_tag(tx, id, tags::NON_POPUP_TAG)
                }
            })
        })
        .await?;
        self.mark_unsaved().await
    }

    /// Moves audio between the mutually-exclusive background (unmarked) and popup roles.
    pub async fn set_popup_audio(&self, ids: Vec<u64>, popup: bool) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let _handle = self.saving.read().await;
        self.db_execute(move |conn| ops::library::set_popup_audio(&conn, &ids, popup))
            .await?;
        self.mark_unsaved().await
    }
}

/// Deletes `media` if it exists only as scenery that `behaviour` no longer refers to -- the rule
/// behind both ways a slot can stop pointing at a file, being cleared and being replaced.
///
/// A file still carrying `__lewdware-non-popup` was brought in for a slot and nothing else, so a
/// slot letting go of it leaves a file the author cannot see anywhere: not in Popups, which
/// excludes the marker, and not in any slot or pool. One that has been un-marked ("show as popup")
/// is real content and stays, and so does one another slot still references -- a base wallpaper
/// reused by a timeline stage is Edgeware's ordinary case.
///
/// Call with the *updated* behaviour, so "still referenced" means after the change, not before.
pub(super) fn delete_unreferenced_scenery(
    tx: &rusqlite::Transaction<'_>,
    media: u64,
) -> Result<Option<u64>> {
    // Asked of the tables, not of a read document: a document read while the timeline is switched
    // off has no stages in it, so every stage wallpaper would look unreferenced to this and be
    // deleted. See `shared::behaviour::editor::is_media_referenced`.
    if shared::behaviour::editor::is_media_referenced(tx, media)? {
        return Ok(None);
    }
    let scenery: Option<u64> = tx
        .query_row(
            "SELECT media.id FROM media
             JOIN media_tags ON media_tags.media_id = media.id
             JOIN tags ON tags.id = media_tags.tag_id
             WHERE media.id = ? AND media.deleted = 0 AND tags.name IN (?, ?)",
            params![media, tags::NON_POPUP_TAG, tags::EXPLICIT_ONLY_TAG],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = scenery {
        tx.execute("UPDATE media SET deleted = 1 WHERE id = ?", params![id])?;
    }
    Ok(scenery)
}

/// Every visible (not soft-deleted) file with its tags and artists, or only those among `ids`.
/// `ids` that are deleted or don't exist are left out rather than reported.
pub fn read_files(conn: &rusqlite::Connection, ids: Option<&[u64]>) -> Result<Vec<MediaFile>> {
    // Two forms of each query rather than `?1 IS NULL OR id IN ...`: the OR stops SQLite using
    // the key, so re-reading one file after an edit would scan every file (~50ms at 10,000).
    let selected = ids.map(media_id_array).transpose()?;
    let filter = |column: &str| match selected {
        Some(_) => format!("{column} IN (SELECT value FROM rarray(?1))"),
        None => "?1 IS NULL".to_string(),
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT m.id, m.file_type, m.file_name, m.width, m.height, m.transparent,
                m.duration, m.audio, m.hash, p.length AS length,
                m.source_url
         FROM media m
         LEFT JOIN pack_media p ON p.media_id = m.id
         WHERE m.deleted = FALSE AND {}",
        filter("m.id")
    ))?;
    let mut files: Vec<MediaFile> = {
        let rows = stmt.query_and_then(params![selected], |row| -> Result<_> {
            Ok(MediaFile {
                id: row.get("id")?,
                file_name: row.get("file_name")?,
                file_info: FileInfo::try_from_parts(&FileInfoParts {
                    file_type: row.get::<_, String>("file_type")?.parse()?,
                    width: row.get("width")?,
                    height: row.get("height")?,
                    transparent: row.get("transparent")?,
                    duration: row.get("duration")?,
                    audio: row.get("audio")?,
                })?,
                hash: blake3::Hash::from_bytes(row.get("hash")?).to_string(),
                tags: vec![],
                artists: vec![],
                source_url: row.get("source_url")?,
                size: row.get::<_, Option<u64>>("length")?.unwrap_or(0),
                popup_eligible: false,
                explicit_only: false,
                audio_role: None,
            })
        })?;
        rows.collect::<Result<Vec<_>>>()?
    };

    // Build id → index map then load all tag/artist associations in one query each.
    let id_to_idx: std::collections::HashMap<u64, usize> =
        files.iter().enumerate().map(|(i, f)| (f.id, i)).collect();

    let mut tag_stmt = conn.prepare(&format!(
        "SELECT mt.media_id, t.name FROM media_tags mt JOIN tags t ON mt.tag_id = t.id WHERE {}",
        filter("mt.media_id")
    ))?;
    let tag_rows = tag_stmt.query_map(params![selected], |row| {
        Ok((
            row.get::<_, u64>("media_id")?,
            row.get::<_, String>("name")?,
        ))
    })?;
    for row in tag_rows {
        let (media_id, tag_name) = row?;
        if let Some(&idx) = id_to_idx.get(&media_id) {
            files[idx].tags.push(tag_name);
        }
    }

    for file in &mut files {
        file.explicit_only = file.tags.iter().any(|tag| tag == tags::EXPLICIT_ONLY_TAG);
        file.popup_eligible = !matches!(&file.file_info, FileInfo::Audio { .. })
            && !file.explicit_only
            && !file.tags.iter().any(|tag| tag == tags::NON_POPUP_TAG);
        file.audio_role = matches!(&file.file_info, FileInfo::Audio { .. }).then(|| {
            if file.tags.iter().any(|tag| tag == tags::POPUP_AUDIO_TAG) {
                "popup".to_string()
            } else {
                "background".to_string()
            }
        });
    }

    let mut artist_stmt = conn.prepare(&format!(
        "SELECT ma.media_id, a.name FROM media_artists ma JOIN artists a ON ma.artist_id = a.id \
         WHERE {}",
        filter("ma.media_id")
    ))?;
    let artist_rows = artist_stmt.query_map(params![selected], |row| {
        Ok((
            row.get::<_, u64>("media_id")?,
            row.get::<_, String>("name")?,
        ))
    })?;
    for row in artist_rows {
        let (media_id, artist_name) = row?;
        if let Some(&idx) = id_to_idx.get(&media_id) {
            files[idx].artists.push(artist_name);
        }
    }

    Ok(files)
}
