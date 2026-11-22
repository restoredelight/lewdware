//! `Session` methods for pack metadata and modes, plus what the shell needs around a session to
//! bring media in: [`Imports`] (running and cancelling import pipelines against the open pack),
//! [`ImportProgress`] (folding their events into a readout) and [`create_from_edgeware`].
//!
//! Each `Session` method is one line over [`Session::write`](super::Session) and a function in
//! `crate::pack::ops::lifecycle`.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use async_lock::{Mutex, MutexGuardArc, RwLock, RwLockWriteGuardArc};
use converter::{ConvertedMedia, ZipSource};
use shared::behaviour::MediaSlot;
use shared::encode::HardwareEncoder;
use shared::pack::Metadata;
use shared::sync::watch;

use super::{Applied, Session, WriteKind};
use crate::changes::Scope;
use crate::encode::{self, UploadErrorPayload};
use crate::events::{Events, ImportEvent};
use crate::import;
use crate::pack::ops::content::{self as content_ops, SlotImport};
use crate::pack::ops::lifecycle::{self as ops, AddedMode, EmbeddedMode, MetadataField};
use crate::pack::MediaPack;
use crate::PackState;

impl Session {
    /// The pack's name, creator, description, version and recommended mode.
    pub fn metadata(&self) -> Metadata {
        self.pack.metadata()
    }

    /// Sets one metadata field: one undo entry, none if the value is unchanged.
    pub fn set_metadata(&mut self, field: MetadataField) -> Result<Applied<bool>> {
        self.write_metadata(|c| ops::set_metadata(c, field))
    }

    /// The pack's icon, a square WebP (`design/pack-icons.md`), if it has one.
    pub fn icon(&self) -> Result<Option<Vec<u8>>> {
        self.read(ops::icon)
    }

    /// The modes bundled with the pack. Reads every mode file, so views keep the result until
    /// the `Modes` scope changes.
    pub fn modes(&self) -> Result<Vec<EmbeddedMode>> {
        self.read(ops::modes)
    }

    pub fn add_mode(&mut self, bytes: Vec<u8>) -> Result<Applied<AddedMode>> {
        self.write(WriteKind::Edit, |c| ops::add_mode(c, bytes))
    }

    /// Removes a mode, and the recommendation with it if it pointed there.
    pub fn remove_mode(&mut self, id: u64) -> Result<Applied<()>> {
        self.write_metadata(|c| ops::remove_mode(c, id))
    }

    /// A write that may change metadata, which `MediaPack` also caches.
    fn write_metadata<T>(
        &mut self,
        op: impl FnOnce(&crate::pack::History<'_>) -> Result<T>,
    ) -> Result<Applied<T>> {
        let applied = self.write(WriteKind::Edit, op)?;
        if applied.changes.scopes.contains(Scope::Metadata) {
            ops::sync_metadata(&self.pack, &self.connection)?;
        }
        Ok(applied)
    }
}

// ── Imports ─────────────────────────────────────────────────────────────────────────────────

/// The import pipelines for one open pack: starting them, cancelling them, and waiting for them
/// to stop writing before the pack is closed, discarded or saved somewhere new.
///
/// The pipelines (`encode::process_files`, `import::run_import`) write on pooled connections from
/// worker threads and report through [`Events`]; feed those to [`Session::import_event`] and
/// [`ImportProgress::apply`] on the UI thread.
pub struct Imports {
    pack: PackState,
    /// Each running batch holds the read side; [`Self::stop`] and [`Self::exclusive`] take the
    /// write side, which waits for every batch (and its history entry) to finish.
    lock: Arc<RwLock<()>>,
    cancel: watch::Sender<bool>,
}

impl Imports {
    pub fn new(pack: Arc<MediaPack>) -> Self {
        Self {
            pack: Arc::new(Mutex::new(Some(pack))),
            lock: Arc::new(RwLock::new(())),
            cancel: watch::channel(false).0,
        }
    }

