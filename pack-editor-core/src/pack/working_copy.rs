//! Keep the working directory and its lock alive until every SQLite handle is closed.

use std::ops::{Deref, DerefMut};

use super::*;
use rusqlite::OptionalExtension;

pub(super) struct WorkingCopy {
    dir: PathBuf,
    pub delete: AtomicBool,
    _lock: Option<Lock>,
}

impl WorkingCopy {
    pub fn new(dir: PathBuf, lock: Option<Lock>) -> Self {
        Self {
            dir,
            delete: AtomicBool::new(false),
            _lock: lock,
        }
    }
}

impl Drop for WorkingCopy {
    fn drop(&mut self) {
        if self.delete.load(Ordering::SeqCst) {
            if let Err(error) = fs::remove_dir_all(&self.dir) {
                if error.kind() != io::ErrorKind::NotFound {
                    tracing::error!(dir = %self.dir.display(), %error, "working-copy cleanup failed");
                }
            }
        }
    }
}

/// A SQLite pool manager whose connections retain ownership of their working copy.
pub struct SqliteConnectionManager {
    inner: r2d2_sqlite::SqliteConnectionManager,
    working_copy: Option<Arc<WorkingCopy>>,
}

impl SqliteConnectionManager {
    pub(super) fn file(path: &Path) -> Self {
        Self {
            inner: r2d2_sqlite::SqliteConnectionManager::file(path),
            working_copy: None,
        }
    }

    pub(super) fn with_init<F>(mut self, init: F) -> Self
    where
        F: Fn(&mut rusqlite::Connection) -> rusqlite::Result<()> + Send + Sync + 'static,
    {
        self.inner = self.inner.with_init(init);
        self
    }

    pub(super) fn with_working_copy(mut self, working_copy: Arc<WorkingCopy>) -> Self {
        self.working_copy = Some(working_copy);
        self
    }
}

pub struct Connection {
    // Field order matters: close SQLite before releasing the directory and lock.
    inner: rusqlite::Connection,
    _working_copy: Option<Arc<WorkingCopy>>,
}

impl Deref for Connection {
    type Target = rusqlite::Connection;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for Connection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl r2d2::ManageConnection for SqliteConnectionManager {
    type Connection = Connection;
    type Error = rusqlite::Error;

    fn connect(&self) -> rusqlite::Result<Connection> {
        Ok(Connection {
            inner: self.inner.connect()?,
            _working_copy: self.working_copy.clone(),
        })
    }

    fn is_valid(&self, connection: &mut Connection) -> rusqlite::Result<()> {
        self.inner.is_valid(&mut connection.inner)
    }

    fn has_broken(&self, connection: &mut Connection) -> bool {
        self.inner.has_broken(&mut connection.inner)
    }
}

// ── Where a saved pack's working copy lives, and whether a draft there still applies ──────────

/// The folder all working copies live in.
pub(super) fn editor_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("Lewdware Pack Editor")
}

/// A saved pack's working copy: keyed by the pack's canonical path, so copies of a pack (which
/// share an `id`) don't share a draft. Untitled drafts are keyed by their `id` instead.
pub(super) fn saved_dir(data_dir: &Path, pack: &Path) -> PathBuf {
    let canonical = fs::canonicalize(pack).unwrap_or_else(|_| pack.to_path_buf());
    let hash = blake3::hash(canonical.as_os_str().as_encoded_bytes());
    editor_dir(data_dir).join(format!("pack-{}", &hash.to_hex()[..32]))
}

/// A commit of the pack: its `seq`, and the archive generation its index carries. The generation
/// tells apart two commits with the same `seq` (a copy edited elsewhere, say). `None` when it
/// isn't known: a pack never saved has none, and a damaged index can't be read for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Commit {
    pub seq: u64,
    pub generation: Option<String>,
}

/// What a working copy says it's a draft of (`editor_state`).
#[derive(Debug, Default)]
pub(super) struct Record {
    pub pack_path: Option<PathBuf>,
    pub base: Option<Commit>,
    pub pending: Option<Commit>,
    /// It has work the pack doesn't (`current_state_id` isn't `saved_state_id`). An untitled
    /// draft always has.
    pub dirty: bool,
}

