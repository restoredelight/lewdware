mod behaviour;
mod compact;
mod failpoints;
mod garbage;
mod labels;
mod media;
pub mod ops;
mod save;
mod view;
mod working_copy;

pub use working_copy::SqliteConnectionManager;
use working_copy::{Commit, WorkingCopy};

pub use behaviour::{behaviour_edit_on, membership_tag_actions};
pub use compact::{CompactWhen, Compacted};
pub use labels::MediaUsage;
pub use media::read_files;

use save::process_pending_file_deletions;
#[cfg(test)]
use view::resolve_range;

use std::{
    fs::{self, create_dir_all},
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, RwLock as StdRwLock,
    },
    thread::available_parallelism,
    time::Instant,
};

use anyhow::{anyhow, bail, Result};
use r2d2::{Pool, PooledConnection};
use rusqlite::{params, vtab::array};
use serde::{Deserialize, Serialize};
use shared::{
    encode::FileInfo,
    pack::{Header, Metadata, ReadError},
    tags,
};
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{mpsc, oneshot, Mutex as AsyncMutex, RwLock},
    task::{spawn_blocking, JoinHandle},
};
use uuid::Uuid;

use rusqlite::{types::Value, vtab::array::Array};
use std::rc::Rc;

use crate::editor_db;
use crate::history;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MediaFile {
    pub id: u64,
    pub file_info: FileInfo,
    pub file_name: String,
    pub hash: String,
    pub tags: Vec<String>,
    pub artists: Vec<String>,
    pub source_url: Option<String>,
    pub size: u64,
    pub popup_eligible: bool,
    pub explicit_only: bool,
    pub audio_role: Option<String>,
}

/// Every table where a behaviour document references a tag. Merging a tag re-points each of them;
/// deleting one relies on their `ON DELETE CASCADE` instead.
const TAG_JOIN_TABLES: &[(&str, &str)] = &[
    ("behaviour_stage_tag", "stage_id"),
    ("behaviour_content_entry_tag", "entry_id"),
    ("behaviour_content_group_tag", "group_id"),
];

/// What one behaviour edit produced, beyond the rows it wrote.
///
/// No document: the front end fetches what it renders, so handing it a copy of the whole document
/// to reconcile against is exactly the arrangement this replaced. What is left is the part the
/// front end could not have worked out for itself — the side effects the backend *decided*.
#[derive(Serialize, Clone, Debug, Default)]
pub struct BehaviourOutcome {
    /// Media the edit retired that turned out to be scenery nothing else referenced, so it left
    /// the pack with the edit. The front end drops these from its media grid.
    pub deleted_ids: Vec<u64>,
    /// Tags the edit's [`TagAction`]s took out of the pack. Reported rather than assumed: a
    /// retirement is conditional on nothing claiming the tag, and that is decided here.
    pub removed_tags: Vec<String>,
    /// `[from, to]` for each rename that actually happened, for the same reason: a rename onto a
    /// name the pack already has is skipped rather than turned into a merge.
    pub renamed_tags: Vec<(String, String)>,
    /// Tags the edit put on or took off individual files, as `[media id, tag, added]`.
    ///
    /// The front end keeps the media grid as a client-side list, so it needs the delta to stay in
    /// step. Reported rather than applied optimistically because which tags a membership toggle
    /// comes to is worked out here — an author tag that has to be rescued into a fresh one is not
    /// something the caller could have known — and because an edit that fails must leave the grid
    /// showing what is really stored.
    pub media_tags: Vec<(u64, String, bool)>,
}

/// What preparing an action worked out, before any of it is written.
///
/// One value from one read of the pre-edit pack, so the three halves cannot disagree: the tags the
/// action edits, the media it lets go of, and whatever the row write needs to know are all facts
/// about the same moment. A stage's scenery and the name of the tag it owns are the same question
/// asked twice, and asking them separately is how the two come to describe different packs.
pub struct Prepared<P> {
    /// Whatever the row write needs from the preparation, and `()` where it needs nothing.
    ///
    /// This is what a plan travels in. Restricting a stage names its new tag once — the tag phase
    /// creates it and the row phase selects by it — and naming it twice would not give the same
    /// answer, because the first pass has already taken the name.
    pub value: P,
    /// Tag edits belonging to the same action, run in the same transaction.
    ///
    /// So that renaming a stage and renaming the tag it owns cannot come apart under undo. See
    /// [`TagAction`] for why they are ordered by phase rather than by position.
    pub tag_actions: Vec<TagAction>,
    /// Media this action *deliberately* lets go of — a stage's wallpaper when the stage itself is
    /// going. Each is dropped if it was only ever that slot's scenery.
    ///
    /// Deliberate rather than inferred, because the two are not the same thing and the difference
    /// is destructive: switching the timeline off drops every stage on purpose *without* retiring
    /// their wallpapers. See `design/behaviour-storage.md`, "Invariants to preserve".
    pub retiring: Vec<u64>,
}

impl<P: Default> Default for Prepared<P> {
    fn default() -> Self {
        Self {
            value: P::default(),
            tag_actions: Vec::new(),
            retiring: Vec::new(),
        }
    }
}

/// One author action, as [`MediaPack::behaviour_edit`] takes it.
///
/// Two closures rather than one, because an action happens in two phases and they cannot be
/// interleaved: tag work runs before the document write and retirement after it (see
/// [`MediaPack::behaviour_edit`]). Splitting them this way is what lets a decision be made *once*
/// and used by both — `prepare` returns it in [`Prepared::value`] and `apply` receives it — with
/// ordinary ownership rather than a cell the two closures share and a runtime check that the first
/// one ran.
pub struct BehaviourAction<P> {
    /// The author's word for what they did — it becomes the undo entry.
    pub label: String,
    /// Works out what the action comes to, from the pack as it stands before anything is written.
    ///
    /// Inside the transaction, because that is the only place the answer holds still. The front end
    /// computing it means sending a decision made against whatever it last fetched: a stage whose
    /// wallpaper changed on another surface retires the file it *used* to have, and the one it
    /// actually has stays behind with nothing pointing at it.
    prepare: Prepare<P>,
    /// Writes the rows. Whether that came to anything is the changeset's answer to give, not
    /// this closure's -- see [`MediaPack::behaviour_edit`].
    apply: Apply<P>,
}

