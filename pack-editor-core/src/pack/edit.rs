//! Editing a pack without the editor (`design/lw-pack.md`, "`PackEdit`"): what `lw pack` is
//! built on.
//!
//! [`PackEdit::open`] takes the pack's lock and reads its committed index into an in-memory
//! database. The ops run on that, through the [`Plain`] store, and [`PackEdit::commit`]
//! serializes it and commits it to the pack: the in-memory index *is* the next index, so there's
//! no working copy, no history and no export. One `PackEdit` is one commit, however many edits
//! it makes.
//!
//! Every edit is all or nothing. Nothing outside the process can finish an edit that stopped,
//! so a `PackEdit` dropped without committing (an error, say) cuts the file back to the end of
//! the commit it opened, and what it appended goes with it. The one exception is a commit that
//! fails after its header lands, which is committed all the same.

use std::fs;

use rusqlite::MAIN_DB;
use shared::pack::{Header, ReadError};

use super::file::{PackFile, Writer};
use super::garbage::index_media_ranges;
use super::save::committed_end;
use super::working_copy::{self, Commit, Record};
use super::*;
use crate::editor_db;

/// How [`PackEdit::open`] treats a draft the editor left at the pack's path.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenOptions {
    /// Throw away a draft with work the pack doesn't have, rather than refuse.
    pub discard_draft: bool,
}

/// A pack opened for editing without the editor. See the module docs.
pub struct PackEdit {
    file: Arc<PackFile>,
    index: rusqlite::Connection,
    /// The commit the pack was at when it was opened, which a dropped edit cuts the file back to.
    opened: Header,
    committed: bool,
    _lock: Lock,
}

impl PackEdit {
    /// Opens the pack at `path` to edit. Fails at once if the pack editor has it open, and if
    /// the editor left a draft of it with work it hasn't committed (it crashed, or couldn't
    /// commit on close), unless `options` says to throw that draft away. `data_dir` is where the
    /// editor keeps its working copies.
    ///
    /// Blocking.
    pub fn open(path: &Path, data_dir: &Path, options: OpenOptions) -> Result<Self> {
        let lock =
            Lock::new(path.with_added_extension("lock")).map_err(|error| match error
                .downcast_ref::<fs::TryLockError>(
            ) {
                Some(fs::TryLockError::WouldBlock) => {
                    anyhow!("the pack is open in the pack editor")
                }
                _ => error,
            })?;
        let mut file = fs::OpenOptions::new().read(true).write(true).open(path)?;
        // Under the lock, so this is the one writer: it may repair a torn header.
        let opened = shared::pack::open_for_writing(&mut file)?;
        drop(file);
        let header = opened.header;
        let bytes = match opened.index {
            Ok(bytes) => bytes,
            Err(ReadError::NeverSaved) => bail!("the pack has nothing in it yet"),
            Err(error) => return Err(error.into()),
        };

        let mut index = rusqlite::Connection::open_in_memory()?;
        index.deserialize_read_exact(MAIN_DB, bytes.as_slice(), bytes.len(), false)?;
        drop(bytes);
        // Brings an older index up to date, and loads `rarray`.
        shared::db::migrate(&mut index)?;
        index.pragma_update(None, "foreign_keys", true)?;
        // What the ops read files through (see `super::store`). In `temp`, so it's never
        // committed.
        index.execute_batch("CREATE TEMP VIEW live_media AS SELECT * FROM main.media")?;

        let on_disk = Commit {
            seq: header.seq,
            generation: editor_db::generation_of(&index)?,
        };
        check_draft(path, data_dir, &on_disk, options)?;

        let committed = index_media_ranges(&index)?;
        let scratch = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .to_path_buf();
        let pack_file = PackFile::new(
            path.to_path_buf(),
            scratch,
            header.clone(),
            committed_end(&header),
            Some(committed),
            Arc::new(Unshared),
        );
        Ok(Self {
            file: Arc::new(pack_file),
            index,
            opened: header,
            committed: false,
            _lock: lock,
        })
    }

