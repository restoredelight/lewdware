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

use std::{fs, io};

use rusqlite::MAIN_DB;
use shared::encode::EncodedFile;
use shared::pack::{Header, ReadError};

use super::compact::{self, should_compact, Footprint};
use super::file::{PackFile, Writer};
use super::garbage::{index_media_ranges, RangeSet};
use super::save::{commit_index, committed_end, index_icon};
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
    /// [`PackEdit::create`] made the file: an edit that doesn't commit deletes it.
    created: bool,
    _lock: Lock,
}

/// How much of a pack is garbage: what [`compact`](PackEdit::compact) would drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unused {
    /// Bytes of the pack's logical size that nothing committed references.
    pub bytes: u64,
    /// Whether that's past the threshold the editor compacts at on close (a percent of the
    /// file, or 64 MB): worth telling the author about.
    pub worth_compacting: bool,
}

impl Unused {
    fn of(header: &Header, media: &RangeSet) -> Self {
        if header.is_default() {
            return Self {
                bytes: 0,
                worth_compacting: false,
            };
        }
        let footprint = Footprint {
            committed_end: committed_end(header),
            live_media: media.ranges().iter().map(|(start, end)| end - start).sum(),
            uncommitted: 0,
            index: header.index_length + header.icon_length,
            punched: 0,
        };
        Self {
            bytes: footprint.garbage(),
            worth_compacting: should_compact(&footprint, CompactWhen::Closing),
        }
    }
}

/// What a [`PackEdit::commit`] committed.
#[derive(Debug, Clone)]
pub struct Committed {
    pub header: Header,
    /// The pack's garbage once the commit is in.
    pub unused: Unused,
}

/// A pack's committed index, read without its lock: for commands that only look.
pub struct Inspected {
    pub header: Header,
    /// The committed index, in memory, with the `live_media` view the ops' reads go through.
    pub index: rusqlite::Connection,
    pub unused: Unused,
    /// The file's size.
    pub size: u64,
}

/// Reads the pack at `path` as a player would: its committed index, whatever is editing it.
/// Blocking.
pub fn inspect(path: &Path) -> Result<Inspected> {
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    let (header, bytes) = match shared::pack::read_index(&mut file) {
        Ok(read) => read,
        Err(ReadError::NeverSaved) => bail!("the pack has nothing in it yet"),
        Err(error) => return Err(error.into()),
    };
    let index = in_memory_index(&bytes)?;
    let unused = Unused::of(&header, &index_media_ranges(&index)?);
    Ok(Inspected {
        header,
        index,
        unused,
        size,
    })
}

/// A committed index's bytes as an in-memory database, brought up to date, with `live_media`.
fn in_memory_index(bytes: &[u8]) -> Result<rusqlite::Connection> {
    let mut index = rusqlite::Connection::open_in_memory()?;
    index.deserialize_read_exact(MAIN_DB, bytes, bytes.len(), false)?;
    // Brings an older index up to date, and loads `rarray`.
    shared::db::migrate(&mut index)?;
    index.pragma_update(None, "foreign_keys", true)?;
    // What the ops read files through (see `super::store`). In `temp`, so it's never committed.
    index.execute_batch("CREATE TEMP VIEW live_media AS SELECT * FROM main.media")?;
    Ok(index)
}

/// Gives a pack without a name its name, as the editor does before every commit
/// (`MediaPack::ensure_name`): from its title and author, after titling it after the file at
/// `path` if it's still untitled.
fn ensure_name(index: &rusqlite::Connection, path: &Path) -> Result<()> {
    let mut metadata = Metadata::read(index)?;
    if metadata.name.is_some() {
        return Ok(());
    }
    if metadata.title == UNTITLED_TITLE {
        if let Some(stem) = path.file_stem().map(|stem| stem.to_string_lossy()) {
            if !stem.trim().is_empty() {
                metadata.title = stem.trim().to_string();
            }
        }
    }
    let name = Slug::derive(metadata.creator.as_deref(), &metadata.title);
    index.execute(
        "UPDATE pack_metadata SET title = ?, name = ? WHERE singleton = 1",
        params![metadata.title, name.to_string()],
    )?;
    Ok(())
}

/// Takes the lock beside `path`, saying so plainly when the editor holds it.
fn lock(path: &Path) -> Result<Lock> {
    Lock::new(path.with_added_extension("lock")).map_err(|error| {
        match error.downcast_ref::<fs::TryLockError>() {
            Some(fs::TryLockError::WouldBlock) => anyhow!("the pack is open in the pack editor"),
            _ => error,
        }
    })
}

/// Whether [`PackEdit::open_inner`] looks for an editor's draft.
#[derive(Clone, Copy)]
enum Drafts {
    Check(OpenOptions),
    /// The caller doesn't change the pack, so a draft of it doesn't matter.
    Ignore,
}