type Prepare<P> = Box<dyn FnOnce(&rusqlite::Transaction<'_>) -> Result<Prepared<P>> + Send>;
type Apply<P> = Box<dyn FnOnce(&rusqlite::Transaction<'_>, P) -> Result<()> + Send>;

impl BehaviourAction<()> {
    /// An action that only writes behaviour rows — no tags, nothing retired. The common case, and
    /// what every per-field setter is.
    pub fn new<F>(label: impl Into<String>, edit: F) -> Self
    where
        F: FnOnce(&rusqlite::Transaction<'_>) -> Result<()> + Send + 'static,
    {
        Self {
            label: label.into(),
            prepare: Box::new(|_| Ok(Prepared::default())),
            apply: Box::new(move |tx, ()| edit(tx)),
        }
    }
}

impl<P: Send + 'static> BehaviourAction<P> {
    /// An action that works out what it is doing first, and then does it.
    ///
    /// For the edits whose tag work and row work answer to one decision, and for any that let go of
    /// media: `prepare` reads the pack as it stands, and what it returns is what the rest of the
    /// action runs on.
    pub fn planned<R, A>(label: impl Into<String>, prepare: R, apply: A) -> Self
    where
        R: FnOnce(&rusqlite::Transaction<'_>) -> Result<Prepared<P>> + Send + 'static,
        A: FnOnce(&rusqlite::Transaction<'_>, P) -> Result<()> + Send + 'static,
    {
        Self {
            label: label.into(),
            prepare: Box::new(prepare),
            apply: Box::new(apply),
        }
    }
}

/// A tag edit that belongs to the same author action as a behaviour patch.
///
/// The tag half of `retiring`, and there for the same reason: renaming a stage renames the tag it
/// owns, and dropping a stage retires it, so the two halves have to be one transaction or undo
/// would leave a stage renamed and its tag not (or the reverse). See
/// `behaviour-design/default-mode-v2.md`, "Stage tags".
///
/// Ordering is by *phase*, not by position in the list, because the two groups ask their questions
/// of different documents: [`TagAction::Apply`], [`TagAction::Remove`] and [`TagAction::Rename`]
/// run before the patch is written, so media membership and the stage association change in one
/// transaction (and a rename afterwards would be undone on the spot, since writing a tag list
/// re-creates any name it does not find). Retirement and deletion run after it, because "does
/// anything still claim this tag?" is a question about the document the edit produced.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TagAction {
    /// Puts `tag` on media, creating the tag if the pack does not have it.
    ///
    /// `media` of `None` means every file in the pack -- the seeding rule, which keeps a stage
    /// showing what it showed a moment before its tags were switched on. A list rather than ids for
    /// that case would mean shipping every id in the pack across the IPC boundary to describe one
    /// checkbox.
    Apply {
        tag: String,
        media: Option<Vec<u64>>,
    },
    /// Removes `tag` from the named media.
    ///
    /// This is part of a behaviour edit (rather than the ordinary tag command) when leaving one
    /// stage first has to give neighbouring stages replacement tags. Keeping the additions, the
    /// stage patch and the removal in one transaction makes the whole toggle one undo entry.
    Remove { tag: String, media: Vec<u64> },
    /// Renames `from` to `to`, and does nothing at all if the pack already has a tag called `to`.
    ///
    /// Skipped rather than refused: this rides along with a stage rename, and failing the whole
    /// edit would mean the author's stage cannot be renamed because a *tag* name collides. The
    /// stage keeps the tag it had, under the name it had, which is the honest outcome.
    Rename { from: String, to: String },
    /// Deletes `tag` if nothing claims it: no media carries it, and no stage or content entry
    /// or content group names it in the patched document. Otherwise leaves it entirely alone.
    ///
    /// The condition is re-checked here rather than trusted from the front end, because the front
    /// end asked it of the document *before* the edit.
    RetireIfUnclaimed { tag: String },
    /// Deletes `tag` outright, associations and all -- the author having been told what it is on
    /// and having asked for it anyway.
    Delete { tag: String },
}

#[derive(Serialize, Clone, Debug)]
pub struct TagSummary {
    pub name: String,
    pub media_count: u64,
}

/// One tag, with everything the Tags tab shows about it.
///
/// `content_uses` and `experience_uses` are separate because they answer different halves of "what
/// breaks if I delete this?" — captions and groups on one side, which stages select which media on
/// the other.
#[derive(Serialize, Clone, Debug)]
pub struct TagRow {
    pub name: String,
    pub media_count: u64,
    pub content_uses: u64,
    pub experience_uses: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct ArtistSummary {
    pub name: String,
    pub media_count: u64,
}

enum AddFileResult {
    Inserted(u64),
    Restored(u64),
    Duplicate(u64),
}

/// What adding a file actually did.
///
/// A bulk import treats `Duplicate` as a skip, but the media slots need the file it collided
/// with: "put this image in the wallpaper slot" is answered just as well by a copy the pack
/// already has as by a fresh import, and importing it twice would be the wrong answer.
pub enum AddOutcome {
    Added(MediaFile),
    /// The pack already held these bytes, as this file.
    Duplicate(MediaFile),
}

/// One file joining a media slot.
///
/// Carries `new_to_pack` because that is the whole of what decides `__lewdware-non-popup`, and it
/// is not a fact the transaction can recover for itself: a file imported a second ago and one the
/// author imported last week look identical in the database.
#[derive(Debug, Clone, Copy)]
pub struct MediaAddition {
    pub id: u64,
    /// Whether this operation is what brought the file into the pack.
    ///
    /// Only then is the file marked as scenery. A file the pack already held is ordinary media the
    /// author put there on purpose: marking it would take it out of the media grid (which lists
    /// only popup media) and, worse, hand it to the scenery lifecycle -- emptying the slot
    /// deletes whatever is still marked, so a wallpaper picked from a file already in the
    /// pack would take that file with it. See `clear_media_slot`.
    pub new_to_pack: bool,
}

impl From<&AddOutcome> for MediaAddition {
    fn from(outcome: &AddOutcome) -> Self {
        Self {
            id: outcome.file().id,
            new_to_pack: matches!(outcome, AddOutcome::Added(_)),
        }
    }
}

impl AddOutcome {
    pub fn file(&self) -> &MediaFile {
        match self {
            Self::Added(file) | Self::Duplicate(file) => file,
        }
    }

    pub fn into_added(self) -> Option<MediaFile> {
        match self {
            Self::Added(file) => Some(file),
            Self::Duplicate(_) => None,
        }
    }
}

struct Lock {
    file: Option<fs::File>,
    path: PathBuf,
}

impl Lock {
    fn new(path: PathBuf) -> Result<Self> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.try_lock()?;
        Ok(Self {
            file: Some(file),
            path,
        })
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            if let Err(err) = file.unlock() {
                tracing::error!("{err}");
            }
            drop(file);
        }
        if let Err(err) = fs::remove_file(&self.path) {
            if err.kind() != io::ErrorKind::NotFound {
                tracing::error!("{err}");
            }
        }
    }
}

pub struct MediaPack {
    path: Option<PathBuf>,
    data_dir: PathBuf,
    saving: Arc<RwLock<()>>,
    archive_io: Arc<RwLock<()>>,
    save_serial: Arc<AsyncMutex<()>>,
    /// Held (shared) while a save reads loose files, and exclusively by the collector that
    /// deletes them, so a save never loses a file it's copying.
    loose_files: Arc<RwLock<()>>,
    /// Makes "saved" and "unsaved" (the flag, `revision` and the `UNSAVED` marker) change as
    /// one, so a save marking the pack saved and an edit marking it unsaved can't interleave.
    saved_state: std::sync::Mutex<()>,
    garbage_collection: GarbageCollector,
    header: StdRwLock<Header>,
    dir: PathBuf,
    metadata: StdRwLock<Metadata>,
    db_pool: Pool<SqliteConnectionManager>,
    db_path: PathBuf,
    saved: AtomicBool,
    revision: AtomicU64,
    closing: AtomicBool,
    /// Bumped to cancel a running compaction: by a save (which shouldn't wait for one), and by
    /// [`cancel_compaction`](Self::cancel_compaction). A compaction stops once it sees this move.
    compaction_epoch: Arc<AtomicU64>,
    /// A compaction renamed its file over the pack but the working copy couldn't take in the new
    /// offsets. Saves and compactions refuse until the pack is reopened.
    stale_offsets: AtomicBool,
    /// What's committed and what's been cleared, for clearing garbage (`garbage.rs`).
    garbage: std::sync::Mutex<garbage::GarbageState>,
    working_copy: Arc<WorkingCopy>,
    /// Opening found a draft made against a version of the pack that no longer exists, and
    /// discarded it.
    discarded_stale_draft: bool,
}

pub struct MediaPackView {
    path: Option<PathBuf>,
    archive_io: Arc<RwLock<()>>,
    dir: PathBuf,
    db_pool: Pool<SqliteConnectionManager>,
}

#[derive(Clone)]
enum MetadataEdit {
    Name(String),
    Creator(Option<String>),
    Description(Option<String>),
    Version(Option<String>),
    RecommendedMode(Option<shared::pack::RecommendedMode>),
}

impl MetadataEdit {
    fn write(&self, connection: &rusqlite::Connection) -> Result<bool> {
        let changed = match self {
            Self::Name(value) => connection.execute(
                "UPDATE pack_metadata SET name = ? WHERE singleton = 1 AND name IS NOT ?",
                params![value, value],
            )?,
            Self::Creator(value) => connection.execute(
                "UPDATE pack_metadata SET creator = ? WHERE singleton = 1 AND creator IS NOT ?",
                params![value, value],
            )?,
            Self::Description(value) => connection.execute(
                "UPDATE pack_metadata SET description = ?
                     WHERE singleton = 1 AND description IS NOT ?",
                params![value, value],
            )?,
            Self::Version(value) => connection.execute(
                "UPDATE pack_metadata SET version = ? WHERE singleton = 1 AND version IS NOT ?",
                params![value, value],
            )?,
            Self::RecommendedMode(value) => {
                let (kind, id) = match value {
                    None => (None, None),
                    Some(shared::pack::RecommendedMode::Sandbox) => (Some("sandbox"), None),
                    Some(shared::pack::RecommendedMode::Experience) => (Some("experience"), None),
                    Some(shared::pack::RecommendedMode::Pack { id }) => (Some("pack"), Some(*id)),
                };
                connection.execute(
                    "UPDATE pack_metadata
                     SET recommended_mode_kind = ?, recommended_mode_id = ?
                     WHERE singleton = 1
                       AND (recommended_mode_kind IS NOT ? OR recommended_mode_id IS NOT ?)",
                    params![kind, id, kind, id],
                )?
            }
        };
        Ok(changed != 0)
    }

    fn update_cached(self, metadata: &mut Metadata) {
        match self {
            Self::Name(value) => metadata.name = value,
            Self::Creator(value) => metadata.creator = value,
            Self::Description(value) => metadata.description = value,
            Self::Version(value) => metadata.version = value,
            Self::RecommendedMode(value) => metadata.recommended_mode = value,
        }
    }
}

enum GarbageCollectorCommand {
    Collect,
    CollectAndWait(oneshot::Sender<Result<()>>),
    Shutdown(oneshot::Sender<()>),
}

struct GarbageCollector {
    sender: mpsc::Sender<GarbageCollectorCommand>,
    handle: AsyncMutex<Option<JoinHandle<()>>>,
    _pool: Arc<Pool<SqliteConnectionManager>>,
}

impl GarbageCollector {
    fn start(
        pool: Pool<SqliteConnectionManager>,
        media_dir: PathBuf,
        loose_files: Arc<RwLock<()>>,
    ) -> Self {
        let (sender, mut receiver) = mpsc::channel(1);
        // An idle task must not keep database handles (and the working-copy lock)
        // alive until the runtime gets around to processing its cancellation.
        let pool = Arc::new(pool);
        let weak_pool = Arc::downgrade(&pool);
        let handle = tokio::spawn(async move {
            while let Some(command) = receiver.recv().await {
                let Some(pool) = weak_pool.upgrade() else {
                    break;
                };
                // A save copying loose files into the pack holds this until it's done with them.
                let _loose_files = match command {
                    GarbageCollectorCommand::Shutdown(_) => None,
                    _ => Some(loose_files.write().await),
                };
                match command {
                    GarbageCollectorCommand::Collect => {
                        if let Err(error) =
                            process_pending_file_deletions(pool.as_ref().clone(), media_dir.clone())
                                .await
                        {
                            tracing::error!("loose-media garbage collection failed: {error}");
                        }
                    }
                    GarbageCollectorCommand::CollectAndWait(reply) => {
                        let result = process_pending_file_deletions(
                            pool.as_ref().clone(),
                            media_dir.clone(),
                        )
                        .await;
                        let _ = reply.send(result);
                    }
                    GarbageCollectorCommand::Shutdown(reply) => {
                        let _ = reply.send(());
                        break;
                    }
                }
            }
        });
        Self {
            sender,
            handle: AsyncMutex::new(Some(handle)),
            _pool: pool,
        }
    }

    fn wake(&self) {
        match self.sender.try_send(GarbageCollectorCommand::Collect) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => {
                tracing::debug!("garbage collector is already shut down");
            }
        }
    }

    async fn collect(&self) -> Result<()> {
        let (reply, response) = oneshot::channel();
        self.sender
            .send(GarbageCollectorCommand::CollectAndWait(reply))
            .await
            .map_err(|_| anyhow!("garbage collector is shut down"))?;
        response
            .await
            .map_err(|_| anyhow!("garbage collector stopped without replying"))?
    }

    async fn shutdown(&self) {
        let (reply, response) = oneshot::channel();
        if self
            .sender
            .send(GarbageCollectorCommand::Shutdown(reply))
            .await
            .is_ok()
        {
            let _ = response.await;
        }
        if let Some(handle) = self.handle.lock().await.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for GarbageCollector {
    fn drop(&mut self) {
        if let Ok(mut handle) = self.handle.try_lock() {
            if let Some(handle) = handle.take() {
                handle.abort();
            }
        }
    }
}

fn log_save_phase(phase: &'static str, started: Instant) {
    tracing::info!(
        phase,
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        "save phase completed"
    );
}

#[derive(Debug)]
pub struct MediaData {
    pub id: i64,
    pub offset: u64,
    pub length: u64,
}

#[derive(Debug)]
struct CopyRun {
    source_offset: u64,
    dest_offset: u64,
    length: u64,
    media_ids: Vec<i64>,
}

/// A newly-staged file (still a loose file under `dir/media/`) that needs
/// appending into the pack file at `dest_offset`. `expected_length` comes from
/// the DB (recorded when the file was staged) and is used to size the file
/// upfront via `set_len`, bounding this job's copy so it can never overrun into
/// a neighboring job's region even if the on-disk file were somehow larger.
#[derive(Debug)]
struct NewFileJob {
    id: i64,
    full_path: PathBuf,
    dest_offset: u64,
    expected_length: u64,
}

pub enum FileData {
    Path(PathBuf),
    Data(Vec<u8>),
}

/// A byte range of one media file, opened and positioned but not yet read -- the body of a
/// preview response, handed over as a stream rather than a buffer.
///
/// Buffering was the old shape, and it forced a cap on how much of a file one response could
/// carry (memory), which in turn made every response to an open-ended request a short one. Media
/// clients do not treat a short response as an invitation to ask for the rest: GStreamer -- what
/// WebKitGTK plays `<video>` through -- issues a range-less GET, reads the body to its end, and
/// stops there. A capped response therefore *was* the whole video as far as the player was
/// concerned: it would show the full duration (`+faststart` puts the header first) and stop dead
/// part-way through. Streaming lets a response be as long as the range asked for while the memory
/// it costs stays one chunk.
#[allow(clippy::len_without_is_empty)] // A stream over a requested range, never empty.
pub struct FileRangeStream {
    file: File,
    pub start: u64,
    pub end: u64,
    pub total_size: u64,
    /// The media's content hash, hex-encoded, for the response's `ETag`.
    ///
    /// A client that has part of a resource and asks for the rest needs a validator to know the
    /// partial response belongs to the same entity it already holds (RFC 9110 §8.8). Without one,
    /// a range response is unverifiable -- and this server hands out exactly that pattern: a full
    /// `200` for the first read, then `206`s as the player seeks around.
    pub entity_tag: String,
}

impl FileRangeStream {
    /// Hands a positioned range to a native decoder. The open file pins the archive generation
    /// across ordinary save/rename, and the caller must bound positional reads to this length.
    pub async fn into_file_range(mut self) -> io::Result<(fs::File, u64, u64)> {
        let length = self.len();
        let offset = self.file.stream_position().await?;
        Ok((self.file.into_std().await, offset, length))
    }

    pub fn len(&self) -> u64 {
        self.end - self.start
    }

    /// The range's bytes, read a chunk at a time.
    ///
    /// The file is already positioned at `start` and is read from that point regardless of what
    /// happens to the pack file underneath: a save only appends, and a compaction renames a new
    /// file over the old one, which leaves this handle reading the file the response began with --
    /// self-consistent, and no reason to make either wait for a video someone is still watching.
    /// The one exception is deleted media cleared after a save, which reads back as zeros; nothing
    /// previews media that's been deleted.
    pub fn into_stream(self) -> impl futures::Stream<Item = io::Result<Vec<u8>>> + Send {
        const CHUNK: u64 = 256 * 1024;
        let length = self.len();
        futures::stream::try_unfold((self.file, length), |(mut file, remaining)| async move {
            if remaining == 0 {
                return Ok(None);
            }
            let mut buffer = vec![0u8; remaining.min(CHUNK) as usize];
            let read = file.read(&mut buffer).await?;
            if read == 0 {
                // Short of the length the range promised -- the file was replaced under us.
                // Ending here beats spinning on a reader that will never produce again.
                return Ok(None);
            }
            buffer.truncate(read);
            Ok(Some((buffer, (file, remaining - read as u64))))
        })
    }
}

pub struct Range {
    pub start: Option<u64>,
    pub end: Option<u64>,
}

#[derive(Debug)]
pub struct InvalidRange;

impl std::fmt::Display for InvalidRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Invalid range")
    }
}

impl std::error::Error for InvalidRange {}

fn remove_dir_if_exists(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn draft_lock_path(data_dir: &Path, id: Uuid) -> PathBuf {
    data_dir
        .join("Lewdware Pack Editor")
        .join(format!("{id}.lock"))
}

impl MediaPack {
    pub fn remove_recoverable_draft(data_dir: &Path, id: Uuid) -> Result<()> {
        let dir = data_dir.join("Lewdware Pack Editor").join(id.to_string());
        if !dir.exists() {
            return Ok(());
        }
        let _lock = Lock::new(draft_lock_path(data_dir, id))?;
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub async fn new_unsaved(data_dir: &Path, name: &str) -> Result<Self> {
        let header = Header::new();
        let metadata = Metadata {
            name: name.to_string(),
            ..Metadata::default()
        };
        Self::initialize(None, data_dir, header, metadata, None).await
    }

    pub async fn recover_unsaved(data_dir: &Path, id: Uuid) -> Result<Self> {
        let dir = data_dir.join("Lewdware Pack Editor").join(id.to_string());
        if !dir.join("UNSAVED").is_file() {
            bail!("draft no longer exists");
        }
        let lock = Lock::new(draft_lock_path(data_dir, id))?;
        let db_path = dir.join("index.db");
        if !db_path.is_file() {
            bail!("draft database is missing");
        }
        let working_copy = Arc::new(WorkingCopy::new(dir.clone(), Some(lock)));
        let manager = sqlite_connection_manager(&db_path).with_working_copy(working_copy.clone());
        let db_pool = Pool::builder().build(manager)?;
        let loose_files = Arc::new(RwLock::new(()));
        let pool = db_pool.clone();
        let metadata = spawn_blocking(move || -> Result<_> {
            let conn = pool.get()?;
            conn.pragma_update(None, "journal_mode", "WAL")?;
            editor_db::initialize(&conn)?;
            Ok(Metadata::read(&conn)?)
        })
        .await??;
        let mut header = Header::new();
        header.id = id;
        let pack = Self {
            path: None,
            data_dir: data_dir.to_path_buf(),
            saving: Arc::new(RwLock::new(())),
            archive_io: Arc::new(RwLock::new(())),
            save_serial: Arc::new(AsyncMutex::new(())),
            loose_files: loose_files.clone(),
            saved_state: std::sync::Mutex::new(()),
            garbage_collection: GarbageCollector::start(
                db_pool.clone(),
                dir.join("media"),
                loose_files,
            ),
            header: StdRwLock::new(header),
            dir,
            metadata: StdRwLock::new(metadata),
            db_pool,
            db_path,
            saved: AtomicBool::new(false),
            revision: AtomicU64::new(0),
            closing: AtomicBool::new(false),
            compaction_epoch: Arc::new(AtomicU64::new(0)),
            stale_offsets: AtomicBool::new(false),
            garbage: std::sync::Mutex::new(garbage::GarbageState {
                committed: Some(garbage::RangeSet::default()),
                ..Default::default()
            }),
            working_copy,
            discarded_stale_draft: false,
        };
        pack.sweep_loose_files().await?;
        Ok(pack)
    }

    pub async fn new(path: PathBuf, data_dir: &Path, name: &str) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .await?;

        let lock_path = path.with_added_extension("lock");
        let lock = Lock::new(lock_path)?;
        let header = Header::new();

        file.write_all(&header.to_buf()).await?;

        let metadata = Metadata {
            name: name.to_string(),
            ..Metadata::default()
        };

        Self::initialize(Some(path), data_dir, header, metadata, Some(lock)).await
    }

    async fn initialize(
        path: Option<PathBuf>,
        data_dir: &Path,
        header: Header,
        metadata: Metadata,
        lock: Option<Lock>,
    ) -> Result<Self> {
        let dir = match &path {
            Some(path) => {
                // The file was just created, so a working copy at its path is from whatever was
                // there before.
                let dir = working_copy::saved_dir(data_dir, path);
                remove_dir_if_exists(&dir)?;
                dir
            }
            None => working_copy::editor_dir(data_dir).join(header.id.to_string()),
        };

        create_dir_all(&dir)?;
        create_dir_all(dir.join("media"))?;
        // Saved packs are protected by their adjacent pack-file lock. Drafts have no pack
        // path, so use a sibling lock keyed by their working directory identity.
        let lock = match lock {
            Some(lock) => Some(lock),
            None => Some(Lock::new(draft_lock_path(data_dir, header.id))?),
        };

        let db_path = dir.join("index.db");
        let working_copy = Arc::new(WorkingCopy::new(dir.clone(), lock));
        let manager = sqlite_connection_manager(&db_path).with_working_copy(working_copy.clone());
        let db_pool = Pool::builder().build(manager)?;
        let loose_files = Arc::new(RwLock::new(()));

        let pool = db_pool.clone();
        let metadata_for_db = metadata.clone();
        let (id, pack_path) = (header.id, path.clone());
        let base = Commit {
            seq: header.seq,
            generation: None,
        };
        spawn_blocking(move || -> Result<_> {
            let conn = pool.get()?;
            conn.pragma_update(None, "journal_mode", "WAL")?;
            editor_db::initialize_empty(&conn, &metadata_for_db)?;
            working_copy::record_base(&conn, id, pack_path.as_deref(), &base)
        })
        .await??;

        File::create(dir.join("UNSAVED")).await?;

        let pack = Self {
            path,
            data_dir: data_dir.to_path_buf(),
            saving: Arc::new(RwLock::new(())),
            archive_io: Arc::new(RwLock::new(())),
            save_serial: Arc::new(AsyncMutex::new(())),
            loose_files: loose_files.clone(),
            saved_state: std::sync::Mutex::new(()),
            garbage_collection: GarbageCollector::start(
                db_pool.clone(),
                dir.join("media"),
                loose_files,
            ),
            header: StdRwLock::new(header),
            dir,
            metadata: StdRwLock::new(metadata),
            db_pool,
            saved: AtomicBool::new(false),
            revision: AtomicU64::new(0),
            closing: AtomicBool::new(false),
            compaction_epoch: Arc::new(AtomicU64::new(0)),
            stale_offsets: AtomicBool::new(false),
            garbage: std::sync::Mutex::new(garbage::GarbageState {
                committed: Some(garbage::RangeSet::default()),
                ..Default::default()
            }),
            working_copy,
            db_path,
            discarded_stale_draft: false,
        };
        pack.sweep_loose_files().await?;
        Ok(pack)
    }

    pub async fn open(path: PathBuf, data_dir: &Path) -> Result<Self> {
        Self::open_internal(path, data_dir, false).await
    }

    /// Opens the pack at `path` for editing, with the working copy keyed by that path
    /// (`design/pack-storage.md`, "Working copy: keyed by path, pinned to a `seq`").
    ///
    /// A draft left there is kept only if it's still a draft of the pack on disk (see
    /// [`Record::is_draft_of`](working_copy::Record::is_draft_of)); otherwise it's discarded, and
    /// [`discarded_stale_draft`](Self::discarded_stale_draft) says so. With no working copy at
    /// `path`, a draft of the same pack whose recorded path is gone (the pack moved) is adopted.
    ///
    /// `fresh`: the pack was just written ("Save as"), so a working copy at its path is from what
    /// was there before, and is dropped without a look.
    async fn open_internal(path: PathBuf, data_dir: &Path, fresh: bool) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .await?;

        let lock_path = path.with_added_extension("lock");
        let lock = Lock::new(lock_path)?;

        // Under the lock, so this is the one writer: `open_for_writing` may repair a torn header.
        let mut file = file.into_std().await;
        let opened = spawn_blocking(move || shared::pack::open_for_writing(&mut file)).await??;
        let repaired = opened.repaired;
        if repaired {
            tracing::warn!(
                "{}: the header was damaged and has been rebuilt from the index trailer",
                path.display()
            );
        }
        let header = opened.header;
        remove_abandoned_rewrites(&path);

        // The committed index goes to a scratch folder first: which working copy applies depends
        // on the generation it carries.
        let editor_dir = working_copy::editor_dir(data_dir);
        create_dir_all(&editor_dir)?;
        let staging = tempfile::Builder::new()
            .prefix(".open-")
            .tempdir_in(&editor_dir)?;
        let runtime_path = staging.path().join("saved-index.db");
        let never_saved = matches!(opened.index, Err(ReadError::NeverSaved));
        let (db_data, index_damaged) = match opened.index {
            Ok(index) => (Some(index), false),
            Err(ReadError::NeverSaved) => (None, false),
            Err(ReadError::DamagedIndex) => (None, true),
            Err(error) => return Err(error.into()),
        };
        let generation = match &db_data {
            Some(db_data) => {
                tokio::fs::write(&runtime_path, db_data).await?;
                let runtime = runtime_path.clone();
                spawn_blocking(move || editor_db::runtime_generation(&runtime)).await??
            }
            None => None,
        };
        let on_disk = Commit {
            seq: header.seq,
            generation,
        };

        let dir = working_copy::saved_dir(data_dir, &path);
        if fresh {
            remove_dir_if_exists(&dir)?;
        } else if !dir.join("UNSAVED").is_file() {
            if let Some((moved, _old_lock)) =
                working_copy::find_moved(data_dir, header.id, &on_disk, &dir)
            {
                tracing::info!(
                    "{}: picking up the draft left when the pack was at another path",
                    path.display()
                );
                remove_dir_if_exists(&dir)?;
                fs::rename(&moved, &dir)?;
            }
        }
        let mut discarded_stale_draft = false;
        if dir.join("UNSAVED").is_file() && dir.join("index.db").is_file() {
            let current = working_copy::Record::read_dir(&dir)
                .is_some_and(|record| record.is_draft_of(header.id, &on_disk));
            if !current {
                // Made against a version of the pack that no longer exists: applying it would
                // apply old edits over someone else's newer ones.
                tracing::warn!(
                    "{}: discarding unsaved changes made to an earlier version of the pack",
                    path.display()
                );
                remove_dir_if_exists(&dir)?;
                discarded_stale_draft = true;
            }
        }

        create_dir_all(&dir)?;
        create_dir_all(dir.join("media"))?;

        let db_path = dir.join("index.db");
        let has_unsaved = fs::exists(dir.join("UNSAVED"))? && fs::exists(&db_path)?;
        let has_working_db = has_unsaved;
        if index_damaged && !has_unsaved {
            return Err(ReadError::DamagedIndex.into());
        }
        if index_damaged {
            // Saves never write over a committed index, so this is damage from outside the
            // editor. With a draft pending, the UNSAVED database still says what the pack holds
            // and where, so recover from it rather than refuse the pack.
            tracing::warn!(
                "could not read the saved pack index; recovering from the working database"
            );
        }
        let has_archive_db = db_data.is_some();

        if !has_working_db {
            // The working database uses WAL. Never place a freshly extracted main
            // database beside sidecars belonging to the previous working copy:
            // SQLite could otherwise replay stale pages into the extracted index.
            remove_sqlite_sidecars(&db_path)?;
            let _ = fs::remove_file(&db_path);
        }

        let working_copy = Arc::new(WorkingCopy::new(dir.clone(), Some(lock)));
        let manager = sqlite_connection_manager(&db_path).with_working_copy(working_copy.clone());
        // Sized to comfortably cover the parallel-copy worker count in write_files,
        // so workers grabbing a connection to record their offset never queue on
        // the pool itself (they may still briefly serialize on SQLite's own write
        // lock, which rusqlite's default 5s busy_timeout already handles).
        let pool_size = available_parallelism().map(|n| n.get() as u32).unwrap_or(4);
        let db_pool = Pool::builder().max_size(pool_size).build(manager)?;
        let loose_files = Arc::new(RwLock::new(()));

        let pool = db_pool.clone();
        let runtime = has_archive_db.then_some(runtime_path.clone());
        let (id, pack_path) = (header.id, path.clone());
        let (metadata, committed) = spawn_blocking(move || -> Result<_> {
            // What the committed index references, for clearing garbage. Unknown when the index
            // was damaged, which keeps clearing off until the next commit.
            let committed = match &runtime {
                Some(runtime) => Some(garbage::index_file_media_ranges(runtime)?),
                None if never_saved => Some(garbage::RangeSet::default()),
                None => None,
            };
            let mut conn = pool.get()?;
            conn.pragma_update(None, "journal_mode", "WAL")?;
            if !has_working_db {
                let runtime = runtime
                    .as_ref()
                    .ok_or_else(|| anyhow!("pack has no index"))?;
                editor_db::import_runtime(&mut conn, runtime)?;
            } else {
                editor_db::initialize(&conn)?;
                // A save that stopped before its commit landed left offsets past the committed
                // end. Its files still have their loose copies.
                let record = working_copy::Record::read(&conn)?;
                if record
                    .pending
                    .as_ref()
                    .is_some_and(|pending| *pending != on_disk)
                {
                    working_copy::drop_uncommitted_offsets(&conn, &record)?;
                }
                if let Some(runtime) = &runtime {
                    if let Err(error) = editor_db::reconcile_archive(&mut conn, runtime) {
                        if has_unsaved && editor_db::is_corrupt_database_error(&error) {
                            tracing::warn!(
                                "saved pack index is corrupt after an interrupted in-place save; \
                                 recovering from the working database: {error}"
                            );
                        } else {
                            return Err(error);
                        }
                    }
                }
                editor_db::reset_session(&mut conn, has_unsaved)?;
            }
            working_copy::record_base(&conn, id, Some(&pack_path), &on_disk)?;
            Ok((Metadata::read(&conn)?, committed))
        })
        .await??;
        drop(staging);

        let pack = Self {
            path: Some(path),
            data_dir: data_dir.to_path_buf(),
            saving: Arc::new(RwLock::new(())),
            archive_io: Arc::new(RwLock::new(())),
            save_serial: Arc::new(AsyncMutex::new(())),
            loose_files: loose_files.clone(),
            saved_state: std::sync::Mutex::new(()),
            garbage_collection: GarbageCollector::start(
                db_pool.clone(),
                dir.join("media"),
                loose_files,
            ),
            header: StdRwLock::new(header),
            dir,
            metadata: StdRwLock::new(metadata),
            db_pool,
            saved: AtomicBool::new(!has_unsaved),
            revision: AtomicU64::new(0),
            closing: AtomicBool::new(false),
            compaction_epoch: Arc::new(AtomicU64::new(0)),
            stale_offsets: AtomicBool::new(false),
            garbage: std::sync::Mutex::new(garbage::GarbageState {
                committed,
                ..Default::default()
            }),
            working_copy,
            db_path,
            discarded_stale_draft,
        };
        if !fresh {
            pack.sweep_loose_files().await?;
        }
        pack.process_pending_file_deletions().await?;
        Ok(pack)
    }

    pub fn get_view(&self) -> Result<MediaPackView> {
        Ok(MediaPackView {
            path: self.path.clone(),
            archive_io: self.archive_io.clone(),
            dir: self.dir.clone(),
            db_pool: self.db_pool.clone(),
        })
    }

    pub fn name(&self) -> String {
        self.metadata.read().unwrap().name.clone()
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn id(&self) -> Uuid {
        self.header.read().unwrap().id
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether opening found unsaved changes made against a version of the pack that no longer
    /// exists (it was changed elsewhere since), and discarded them.
    pub fn discarded_stale_draft(&self) -> bool {
        self.discarded_stale_draft
    }

    /// Remove physical media files that have no durable loose-source row.
    async fn sweep_loose_files(&self) -> Result<()> {
        let pool = self.db_pool.clone();
        let referenced = spawn_blocking(move || -> Result<_> {
            let conn = pool.get()?;
            let mut stmt = conn.prepare("SELECT path FROM loose_media")?;
            let paths = stmt
                .query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?
                .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
            Ok(paths)
        })
        .await??;
        let media_dir = self.dir.join("media");
        spawn_blocking(move || -> Result<()> {
            for entry in fs::read_dir(&media_dir)? {
                let entry = entry?;
                let relative = PathBuf::from(entry.file_name());
                if entry.file_type()?.is_file() && !referenced.contains(&relative) {
                    fs::remove_file(entry.path())?;
                }
            }
            if let Some(pack_dir) = media_dir.parent() {
                for entry in fs::read_dir(pack_dir)? {
                    let entry = entry?;
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if entry.file_type()?.is_dir()
                        && (name.starts_with("pack-editor-upload-")
                            || name.starts_with("pack-editor-import-")
                            || name.starts_with("pack-editor-save-")
                            || name.starts_with("pack-editor-save-as-")
                            || name.starts_with("pack-editor-compact-")
                            || name.starts_with("pack-editor-restore-"))
                    {
                        fs::remove_dir_all(entry.path())?;
                    }
                }
            }
            Ok(())
        })
        .await??;
        if let Some(path) = &self.path {
            let parent = path.parent().unwrap_or_else(|| Path::new("."));
            let prefix = format!(".pack-editor-generation-{}-", self.id());
            for entry in fs::read_dir(parent)? {
                let entry = entry?;
                if entry.file_type()?.is_file()
                    && entry.file_name().to_string_lossy().starts_with(&prefix)
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    }

    async fn process_pending_file_deletions(&self) -> Result<()> {
        self.garbage_collection.collect().await
    }

    fn schedule_pending_file_deletions(&self) {
        self.garbage_collection.wake();
    }

    pub fn is_untitled(&self) -> bool {
        self.path.is_none()
    }

    /// Whether the working copy matches the pack file, without waiting for a save in progress.
    /// For rendering: a save that's running reports the state from before it.
    pub fn is_saved_now(&self) -> bool {
        self.saved.load(Ordering::Relaxed)
    }

    pub async fn is_saved(&self) -> bool {
        let _handle = self.saving.write().await;
        self.saved.load(Ordering::Relaxed)
    }

    /// Stops editing the pack: cancels an idle compaction, waits for a save in progress, drops
    /// history and clears the garbage that leaves. A [`compact`](Self::compact) with
    /// [`CompactWhen::Closing`] can follow.
    pub async fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        self.cancel_compaction();
        let _save = self.save_serial.lock().await;
        let _mutations = self.saving.write().await;
        // History goes with the editor (it's reset on the next open anyway), and so does the
        // deleted media only it kept: what that media held in the pack is garbage now.
        let pool = self.db_pool.clone();
        let dropped = spawn_blocking(move || -> Result<()> {
            let mut connection = pool.get()?;
            let tx = connection.transaction()?;
            editor_db::drop_history(&tx)?;
            tx.commit()?;
            Ok(())
        })
        .await
        .map_err(anyhow::Error::from)
        .and_then(|result| result);
        if let Err(error) = dropped {
            tracing::warn!("could not drop history on close: {error:#}");
        }
        if self.garbage.lock().unwrap().committed_this_session {
            self.clear_garbage().await;
        }
        self.garbage_collection.shutdown().await;
    }

    pub async fn close_and_discard(&self) {
        self.close().await;
        self.working_copy.delete.store(true, Ordering::SeqCst);
    }

    pub async fn mark_unsaved(&self) -> Result<()> {
        self.mark_unsaved_now()?;
        self.schedule_pending_file_deletions();
        Ok(())
    }

    fn mark_unsaved_now(&self) -> Result<()> {
        let _state = self.saved_state.lock().unwrap();
        self.revision.fetch_add(1, Ordering::SeqCst);
        if self.saved.load(Ordering::Relaxed) {
            fs::File::create(self.dir.join("UNSAVED"))?;
            self.saved.store(false, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn mark_saved(&self) -> Result<()> {
        self.mark_saved_now()
    }

    /// Removing one small marker file: quick enough to do inline, on any thread.
    fn mark_saved_now(&self) -> Result<()> {
        let _state = self.saved_state.lock().unwrap();
        self.mark_saved_locked()
    }

    /// Marks the pack saved if nothing has been edited since `revision`, and says whether it did.
    /// For a save, which commits the working copy as of `revision` without stopping edits.
    fn mark_saved_if_unchanged(&self, revision: u64) -> Result<bool> {
        let _state = self.saved_state.lock().unwrap();
        if self.revision.load(Ordering::SeqCst) != revision {
            return Ok(false);
        }
        self.mark_saved_locked()?;
        Ok(true)
    }

    fn mark_saved_locked(&self) -> Result<()> {
        if !self.saved.load(Ordering::Relaxed) {
            if let Err(err) = fs::remove_file(self.dir.join("UNSAVED")) {
                if err.kind() != io::ErrorKind::NotFound {
                    return Err(err.into());
                }
            }
            self.saved.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    // ── For `crate::session::Session`, which writes synchronously on a connection it holds ──

    /// A connection of the caller's own from the pool.
    pub fn connection(&self) -> Result<PooledConnection<SqliteConnectionManager>> {
        Ok(self.db_pool.get()?)
    }

    /// Permission to write, held for the length of one edit. Fails rather than waits while a save
    /// is running: a synchronous caller is on the UI thread, which must not block on a save.
    pub fn try_edit_guard(&self) -> Result<tokio::sync::OwnedRwLockReadGuard<()>> {
        self.saving
            .clone()
            .try_read_owned()
            .map_err(|_| anyhow!("The pack is being saved. Try again in a moment."))
    }

    /// After a recorded edit that changed something: the pack has unsaved work, and the edit may
    /// have released files for the garbage collector.
    pub fn note_edited(&self) -> Result<()> {
        self.mark_unsaved_now()?;
        self.schedule_pending_file_deletions();
        Ok(())
    }

    /// After an undo or redo: metadata may have moved with it, and the pack is saved exactly when
    /// history is back at the saved state.
    pub fn note_history_moved(
        &self,
        connection: &rusqlite::Connection,
        status: &history::Status,
    ) -> Result<()> {
        *self.metadata.write().unwrap() = Metadata::read(connection)?;
        if status.at_saved_state {
            self.mark_saved_now()
        } else {
            self.note_edited()
        }
    }

    async fn db_execute<T, F>(&self, mut f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnMut(PooledConnection<SqliteConnectionManager>) -> Result<T> + Send + 'static,
    {
        let pool = self.db_pool.clone();
        spawn_blocking(move || {
            let conn = pool.get()?;
            f(conn)
        })
        .await?
    }

    async fn open_read(&self) -> io::Result<File> {
        let path = self.path.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "pack has not been saved yet")
        })?;
        OpenOptions::new().read(true).open(path).await
    }

    pub fn metadata(&self) -> Metadata {
        self.metadata.read().unwrap().clone()
    }

    pub async fn set_metadata(&self, metadata: &Metadata) -> Result<()> {
        let _handle = self.saving.read().await;
        let metadata_for_db = metadata.clone();
        self.db_execute(move |connection| {
            history::record(&connection, "Edit pack metadata", 0, &[], |tx| {
                metadata_for_db.update(tx)?;
                Ok(())
            })
        })
        .await?;
        *self.metadata.write().unwrap() = metadata.clone();
        self.mark_unsaved().await
    }

    async fn edit_metadata(&self, edit: MetadataEdit, label: String) -> Result<()> {
        let _handle = self.saving.read().await;
        let db_edit = edit.clone();
        let changed = self
            .db_execute(move |connection| {
                history::record(&connection, &label, 0, &[], |tx| db_edit.write(tx))
            })
            .await?;
        edit.update_cached(&mut self.metadata.write().unwrap());
        if changed {
            self.mark_unsaved().await
        } else {
            Ok(())
        }
    }

    pub async fn set_metadata_name(&self, value: String, label: String) -> Result<()> {
        self.edit_metadata(MetadataEdit::Name(value), label).await
    }

    pub async fn set_metadata_creator(&self, value: Option<String>, label: String) -> Result<()> {
        self.edit_metadata(MetadataEdit::Creator(value), label)
            .await
    }

    pub async fn set_metadata_description(
        &self,
        value: Option<String>,
        label: String,
    ) -> Result<()> {
        self.edit_metadata(MetadataEdit::Description(value), label)
            .await
    }

    pub async fn set_metadata_version(&self, value: Option<String>, label: String) -> Result<()> {
        self.edit_metadata(MetadataEdit::Version(value), label)
            .await
    }

    pub async fn set_metadata_recommended_mode(
        &self,
        value: Option<shared::pack::RecommendedMode>,
        label: String,
    ) -> Result<()> {
        self.edit_metadata(MetadataEdit::RecommendedMode(value), label)
            .await
    }
}

impl Drop for MediaPack {
    fn drop(&mut self) {
        // The pool, background collector, views and checked-out connections can outlive
        // this value. WorkingCopy removes the directory after their SQLite handles close.
        if self.saved.load(Ordering::Relaxed) && !self.dir.join("UNSAVED").is_file() {
            self.working_copy.delete.store(true, Ordering::SeqCst);
        }
    }
}

/// Whether `err` (as returned by a query through `db_execute`, which wraps the
/// underlying `rusqlite::Error` in an `anyhow::Error`) is a `UNIQUE` constraint
/// violation on `media.{column}` specifically -- `media` has two unique columns
/// (`hash`, `file_name`), which need different handling (see `add_file`/`set_title`), so
/// the column has to be pulled out of SQLite's own failure message rather than just
/// checking for "some constraint or other failed".
fn violates_unique_constraint(err: &anyhow::Error, column: &str) -> bool {
    match err.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::ConstraintViolation,
                ..
            },
            Some(message),
        )) => message.contains(&format!("media.{column}")),
        _ => false,
    }
}

/// Refuses a tag in the reserved namespace on every command an *author* can reach.
///
/// Guarding the writes rather than the UI is what makes the namespace an invariant: the editor
/// applies these tags itself (through `add_tags`, which is deliberately not guarded -- it's how
/// media import and the media slots write the marker), and nothing else can. See `shared::tags`.
fn reject_managed_tag(tag: &str) -> Result<()> {
    if tags::is_managed(tag) {
        bail!("\"{tag}\" is reserved for Lewdware's own use. Pick a different name.");
    }
    Ok(())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .to_string()
}

fn remove_sqlite_sidecars(path: &Path) -> io::Result<()> {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        match fs::remove_file(PathBuf::from(sidecar)) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// The prefix of a rewrite's temporary file, next to the pack it replaces. Hidden, and named
/// after the pack so that one left behind by a crash is recognisable (and removable) as ours.
fn rewrite_prefix(pack: &Path) -> String {
    let name = pack
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!(".{name}.rewrite-")
}

/// The temporary file a rewrite writes the new pack into, beside `pack` so the final rename stays
/// on one filesystem.
fn rewrite_file(pack: &Path) -> Result<tempfile::NamedTempFile> {
    let parent = pack
        .parent()
        .ok_or_else(|| anyhow!("pack destination has no parent directory"))?;
    let file = tempfile::Builder::new()
        .prefix(&rewrite_prefix(pack))
        .tempfile_in(parent)?;
    file.as_file()
        .set_permissions(fs::metadata(pack)?.permissions())?;
    Ok(file)
}

/// Deletes rewrite files a crash left beside `pack`. Only called holding the pack's lock, so no
/// rewrite of this pack is running; a failure to delete one is logged and otherwise ignored.
fn remove_abandoned_rewrites(pack: &Path) {
    let prefix = rewrite_prefix(pack);
    let Some(Ok(entries)) = pack.parent().map(fs::read_dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            match fs::remove_file(entry.path()) {
                Ok(()) => {
                    tracing::info!("removed an abandoned rewrite: {}", entry.path().display())
                }
                Err(error) => tracing::warn!(
                    "could not remove an abandoned rewrite {}: {error}",
                    entry.path().display()
                ),
            }
        }
    }
}

/// Renames `file` over `target`, replacing it even while other processes have it open (a running
/// engine session, say), which keep reading the file they opened.
///
/// That's the default on Unix. On Windows, an ordinary rename (`MoveFileEx`, which `tempfile`'s
/// `persist` uses) fails with "Access is denied" while `target` has open handles. A POSIX-semantics
/// rename (Windows 10 1809 and later, on NTFS) doesn't, provided those handles allow
/// `FILE_SHARE_DELETE`, which Rust's `File::open` always does. Elsewhere, and if that fails, it's
/// the ordinary rename.
fn replace_file(file: tempfile::NamedTempFile, target: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let path = file.into_temp_path();
        match posix_rename(&path, target) {
            Ok(()) => {
                // Gone from its old name, so there's nothing left to delete.
                let _ = path.keep();
                return Ok(());
            }
            Err(error) => {
                tracing::debug!("POSIX-semantics rename failed, trying an ordinary one: {error}");
                return path.persist(target).map_err(|error| error.error);
            }
        }
    }
    #[cfg(not(windows))]
    {
        file.persist(target)
            .map(|_| ())
            .map_err(|error| error.error)
    }
}

#[cfg(windows)]
fn posix_rename(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            FileRenameInfoEx, SetFileInformationByHandle, DELETE, FILE_RENAME_INFO,
        },
    };
    const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x1;
    const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x2;
    // FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE
    const SHARE_ALL: u32 = 0x7;

    let source = fs::OpenOptions::new()
        .access_mode(DELETE.0)
        .share_mode(SHARE_ALL)
        .open(from)?;
    let name: Vec<u16> = std::path::absolute(to)?.as_os_str().encode_wide().collect();
    // FILE_RENAME_INFO ends in a one-element array that really holds the whole name.
    let size = std::mem::size_of::<FILE_RENAME_INFO>() + name.len() * 2;
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let info = buffer.as_mut_ptr() as *mut FILE_RENAME_INFO;
    unsafe {
        (*info).Anonymous.Flags =
            FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS;
        (*info).RootDirectory = HANDLE::default();
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            std::ptr::addr_of_mut!((*info).FileName) as *mut u16,
            name.len(),
        );
        SetFileInformationByHandle(
            HANDLE(source.as_raw_handle()),
            FileRenameInfoEx,
            info as *const _,
            size as u32,
        )
    }
    .map_err(|error| io::Error::from_raw_os_error(error.code().0 & 0xffff))
}