    /// Imports `paths` (files, already resolved with [`media_paths`]) as one batch and one undo
    /// entry. Run the future on an executor; it ends with `ImportEvent::Done`.
    pub fn files(
        &self,
        paths: Vec<PathBuf>,
        events: Events,
        encoder: HardwareEncoder,
    ) -> impl Future<Output = ()> + Send + 'static {
        let cancel = self.fresh_cancel();
        encode::process_files(
            self.pack.clone(),
            paths,
            events,
            encoder,
            self.lock.clone(),
            cancel,
        )
    }

    /// Streams an Edgeware pack's media into the draft [`create_from_edgeware`] made, filling the
    /// wallpaper and splash slots as their files land.
    pub fn edgeware(
        &self,
        media: EdgewareMedia,
        events: Events,
        encoder: HardwareEncoder,
    ) -> impl Future<Output = ()> + Send + 'static {
        let cancel = self.fresh_cancel();
        import::run_import(
            self.pack.clone(),
            media.source,
            media.media,
            media.references,
            events,
            encoder,
            self.lock.clone(),
            cancel,
        )
    }

    /// Imports `path` into `slot`: encodes it, adds it (or finds the copy the pack already has),
    /// and points the slot at it, as one undo entry. It runs under the same lock as the batches,
    /// so [`Self::stop`], [`Self::exclusive`] and [`Self::hold`] wait for it too, and it uses the
    /// encoder the batches do: `encoder` resolves to it (probing it, the first time, is slow).
    /// Afterwards, [`Session::slot_filled_by_import`] brings the session up to date.
    ///
    /// Not cancelled by [`Self::cancel`]: it's one file the author asked for by name.
    pub fn into_slot(
        &self,
        path: PathBuf,
        slot: MediaSlot,
        encoder: impl Future<Output = HardwareEncoder> + Send + 'static,
    ) -> impl Future<Output = Result<SlotImport>> + Send + 'static {
        let pack = self.pack.clone();
        let lock = self.lock.clone();
        async move {
            let encoder = encoder.await;
            let events: Events = Arc::new(|_| {});
            let label = content_ops::import_label(&slot);
            let (outcome, deleted) =
                encode::process_file_into_slot(&pack, &path, &events, encoder, &lock, slot, label)
                    .await?;
            Ok(SlotImport {
                added: matches!(outcome, crate::pack::AddOutcome::Added(_)),
                file: outcome.file().clone(),
                deleted,
            })
        }
    }

    /// Asks every running batch to stop. Files already in finish; the rest are never started.
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }

    /// Cancels, and resolves once nothing is importing any more.
    pub fn stop(&self) -> impl Future<Output = ()> + Send + 'static {
        self.cancel();
        let lock = self.lock.clone();
        async move {
            drop(lock.write().await);
        }
    }

    /// Cancels, waits, and detaches the pack: nothing can import into it afterwards. For closing.
    pub fn close(&self) -> impl Future<Output = ()> + Send + 'static {
        let stop = self.stop();
        let pack = self.pack.clone();
        async move {
            stop.await;
            pack.lock().await.take();
        }
    }

    /// Waits for running batches to finish (without cancelling them) and holds new ones off
    /// until the guard drops.
    pub fn exclusive(&self) -> impl Future<Output = RwLockWriteGuardArc<()>> + Send + 'static {
        let lock = self.lock.clone();
        async move { lock.write_arc().await }
    }

    /// Stops running imports writing to the pack until the guard drops, without stopping them:
    /// a file being added finishes first, and encoding carries on meanwhile. For saving to a new
    /// file (a draft's first save, Save As), which reopens the pack there: hold, save, then
    /// [`HeldImports::retarget`] the imports at the new pack, and drop the guard once the editor
    /// has moved onto it, so every file added after the save goes there and reaches its session.
    pub fn hold(&self) -> impl Future<Output = HeldImports> + Send + 'static {
        let pack = self.pack.clone();
        async move {
            HeldImports {
                pack: pack.lock_arc().await,
            }
        }
    }

    /// A new batch shouldn't inherit an earlier batch's cancellation.
    fn fresh_cancel(&self) -> watch::Receiver<bool> {
        self.cancel.send_replace(false);
        self.cancel.subscribe()
    }
}