impl PackEdit {
    /// Opens the pack at `path` to edit. Fails at once if the pack editor has it open, and if
    /// the editor left a draft of it with work it hasn't committed (it crashed, or couldn't
    /// commit on close), unless `options` says to throw that draft away. `data_dir` is where the
    /// editor keeps its working copies.
    ///
    /// Blocking.
    pub fn open(path: &Path, data_dir: &Path, options: OpenOptions) -> Result<Self> {
        Self::open_inner(path, data_dir, Drafts::Check(options))
    }

    fn open_inner(path: &Path, data_dir: &Path, drafts: Drafts) -> Result<Self> {
        let lock = lock(path)?;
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
        let index = in_memory_index(&bytes)?;
        drop(bytes);

        if let Drafts::Check(options) = drafts {
            let on_disk = Commit {
                seq: header.seq,
                generation: editor_db::generation_of(&index)?,
            };
            check_draft(path, data_dir, &on_disk, options)?;
        }

        let committed = index_media_ranges(&index)?;
        Ok(Self::assemble(
            path,
            index,
            header,
            Some(committed),
            lock,
            false,
        ))
    }

    /// Creates a new pack at `path`, described by `metadata`, and opens it to edit: it's
    /// written when this commits, and deleted if it doesn't. Fails if something is already at
    /// `path`. A name is derived from the title and author if `metadata` has none. A working
    /// copy the editor kept for a pack once at `path` is deleted. Blocking.
    pub fn create(path: &Path, data_dir: &Path, metadata: &Metadata) -> Result<Self> {
        let lock = lock(path)?;
        let header = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(file) => {
                drop(file);
                PackFile::create(path)?
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                bail!("{} already exists", path.display())
            }
            Err(error) => return Err(error.into()),
        };
        let made = (|| -> Result<rusqlite::Connection> {
            remove_dir_if_exists(&working_copy::saved_dir(data_dir, path))?;
            let mut index = rusqlite::Connection::open_in_memory()?;
            shared::db::migrate(&mut index)?;
            index.pragma_update(None, "foreign_keys", true)?;
            index.execute_batch("CREATE TEMP VIEW live_media AS SELECT * FROM main.media")?;
            metadata.insert(&index)?;
            Ok(index)
        })();
        let index = match made {
            Ok(index) => index,
            Err(error) => {
                let _ = fs::remove_file(path);
                return Err(error);
            }
        };
        Ok(Self::assemble(
            path,
            index,
            header,
            Some(RangeSet::default()),
            lock,
            true,
        ))
    }

    fn assemble(
        path: &Path,
        index: rusqlite::Connection,
        header: Header,
        committed: Option<RangeSet>,
        lock: Lock,
        created: bool,
    ) -> Self {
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
            committed,
            Arc::new(Unshared),
        );
        Self {
            file: Arc::new(pack_file),
            index,
            opened: header,
            committed: false,
            created,
            _lock: lock,
        }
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

    /// The pack's garbage as it was opened (before these edits).
    pub fn unused(&self) -> Unused {
        let committed = self.file.garbage.lock().unwrap().committed.clone();
        Unused::of(&self.opened, &committed.unwrap_or_default())
    }

    /// Commits the edits: serializes the index, commits it to the pack, and clears the garbage
    /// that leaves (so a removed file's bytes are gone at once). A pack without a name gets
    /// one first, as the editor would give it.
    pub async fn commit(mut self) -> Result<Committed> {
        ensure_name(&self.index, self.file.path())?;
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
        Ok(Committed {
            unused: Unused::of(&header, &ranges),
            header,
        })
    }

    /// Rewrites the pack without its garbage, whatever there is of it (`CompactWhen::Always`),
    /// leaving edits made through this uncommitted (so there should be none). `on_progress`
    /// gets bytes copied and bytes to copy.
    pub async fn compact(
        mut self,
        on_progress: impl Fn(u64, u64) + Send + Sync + 'static,
    ) -> Result<Compacted> {
        let file = self.file.clone();
        let result = file.compact(CompactWhen::Always, on_progress).await;
        // A compaction replaces the file: nothing to cut back.
        self.committed = file.header() != self.opened;
        result
    }

    /// Writes a compacted copy of the pack at `from`, as last committed, to `to`, with the same
    /// name (`design/identity.md`, "Save as"), its own `seq` from 1. Fails if something is
    /// already at `to`. The editor's draft of `from` doesn't matter, since `from` isn't changed.
    /// `on_progress` gets bytes copied and bytes to copy. Blocking.
    pub fn copy(
        from: &Path,
        data_dir: &Path,
        to: &Path,
        on_progress: impl Fn(u64, u64),
    ) -> Result<Header> {
        let mut source = Self::open_inner(from, data_dir, Drafts::Ignore)?;
        // Nothing to cut back on drop: this appends nothing, and past the committed end may be
        // media a draft of `from` has and hasn't committed.
        source.committed = true;
        let _lock = lock(to)?;
        if fs::symlink_metadata(to).is_ok() {
            bail!("{} already exists", to.display());
        }
        ensure_name(&source.index, from)?;
        let staging = tempfile::Builder::new()
            .prefix("lw-pack-copy-")
            .tempdir_in(&source.file.scratch)?;
        let index_path = staging.path().join("index.db");
        fs::write(&index_path, &*source.index.serialize(MAIN_DB)?)?;
        let media = compact::index_media(&index_path)?;
        let ranges: Vec<(u64, u64)> = media
            .iter()
            .map(|file| (file.offset, file.length))
            .collect();
        let file = rewrite_file(to, from)?;
        let (moved, index_offset) =
            compact::copy_media(from, file.path(), &ranges, &|| false, &on_progress)?
                .ok_or_else(|| anyhow!("copying the media was cancelled"))?;
        let (index, _) =
            compact::move_index_media(&index_path, &media, &moved, &Uuid::new_v4().to_string())?;
        let header = smol::block_on(async {
            let mut out =
                async_fs::File::from(fs::OpenOptions::new().write(true).open(file.path())?);
            let icon = index_icon(&index)?;
            commit_index(
                &mut out,
                &Header::new(),
                index_offset,
                &icon,
                &index,
                to,
                true,
            )
            .await
        })?;
        replace_file(file, to)?;
        sync_parent_directory(to)?;
        Ok(header)
    }

    /// Appends an encoded file (and its thumbnail) at the tail. Blocking.
    fn append_encoded(&self, encoded: &EncodedFile) -> Result<(u64, u64, Option<u64>)> {
        use std::io::Read;
        let length = fs::metadata(&encoded.path)?.len();
        let thumbnail = encoded.thumbnail.as_deref();
        let appended = self.file.append_blocking(|output| {
            let mut input = fs::File::open(&encoded.path)?;
            let copied = io::copy(&mut (&mut input).take(length), output)?;
            if copied != length {
                bail!(
                    "{} changed size while it was being added",
                    encoded.path.display()
                );
            }
            if let Some(thumbnail) = thumbnail {
                io::Write::write_all(output, thumbnail)?;
            }
            Ok(length + thumbnail.map_or(0, |bytes| bytes.len() as u64))
        })?;
        let offset = appended.offset();
        // Kept at once: until this commits, nothing past the opened commit is kept anyway (a
        // dropped edit cuts it all off).
        appended.keep();
        Ok((offset, length, thumbnail.map(|bytes| bytes.len() as u64)))
    }

    /// Adds an encoded file to the pack as `file_name`, with the artists and source the encode
    /// found in it. `hash` is the source file's, and `origin` its path in the folder it came from
    /// (`ops::library::set_origin`). Fails if the pack has a file with that hash or that name:
    /// the caller decides what a clash means. Returns its id. Blocking.
    pub fn add_encoded(
        &mut self,
        encoded: &EncodedFile,
        file_name: &str,
        hash: &blake3::Hash,
        origin: Option<&str>,
    ) -> Result<u64> {
        let (offset, length, thumbnail_length) = self.append_encoded(encoded)?;
        let parts = encoded.info.to_parts();
        let id = self.store().write("Add media item", 0, &[], |tx| {
            Ok(tx.query_row(
                "INSERT INTO media (file_name, file_type, width, height, transparent, duration,
                                    audio, hash, source_url, origin, \"offset\", length,
                                    thumbnail_length)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
                params![
                    file_name,
                    parts.file_type.as_str(),
                    parts.width,
                    parts.height,
                    parts.transparent,
                    parts.duration,
                    parts.audio,
                    hash.as_bytes(),
                    encoded.source_url,
                    origin,
                    offset,
                    length,
                    thumbnail_length,
                ],
                |row| row.get::<_, u64>(0),
            )?)
        })?;
        for artist in &encoded.artists {
            ops::add_artist_to_files(&self.store(), &[id], artist)?;
        }
        Ok(id)
    }

    /// Points file `id` at an encoded file's content instead of its own (`ops::library::
    /// replace_media`), keeping everything else about it. Blocking.
    pub fn replace_with_encoded(
        &mut self,
        id: u64,
        encoded: &EncodedFile,
        hash: &blake3::Hash,
        extension: Option<&str>,
    ) -> Result<()> {
        let (offset, length, thumbnail_length) = self.append_encoded(encoded)?;
        ops::library::replace_media(
            &self.store(),
            id,
            &ops::library::Replacement {
                info: encoded.info.clone(),
                hash: *hash,
                offset,
                length,
                thumbnail_length,
            },
            extension,
        )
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
        if self.created {
            if let Err(error) = fs::remove_file(self.file.path()) {
                tracing::warn!("could not delete a new pack that wasn't committed: {error}");
            }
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