    /// The store the ops write through: `ops::add_tag_to_files(&edit.store(), …)`.
    pub fn store(&self) -> Plain<'_> {
        Plain(&self.index)
    }

    /// The index as edited so far, for reads.
    pub fn connection(&self) -> &rusqlite::Connection {
        &self.index
    }

    /// The header of the commit the pack was at when it was opened.
    pub fn header(&self) -> Header {
        self.opened.clone()
    }

    /// Commits the edits: serializes the index, commits it to the pack, and clears the garbage
    /// that leaves (so a removed file's bytes are gone at once). Returns the new header.
    pub async fn commit(mut self) -> Result<Header> {
        // A new generation, so the editor knows a working copy pinned to the commit before isn't
        // a draft of this one.
        editor_db::set_runtime_generation(&self.index, &Uuid::new_v4().to_string())?;
        let free_pages: u64 = self
            .index
            .pragma_query_value(None, "freelist_count", |row| row.get(0))?;
        if free_pages > 0 {
            // What removing files leaves behind in the index: a pack is downloaded many times.
            self.index.execute_batch("VACUUM")?;
        }
        let bytes = self.index.serialize(MAIN_DB)?.to_vec();
        let ranges = index_media_ranges(&self.index)?;

        let file = self.file.clone();
        let serial = file.serial().await;
        let result = file.commit(&serial, &bytes, &ranges).await;
        // A commit that failed after its header landed is committed: the file isn't cut back.
        self.committed = file.header() != self.opened;
        let header = result?;
        file.clear_garbage(&serial).await;
        Ok(header)
    }

    /// Appends `content`, and `thumbnail` after it, and records them as a new media file
    /// described by `media`. Returns its id. For tests, which make media directly rather than
    /// encode files. Blocking.
    #[doc(hidden)]
    pub fn append_raw_media(
        &mut self,
        media: RawMedia,
        content: &[u8],
        thumbnail: Option<&[u8]>,
    ) -> Result<u64> {
        use std::io::Write;
        let appended = self.file.append_blocking(|output| {
            output.write_all(content)?;
            if let Some(thumbnail) = thumbnail {
                output.write_all(thumbnail)?;
            }
            Ok(content.len() as u64 + thumbnail.map_or(0, |bytes| bytes.len() as u64))
        })?;
        let id = self.index.query_row(
            "INSERT INTO media (file_name, file_type, width, height, transparent, duration,
                                audio, hash, \"offset\", length, thumbnail_length)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
            params![
                media.file_name,
                media.file_type,
                media.width,
                media.height,
                media.transparent,
                media.duration,
                media.audio,
                media.hash,
                appended.offset(),
                content.len() as u64,
                thumbnail.map(|bytes| bytes.len() as u64),
            ],
            |row| row.get(0),
        )?;
        appended.keep();
        Ok(id)
    }
}

impl Drop for PackEdit {
    /// An edit that didn't commit leaves the pack as it was: what it appended is cut off.
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let end = committed_end(&self.opened);
        let cut = fs::OpenOptions::new()
            .write(true)
            .open(self.file.path())
            .and_then(|file| match file.metadata()?.len() > end {
                true => {
                    file.set_len(end)?;
                    file.sync_all()
                }
                false => Ok(()),
            });
        if let Err(error) = cut {
            tracing::warn!("could not cut off what an unfinished edit appended: {error}");
        }
    }
}

/// Refuses to edit a pack the editor has a draft of with work to commit, unless `options` says
/// to throw it away. A clean working copy is left alone: once this commits, its pin no longer
/// matches, and the editor drops it on the next open. So is a draft of an older version of the
/// pack, which the editor discards on its own.
fn check_draft(path: &Path, data_dir: &Path, on_disk: &Commit, options: OpenOptions) -> Result<()> {
    let dir = working_copy::saved_dir(data_dir, path);
    let Some(record) = Record::read_dir(&dir) else {
        return Ok(());
    };
    if !record.dirty || !record.is_draft_of(on_disk) {
        return Ok(());
    }
    if !options.discard_draft {
        bail!(
            "the pack editor has changes to this pack that it hasn't saved (it may have closed \
             without saving); open the pack in the editor to save them, or discard them with \
             --discard-draft"
        );
    }
    remove_dir_if_exists(&dir)?;
    Ok(())
}

/// The writer for a [`PackEdit`]: its media is all in the index it commits, so there's nothing
/// else in the file for clearing to keep, and no working copy to follow a compaction.
struct Unshared;

impl Writer for Unshared {
    fn media_ranges(&self) -> Result<Vec<(u64, u64)>> {
        Ok(Vec::new())
    }

    fn compaction_pending(
        &self,
        _pending: &Commit,
        _moved: &std::collections::HashMap<u64, u64>,
    ) -> Result<()> {
        Ok(())
    }

    fn compacted(&self, _pending: &Commit) -> Result<()> {
        Ok(())
    }
}
