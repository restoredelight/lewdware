use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, Weak},
    thread::available_parallelism,
};

use anyhow::{anyhow, Context};
use async_lock::{RwLock, Semaphore};
use futures::channel::oneshot;
use futures::{stream, StreamExt};
use infer::MatcherType;
use serde::Serialize;
use shared::encode::{encode_file_cancellable, hash_file, HardwareEncoder};
use shared::sync::watch;
use tempfile::TempDir;
use uuid::Uuid;
use walkdir::WalkDir;

use shared::behaviour::MediaSlot;

use crate::events::ImportEvent;
use crate::pack::{AddOutcome, MediaFile, MediaPack};

#[derive(Clone, Debug, Serialize)]
pub struct UploadErrorPayload {
    pub path: String,
    pub file_name: String,
    pub error: String,
}

impl UploadErrorPayload {
    pub fn new(path: &Path, error: impl Into<String>) -> Self {
        let file_name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned();
        Self {
            path: path.to_string_lossy().into_owned(),
            file_name,
            error: error.into(),
        }
    }
}

#[derive(Debug)]
pub enum ProcessErrorKind {
    Skipped,
    Unrecognized,
    EncodeError(anyhow::Error),
    PackError(anyhow::Error),
    HashError(io::Error),
    Other(anyhow::Error),
}

impl std::fmt::Display for ProcessErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Skipped => write!(f, "Duplicate (skipped)"),
            Self::Unrecognized => write!(f, "Not a recognizable image/video/audio file"),
            Self::EncodeError(e) => write!(f, "Encode error: {e}"),
            Self::PackError(e) => write!(f, "Pack error: {e}"),
            Self::HashError(e) => write!(f, "Hash error: {e}"),
            Self::Other(e) => write!(f, "{e}"),
        }
    }
}

/// Resolves when the current import batch is cancelled; pends forever if it can't be.
pub async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|cancelled| *cancelled).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Wraps a handle to work running outside this future (a rayon encode, a blocking extract).
/// If the wrapping future is dropped before the work lands — the import was cancelled — await
/// the work in a detached task and delete its output file. An encode notices its receiver has
/// gone and stops its worker (`encode_file_cancellable`); other work runs to the end.
pub struct DiscardOnDrop<F: Future + Send + Unpin + 'static>
where
    F::Output: Send,
{
    work: Option<F>,
    output: PathBuf,
    staging: Option<Arc<TempDir>>,
}

impl<F: Future + Send + Unpin + 'static> DiscardOnDrop<F>
where
    F::Output: Send,
{
    pub fn new(work: F, output: PathBuf, staging: Arc<TempDir>) -> Self {
        Self {
            work: Some(work),
            output,
            staging: Some(staging),
        }
    }

    pub async fn finish(mut self) -> F::Output {
        let result = self.work.as_mut().expect("finish called once").await;
        self.work = None;
        result
    }
}

impl<F: Future + Send + Unpin + 'static> Drop for DiscardOnDrop<F>
where
    F::Output: Send,
{
    fn drop(&mut self) {
        if let Some(work) = self.work.take() {
            let output = std::mem::take(&mut self.output);
            let staging = self.staging.take();
            smol::spawn(async move {
                let _ = work.await;
                let _ = async_fs::remove_file(&output).await;
                drop(staging);
            })
            .detach();
        }
    }
}

static ENCODE_SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();

pub fn encode_semaphore() -> &'static Semaphore {
    ENCODE_SEMAPHORE.get_or_init(|| {
        let permits = available_parallelism()
            .map(|x| (x.get() / 4).max(2))
            .unwrap_or(2);
        Semaphore::new(permits)
    })
}

/// OS-generated cruft that can end up sitting next to real media (AppleDouble sidecar files and
/// the `__MACOSX/` mirror directory a zip built on macOS carries, Windows thumbnail/folder-view
/// caches) but isn't itself media -- excluded here so it never reaches ffprobe and shows up as a
/// spurious error.
pub fn is_junk_path(path: &Path) -> bool {
    let is_junk_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.starts_with("._") || n == ".DS_Store" || n == "Thumbs.db" || n == "desktop.ini")
        .unwrap_or(false);
    is_junk_name || path.components().any(|c| c.as_os_str() == "__MACOSX")
}

pub fn explore_folder(path: &Path) -> Vec<PathBuf> {
    WalkDir::new(path)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path().is_file()
                && !is_junk_path(e.path())
                && is_media_path(e.path()).unwrap_or(false)
        })
        .map(|e| e.path().to_path_buf())
        .collect()
}