impl Record {
    pub fn read(connection: &rusqlite::Connection) -> Result<Self> {
        let row = connection
            .query_row(
                "SELECT pack_path, base_seq, base_generation, pending_seq,
                        pending_generation, current_state_id IS NOT saved_state_id
                 FROM editor_state WHERE singleton = 1",
                [],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<u64>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<u64>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, bool>(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((path, base_seq, base_generation, pending_seq, pending_generation, dirty)) = row
        else {
            return Ok(Self::default());
        };
        Ok(Self {
            pack_path: path.map(PathBuf::from),
            base: base_seq.map(|seq| Commit {
                seq,
                generation: base_generation,
            }),
            pending: pending_seq.map(|seq| Commit {
                seq,
                generation: pending_generation,
            }),
            dirty,
        })
    }

    /// Opens `dir`'s working database just to read its record, or `None` if there isn't one (or
    /// it's from before the schema squash, which is no draft this build can open).
    pub fn read_dir(dir: &Path) -> Option<Self> {
        let db = dir.join("index.db");
        if !db.is_file() {
            return None;
        }
        let connection = rusqlite::Connection::open(db).ok()?;
        let version: u32 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .ok()?;
        if version == 0 {
            return None;
        }
        Self::read(&connection).ok()
    }

    /// Whether a draft recorded against this is still a draft of the pack as it is on disk: the
    /// pack is at the commit it was based on, or at one it was committing when it stopped.
    /// Anything else means the pack changed underneath it. The commit's generation is random
    /// for each commit, so it's what tells packs apart; there's no need to compare the packs'
    /// names as well.
    ///
    /// `generation` is `None` when the pack's index can't be read; the `seq` alone decides then.
    pub fn is_draft_of(&self, on_disk: &Commit) -> bool {
        let same = |commit: &Option<Commit>| {
            commit.as_ref().is_some_and(|commit| {
                commit.seq == on_disk.seq
                    && (on_disk.generation.is_none() || commit.generation == on_disk.generation)
            })
        };
        same(&self.base) || same(&self.pending)
    }
}

/// Records what the working copy is now a draft of: `pack` (when it has a path) at `base`. Clears
/// any pending commit, which has either landed (and is `base`) or never will.
pub(super) fn record_base(
    connection: &rusqlite::Connection,
    pack: Option<&Path>,
    base: &Commit,
) -> Result<()> {
    let path = pack.map(|pack| {
        fs::canonicalize(pack)
            .unwrap_or_else(|_| pack.to_path_buf())
            .to_string_lossy()
            .into_owned()
    });
    connection.execute(
        "UPDATE editor_state SET pack_path = ?, base_seq = ?, base_generation = ?,
         pending_seq = NULL, pending_generation = NULL
         WHERE singleton = 1",
        params![path, base.seq, base.generation],
    )?;
    Ok(())
}

/// Moves the base to `base` after a commit, keeping the rest of the record.
pub(super) fn advance_base(connection: &rusqlite::Connection, base: &Commit) -> Result<()> {
    connection.execute(
        "UPDATE editor_state SET base_seq = ?, base_generation = ?,
         pending_seq = NULL, pending_generation = NULL
         WHERE singleton = 1",
        params![base.seq, base.generation],
    )?;
    Ok(())
}

/// Notes a commit about to be written, before its header can land: if the editor stops after
/// that, reopening finds the pack at `pending` and knows it for this draft's own. Clears offsets
/// an earlier compaction stashed, which were for a commit that's now never going to land.
pub(super) fn record_pending(connection: &rusqlite::Connection, pending: &Commit) -> Result<()> {
    connection.execute(
        "UPDATE editor_state SET pending_seq = ?, pending_generation = ? WHERE singleton = 1",
        params![pending.seq, pending.generation],
    )?;
    connection.execute("DELETE FROM compaction_offsets", [])?;
    Ok(())
}

/// [`record_pending`] for a compaction, with where each of the working copy's media files will
/// be in the compacted file: `moved` maps each old offset to its new one. One transaction, so a
/// reopen that finds the compaction landed always finds its offsets too.
pub(super) fn record_pending_compaction(
    connection: &mut rusqlite::Connection,
    pending: &Commit,
    moved: &std::collections::HashMap<u64, u64>,
) -> Result<()> {
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    record_pending(&tx, pending)?;
    let rows = {
        let mut statement = tx.prepare("SELECT id, \"offset\" FROM media")?;
        let rows = statement
            .query_map([], |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    {
        let mut insert =
            tx.prepare("INSERT INTO compaction_offsets(media_id, \"offset\") VALUES (?, ?)")?;
        for (id, offset) in rows {
            let new = moved.get(&offset).ok_or_else(|| {
                anyhow!("media {id} at {offset} isn't in what the compaction copies")
            })?;
            insert.execute(params![id, new])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Takes in a compaction that landed: moves every media file to the offset the compaction
/// stashed for it, and drops the stash.
pub(super) fn apply_stashed_offsets(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    let unstashed: u64 = tx.query_row(
        "SELECT COUNT(*) FROM media WHERE id NOT IN (SELECT media_id FROM compaction_offsets)",
        [],
        |row| row.get(0),
    )?;
    if unstashed > 0 {
        // Nothing adds media while a compaction runs, so this can't happen. If it did, those
        // offsets are the old file's, and reading them would give the wrong bytes.
        bail!("{unstashed} media files have no offset in the compacted pack");
    }
    tx.execute(
        "UPDATE media SET \"offset\" = (
             SELECT c.\"offset\" FROM compaction_offsets c WHERE c.media_id = media.id
         )",
        [],
    )?;
    tx.execute("DELETE FROM compaction_offsets", [])?;
    Ok(())
}

/// On open: if the commit the working copy was in the middle of (`record.pending`) is the one on
/// disk, it landed, and the working copy takes it in: it becomes the base, and for a compaction,
/// the stashed offsets apply. Otherwise any stash is for a compaction that never landed, and
/// goes. A save that landed is left with work to commit (its `saved_state_id` was never moved),
/// so autosave commits the same again: harmless, and simpler than trusting a half-finished save.
///
/// Uncommitted media keeps its rows either way: nothing past the end of the last append is ever
/// written over, and a compaction carries it into the new file.
pub(super) fn settle_pending(
    connection: &mut rusqlite::Connection,
    record: &Record,
    on_disk: &Commit,
) -> Result<()> {
    let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    // A commit always has a generation; one that doesn't is a pack never saved.
    let landed = on_disk.generation.is_some() && record.pending.as_ref() == Some(on_disk);
    if landed {
        let stashed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM compaction_offsets)",
            [],
            |row| row.get(0),
        )?;
        if stashed {
            apply_stashed_offsets(&tx)?;
        }
        advance_base(&tx, on_disk)?;
    } else {
        tx.execute("DELETE FROM compaction_offsets", [])?;
    }
    tx.commit()?;
    Ok(())
}

/// A pack that's been moved (or renamed) with a draft pending has no working copy at its new
/// path. Its draft is in a working copy recording the same commit, whose
/// recorded path no longer exists. Returns that folder, with the old path's lock held (when its
/// folder is still there) so no editor that opened the pack before it moved still has it.
pub(super) fn find_moved(
    data_dir: &Path,
    on_disk: &Commit,
    except: &Path,
) -> Option<(PathBuf, Option<Lock>)> {
    let entries = fs::read_dir(editor_dir(data_dir)).ok()?;
    for entry in entries.flatten() {
        let dir = entry.path();
        let is_pack_dir = entry.file_name().to_string_lossy().starts_with("pack-")
            && entry.file_type().is_ok_and(|kind| kind.is_dir());
        if !is_pack_dir || dir == except {
            continue;
        }
        let Some(record) = Record::read_dir(&dir).filter(|record| record.dirty) else {
            continue;
        };
        let Some(old_path) = record.pack_path.clone() else {
            continue;
        };
        if old_path.exists() || !record.is_draft_of(on_disk) {
            continue;
        }
        // An editor that had the pack open before it moved still holds this lock. With the old
        // folder gone too, nothing can.
        let lock = match old_path.parent().is_some_and(Path::is_dir) {
            true => match Lock::new(old_path.with_added_extension("lock")) {
                Ok(lock) => Some(lock),
                Err(_) => continue,
            },
            false => None,
        };
        return Some((dir, lock));
    }
    None
}

/// The editor's [`Writer`](super::file::Writer): what the working copy has in the pack, and
/// following a compaction there.
pub(super) struct WorkingMedia {
    pool: Pool<SqliteConnectionManager>,
}

impl WorkingMedia {
    pub fn new(pool: Pool<SqliteConnectionManager>) -> Self {
        Self { pool }
    }
}

impl super::file::Writer for WorkingMedia {
    /// Every media row, deleted ones included: undo can bring those back, so their bytes stay.
    fn media_ranges(&self) -> Result<Vec<(u64, u64)>> {
        let connection = self.pool.get()?;
        let mut statement = connection
            .prepare("SELECT \"offset\", length + COALESCE(thumbnail_length, 0) FROM media")?;
        let ranges = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ranges)
    }

    fn compaction_pending(
        &self,
        pending: &Commit,
        moved: &std::collections::HashMap<u64, u64>,
    ) -> Result<()> {
        record_pending_compaction(&mut *self.pool.get()?, pending, moved)
    }

    fn compacted(&self, pending: &Commit) -> Result<()> {
        let mut connection = self.pool.get()?;
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        apply_stashed_offsets(&tx)?;
        advance_base(&tx, pending)?;
        tx.commit()?;
        Ok(())
    }
}
