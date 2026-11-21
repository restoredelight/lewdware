//! The pack file, apart from the working copy (`design/lw-pack.md`, "`PackFile`"): its header,
//! the end of the last append and the lock that guards it, the garbage it holds, and what commits
//! to it or rewrites it. The commit itself is in `save.rs`, clearing in `garbage.rs` and
//! compaction in `compact.rs`; this is the type and appending.
//!
//! A `PackFile` knows nothing of the editor. What it needs from whoever writes to it, besides
//! the index each commit hands it, is behind [`Writer`]: the media that writer has in the file
//! (some of it not committed yet), and following a compaction that moves that media.

use std::{
    collections::HashMap,
    fs, io,
    io::{Seek, SeekFrom},
};

use async_lock::{MutexGuard, MutexGuardArc};

use super::garbage::{GarbageState, RangeSet};
use super::working_copy::Commit;
use super::*;

/// What a [`PackFile`] needs from the one writing to it. Called on blocking threads.
pub(super) trait Writer: Send + Sync + 'static {
    /// Every range `(offset, length)` the writer's media (and each file's thumbnail) takes in the
    /// pack, committed or not. Clearing never touches them, and a compaction carries them over.
    fn media_ranges(&self) -> Result<Vec<(u64, u64)>>;

    /// A compaction is about to make `pending` the pack, with the media at each old offset in
    /// `moved` at the new one. Recorded where opening the pack after a crash finds it.
    fn compaction_pending(&self, pending: &Commit, moved: &HashMap<u64, u64>) -> Result<()>;

    /// That compaction's file is the pack now: the writer takes in where its media went.
    fn compacted(&self, pending: &Commit) -> Result<()>;
}

/// A pack file being written to. See the module docs.
pub(super) struct PackFile {
    pub(super) path: PathBuf,
    /// Where a compaction stages the committed index it reads out of the pack.
    pub(super) scratch: PathBuf,
    /// Taken (shared) by a preview to look up a file's offset and open the pack, and
    /// (exclusively) by a compaction to rename its file over the pack and move the writer's
    /// offsets, so a preview sees both old or both new.
    pub(super) archive_io: Arc<RwLock<()>>,
    /// Serialises what commits to the pack or rewrites it: commits, Save As, clearing garbage
    /// and compaction. Taken before `tail`.
    serial: AsyncMutex<()>,
    /// The append lock, guarding the end of the last append (`design/pack-storage.md`,
    /// "Concurrency"). Appends hold it while they write, a commit while it writes its index and
    /// header there, and a compaction for as long as it copies. Nothing past it is needed, so a
    /// failed commit cuts the file off here. Taken after `serial`, never before.
    pub(super) tail: Arc<AsyncMutex<u64>>,
    pub(super) header: StdRwLock<Header>,
    /// What's committed and what's been cleared, for clearing garbage (`garbage.rs`).
    pub(super) garbage: std::sync::Mutex<GarbageState>,
    /// Bumped to cancel a running compaction: by an append and a commit (which shouldn't wait
    /// for one), and by [`cancel_compaction`](Self::cancel_compaction). A compaction stops once
    /// it sees this move.
    pub(super) compaction_epoch: Arc<AtomicU64>,
    /// A compaction renamed its file over the pack but the writer couldn't take in the new
    /// offsets. Commits and compactions refuse until the pack is reopened.
    pub(super) stale_offsets: AtomicBool,
    pub(super) writer: Arc<dyn Writer>,
}

/// Holding [`PackFile::serial`]: nothing else commits to the pack or rewrites it meanwhile.
pub(super) struct Serial<'a>(#[allow(dead_code)] MutexGuard<'a, ()>);

impl PackFile {
    /// The pack at `path`, committed by `header`, appended to up to `tail`. `committed` is the
    /// media ranges the committed index references, or `None` if they aren't known (which keeps
    /// clearing off until the next commit).
    pub fn new(
        path: PathBuf,
        scratch: PathBuf,
        header: Header,
        tail: u64,
        committed: Option<RangeSet>,
        writer: Arc<dyn Writer>,
    ) -> Self {
        Self {
            path,
            scratch,
            archive_io: Arc::new(RwLock::new(())),
            serial: AsyncMutex::new(()),
            tail: Arc::new(AsyncMutex::new(tail)),
            header: StdRwLock::new(header),
            garbage: std::sync::Mutex::new(GarbageState {
                committed,
                ..Default::default()
            }),
            compaction_epoch: Arc::new(AtomicU64::new(0)),
            stale_offsets: AtomicBool::new(false),
            writer,
        }
    }

    /// Writes a new, empty pack at `path` (a header with nothing committed), replacing whatever
    /// was there, and returns its header.
    pub fn create(path: &Path) -> io::Result<Header> {
        let header = Header::new();
        fs::write(path, header.to_buf())?;
        Ok(header)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The header in memory: the pack's last commit.
    pub fn header(&self) -> Header {
        self.header.read().unwrap().clone()
    }

    /// Waits for whatever is committing to the pack or rewriting it, and holds off the next.
    pub async fn serial(&self) -> Serial<'_> {
        Serial(self.serial.lock().await)
    }

    /// Appends at the tail: `write` gets the file positioned there, writes, and returns how many
    /// bytes it wrote. Then syncs. Returns the append lock with the tail where it was, which is
    /// where the bytes went: [`Appended::keep`] once they're recorded, or drop it to cut them off.
    ///
    /// Blocking. Cancels a running compaction, which holds the append lock for as long as it
    /// copies.
    pub fn append_blocking(
        &self,
        write: impl FnOnce(&mut fs::File) -> Result<u64>,
    ) -> Result<Appended> {
        self.note_appended();
        self.cancel_compaction();
        let tail = self.tail.clone().lock_arc_blocking();
        let offset = *tail;
        let mut appended = Appended {
            tail,
            offset,
            end: offset,
            path: self.path.clone(),
            kept: false,
        };
        let mut output = fs::OpenOptions::new().write(true).open(&self.path)?;
        output.seek(SeekFrom::Start(offset))?;
        let length = write(&mut output)?;
        output.sync_data()?;
        appended.end = offset + length;
        Ok(appended)
    }
}

/// Bytes appended at the tail, holding the append lock. See [`PackFile::append_blocking`].
pub(super) struct Appended {
    tail: MutexGuardArc<u64>,
    offset: u64,
    end: u64,
    path: PathBuf,
    kept: bool,
}

impl Appended {
    /// Where the bytes start.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Something records the bytes now: the tail moves past them.
    pub fn keep(mut self) {
        *self.tail = self.end;
        self.kept = true;
    }
}

impl Drop for Appended {
    /// Nothing records the bytes, and they're past the tail: cut them off.
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        let cut = fs::OpenOptions::new()
            .write(true)
            .open(&self.path)
            .and_then(|file| match file.metadata()?.len() > self.offset {
                true => file.set_len(self.offset),
                false => Ok(()),
            });
        if let Err(error) = cut {
            tracing::warn!("could not cut off an append that didn't go in: {error}");
        }
    }
}