/// The running imports, kept from writing to the pack (see [`Imports::hold`]).
pub struct HeldImports {
    pack: MutexGuardArc<Option<Arc<MediaPack>>>,
}

impl HeldImports {
    /// Points the running imports, and any started later, at `pack` once this drops. A batch
    /// carries on there with an undo entry of its own (`encode::BatchHistory`); one that must
    /// stay in one pack (a file into a media slot) stops.
    pub fn retarget(&mut self, pack: Arc<MediaPack>) {
        *self.pack = Some(pack);
    }
}

/// What dropped or picked paths hold that can be imported: folders are walked, and anything
/// that isn't an image, video or audio file (or is OS cruft such as `.DS_Store`) is left out.
/// Touches the disk, so call it off the UI thread.
pub fn media_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for path in paths {
        if path.is_dir() {
            found.extend(encode::explore_folder(&path));
        } else if !encode::is_junk_path(&path) && encode::is_media_path(&path).unwrap_or(false) {
            found.push(path);
        }
    }
    found
}

/// How long the import window stays after an import that went cleanly, so the end of it is seen.
pub const CLEAN_IMPORT_LINGER: std::time::Duration = std::time::Duration::from_secs(3);

/// Import progress across every batch running at once, as the import window shows it.
#[derive(Clone, Debug, Default)]
pub struct ImportProgress {
    /// Batches started and not yet done.
    pub batches: usize,
    /// Files in the batches since the last time nothing was importing.
    pub total: usize,
    /// Of those, how many have finished, however they ended.
    pub done: usize,
    /// Files passed over because the pack already has them.
    pub skipped: usize,
    /// Files that failed, kept until dismissed.
    pub errors: Vec<UploadErrorPayload>,
}

impl ImportProgress {
    pub fn apply(&mut self, event: &ImportEvent) {
        match event {
            ImportEvent::Start { total } => {
                if self.batches == 0 {
                    self.total = *total;
                    self.done = 0;
                    self.skipped = 0;
                } else {
                    self.total += total;
                }
                self.batches += 1;
            }
            ImportEvent::FileDone => self.done += 1,
            ImportEvent::Skipped(_) => self.skipped += 1,
            ImportEvent::Error(error) => self.errors.push(error.clone()),
            ImportEvent::Done => self.batches = self.batches.saturating_sub(1),
            ImportEvent::Added(_) | ImportEvent::SlotsFilled(_) => {}
        }
    }

    pub fn running(&self) -> bool {
        self.batches > 0
    }

    /// From 0 to 1.
    pub fn fraction(&self) -> f32 {
        if self.total == 0 {
            return 0.0;
        }
        (self.done as f32 / self.total as f32).min(1.0)
    }

    /// Whether a finished import still has something to say.
    pub fn has_report(&self) -> bool {
        self.skipped > 0 || !self.errors.is_empty()
    }

    /// Imports ran and all ended with nothing to report: the import window shows this for a few
    /// seconds ([`CLEAN_IMPORT_LINGER`]), then the editor resets the progress.
    pub fn finished_cleanly(&self) -> bool {
        self.batches == 0 && self.total > 0 && !self.has_report()
    }
}

// ── Edgeware ────────────────────────────────────────────────────────────────────────────────

pub use converter::{group_warnings, Warning as ConversionWarning, WarningGroup, WarningKind};

