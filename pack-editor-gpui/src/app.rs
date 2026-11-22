//! The window's root: the start screen (new, open, recent packs, import from Edgeware) or the
//! open pack's editor, and the lifecycle between them -- opening, autosaving, saving a draft or
//! saving as, closing (committing first, or asking what to do with a draft). Also the window
//! title, and the file pickers that start an import.
//!
//! Autosave (`design/pack-storage.md`, "Autosave"): a saved pack is committed a couple of seconds
//! after the last edit, sooner if edits keep coming, and before it closes. There's no "Discard
//! changes": undo is the way back. Untitled drafts aren't autosaved; their working copy already
//! keeps them, and their first save picks where the file goes. Ported from
//! `pack-editor/src/lib/Start.svelte`, `Editor.svelte`, `packActions` and
//! `src-tauri/src/commands/{lifecycle,upload}.rs`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _};
use futures::{FutureExt, StreamExt};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::*;
use gpui_kit::{
    actions, div, px, App, AsyncApp, Context, Entity, FocusHandle, FontWeight, Global,
    SharedString, Task, WeakEntity, Window,
};
use pack_editor_core::pack::{CompactWhen, Compacted, MediaPack, UNTITLED_TITLE};
use pack_editor_core::recents::{self, RecentPack};
use pack_editor_core::session::lifecycle::{
    create_from_edgeware, ConversionWarning, EdgewareMedia, HeldImports,
};
use pack_editor_core::session::Session;
use uuid::Uuid;

use crate::editor::{Editor, SaveProgress};
use crate::shell::Shell;
use crate::theme::{self, c};
use crate::ui::{self, Button, DialogAction, KeyboardFocus as _, Size, Variant};
use crate::{keep_awake, runtime};

actions!(
    pack_editor,
    [
        Undo,
        Redo,
        Save,
        SaveAs,
        ClosePack,
        /// Start screen: a new draft.
        NewPack,
        /// Start screen: pick a pack to open.
        OpenPack,
        /// Pick files to import into the open pack. Views can dispatch it (e.g. an empty
        /// media list's "Import files..." button).
        ImportFiles,
        /// Pick a folder to import into the open pack.
        ImportFolder,
    ]
);

pub const APP_TITLE: &str = "Lewdware pack editor";

/// The key context the editor's shortcuts are bound in (see `main.rs`).
pub const KEY_CONTEXT: &str = "PackEditor";

/// The focus handle `KEY_CONTEXT` is bound on (the root view's), for [`leave_field`].
struct RootFocus(FocusHandle);

impl Global for RootFocus {}

/// Takes focus out of a field (Enter, Escape, a pick) and back to the window's root, so the
/// editor's shortcuts still apply. `window.blur` would leave nothing focused, and then no key
/// binding fires (Ctrl+W, Ctrl+Z...) until something is clicked.
pub fn leave_field(window: &mut Window, cx: &mut App) {
    match cx.try_global::<RootFocus>() {
        Some(RootFocus(focus)) => {
            let focus = focus.clone();
            window.focus(&focus, cx);
        }
        None => window.blur(cx),
    }
}

enum Screen {
    Start,
    /// Opening or creating a pack; the message says which.
    Busy(SharedString),
    Editor {
        editor: Entity<Editor>,
        shell: Entity<Shell>,
    },
    /// Closed, and dropping the pack's garbage before it's shared: `done` of `total` bytes copied.
    Compacting {
        pack: Arc<MediaPack>,
        done: u64,
        total: u64,
    },
}

/// How long after a save the editor waits before compacting, if nothing else has saved since.
const IDLE_COMPACTION_DELAY: Duration = Duration::from_secs(30);

/// Autosave commits once edits have stopped for this long...
const AUTOSAVE_QUIET: Duration = Duration::from_secs(2);
/// ...or once there's been work to commit for this long, if they haven't (a long import, steady
/// typing).
const AUTOSAVE_MAX_WAIT: Duration = Duration::from_secs(15);
/// After a failed commit, autosave tries again after this, doubling up to the cap.
const AUTOSAVE_RETRY_FIRST: Duration = Duration::from_secs(2);
const AUTOSAVE_RETRY_CAP: Duration = Duration::from_secs(60);

/// What to open.
enum Source {
    New,
    Pick,
    Path(PathBuf),
    Draft(Uuid),
    /// Pick an Edgeware `.zip` and convert it into a new draft.
    PickEdgeware,
    Edgeware(PathBuf),
}

/// An opened pack, and what has to happen once the editor is showing it.
struct Opened {
    session: Session,
    /// An Edgeware import: the media still to bring in, and what didn't convert.
    edgeware: Option<(EdgewareMedia, Vec<ConversionWarning>)>,
    /// Unsaved work from an earlier session was made against a version of the pack that's since
    /// been replaced, so it was discarded.
    discarded_stale_draft: bool,
}

/// What closing is for: back to the start screen, or quitting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CloseIntent {
    Pack,
    Window,
}

/// Closing is waiting on the author.
enum CloseDialog {
    /// An untitled draft: save it somewhere, keep it as a draft, or delete it.
    Draft(CloseIntent),
    /// The commit before closing failed with this: try again, or close and leave the work in the
    /// working copy, which the next open picks up.
    SaveFailed(CloseIntent, SharedString),
}

/// When autosave next commits the open pack, and how the last one went.
#[derive(Default)]
struct Autosave {
    /// Waits for the next commit. Replacing it cancels the one before.
    timer: Option<Task<()>>,
    /// The pack's revision when the timer was set: a notify that isn't an edit leaves it be.
    revision: Option<u64>,
    /// Since when the working copy has had work the pack doesn't, for `AUTOSAVE_MAX_WAIT`.
    dirty_since: Option<Instant>,
    /// A commit is running.
    running: bool,
    /// Commits that have failed in a row.
    failures: u32,
    /// Close once the working copy is committed.
    then_close: Option<CloseIntent>,
}