pub fn is_media_path(path: &Path) -> anyhow::Result<bool> {
    let guess = mime_guess::from_path(path);
    if guess.iter().any(|m| {
        let t = m.type_();
        t == mime_guess::mime::IMAGE || t == mime_guess::mime::VIDEO || t == mime_guess::mime::AUDIO
    }) {
        return Ok(true);
    }
    if guess.first().is_some() {
        return Ok(false);
    }
    if let Some(g) = infer::get_from_path(path)? {
        let t = g.matcher_type();
        if t == MatcherType::Image || t == MatcherType::Audio || t == MatcherType::Video {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A batch's undo entry, in the pack the batch is writing to now. Saving to a new file hands
/// running imports over to the saved copy (`Imports::hold`), whose working copy starts afresh, so
/// the files after that go under an entry of their own there; the one in the old pack goes with
/// it. Only touched with the pack lock held, which orders the begins and the appends.
pub(crate) struct BatchHistory(std::sync::Mutex<Option<(Weak<MediaPack>, i64)>>);

impl BatchHistory {
    pub(crate) fn new() -> Self {
        Self(std::sync::Mutex::new(None))
    }

    fn current(&self, pack: &Arc<MediaPack>) -> Option<i64> {
        let entry = self.0.lock().unwrap();
        let (owner, id) = entry.as_ref()?;
        // Upgraded rather than compared by address: a pack dropped since could share one.
        owner
            .upgrade()
            .is_some_and(|owner| Arc::ptr_eq(&owner, pack))
            .then_some(*id)
    }

    /// The entry's id in `pack`, begun there if the batch has none in it yet.
    pub(crate) async fn id_in(&self, pack: &Arc<MediaPack>) -> anyhow::Result<i64> {
        if let Some(id) = self.current(pack) {
            return Ok(id);
        }
        let id = pack.begin_media_import().await?;
        *self.0.lock().unwrap() = Some((Arc::downgrade(pack), id));
        Ok(id)
    }

    /// Finishes the entry if it's in `pack` (labelled `label`, or by its files).
    pub(crate) async fn finish_in(
        &self,
        pack: &Arc<MediaPack>,
        label: Option<String>,
    ) -> anyhow::Result<()> {
        if let Some(id) = self.current(pack) {
            pack.finish_media_import(id, label).await?;
        }
        Ok(())
    }
}

pub async fn process_files(
    pack_state: crate::PackState,
    paths: Vec<PathBuf>,
    events: crate::events::Events,
    encoder: HardwareEncoder,
    upload_lock: Arc<RwLock<()>>,
    mut cancel: watch::Receiver<bool>,
) {
    // Close, discard and identity-changing Save As operations take the write side. Holding this
    // for the complete batch gives those operations a reliable way to cancel and drain imports,
    // including their pending history entry, rather than merely waiting for the final DB commit.
    let _batch_guard = upload_lock.read().await;
    let total = paths.len();
    events(ImportEvent::Start { total });

    // Held to the end: the staging folder is in its folder, which a draft's first save deletes
    // when the draft is dropped, while the batch carries on into the saved pack.
    let origin = match pack_state.lock().await.as_ref() {
        Some(pack) => pack.clone(),
        None => {
            events(ImportEvent::Done);
            return;
        }
    };
    let dir = origin.dir().to_path_buf();
    let staging = match tempfile::Builder::new()
        .prefix("pack-editor-upload-")
        .tempdir_in(&dir)
    {
        Ok(staging) => Arc::new(staging),
        Err(error) => {
            events(ImportEvent::Error(UploadErrorPayload::new(
                &dir,
                format!("Could not create upload staging directory: {error}"),
            )));
            events(ImportEvent::Done);
            return;
        }
    };
    let history = Arc::new(BatchHistory::new());
    {
        let lock = pack_state.lock().await;
        let Some(pack) = lock.as_ref() else {
            events(ImportEvent::Done);
            return;
        };
        if let Err(error) = history.id_in(pack).await {
            events(ImportEvent::Error(UploadErrorPayload::new(
                &dir,
                format!("Could not begin import: {error}"),
            )));
            events(ImportEvent::Done);
            return;
        }
    }

    let limit = available_parallelism().map(|x| x.get()).ok();

    let process_all = stream::iter(paths).for_each_concurrent(limit, |path| {
        let pack_state = pack_state.clone();
        let events = events.clone();
        let encoder = encoder.clone();
        let upload_lock = upload_lock.clone();
        let staging = staging.clone();
        let history = history.clone();
        async move {
            match process_one_file(
                &pack_state,
                &path,
                &staging,
                encoder,
                &upload_lock,
                &history,
            )
            .await
            {
                Ok(Some(media_file)) => {
                    events(ImportEvent::Added(media_file.clone()));
                }
                Ok(None) => {}
                Err(ProcessErrorKind::Skipped) => {
                    events(ImportEvent::Skipped(path.to_string_lossy().into_owned()));
                }
                Err(err) => {
                    events(ImportEvent::Error(UploadErrorPayload::new(
                        &path,
                        err.to_string(),
                    )));
                }
            }
            events(ImportEvent::FileDone);
        }
    });
    let mut process_all = Box::pin(process_all);

    // Dropping the stream is the cancellation: queued paths are never visited, in-flight
    // files stop at their next await, and encodes already running on the rayon pool finish
    // detached with their output discarded (see DiscardOnDrop).
    futures_lite::future::or(
        async {
            (&mut process_all).await;
        },
        wait_cancelled(&mut cancel),
    )
    .await;
    // Dropped now, not at the end of the function: an in-flight file can be holding the pack
    // lock, which finishing the history entry below waits for.
    drop(process_all);

    {
        let lock = pack_state.lock().await;
        if let Some(pack) = lock.as_ref() {
            if let Err(error) = history.finish_in(pack, None).await {
                events(ImportEvent::Error(UploadErrorPayload::new(
                    &dir,
                    format!("Could not finalize import history: {error}"),
                )));
            }
        }
    }

    events(ImportEvent::Done);
    drop(staging);
    drop(origin);
}

/// Brings in one file and puts it in `slot`, as a single action.
///
/// Same pipeline as `process_files`, minus the batch: one staging directory, no cancellation (a
/// single encode is short enough that "cancel" means closing the dialog). The `upload:added`
/// event still fires, so the media grid picks the file up exactly as it would from any other add.
/// A file the pack already has comes back as `AddOutcome::Duplicate` rather than an error -- for
/// a slot that's a perfectly good answer.
///
/// The slot write happens *inside* the import's own history entry rather than after it, so the
/// whole thing is one undo step: "set the wallpaper", not "import a file" and then "set the
/// wallpaper" (see `history::record_into_pending`).
pub async fn process_file_into_slot(
    pack_state: &crate::PackState,
    path: &Path,
    events: &crate::events::Events,
    encoder: HardwareEncoder,
    upload_lock: &Arc<RwLock<()>>,
    slot: MediaSlot,
    label: String,
) -> anyhow::Result<(AddOutcome, Option<u64>)> {
    let _batch_guard = upload_lock.read().await;
    // One undo entry in one pack: the slot write goes into the import's own entry, so if the
    // pack it began in is no longer the one in `pack_state`, this stops rather than following.
    let origin = pack_state.lock().await.clone().context("No pack is open")?;
    let staging = Arc::new(
        tempfile::Builder::new()
            .prefix("pack-editor-slot-")
            .tempdir_in(origin.dir())
            .context("Could not create upload staging directory")?,
    );
    let history = BatchHistory::new();
    let history_id = {
        let lock = pack_state.lock().await;
        let pack = lock
            .as_ref()
            .filter(|pack| Arc::ptr_eq(pack, &origin))
            .context("No pack is open")?;
        history.id_in(pack).await?
    };

    let outcome = process_one_file_outcome(
        pack_state,
        Some(&origin),
        path,
        &staging,
        encoder,
        upload_lock,
        &history,
    )
    .await
    .map_err(|err| anyhow!("{err}"));

    // The import entry has to be finished either way -- an abandoned pending entry blocks undo
    // for everything after it -- so the slot write and the finish are both guarded rather than
    // short-circuited on failure.
    let filled = match &outcome {
        Ok(outcome) => {
            let lock = pack_state.lock().await;
            match lock.as_ref().filter(|pack| Arc::ptr_eq(pack, &origin)) {
                Some(pack) => {
                    let addition = crate::pack::MediaAddition::from(outcome);
                    pack.fill_media_slot_during_import(
                        slot,
                        addition.id,
                        history_id,
                        addition.new_to_pack,
                    )
                    .await
                    .map(Some)
                }
                None => Ok(None),
            }
        }
        Err(_) => Ok(None),
    };

    {
        let lock = pack_state.lock().await;
        if let Some(pack) = lock.as_ref().filter(|pack| Arc::ptr_eq(pack, &origin)) {
            history.finish_in(pack, Some(label)).await?;
        }
    }

    let outcome = outcome?;
    let displaced = filled?.context("The pack was closed while importing")?;
    if let AddOutcome::Added(file) = &outcome {
        events(ImportEvent::Added(file.clone()));
    }
    Ok((outcome, displaced))
}

// The per-file arguments are one path; the rest is the loop-invariant context every file in a
// batch shares, which the caller resolves once before the stream starts.
#[allow(clippy::too_many_arguments)]
async fn process_one_file(
    pack_state: &crate::PackState,
    path: &Path,
    staging: &Arc<TempDir>,
    encoder: HardwareEncoder,
    upload_lock: &RwLock<()>,
    history: &BatchHistory,
) -> Result<Option<MediaFile>, ProcessErrorKind> {
    match process_one_file_outcome(
        pack_state,
        None,
        path,
        staging,
        encoder,
        upload_lock,
        history,
    )
    .await?
    {
        AddOutcome::Added(file) => Ok(Some(file)),
        // A bulk add treats a file the pack already has as a skip: the copy that's here is as
        // good, and a second one would only be clutter.
        AddOutcome::Duplicate(_) => Err(ProcessErrorKind::Skipped),
    }
}

#[allow(clippy::too_many_arguments)]
/// `only_into`: the pack the file must go into, or `None` for whichever `pack_state` holds when
/// it's ready (a batch, which follows a save to a new file).
async fn process_one_file_outcome(
    pack_state: &crate::PackState,
    only_into: Option<&Arc<MediaPack>>,
    path: &Path,
    staging: &Arc<TempDir>,
    encoder: HardwareEncoder,
    _upload_lock: &RwLock<()>,
    history: &BatchHistory,
) -> Result<AddOutcome, ProcessErrorKind> {
    let path_owned = path.to_path_buf();
    let hash = blocking::unblock(move || hash_file(&path_owned))
        .await
        .map_err(ProcessErrorKind::HashError)?;

    // Duplicates are always rejected (add_file enforces this with a DB-level
    // constraint, so this can't be turned off) - checking here just avoids
    // wasting an encode on a file we already know will be rejected.
    {
        let lock = pack_state.lock().await;
        if let Some(pack) = lock.as_ref() {
            if let Some(existing) = pack
                .file_with_hash(&hash)
                .await
                .map_err(ProcessErrorKind::Other)?
            {
                return Ok(AddOutcome::Duplicate(existing));
            }
        }
    }

    let _permit = encode_semaphore().acquire().await;

    let id = Uuid::new_v4();
    let output_path = staging.path().join(id.to_string());
    let path_owned = path.to_path_buf();

    let (tx, rx) = oneshot::channel();
    let encode_output = output_path.clone();
    // Cancelling drops `rx` (DiscardOnDrop), which stops the encode's worker.
    rayon::spawn(move || {
        let result =
            encode_file_cancellable(&path_owned, &encode_output, encoder, &|| tx.is_canceled());
        let _ = tx.send(result);
    });

    let encoded = DiscardOnDrop::new(rx, output_path, staging.clone())
        .finish()
        .await
        .map_err(|e| ProcessErrorKind::Other(e.into()))?
        .map_err(ProcessErrorKind::EncodeError)?;

    let encoded = match encoded {
        Some(e) => e,
        None => return Err(ProcessErrorKind::Unrecognized),
    };

    let lock = pack_state.lock().await;
    let pack = lock
        .as_ref()
        .filter(|pack| only_into.is_none_or(|only| Arc::ptr_eq(pack, only)))
        .ok_or_else(|| ProcessErrorKind::Other(anyhow!("The pack was closed while encoding")))?;
    let history_id = history.id_in(pack).await.map_err(ProcessErrorKind::Other)?;

    let media = pack
        .add_file_to_import(encoded, path, hash, Some(history_id))
        .await
        .map_err(ProcessErrorKind::PackError)?;
    match media {
        // The pre-check above already handles the common case; this only
        // fires when a race let a since-inserted duplicate through, and the
        // DB's own uniqueness constraint caught it.
        Some(outcome) => Ok(outcome),
        None => Err(ProcessErrorKind::Skipped),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::UploadErrorPayload;

    #[test]
    fn upload_errors_include_the_file_name_and_full_path() {
        let path = Path::new("media").join("imports").join("clip.mp4");
        let payload = UploadErrorPayload::new(&path, "failed");
        assert_eq!(payload.file_name, "clip.mp4");
        assert_eq!(payload.path, path.to_string_lossy());
    }
}