/// A short, sentence-case name for a kind of conversion warning, for grouping them in a list.
pub fn warning_kind_label(kind: WarningKind) -> &'static str {
    match kind {
        WarningKind::MalformedSource => "Unreadable file",
        WarningKind::UnsupportedFeatureDropped => "Feature not supported",
        WarningKind::ScriptSkipped => "Script not converted",
        WarningKind::DiscordSkipped => "Discord status not supported",
        WarningKind::CorruptionNotConverted => "Corruption not converted",
        WarningKind::ConfigNotConverted => "Settings not converted",
        WarningKind::UnreadableMediaFile => "Missing media file",
    }
}

/// A draft made from an Edgeware pack: its behaviour and metadata are already written, and its
/// media is waiting to be imported with [`Imports::edgeware`].
pub struct EdgewareDraft {
    pub pack: MediaPack,
    /// What the converter couldn't carry over.
    pub warnings: Vec<converter::Warning>,
    pub media: EdgewareMedia,
}

/// An Edgeware pack's media, still in its zip.
pub struct EdgewareMedia {
    source: Arc<ZipSource>,
    media: Vec<ConvertedMedia>,
    references: Vec<(MediaSlot, String)>,
}

impl EdgewareMedia {
    pub fn len(&self) -> usize {
        self.media.len()
    }

    pub fn is_empty(&self) -> bool {
        self.media.is_empty()
    }
}

/// The smallest Edgeware icon worth keeping as the pack's: below this, the first image's
/// thumbnail (what config falls back to) looks better than the icon scaled up.
const MIN_EDGEWARE_ICON: u32 = 48;

/// An Edgeware pack's `icon.ico` (at `path` in `zip`) as a pack icon (`design/pack-icons.md`),
/// from its largest picture. `None`, with a warning, if it can't be read; `None` alone if it's
/// too small to be worth it. Blocking.
fn edgeware_icon(
    zip: &ZipSource,
    path: &str,
    warnings: &mut Vec<converter::Warning>,
) -> Option<Vec<u8>> {
    let render = || -> Result<Option<Vec<u8>>> {
        let file = tempfile::Builder::new().suffix(".ico").tempfile()?;
        zip.extract_file(path, file.path())?;
        let (width, height) = shared::encode::picture_size(file.path())?;
        if width.min(height) < MIN_EDGEWARE_ICON {
            return Ok(None);
        }
        Ok(Some(shared::encode::icon_webp(file.path(), None)?))
    };
    match render() {
        Ok(icon) => icon,
        Err(error) => {
            tracing::warn!("couldn't convert {path}: {error:#}");
            warnings.push(converter::Warning::new(
                converter::WarningKind::MalformedSource,
                format!("{path} couldn't be read, so the pack has no icon."),
            ));
            None
        }
    }
}

/// Converts the Edgeware `.zip` at `source` into a new draft pack. Reading and converting happen
/// before the draft exists, so an unreadable zip leaves nothing behind.
pub async fn create_from_edgeware(source: &Path, data_dir: &Path) -> Result<EdgewareDraft> {
    let source = source.to_path_buf();
    let (zip, output, icon) = blocking::unblock(move || -> Result<_> {
        let (zip, mut output) = import::load(&source)?;
        let icon = output
            .icon
            .as_deref()
            .and_then(|path| edgeware_icon(&zip, path, &mut output.warnings));
        Ok((zip, output, icon))
    })
    .await?;
    let converter::ConversionOutput {
        metadata,
        behaviour,
        media,
        media_references,
        icon: _,
        warnings,
    } = output;
    let pack = MediaPack::new_unsaved(data_dir, &metadata.title, metadata.creator.clone()).await?;
    // Not an undo entry: this is where the draft starts.
    pack.initialize_from_conversion(behaviour, metadata, icon)
        .await?;
    Ok(EdgewareDraft {
        pack,
        warnings,
        media: EdgewareMedia {
            source: Arc::new(zip),
            media,
            references: media_references,
        },
    })
}