pub struct Root {
    pending_document: Option<PathBuf>,
    screen: Screen,
    recents: Vec<RecentPack>,
    /// A failure from the start screen (opening, creating). The editor shows its own.
    error: Option<SharedString>,
    /// Closing is waiting on a dialog.
    confirm_close: Option<CloseDialog>,
    autosave: Autosave,
    /// The open pack's name, while the editor says its old unsaved changes were discarded.
    stale_draft_notice: Option<String>,
    stale_draft_focused: bool,
    /// The Save As modal took focus, so it goes back when the save is done.
    save_modal_focused: bool,
    /// What the window title was last set to.
    title: String,
    /// Bumped by every save, so an idle compaction only runs for the latest one.
    idle_compaction: u64,
    /// The window was closed while closing the pack: quit when that's done, whatever it was for.
    quit_after_close: bool,
    /// The download page of a newer release, once the check finds one and until dismissed.
    update_url: Option<String>,
    focus: FocusHandle,
    dialog_focus: FocusHandle,
}

impl Root {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        cx.set_global(RootFocus(focus.clone()));

        let root = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            root.update(cx, |root, cx| root.should_close_window(window, cx))
                .unwrap_or(true)
        });

        let mut this = Self {
            pending_document: None,
            screen: Screen::Start,
            recents: Vec::new(),
            error: None,
            confirm_close: None,
            autosave: Autosave::default(),
            stale_draft_notice: None,
            stale_draft_focused: false,
            save_modal_focused: false,
            title: APP_TITLE.to_string(),
            idle_compaction: 0,
            quit_after_close: false,
            update_url: None,
            focus,
            dialog_focus: cx.focus_handle(),
        };
        this.refresh_recents(cx);
        this.check_for_update(cx);
        // The headless check can't drive the file picker, so debug builds can be pointed at an
        // Edgeware zip to convert at startup instead.
        if cfg!(debug_assertions) {
            if let Some(path) = std::env::var_os("PACK_EDITOR_CHECK_EDGEWARE") {
                cx.defer_in(window, move |this, window, cx| {
                    this.open(Source::Edgeware(PathBuf::from(path)), window, cx)
                });
            }
        }
        this
    }

    /// Asks lewdware.net whether a newer release is out. Every app ships in the same installers,
    /// so this is the same manifest, and the same answer, as the config app's. A failed check
    /// (offline) says nothing. `LEWDWARE_NO_UPDATE_CHECK` skips it.
    fn check_for_update(&mut self, cx: &mut Context<Self>) {
        if cfg!(debug_assertions) {
            // The headless check has no network: show the banner for a made-up release.
            if let Ok(url) = std::env::var("PACK_EDITOR_CHECK_UPDATE_URL") {
                self.update_url = Some(url);
                return;
            }
        }
        if std::env::var_os("LEWDWARE_NO_UPDATE_CHECK").is_some() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let found =
                runtime::blocking(|| shared::updates::check(env!("CARGO_PKG_VERSION"))).await;
            match found.and_then(|result| result) {
                Ok(Some(url)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.update_url = Some(url);
                        cx.notify();
                    });
                }
                Ok(None) => {}
                Err(error) => tracing::debug!("couldn't check for an update: {error:#}"),
            }
        })
        .detach();
    }

    fn update_banner(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let url = self.update_url.clone()?;
        let dismiss = cx.entity();
        Some(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_3()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(c(theme::ACCENT).opacity(0.3))
                .bg(c(theme::ACCENT).opacity(0.1))
                .text_size(px(13.))
                .child(
                    div()
                        .flex_1()
                        .child("A new version of Lewdware is available."),
                )
                .child(
                    div()
                        .id("download-update")
                        .focus_ring_flat()
                        .font_weight(FontWeight::MEDIUM)
                        .underline()
                        .cursor_pointer()
                        .hover(|style| style.text_color(c(theme::ACCENT_HOVER)))
                        .child("Download update")
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                )
                .child(
                    div()
                        .id("dismiss-update")
                        .focus_ring_flat()
                        .size(px(24.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .opacity(0.6)
                        .cursor_pointer()
                        .hover(|style| style.opacity(1.))
                        .child(gpui_kit::assets::IconName::Close)
                        .on_click(move |_, _, cx| {
                            dismiss.update(cx, |this, cx| {
                                this.update_url = None;
                                cx.notify();
                            })
                        }),
                ),
        )
    }

    fn editor(&self) -> Option<&Entity<Editor>> {
        match &self.screen {
            Screen::Editor { editor, .. } => Some(editor),
            _ => None,
        }
    }

    /// Has the views commit the field being typed in, then runs `then`, which sees the edit.
    fn after_commit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if let Some(editor) = self.editor() {
            editor.update(cx, |editor, cx| editor.commit_pending(cx));
        }
        cx.defer_in(window, then);
    }

    fn refresh_recents(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let recents = runtime::blocking(recents::list).await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.recents = recents;
                cx.notify();
            });
        })
        .detach();
    }

    // ── Opening ─────────────────────────────────────────────────────────────────────────────

    pub fn open_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor().is_some_and(|editor| {
            editor
                .read(cx)
                .pack()
                .path()
                .is_some_and(|current| current == path)
        }) {
            return;
        }
        // This is a single-document editor. A newer request supersedes a queued request;
        // the current document always goes through the same close/save flow as Ctrl+W.
        self.pending_document = Some(path);
        self.advance_document(window, cx);
        cx.notify();
    }

    fn advance_document(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_document.is_none() {
            return;
        }
        if matches!(self.screen, Screen::Start) {
            let path = self.pending_document.take().unwrap();
            self.open(Source::Path(path), window, cx);
        } else if self.confirm_close.is_none() && self.autosave.then_close.is_none() {
            if let Some(editor) = self.editor() {
                if editor.read(cx).saving.is_some() || editor.read(cx).importing() {
                    return;
                }
                self.after_commit(window, cx, |this, window, cx| {
                    this.request_close(CloseIntent::Pack, window, cx)
                });
            }
        }
    }

    fn open(&mut self, source: Source, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.screen, Screen::Start) {
            return;
        }
        self.error = None;
        if !matches!(source, Source::Pick | Source::PickEdgeware) {
            self.screen = Screen::Busy(busy_message(&source));
        }
        cx.notify();
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let opened = open_session(source, &this, cx).await;
            let _ = cx.update_window(window_handle, |_, window, cx| {
                let _ = this.update(cx, |this, cx| {
                    match opened {
                        Ok(Some(opened)) => this.show_editor(opened, window, cx),
                        Ok(None) => this.screen = Screen::Start,
                        Err(error) => {
                            tracing::warn!("couldn't open a pack: {error:#}");
                            this.screen = Screen::Start;
                            this.error = Some(format!("{error:#}").into());
                            this.refresh_recents(cx);
                        }
                    }
                    cx.notify();
                });
            });
        })
        .detach();
    }

    fn show_editor(&mut self, opened: Opened, window: &mut Window, cx: &mut Context<Self>) {
        let stale_draft_notice = opened
            .discarded_stale_draft
            .then(|| opened.session.pack().title());
        let editor = self.new_editor(opened.session, cx);
        if let Some((media, warnings)) = opened.edgeware {
            editor.update(cx, |editor, cx| editor.import_edgeware(media, warnings, cx));
        }
        // The headless check can't drop files on the window, so debug builds can be told what to
        // import as a pack opens (paths separated as in PATH).
        if cfg!(debug_assertions) {
            if let Some(paths) = std::env::var_os("PACK_EDITOR_CHECK_IMPORT") {
                let paths = std::env::split_paths(&paths).collect();
                editor.update(cx, |editor, cx| editor.import_paths(paths, cx));
            }
        }
        let shell = cx.new(|cx| Shell::new(editor.clone(), window, cx));
        self.screen = Screen::Editor { editor, shell };
        // The notice's dialog takes focus once it's showing (so Escape closes it).
        self.stale_draft_notice = stale_draft_notice;
        self.stale_draft_focused = false;
        window.focus(&self.focus, cx);
        // Work recovered from an earlier session is committed like any other.
        self.edited(cx);
    }

    fn dismiss_stale_draft_notice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stale_draft_notice = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn stale_draft_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        if !matches!(self.screen, Screen::Editor { .. }) {
            return None;
        }
        let name = self.stale_draft_notice.as_ref()?;
        if !self.stale_draft_focused {
            // On the next frame: the editor's first render (this one) creates its view, which
            // takes focus.
            self.stale_draft_focused = true;
        }
        let (ok, close) = (cx.entity(), cx.entity());
        Some(ui::dialog(
            "Unsaved changes discarded",
            format!(
                "\"{name}\" had changes from an earlier session that were never saved, but the \
                 pack has been changed elsewhere since. They were made to a version that no \
                 longer exists, so they've been discarded and the pack is shown as it is now."
            ),
            vec![DialogAction::new(
                "OK",
                Variant::Primary,
                move |_, window, cx| {
                    ok.update(cx, |this, cx| this.dismiss_stale_draft_notice(window, cx))
                },
            )],
            move |window, cx| {
                close.update(cx, |this, cx| this.dismiss_stale_draft_notice(window, cx))
            },
            &self.dialog_focus,
            window,
        ))
    }

    fn new_editor(&mut self, session: Session, cx: &mut Context<Self>) -> Entity<Editor> {
        // A new pack: nothing scheduled for the last one carries over.
        self.autosave = Autosave::default();
        let editor = cx.new(|_| Editor::new(session));
        cx.observe(&editor, |this, _, cx| {
            this.edited(cx);
            cx.notify();
        })
        .detach();
        editor
    }

    /// Moves the open editor onto the copy of its pack just saved to a new file (a draft's
    /// first save, Save As). The views stay, scrolled and selected as they were: swapping in a
    /// new editor rebuilt them all, back at the top.
    fn replace_editor(&mut self, session: Session, cx: &mut Context<Self>) {
        // Nothing scheduled for the old file carries over.
        self.autosave = Autosave::default();
        if let Some(editor) = self.editor().cloned() {
            editor.update(cx, |editor, cx| editor.move_to(session, cx));
        }
        self.edited(cx);
    }

    // ── Importing ───────────────────────────────────────────────────────────────────────────

    /// Picks files (or a folder) and imports them into the open pack.
    fn pick_import(&mut self, folder: bool, cx: &mut Context<Self>) {
        let Some(editor) = self.editor().cloned() else {
            return;
        };
        if editor.read(cx).saving.is_some() {
            return;
        }
        tracing::info!(
            "import picker requested ({})",
            if folder { "folder" } else { "files" }
        );
        // For `scripts/ui-check.sh`, which must not open a file picker on the real desktop.
        if std::env::var_os("LEWDWARE_NO_FILE_PICKER").is_some() {
            return;
        }
        cx.spawn(async move |_, cx| {
            let picked = runtime::run(async move {
                let dialog = rfd::AsyncFileDialog::new();
                if folder {
                    dialog
                        .set_title("Import a folder")
                        .pick_folder()
                        .await
                        .map(|folder| vec![folder.path().to_path_buf()])
                } else {
                    dialog
                        .set_title("Import files")
                        .pick_files()
                        .await
                        .map(|files| {
                            files
                                .into_iter()
                                .map(|file| file.path().to_path_buf())
                                .collect()
                        })
                }
            })
            .await;
            match picked {
                Ok(Some(paths)) => {
                    editor.update(cx, |editor, cx| editor.import_paths(paths, cx));
                }
                Ok(None) => {}
                Err(error) => {
                    editor.update(cx, |editor, cx| {
                        editor.report(format!("Couldn't open the file picker: {error:#}"), cx)
                    });
                }
            }
        })
        .detach();
    }

    // ── Saving ──────────────────────────────────────────────────────────────────────────────

    /// The editor changed: (re)schedule autosave if the pack has work to commit. Every notify
    /// lands here, so only a new revision moves the timer.
    fn edited(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor() else {
            return;
        };
        let editor = editor.read(cx);
        if editor.pack().is_untitled() || editor.saving.is_some() {
            return;
        }
        if !editor.is_dirty() {
            if !self.autosave.running {
                self.autosave.timer = None;
                self.autosave.revision = None;
                self.autosave.dirty_since = None;
            }
            return;
        }
        let revision = editor.pack().revision();
        let autosave = &mut self.autosave;
        // A commit that's running picks this up when it's done. A failure's retry keeps its
        // backoff, whatever is edited meanwhile.
        if autosave.running
            || (autosave.timer.is_some()
                && (autosave.revision == Some(revision) || autosave.failures > 0))
        {
            return;
        }
        let now = Instant::now();
        let dirty_since = *autosave.dirty_since.get_or_insert(now);
        let delay = AUTOSAVE_QUIET.min(AUTOSAVE_MAX_WAIT.saturating_sub(now - dirty_since));
        self.schedule_commit(delay, revision, cx);
    }

    fn schedule_commit(&mut self, delay: Duration, revision: u64, cx: &mut Context<Self>) {
        self.autosave.revision = Some(revision);
        self.autosave.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let _ = this.update(cx, |this, cx| {
                this.autosave.timer = None;
                this.commit(None, cx);
            });
        }));
    }

    /// Commits the open pack's working copy now (autosave, Ctrl+S, closing), then closes if
    /// `then_close` says to. A commit already running is followed by another if there's still
    /// work, rather than run alongside it.
    fn commit(&mut self, then_close: Option<CloseIntent>, cx: &mut Context<Self>) {
        let Some(editor) = self.editor().cloned() else {
            return;
        };
        if then_close.is_some() {
            self.autosave.then_close = then_close;
        }
        if self.autosave.running {
            return;
        }
        self.autosave.timer = None;
        let pack = editor.read(cx).pack().clone();
        if pack.is_untitled() || editor.read(cx).saving.is_some() {
            return;
        }
        if !editor.read(cx).is_dirty() {
            self.autosave.dirty_since = None;
            if let Some(intent) = self.autosave.then_close.take() {
                self.close(false, intent, cx);
            }
            return;
        }
        self.autosave.running = true;
        self.autosave.dirty_since = None;
        editor.update(cx, |editor, cx| {
            editor.committing = true;
            cx.notify();
        });
        // A save can name the pack (its first, or the first since packs had names), which no edit
        // reports.
        let metadata_before = pack.metadata();
        cx.spawn(async move |this, cx| {
            let committed = {
                let pack = pack.clone();
                runtime::run(async move {
                    let _awake = keep_awake::acquire("Saving a pack").await;
                    pack.save().await?;
                    if let Some(path) = pack.path() {
                        recents::remember_pack(path, pack.title())?;
                    }
                    anyhow::Ok(())
                })
                .await
                .and_then(|result| result)
            };
            let _ = this.update(cx, |this, cx| {
                if pack.metadata() != metadata_before {
                    editor.update(cx, |editor, cx| editor.metadata_changed(cx));
                }
                this.committed(&pack, committed, &editor, cx);
            });
        })
        .detach();
    }

    /// A commit of `pack` finished.
    fn committed(
        &mut self,
        pack: &Arc<MediaPack>,
        result: anyhow::Result<()>,
        editor: &Entity<Editor>,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .editor()
            .is_some_and(|current| Arc::ptr_eq(current.read(cx).pack(), pack));
        if !current {
            // The editor moved on (Save As); its own state is fresh.
            return;
        }
        self.autosave.running = false;
        let intent = self.autosave.then_close.take();
        match result {
            Ok(()) => {
                self.autosave.failures = 0;
                editor.update(cx, |editor, cx| {
                    editor.committing = false;
                    editor.save_failed = None;
                    cx.notify();
                });
                self.schedule_idle_compaction(Arc::downgrade(pack), cx);
                match intent {
                    // Edited while committing: commit that too before closing.
                    Some(intent) => self.commit(Some(intent), cx),
                    None => self.edited(cx),
                }
            }
            Err(error) => {
                tracing::warn!("couldn't save: {error:#}");
                let message: SharedString = format!("{error:#}").into();
                editor.update(cx, |editor, cx| {
                    editor.committing = false;
                    editor.save_failed = Some(message.clone());
                    cx.notify();
                });
                self.autosave.failures += 1;
                if let Some(intent) = intent {
                    self.confirm_close = Some(CloseDialog::SaveFailed(intent, message));
                    cx.notify();
                }
                let delay = retry_delay(self.autosave.failures);
                let revision = pack.revision();
                self.schedule_commit(delay, revision, cx);
            }
        }
    }

    /// Ctrl+S: commits a saved pack now, or picks where an untitled draft goes.
    fn save_now(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor() else {
            return;
        };
        if editor.read(cx).pack().is_untitled() {
            self.save_to_file(false, None, cx);
        } else {
            self.commit(None, cx);
        }
    }

    /// Saves the pack to a file the author picks: an untitled draft's first save, or Save As.
    fn save_to_file(
        &mut self,
        save_as: bool,
        then_close: Option<CloseIntent>,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = self.editor().cloned() else {
            return;
        };
        if editor.read(cx).saving.is_some() {
            return;
        }
        let pack = editor.read(cx).pack().clone();
        let hold_imports = editor.read(cx).imports().hold();
        cx.spawn(async move |this, cx| {
            let saved = save_to_new_file(pack, save_as, hold_imports, &editor, cx).await;
            let _ = this.update(cx, |this, cx| {
                match saved {
                    Ok(Saved::Cancelled) => return,
                    // The new file is the open pack: edits from here on go to it. Running imports
                    // carry on into it once the editor is there, so what they add reaches the
                    // new session.
                    Ok(Saved::As(session, imports)) => {
                        this.replace_editor(*session, cx);
                        drop(imports);
                    }
                    Err(error) => {
                        tracing::warn!("couldn't save: {error:#}");
                        if let Some(editor) = this.editor() {
                            editor.update(cx, |editor, cx| {
                                editor.error = Some(format!("Couldn't save: {error:#}").into());
                                cx.notify();
                            });
                        }
                        return;
                    }
                }
                if let Some(intent) = then_close {
                    this.close(false, intent, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Compacts the pack a while after a save, if no other save has come along since and there's
    /// enough garbage to be worth it. Holds only a weak reference while it waits, so it never
    /// keeps a closed pack (and its lock) alive. Edits carry on while it runs, and a save cancels
    /// it.
    fn schedule_idle_compaction(
        &mut self,
        pack: std::sync::Weak<MediaPack>,
        cx: &mut Context<Self>,
    ) {
        self.idle_compaction += 1;
        let scheduled = self.idle_compaction;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(IDLE_COMPACTION_DELAY).await;
            let latest = this
                .update(cx, |this, _| this.idle_compaction == scheduled)
                .unwrap_or(false);
            let Some(pack) = pack.upgrade().filter(|_| latest) else {
                return;
            };
            let compacted =
                runtime::run(async move { pack.compact(CompactWhen::Idle, |_, _| {}).await }).await;
            match compacted {
                Ok(Ok(outcome)) => tracing::debug!(?outcome, "idle compaction"),
                Ok(Err(error)) | Err(error) => {
                    tracing::warn!("couldn't compact the pack: {error:#}")
                }
            }
        })
        .detach();
    }

    // ── Closing ─────────────────────────────────────────────────────────────────────────────

    fn request_close(&mut self, intent: CloseIntent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.editor() else {
            if intent == CloseIntent::Window {
                cx.quit();
            }
            return;
        };
        if editor.read(cx).saving.is_some() {
            return;
        }
        if editor.read(cx).importing() {
            editor.update(cx, |editor, cx| {
                editor.report("Stop the import before closing the pack.", cx)
            });
            return;
        }
        if editor.read(cx).pack().is_untitled() {
            self.confirm_close = Some(CloseDialog::Draft(intent));
            cx.notify();
        } else {
            // Commits what autosave hasn't yet, then closes.
            self.commit(Some(intent), cx);
        }
    }

    fn should_close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Screen::Compacting { pack, .. } = &self.screen {
            // Stop the compaction (the pack is already saved) and quit once it has.
            pack.cancel_compaction();
            self.quit_after_close = true;
            return false;
        }
        if self.editor().is_none() {
            return true;
        }
        // Closing the pack properly (committing it, or asking about a draft) quits afterwards.
        self.after_commit(window, cx, |this, window, cx| {
            this.request_close(CloseIntent::Window, window, cx)
        });
        false
    }

    /// Leaves the editor. `discard` deletes an untitled draft. A saved pack is committed first
    /// (see [`commit`](Self::commit)); whatever isn't stays in its working copy for next time.
    fn close(&mut self, discard: bool, intent: CloseIntent, cx: &mut Context<Self>) {
        self.confirm_close = None;
        self.autosave = Autosave::default();
        let Some(editor) = self.editor().cloned() else {
            return;
        };
        let pack = editor.read(cx).pack().clone();
        let imports_closed = editor.read(cx).imports().close();
        // The editor goes first, and its `Session` with it, so nothing writes while the pack shuts.
        self.screen = Screen::Busy("Closing...".into());
        drop(editor);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (sender, mut progress) = futures::channel::mpsc::unbounded::<(u64, u64)>();
            let work = runtime::run({
                let pack = pack.clone();
                async move {
                    imports_closed.await;
                    let draft = pack.draft_id();
                    let saved = pack.is_saved();
                    if discard {
                        pack.close_and_discard().await;
                    } else {
                        pack.close().await;
                    }
                    // A draft leaves the recent list when it's discarded, or when it was saved
                    // elsewhere and this copy has nothing new.
                    if let Some(id) = draft.filter(|_| discard || saved) {
                        let _ = recents::forget_draft(id);
                    }
                    // Closing is usually the step before a pack is shared, so the space its saves
                    // left behind goes now. Optional: skipping or failing leaves the saved pack.
                    let _awake = keep_awake::acquire("Compacting a pack").await;
                    let on_progress = move |done, total| {
                        let _ = sender.unbounded_send((done, total));
                    };
                    match pack.compact(CompactWhen::Closing, on_progress).await {
                        Ok(Compacted::Cancelled) => tracing::info!("compaction on close skipped"),
                        Ok(outcome) => tracing::debug!(?outcome, "compaction on close"),
                        Err(error) => {
                            tracing::warn!("couldn't compact the pack on close: {error:#}")
                        }
                    }
                }
            });
            let mut work = Box::pin(work).fuse();
            let closed = loop {
                futures::select_biased! {
                    result = work => break result,
                    update = progress.next() => {
                        if let Some((done, total)) = update {
                            let pack = pack.clone();
                            let _ = this.update(cx, |this, cx| {
                                this.screen = Screen::Compacting { pack, done, total };
                                cx.notify();
                            });
                        }
                    }
                }
            };
            if let Err(error) = closed {
                tracing::warn!("closing the pack failed: {error:#}");
            }
            let _ = this.update(cx, |this, cx| {
                if intent == CloseIntent::Window || this.quit_after_close {
                    cx.quit();
                    return;
                }
                this.screen = Screen::Start;
                this.refresh_recents(cx);
                cx.notify();
            });
        })
        .detach();
    }

    // ── Rendering ───────────────────────────────────────────────────────────────────────────

    fn start_screen(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let new = entity.clone();
        let pick = entity.clone();
        div()
            .size_full()
            .flex()
            .justify_center()
            .overflow_hidden()
            .child(
                div()
                    .w(px(560.))
                    .max_w_full()
                    .h_full()
                    .pt(px(64.))
                    .pb_6()
                    .px_6()
                    .flex()
                    .flex_col()
                    .gap_6()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(ui::page_title("Pack editor"))
                            .child(ui::hint(
                                "Packs hold the images, videos and audio Lewdware shows, and how it uses them.",
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                Button::new("new-pack", "New pack")
                                    .variant(Variant::Primary)
                                    .on_click(move |_, window, cx| {
                                        new.update(cx, |this, cx| this.open(Source::New, window, cx))
                                    }),
                            )
                            .child(
                                Button::new("open-pack", "Open pack...")
                                    .variant(Variant::Secondary)
                                    .on_click(move |_, window, cx| {
                                        pick.update(cx, |this, cx| {
                                            this.open(Source::Pick, window, cx)
                                        })
                                    }),
                            ),
                    )
                    .children(self.error.clone().map(|error| {
                        div()
                            .px_3()
                            .py_2()
                            .rounded(theme::RADIUS_MD)
                            .border_1()
                            .border_color(c(theme::DANGER_BORDER))
                            .bg(c(theme::DANGER_BG))
                            .text_color(c(theme::DANGER))
                            .text_size(px(13.))
                            .child(error)
                    }))
                    // The way in stays put; only the recent list scrolls (and shrinks), so
                    // no number of recent packs pushes anything off the window.
                    .child(self.edgeware_section(cx))
                    .child(self.recent_list(cx)),
            )
    }

    fn edgeware_section(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let import = cx.entity();
        ui::card().child(
            div()
                .px_3()
                .py_3()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(ui::label("Moving from Edgeware?"))
                        .child(ui::hint(
                            "Import an Edgeware pack and convert it into an editable Lewdware pack.",
                        )),
                )
                .child(
                    Button::new("import-edgeware", "Import Edgeware pack...")
                        .variant(Variant::Secondary)
                        .size(Size::Compact)
                        .on_click(move |_, window, cx| {
                            import.update(cx, |this, cx| {
                                this.open(Source::PickEdgeware, window, cx)
                            })
                        }),
                ),
        )
    }

    fn recent_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.recents.iter().enumerate().map(|(index, recent)| {
            let open = cx.entity();
            let remove = cx.entity();
            let source = match (&recent.path, &recent.draft_id) {
                (Some(path), _) => Some(Source::Path(PathBuf::from(path))),
                (None, Some(id)) => Uuid::parse_str(id).ok().map(Source::Draft),
                (None, None) => None,
            };
            let detail: SharedString = match &recent.path {
                Some(path) => path.clone().into(),
                None => "Draft, never saved".into(),
            };
            let path = recent.path.clone();
            let draft = recent
                .draft_id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok());
            let source = std::cell::RefCell::new(source);
            div()
                .id(("recent", index))
                .focus_ring_flat()
                .flex()
                .items_center()
                .gap_3()
                .px_3()
                .py_2()
                .cursor_pointer()
                .hover(|style| style.bg(c(theme::SURFACE_RAISED)))
                .on_click(move |_, window, cx| {
                    if let Some(source) = source.borrow_mut().take() {
                        open.update(cx, |this, cx| this.open(source, window, cx));
                    }
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(13.))
                                .font_weight(FontWeight::MEDIUM)
                                .truncate()
                                .child(recent.name.clone()),
                        )
                        .child(ui::readout(detail).truncate()),
                )
                .child(
                    Button::new(("remove-recent", index), "Remove")
                        .variant(Variant::Quiet)
                        .size(Size::Compact)
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            let path = path.clone();
                            remove.update(cx, |this, cx| this.remove_recent(path, draft, cx));
                        }),
                )
        });
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_2()
            .child(ui::section_title("Recent"))
            .child(if self.recents.is_empty() {
                ui::hint("Packs you open or create appear here.").into_any_element()
            } else {
                // The card sizes to its rows up to the space left, then its rows scroll.
                div()
                    .id("recent-scroll")
                    .flex()
                    .flex_col()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(ui::card().children(rows))
                    .into_any_element()
            })
    }

    fn remove_recent(&mut self, path: Option<String>, draft: Option<Uuid>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let removed = runtime::blocking(move || recents::remove(path.as_deref(), draft)).await;
            let _ = this.update(cx, |this, cx| {
                if let Err(error) = removed.and_then(|r| r) {
                    this.error = Some(format!("Couldn't remove that: {error:#}").into());
                }
                this.refresh_recents(cx);
            });
        })
        .detach();
    }

    fn close_dialog(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let dialog = self.confirm_close.as_ref()?;
        let name = self.editor()?.read(cx).pack().title();
        let dismiss = |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            this.confirm_close = None;
            this.pending_document = None;
            window.focus(&this.focus, cx);
            cx.notify();
        };
        let (cancel, close) = (cx.entity(), cx.entity());
        let cancel = DialogAction::new("Cancel", Variant::Secondary, move |_, window, cx| {
            cancel.update(cx, |this, cx| dismiss(this, window, cx))
        });
        let (title, body, actions) = match dialog {
            &CloseDialog::Draft(intent) => {
                let (delete, keep, save) = (cx.entity(), cx.entity(), cx.entity());
                (
                    "Keep this draft?".to_string(),
                    format!(
                        "\"{name}\" hasn't been saved to a file yet. Keep it as a draft to come \
                         back to from Recent, or delete it."
                    ),
                    vec![
                        cancel,
                        DialogAction::new("Delete draft", Variant::Destructive, move |_, _, cx| {
                            delete.update(cx, |this, cx| this.close(true, intent, cx))
                        }),
                        DialogAction::new("Keep draft", Variant::Secondary, move |_, _, cx| {
                            keep.update(cx, |this, cx| this.close(false, intent, cx))
                        }),
                        DialogAction::new("Save...", Variant::Primary, move |_, _, cx| {
                            save.update(cx, |this, cx| {
                                this.confirm_close = None;
                                this.save_to_file(false, Some(intent), cx);
                            })
                        }),
                    ],
                )
            }
            CloseDialog::SaveFailed(intent, error) => {
                let intent = *intent;
                let (anyway, retry) = (cx.entity(), cx.entity());
                (
                    format!("Couldn't save \"{name}\""),
                    format!(
                        "{error}\n\nThe latest changes are kept on this computer, and are saved \
                         the next time the pack is opened."
                    ),
                    vec![
                        cancel,
                        DialogAction::new("Close anyway", Variant::Secondary, move |_, _, cx| {
                            anyway.update(cx, |this, cx| this.close(false, intent, cx))
                        }),
                        DialogAction::new("Try again", Variant::Primary, move |_, _, cx| {
                            retry.update(cx, |this, cx| {
                                this.confirm_close = None;
                                this.commit(Some(intent), cx);
                            })
                        }),
                    ],
                )
            }
        };
        Some(ui::dialog(
            title,
            body,
            actions,
            move |window, cx| close.update(cx, |this, cx| dismiss(this, window, cx)),
            &self.dialog_focus,
            window,
        ))
    }

    /// While the pack is being saved to a new file: its progress, over everything, so nothing is
    /// edited until the editor is on the new file (see [`SaveProgress`]).
    fn save_modal(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let editor = self.editor()?;
        let Some(progress) = editor.read(cx).saving else {
            if self.save_modal_focused {
                self.save_modal_focused = false;
                window.focus(&self.focus, cx);
            }
            return None;
        };
        let name = editor.read(cx).pack().title();
        if !self.save_modal_focused {
            self.save_modal_focused = true;
        }
        let status = match (progress.copied * 100).checked_div(progress.total) {
            Some(percent) => format!("Copying media... {percent}%"),
            None => "Saving...".to_string(),
        };
        Some(ui::dialog_window(
            format!("Saving \"{name}\""),
            px(360.),
            div().p_4().child(ui::readout(status)),
            |_, _| {},
            &self.dialog_focus,
            window,
        ))
    }

    /// "Name - Lewdware pack editor". No unsaved marker: autosave keeps the file current.
    fn update_title(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = match self.editor() {
            Some(editor) => window_title(&editor.read(cx).pack().title()),
            None => APP_TITLE.to_string(),
        };
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }
    }
}
impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.advance_document(window, cx);
        let body = match &self.screen {
            Screen::Start => self.start_screen(cx).into_any_element(),
            Screen::Busy(message) => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(ui::readout(message.clone()))
                .into_any_element(),
            Screen::Editor { shell, .. } => shell.clone().into_any_element(),
            Screen::Compacting { pack, done, total } => {
                let percent = (*done * 100).checked_div(*total).unwrap_or(0);
                let pack = pack.clone();
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .items_center()
                    .justify_center()
                    .child(ui::readout(format!(
                        "Removing unused space from the pack... {percent}%"
                    )))
                    .child(
                        Button::new("skip-compaction", "Skip")
                            .variant(Variant::Secondary)
                            .on_click(move |_, _, _| pack.cancel_compaction()),
                    )
                    .into_any_element()
            }
        };
        self.update_title(window, cx);
        let dialog = self.close_dialog(window, cx);
        let save_modal = self.save_modal(window, cx);
        let stale_draft = self.stale_draft_dialog(window, cx);
        let update_banner = self.update_banner(cx);

        ui::leave_field_on_outside_press(ui::select_all_on_double_click(div()), self.focus.clone())
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Undo, _, cx| {
                if let Some(editor) = this.editor().filter(|e| e.read(cx).saving.is_none()) {
                    editor.update(cx, |editor, cx| editor.undo(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &Redo, _, cx| {
                if let Some(editor) = this.editor().filter(|e| e.read(cx).saving.is_none()) {
                    editor.update(cx, |editor, cx| editor.redo(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &Save, window, cx| {
                this.after_commit(window, cx, |this, _, cx| this.save_now(cx))
            }))
            .on_action(cx.listener(|this, _: &SaveAs, window, cx| {
                this.after_commit(window, cx, |this, _, cx| this.save_to_file(true, None, cx))
            }))
            .on_action(cx.listener(|this, _: &ClosePack, window, cx| {
                this.after_commit(window, cx, |this, window, cx| {
                    this.request_close(CloseIntent::Pack, window, cx)
                })
            }))
            .on_action(cx.listener(|this, _: &ImportFiles, _, cx| this.pick_import(false, cx)))
            .on_action(cx.listener(|this, _: &ImportFolder, _, cx| this.pick_import(true, cx)))
            .on_action(
                cx.listener(|this, _: &NewPack, window, cx| this.open(Source::New, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &OpenPack, window, cx| this.open(Source::Pick, window, cx)),
            )
            .relative()
            .size_full()
            .bg(c(theme::BG))
            .text_color(c(theme::TEXT))
            .text_size(px(13.))
            .font_family(theme::FONT_SANS)
            .flex()
            .flex_col()
            .children(update_banner)
            .child(div().relative().flex_1().min_h_0().w_full().child(body))
            .children(dialog)
            .children(save_modal)
            .children(stale_draft)
    }
}

fn window_title(name: &str) -> String {
    format!("{name} - {APP_TITLE}")
}

/// How long autosave waits before trying again after `failures` commits have failed in a row.
fn retry_delay(failures: u32) -> Duration {
    AUTOSAVE_RETRY_FIRST
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(AUTOSAVE_RETRY_CAP)
}

fn busy_message(source: &Source) -> SharedString {
    match source {
        Source::New => "Creating a pack...".into(),
        Source::Edgeware(_) | Source::PickEdgeware => "Converting the Edgeware pack...".into(),
        _ => "Opening pack...".into(),
    }
}

/// Opens or creates the pack and its session. `Ok(None)` when the author cancelled the picker.
async fn open_session(
    source: Source,
    this: &WeakEntity<Root>,
    cx: &mut AsyncApp,
) -> anyhow::Result<Option<Opened>> {
    let data_dir = dirs::data_dir().ok_or_else(|| anyhow!("Couldn't find the data directory"))?;
    let source = match source {
        Source::Pick | Source::PickEdgeware => {
            let edgeware = matches!(source, Source::PickEdgeware);
            let picked = runtime::run(async move {
                let dialog = rfd::AsyncFileDialog::new();
                let dialog = if edgeware {
                    dialog
                        .set_title("Select an Edgeware pack (.zip)")
                        .add_filter("Zip archive", &["zip"])
                } else {
                    dialog
                        .set_title("Open pack")
                        .add_filter("Lewdware pack", &["lwpack"])
                };
                dialog
                    .pick_file()
                    .await
                    .map(|file| file.path().to_path_buf())
            })
            .await?;
            let Some(path) = picked else {
                return Ok(None);
            };
            let source = if edgeware {
                Source::Edgeware(path)
            } else {
                Source::Path(path)
            };
            // Choosing isn't opening: no message until there's something to open.
            let message = busy_message(&source);
            let _ = this.update(cx, |this, cx| {
                this.screen = Screen::Busy(message);
                cx.notify();
            });
            source
        }
        source => source,
    };

    let (pack, edgeware) = runtime::run(async move {
        let (pack, edgeware) = match source {
            Source::New => (
                MediaPack::new_unsaved(
                    &data_dir,
                    UNTITLED_TITLE,
                    shared::user_config::default_author(),
                )
                .await?,
                None,
            ),
            Source::Path(path) => (MediaPack::open(path, &data_dir).await?, None),
            Source::Draft(id) => (MediaPack::recover_unsaved(&data_dir, id).await?, None),
            Source::Edgeware(path) => {
                let draft = create_from_edgeware(&path, &data_dir)
                    .await
                    .context("Couldn't import the Edgeware pack")?;
                (draft.pack, Some((draft.media, draft.warnings)))
            }
            Source::Pick | Source::PickEdgeware => unreachable!("resolved to a path above"),
        };
        match pack.path() {
            Some(path) => recents::remember_pack(path, pack.title())?,
            None => recents::remember_draft(
                pack.draft_id().expect("an untitled pack is a draft"),
                pack.title(),
            )?,
        }
        anyhow::Ok((pack, edgeware))
    })
    .await??;

    // Work an earlier session didn't commit (a crash) is kept, and autosave commits it.
    let discarded_stale_draft = pack.discarded_stale_draft();
    let session = runtime::blocking(move || Session::open(Arc::new(pack)))
        .await?
        .context("Couldn't read the pack's media")?;
    Ok(Some(Opened {
        session,
        edgeware,
        discarded_stale_draft,
    }))
}

enum Saved {
    Cancelled,
    /// Saved to a new file, which is now the open pack. The running imports are pointed at it,
    /// and held until the editor has moved onto it.
    As(Box<Session>, HeldImports),
}

/// Saves the open pack to a file the author picks: a draft's first save, or Save As. Progress is
/// shown on the editor while it runs.
async fn save_to_new_file(
    pack: Arc<MediaPack>,
    save_as: bool,
    hold_imports: impl std::future::Future<Output = HeldImports> + Send + 'static,
    editor: &Entity<Editor>,
    cx: &mut AsyncApp,
) -> anyhow::Result<Saved> {
    let destination = {
        let suggested = format!("{}.lwpack", sanitize_file_name(&pack.title()));
        let title = if save_as { "Save pack as" } else { "Save pack" };
        let picked = runtime::run(async move {
            rfd::AsyncFileDialog::new()
                .set_title(title)
                .add_filter("Lewdware pack", &["lwpack"])
                .set_file_name(suggested)
                .save_file()
                .await
                .map(|file| file.path().to_path_buf())
        })
        .await?;
        match picked {
            Some(path) => path,
            None => return Ok(Saved::Cancelled),
        }
    };

    let set_progress = |progress: Option<SaveProgress>, cx: &mut AsyncApp| {
        editor.update(cx, |editor, cx| {
            editor.saving = progress;
            cx.notify();
        });
    };
    set_progress(Some(SaveProgress::default()), cx);

    // Saving somewhere new reopens the pack there. A running import isn't waited for: the file
    // it's adding now goes in first, then it's held (encoding carries on) and handed the new pack
    // below. Nothing new starts meanwhile: the editor takes no imports while saving.
    let mut imports = match runtime::run(hold_imports).await {
        Ok(held) => held,
        Err(error) => {
            set_progress(None, cx);
            return Err(error);
        }
    };

    let (sender, mut progress) = futures::channel::mpsc::unbounded::<SaveProgress>();
    let on_progress = move |copied, total| {
        let _ = sender.unbounded_send(SaveProgress { copied, total });
    };
    let work = {
        let pack = pack.clone();
        let destination = destination.clone();
        runtime::run(async move {
            let _awake = keep_awake::acquire("Saving a pack").await;
            pack.save_as(&destination, on_progress).await
        })
    };
    let mut work = Box::pin(work).fuse();
    let saved = loop {
        futures::select_biased! {
            result = work => break result,
            update = progress.next() => {
                if let Some(update) = update {
                    set_progress(Some(update), cx);
                }
            }
        }
    };
    set_progress(None, cx);
    let Some(new_pack) = saved?? else {
        // Saving to the file it already is: that's a commit.
        if let Some(path) = pack.path() {
            recents::remember_pack(path, pack.title())?;
        }
        return Ok(Saved::Cancelled);
    };

    let was_untitled = pack.is_untitled();
    if let Some(id) = pack.draft_id() {
        recents::forget_draft(id)?;
    }
    if let Some(path) = new_pack.path() {
        recents::remember_pack(path, new_pack.title())?;
    }
    let new_pack = Arc::new(new_pack);
    imports.retarget(new_pack.clone());
    let session = runtime::blocking(move || Session::open(new_pack)).await??;
    if !was_untitled {
        // The old file stays at its last commit; its working copy, and anything it imported
        // since, go.
        runtime::run(async move { pack.close_and_discard().await }).await?;
    }
    Ok(Saved::As(Box::new(session), imports))
}

/// A pack name as a file name: Windows' reserved characters (the strictest set) become `_`.
fn sanitize_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if r#"<>:"/\|?*"#.contains(c) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    match cleaned.trim() {
        "" => UNTITLED_TITLE.to_string(),
        trimmed => trimmed.to_string(),
    }
}