fn sync_parent_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        fs::File::open(path.parent().unwrap_or_else(|| Path::new(".")))?.sync_all()?;
    }
    // There is no directory handle to fsync off Unix, so the argument goes unread there.
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Produces the next name to try after `name` collided with an existing file: appends
/// " (1)" before the extension, or bumps an existing " (n)" suffix to " (n+1)" so repeated
/// collisions count up instead of piling up " (1) (1) (1)"-style.
fn next_candidate_name(name: &str) -> String {
    let (base, ext) = match name.rsplit_once('.') {
        Some((base, ext)) if !base.is_empty() => (base, Some(ext)),
        _ => (name, None),
    };

    let (stem, next_n) = match base.rfind(" (") {
        Some(open)
            if base.ends_with(')')
                && let Ok(n) = base[open + 2..base.len() - 1].parse::<u32>() =>
        {
            (&base[..open], n + 1)
        }
        _ => (base, 1),
    };

    match ext {
        Some(ext) => format!("{stem} ({next_n}).{ext}"),
        None => format!("{stem} ({next_n})"),
    }
}

/// Binds media ids for a `rarray(?)` subquery -- the only form of `IN (...)` that survives a set
/// larger than SQLite's variable limit (see `bulk_remove_and_restore_exceeds_sqlite_variable_limit`).
pub(crate) fn media_id_array(ids: &[u64]) -> Result<Array> {
    let values = ids
        .iter()
        .map(|&id| Ok(Value::Integer(i64::try_from(id)?)))
        .collect::<Result<Vec<_>>>()?;
    Ok(Rc::new(values))
}

fn sqlite_connection_manager(path: &Path) -> SqliteConnectionManager {
    SqliteConnectionManager::file(path).with_init(|conn| {
        array::load_module(conn)?;
        // `synchronous = NORMAL`: in WAL mode, commits stop waiting for fsync (2.5-5.5ms each on
        // a real disk, longer than the edit itself). The working copy can't be corrupted by
        // this, and an app crash loses nothing; an OS crash or power cut can lose the last
        // moments of edits. Saving writes the `.lwpack` through its own connections and is
        // unaffected.
        conn.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000; PRAGMA synchronous = NORMAL;",
        )
    })
}

#[cfg(test)]
mod tests;
