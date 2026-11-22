//! One media tab (Popups, Audio or All media): the toolbar, the files as a grid of thumbnails (an
//! audio list in Audio), the inspector, and the removal dialog and viewer. Ported from
//! `pack-editor/src/lib/MediaGrid.svelte`, `AudioList.svelte`, `MediaToolbar.svelte` and
//! `mediaSelection.svelte.ts`.
//!
//! Both layouts are a `uniform_list` of fixed-height rows, so only what's on screen is built,
//! whatever the size of the pack. The grid is `grid`'s, shared with a stage's Content tab.
//!
//! Selection and filters are this tab's own (`TabState`), restored when the shell makes the view
//! again. The list itself is recomputed only when the media or the filters change, not per frame.

use std::collections::BTreeSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::*;
use gpui_kit::Focusable as _;
use gpui_kit::{
    canvas, div, px, relative, AnyView, App, ClickEvent, Context, Entity, FocusHandle, FontWeight,
    KeyDownEvent, KeyUpEvent, MouseButton, ScrollStrategy, SharedString, Subscription, Task,
    Window,
};
use pack_editor_core::changes::Scope;
use pack_editor_core::pack::MediaFile;
use pack_editor_core::session::library::{
    grid_step, is_popup_audio, label_names, KindFilter, LabelKind, MediaFilter, MediaTab,
    RoleFilter, Selection, SortKey, Step,
};
use shared::encode::FileInfo;

use super::grid::{MediaGrid, TileMark};
use super::inspector::{self, Inspector, InspectorEvent};
use super::viewer::{Viewer, ViewerEvent};
use super::{format_duration, format_size, TabState};
use crate::editor::{Editor, EditorEvent};
use crate::key_repeat::{KeyRepeater, Press};
use crate::menu::{ContextMenu, MenuEntry};
use crate::theme::{self, c};
use crate::ui::{
    self, Button, DialogAction, KeyboardFocus as _, Select, SelectOption, Size, Variant,
};

const AUDIO_ROW_H: f32 = 52.;

/// The gap between steps of a held arrow key: a step is a scroll and some thumbnails.
const REPEAT_STEP_MS: u64 = 60;

pub(crate) fn create(
    tab: MediaTab,
    editor: Entity<Editor>,
    window: &mut Window,
    cx: &mut App,
) -> AnyView {
    cx.new(|cx| MediaBrowser::new(tab, editor, window, cx))
        .into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Menu {
    Tags,
    Artists,
}

pub(crate) struct MediaBrowser {
    tab: MediaTab,
    editor: Entity<Editor>,
    filter: MediaFilter,
    selection: Selection,
    /// The tab's files after its filters, in order. Shared with the list's render closure.
    list: Rc<Vec<u64>>,
    /// How many files the tab has before its filters.
    total: usize,
    grid: MediaGrid,
    focus: FocusHandle,
    search: Entity<InputState>,
    inspector: Entity<Inspector>,
    viewer: Option<Entity<Viewer>>,
    removing: Option<Removal>,
    dialog_focus: FocusHandle,
    menu: Option<Menu>,
    /// The right-click menu: where it opened, and the file it was opened on.
    context: Option<(gpui_kit::Point<gpui_kit::Pixels>, Option<u64>)>,
    reveal: Option<u64>,
    /// Where the list was scrolled to when the tab was last left, to go back to once the list
    /// has been laid out. Not when a link asks for a file (`reveal`).
    restore_scroll: Option<f32>,
    /// Paces a held arrow key; `held_step` is what its next beat does.
    repeater: KeyRepeater,
    held_step: Option<(Step, bool, bool)>,
    repeat_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

struct Removal {
    ids: Vec<u64>,
    /// The slots removing these files would also empty ("Wallpaper", ...).
    clears: Vec<String>,
}

impl MediaBrowser {
    fn new(
        tab: MediaTab,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let state = super::load_tab(editor.entity_id(), tab, cx);
        let search = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(if tab == MediaTab::Audio {
                    "Search audio..."
                } else {
                    "Search media..."
                })
                .default_value(state.filter.query.clone())
        });
        let inspector = cx.new(|cx| Inspector::new(tab, editor.clone(), window, cx));

        let mut subscriptions = vec![
            cx.subscribe_in(
                &editor,
                window,
                |this, _, event: &EditorEvent, window, cx| {
                    let EditorEvent::Changed(changes) = event;
                    if changes
                        .scopes
                        .intersects(Scope::Media | Scope::Tags | Scope::Artists)
                    {
                        this.refresh(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &search,
                window,
                |this, input, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        // A pasted path, or invisible characters riding along with a name,
                        // would match nothing: the field shows what's actually searched for.
                        let typed = input.read(cx).value().to_string();
                        let query = pack_editor_core::session::library::search_query(&typed);
                        if query != typed {
                            input.update(cx, |input, cx| {
                                input.replace_all(query.clone(), window, cx)
                            });
                        }
                        this.filter.query = query;
                        this.refresh(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &inspector,
                window,
                |this, _, event: &InspectorEvent, window, cx| match event {
                    InspectorEvent::Remove(ids) => this.request_removal(ids.clone(), window, cx),
                    InspectorEvent::View(id) => this.open_viewer(*id, window, cx),
                },
            ),
        ];
        subscriptions.extend(ui::track_focus_of(&search, window, cx));
        if tab == MediaTab::Audio {
            // The rows' play buttons show what the inspector's player is doing.
            let player = inspector.read(cx).player().clone();
            subscriptions.push(cx.observe(&player, |_, _, cx| cx.notify()));
        }
        // The shell drops this view when another is shown: keep what the author set up here, and
        // take the thumbnails out of the atlas.
        subscriptions.push(cx.on_release_in(window, |this, window, cx| {
            this.grid.release(window);
            let state = TabState {
                filter: this.filter.clone(),
                selection: this.selection.clone(),
                reveal: None,
                scroll: this.grid.scroll_offset(),
            };
            super::store_tab(this.editor.entity_id(), this.tab, state, cx);
        }));

        let mut browser = Self {
            tab,
            editor,
            filter: state.filter,
            selection: state.selection,
            list: Rc::new(Vec::new()),
            total: 0,
            grid: MediaGrid::new(),
            // A tab stop: the arrows, Space and Delete act on the grid while it has focus.
            focus: cx.focus_handle().tab_stop(true),
            search,
            inspector,
            viewer: None,
            removing: None,
            dialog_focus: cx.focus_handle(),
            menu: None,
            context: None,
            reveal: state.reveal,
            restore_scroll: (state.reveal.is_none() && state.scroll > 0.).then_some(state.scroll),
            repeater: KeyRepeater::new(Duration::from_millis(REPEAT_STEP_MS)),
            held_step: None,
            repeat_task: None,
            _subscriptions: subscriptions,
        };
        browser.refresh(window, cx);
        window.focus(&browser.focus, cx);
        browser
    }

    // ── The list and the selection ──────────────────────────────────────────────────────────

    /// Recomputes the list from the index and the filters, and keeps the selection, inspector and
    /// viewer in step with it.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.editor.read(cx).session();
        let media = session.media();
        self.total = media.iter().filter(|file| self.tab.includes(file)).count();
        let list = self.filter.apply(self.tab, media.iter());
        self.selection.retain(&list);
        self.list = Rc::new(list);
        if let Some(viewer) = &self.viewer {
            let list = self.list.clone();
            viewer.update(cx, |viewer, cx| viewer.sync(&list, window, cx));
        }
        self.sync_inspector(window, cx);
        cx.notify();
    }

    fn sync_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids = self.selection.ordered(&self.list);
        let primary = self.selection.primary;
        self.inspector.update(cx, |inspector, cx| {
            inspector.set_selection(ids, primary, window, cx)
        });
        cx.notify();
    }

    fn set_filter(
        &mut self,
        change: impl FnOnce(&mut MediaFilter),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        change(&mut self.filter);
        self.refresh(window, cx);
    }

    fn clear_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.clear();
        self.search
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.refresh(window, cx);
    }

    fn columns(&self) -> usize {
        match self.tab {
            MediaTab::Audio => 1,
            _ => self.grid.columns(),
        }
    }

    fn scroll_to(&self, id: u64) {
        if let Some(index) = self.list.iter().position(|&other| other == id) {
            self.grid
                .scroll_handle()
                .scroll_to_item(index / self.columns(), ScrollStrategy::Nearest);
        }
    }

    fn click(&mut self, id: u64, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.menu = None;
        if event.click_count() >= 2 {
            self.selection.select_single(id);
            self.sync_inspector(window, cx);
            self.open_viewer(id, window, cx);
            return;
        }
        let modifiers = event.modifiers();
        self.selection
            .click(&self.list, id, modifiers.shift, modifiers.secondary(cx));
        self.sync_inspector(window, cx);
    }

    /// Moves the selection one step: the arrows, Home and End.
    fn take_step(
        &mut self,
        (step, shift, secondary): (Step, bool, bool),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let from = self
            .selection
            .active
            .and_then(|id| self.list.iter().position(|&other| other == id));
        if let Some(to) = grid_step(step, from, self.list.len(), self.columns()) {
            self.selection.move_to(&self.list, to, shift, secondary);
            self.grid
                .scroll_handle()
                .scroll_to_item(to / self.columns(), ScrollStrategy::Nearest);
            self.sync_inspector(window, cx);
        }
    }

    /// Steps at the repeater's pace while a key is held.
    fn start_repeat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let interval = self.repeater.interval();
        self.repeat_task = Some(cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor().timer(interval).await;
            let go = this.update_in(cx, |this, window, cx| {
                if !this.repeater.tick(Instant::now()) {
                    return false;
                }
                if let Some(held) = this.held_step {
                    this.take_step(held, window, cx);
                }
                true
            });
            if !matches!(go, Ok(true)) {
                break;
            }
        }));
    }

    fn key_up(&mut self, event: &KeyUpEvent) {
        if self.repeater.release(&event.keystroke.key) {
            self.repeat_task = None;
            self.held_step = None;
        }
    }

    /// An Audio row's play button: the inspector's player plays this file (selecting it, so the
    /// player and the list agree), or pauses it if it's the one playing.
    fn toggle_row_play(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if self.selection.len() != 1 || self.selection.primary != Some(id) {
            self.selection.select_single(id);
            self.sync_inspector(window, cx);
        }
        self.inspector
            .update(cx, |inspector, cx| inspector.toggle_play(id, cx));
        cx.notify();
    }

    // ── The right-click menu ────────────────────────────────────────────────────────────────

    /// Opens the menu at `position`, over file `id` or empty space. A file outside the selection
    /// becomes the selection first, as in a file manager.
    fn open_context(
        &mut self,
        id: Option<u64>,
        position: gpui_kit::Point<gpui_kit::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        self.menu = None;
        if let Some(id) = id.filter(|id| !self.selection.contains(*id)) {
            self.selection.select_single(id);
            self.sync_inspector(window, cx);
        }
        self.context = Some((position, id));
        cx.notify();
    }

    fn close_context(&mut self, cx: &mut Context<Self>) {
        if self.context.take().is_some() {
            cx.notify();
        }
    }

    fn context_menu(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (position, file) = self.context?;
        let entity = cx.entity();
        let act = |run: fn(&mut Self, &mut Window, &mut Context<Self>)| {
            let entity = entity.clone();
            move |window: &mut Window, cx: &mut App| {
                entity.update(cx, |this, cx| run(this, window, cx))
            }
        };
        let session = self.editor.read(cx).session();
        let selected = self.selection.ordered(&self.list);
        let count = selected.len();
        let mut entries = Vec::new();
        if let Some(file) = file.and_then(|id| session.media().get(id)) {
            let name = file.file_name.clone();
            entries.push(MenuEntry::item("Copy file name", move |_, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(name.clone()))
            }));
            entries.push(MenuEntry::Separator);
        }
        // The viewer is where every per-popup setting is edited, and it is a one-file surface;
        // this is how a selection reaches it (opened over several, it walks them all). Popups
        // only, and only over media that can be a popup.
        let popup = self.tab == MediaTab::Popups
            && selected
                .iter()
                .filter_map(|id| session.media().get(*id))
                .any(|file| !matches!(file.file_info, FileInfo::Audio { .. }));
        if popup {
            entries.push(MenuEntry::item(
                if count == 1 {
                    "Edit popup...".to_string()
                } else {
                    format!("Edit {count} popups...")
                },
                act(|this, window, cx| {
                    if let Some(id) = this.selection.active.or(this.selection.primary) {
                        this.open_viewer(id, window, cx);
                    }
                }),
            ));
            entries.push(MenuEntry::Separator);
        }
        if count > 0 {
            entries.push(MenuEntry::item(
                if count == 1 {
                    "Remove item".to_string()
                } else {
                    format!("Remove {count} items")
                },
                act(|this, window, cx| {
                    let ids = this.selection.ordered(&this.list);
                    this.request_removal(ids, window, cx)
                }),
            ));
            entries.push(MenuEntry::Separator);
        }
        entries.push(
            MenuEntry::item(
                "Select all",
                act(|this, window, cx| {
                    this.selection.select_all(&this.list);
                    this.sync_inspector(window, cx);
                }),
            )
            .disabled(self.list.is_empty()),
        );
        if count > 0 {
            entries.push(MenuEntry::item(
                "Clear selection",
                act(|this, window, cx| this.clear_selection(window, cx)),
            ));
        }
        let close = cx.entity();
        Some(ContextMenu::new(position, entries, move |_, cx| {
            close.update(cx, |this, cx| this.close_context(cx))
        }))
    }

    fn clear_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.selection.clear();
        self.sync_inspector(window, cx);
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Keys typed into the inspector's fields bubble through here too; they aren't ours.
        if !self.focus.is_focused(window) {
            return;
        }
        let keystroke = &event.keystroke;
        let secondary = keystroke.modifiers.secondary(cx);
        let step = match keystroke.key.as_str() {
            "left" if self.tab != MediaTab::Audio => Some(Step::Left),
            "right" if self.tab != MediaTab::Audio => Some(Step::Right),
            "up" => Some(Step::Up),
            "down" => Some(Step::Down),
            "home" => Some(Step::Home),
            "end" => Some(Step::End),
            _ => None,
        };
        if let Some(step) = step {
            cx.stop_propagation();
            let held = (step, keystroke.modifiers.shift, secondary);
            // Held keys step on the clock, not once per repeat (see `key_repeat`).
            let press = self
                .repeater
                .press(&keystroke.key, event.is_held, Instant::now());
            self.held_step = Some(held);
            match press {
                Press::Ignore => {}
                Press::Step => self.take_step(held, window, cx),
                Press::StepAndStart => {
                    self.take_step(held, window, cx);
                    self.start_repeat(window, cx);
                }
            }
            return;
        }
        match keystroke.key.as_str() {
            "escape" => {
                cx.stop_propagation();
                self.menu = None;
                self.context = None;
                self.clear_selection(window, cx);
            }
            "space" => {
                if let Some(active) = self.selection.active {
                    cx.stop_propagation();
                    self.selection.toggle(active);
                    if self.selection.anchor.is_none() {
                        self.selection.anchor = Some(active);
                    }
                    self.sync_inspector(window, cx);
                }
            }
            "a" if secondary => {
                cx.stop_propagation();
                self.selection.select_all(&self.list);
                self.sync_inspector(window, cx);
            }
            "delete" | "backspace" if !self.selection.is_empty() => {
                cx.stop_propagation();
                let ids = self.selection.ordered(&self.list);
                self.request_removal(ids, window, cx);
            }
            "enter" => {
                if let Some(active) = self.selection.active {
                    cx.stop_propagation();
                    self.open_viewer(active, window, cx);
                }
            }
            _ => {}
        }
    }

    // ── Removing ────────────────────────────────────────────────────────────────────────────

    fn request_removal(&mut self, ids: Vec<u64>, _window: &mut Window, cx: &mut Context<Self>) {
        let session = self.editor.read(cx).session();
        let ids: Vec<u64> = ids
            .into_iter()
            .filter(|id| session.media().get(*id).is_some())
            .collect();
        if ids.is_empty() {
            return;
        }
        let mut clears = BTreeSet::new();
        for &id in &ids {
            for usage in session.media_usage(id).unwrap_or_default() {
                clears.insert(usage.label);
            }
        }
        self.removing = Some(Removal {
            ids,
            clears: clears.into_iter().collect(),
        });
        cx.notify();
    }

    fn cancel_removal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.removing = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn confirm_removal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(removal) = self.removing.take() else {
            return;
        };
        self.editor.update(cx, |editor, cx| {
            editor.apply(cx, |session| session.remove_files(&removal.ids))
        });
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn removal_dialog(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let removal = self.removing.as_ref()?;
        let count = removal.ids.len();
        let name = (count == 1)
            .then(|| self.editor.read(cx).session().media().get(removal.ids[0]))
            .flatten()
            .map(|file| file.file_name.clone());
        let mut description = match name {
            Some(name) => format!("\"{name}\" will be removed from this pack."),
            None => format!("These {count} media items will be removed from this pack."),
        };
        if !removal.clears.is_empty() {
            description.push_str(&format!(
                " This also clears {}.",
                list_words(&removal.clears)
            ));
        }
        description.push_str(if count == 1 {
            " The original file on your computer will not be deleted."
        } else {
            " The original files on your computer will not be deleted."
        });
        let (cancel, confirm, close) = (cx.entity(), cx.entity(), cx.entity());
        Some(ui::dialog(
            if count == 1 {
                "Remove media from pack?".to_string()
            } else {
                format!("Remove {count} items from pack?")
            },
            description,
            vec![
                DialogAction::new("Cancel", Variant::Secondary, move |_, window, cx| {
                    cancel.update(cx, |this, cx| this.cancel_removal(window, cx))
                }),
                DialogAction::new(
                    if count == 1 {
                        "Remove item".to_string()
                    } else {
                        format!("Remove {count} items")
                    },
                    Variant::Destructive,
                    move |_, window, cx| {
                        confirm.update(cx, |this, cx| this.confirm_removal(window, cx))
                    },
                ),
            ],
            move |window, cx| close.update(cx, |this, cx| this.cancel_removal(window, cx)),
            &self.dialog_focus,
            window,
        ))
    }

    // ── The viewer ──────────────────────────────────────────────────────────────────────────

    fn open_viewer(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        // Opened over a selection of several, it walks the selection; otherwise the whole list.
        let selected = self.selection.ordered(&self.list);
        let walking_selection = selected.len() > 1 && selected.contains(&id);
        let ids = if walking_selection {
            selected
        } else {
            self.list.to_vec()
        };
        if !ids.contains(&id) {
            return;
        }
        let editor = self.editor.clone();
        let viewer =
            cx.new(|cx| Viewer::new(editor, self.tab, ids, id, walking_selection, window, cx));
        let subscription = cx.subscribe_in(
            &viewer,
            window,
            |this, _, event: &ViewerEvent, window, cx| match event {
                ViewerEvent::Close => this.close_viewer(window, cx),
                ViewerEvent::Moved(id) => {
                    this.selection.active = Some(*id);
                    if this.selection.len() <= 1 {
                        this.selection.select_single(*id);
                        this.sync_inspector(window, cx);
                    }
                    this.scroll_to(*id);
                    cx.notify();
                }
            },
        );
        self._subscriptions.push(subscription);
        viewer.update(cx, |viewer, cx| viewer.focus(window, cx));
        self.viewer = Some(viewer);
        cx.notify();
    }

    fn close_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Dropping the entity stops its preview and frees its image (`media-gpui`).
        self.viewer = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    // ── Rendering ───────────────────────────────────────────────────────────────────────────

    fn filter_menu(&self, menu: Menu, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (label, selected, kind) = match menu {
            Menu::Tags => ("Tags", &self.filter.tags, LabelKind::Tags),
            Menu::Artists => ("Artists", &self.filter.artists, LabelKind::Artists),
        };
        let open = self.menu == Some(menu);
        let count = selected.len();
        let names = if open {
            label_names(self.editor.read(cx).session().media(), kind)
        } else {
            Vec::new()
        };
        let toggle = cx.entity();
        let close = cx.entity();
        let trigger = div()
            .id(SharedString::from(format!("filter-{label}")))
            .focus_ring()
            .h(theme::CONTROL_COMPACT)
            .px(px(10.))
            .flex()
            .items_center()
            .gap(px(6.))
            .rounded(theme::RADIUS_MD)
            .border_1()
            .border_color(c(if count > 0 {
                theme::ACCENT_HOVER
            } else {
                theme::BORDER_STRONG
            }))
            .bg(c(theme::SURFACE))
            .text_size(px(12.))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .hover(|style| style.bg(c(theme::SURFACE_RAISED)))
            .child(label)
            .when(count > 0, |this| {
                this.child(ui::readout(count.to_string()).text_color(c(theme::TEXT)))
            })
            .on_click(move |_, _, cx| {
                toggle.update(cx, |this, cx| {
                    this.menu = if this.menu == Some(menu) {
                        None
                    } else {
                        Some(menu)
                    };
                    cx.notify();
                })
            });
        let popover = open.then(|| {
            let entity = cx.entity();
            let selected = selected.clone();
            let layer = crate::ui::floating(
                theme::CONTROL_COMPACT + px(4.),
                false,
                div()
                    .id(SharedString::from(format!("filter-menu-{label}")))
                    .occlude()
                    .w(px(220.))
                    .max_h(px(280.))
                    .overflow_y_scrollbar()
                    .p_1()
                    .rounded(theme::RADIUS_MD)
                    .border_1()
                    .border_color(c(theme::BORDER_STRONG))
                    .bg(c(theme::SURFACE_RAISED))
                    .shadow(vec![gpui_kit::BoxShadow {
                        color: theme::shadow_pop(),
                        offset: gpui_kit::point(px(4.), px(4.)),
                        blur_radius: px(0.),
                        spread_radius: px(0.),
                        inset: false,
                    }])
                    .when(names.is_empty(), |this| {
                        this.child(div().px_2().py(px(6.)).child(ui::hint(match menu {
                            Menu::Tags => "No tags yet.",
                            Menu::Artists => "No artists yet.",
                        })))
                    })
                    .children(names.into_iter().enumerate().map(move |(index, name)| {
                        let checked = selected.contains(&name);
                        let entity = entity.clone();
                        div()
                            .id(("filter-option", index))
                            .focus_ring_flat()
                            .px_2()
                            .py(px(6.))
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded(theme::RADIUS_SM)
                            .text_size(px(12.))
                            .cursor_pointer()
                            .hover(|style| style.bg(c(theme::SURFACE_HIGHLIGHT)))
                            .child(ui::checkbox(checked))
                            .child(div().min_w_0().truncate().child(name.clone()))
                            .on_click(move |_, window, cx| {
                                let name = name.clone();
                                entity.update(cx, |this, cx| {
                                    this.set_filter(
                                        |filter| {
                                            let set = match menu {
                                                Menu::Tags => &mut filter.tags,
                                                Menu::Artists => &mut filter.artists,
                                            };
                                            if !set.remove(&name) {
                                                set.insert(name);
                                            }
                                        },
                                        window,
                                        cx,
                                    )
                                })
                            })
                    })),
            );
            let backdrop = ui::dismiss_layer("filter-menu-backdrop", window, move |_, cx| {
                close.update(cx, |this, cx| {
                    this.menu = None;
                    cx.notify();
                })
            });
            [backdrop.into_any_element(), layer.into_any_element()]
        });
        div()
            .relative()
            .child(trigger)
            .children(popover.into_iter().flatten())
    }

    fn toolbar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let search_focused = self.search.read(cx).focus_handle(cx).is_focused(window);
        let entity = cx.entity();
        let kind_or_role = if self.tab == MediaTab::Audio {
            let entity = entity.clone();
            Select::new(
                "audio-role-filter",
                self.filter.role,
                vec![
                    SelectOption::new(RoleFilter::All, "All roles"),
                    SelectOption::new(RoleFilter::Background, "Background"),
                    SelectOption::new(RoleFilter::Popup, "Popup"),
                ],
            )
            .on_change(move |role, window, cx| {
                entity.update(cx, |this, cx| {
                    this.set_filter(|f| f.role = role, window, cx)
                })
            })
            .into_any_element()
        } else {
            let entity = entity.clone();
            let mut options = vec![
                SelectOption::new(KindFilter::All, "All types"),
                SelectOption::new(KindFilter::Image, "Images"),
                SelectOption::new(KindFilter::Video, "Videos"),
            ];
            if self.tab == MediaTab::AllMedia {
                options.push(SelectOption::new(KindFilter::Audio, "Audio"));
            }
            Select::new("kind-filter", self.filter.kind, options)
                .on_change(move |kind, window, cx| {
                    entity.update(cx, |this, cx| {
                        this.set_filter(|f| f.kind = kind, window, cx)
                    })
                })
                .into_any_element()
        };
        let sort = {
            let entity = entity.clone();
            Select::new(
                "sort",
                (self.filter.sort, self.filter.descending),
                vec![
                    SelectOption::new((SortKey::Created, true), "Newest first"),
                    SelectOption::new((SortKey::Created, false), "Oldest first"),
                    SelectOption::new((SortKey::Name, false), "Name: A to Z"),
                    SelectOption::new((SortKey::Name, true), "Name: Z to A"),
                    SelectOption::new((SortKey::Size, true), "Largest first"),
                    SelectOption::new((SortKey::Size, false), "Smallest first"),
                ],
            )
            .on_change(move |(sort, descending), window, cx| {
                entity.update(cx, |this, cx| {
                    this.set_filter(
                        |f| {
                            f.sort = sort;
                            f.descending = descending;
                        },
                        window,
                        cx,
                    )
                })
            })
        };
        let visible = self.list.len();
        let noun = |n| if n == 1 { "file" } else { "files" };
        let count = if self.filter.is_active() && visible != self.total {
            format!("{visible} of {} {}", self.total, noun(self.total))
        } else {
            format!("{} {}", self.total, noun(self.total))
        };
        let clear = entity.clone();
        div()
            .flex_none()
            .min_h(px(48.))
            .px_4()
            .py(px(6.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(c(theme::BORDER))
            .child(ui::search_field(&self.search, search_focused).w(px(220.)))
            .child(div().mx_2().flex_none().flex().child(kind_or_role))
            .child(self.filter_menu(Menu::Tags, window, cx))
            .child(self.filter_menu(Menu::Artists, window, cx))
            .child(div().ml_2().flex_none().flex().child(sort))
            .when(self.filter.is_active(), |this| {
                this.child(
                    Button::new("clear-filters", "Clear filters")
                        .variant(Variant::Quiet)
                        .size(Size::Compact)
                        .on_click(move |_, window, cx| {
                            clear.update(cx, |this, cx| this.clear_filters(window, cx))
                        }),
                )
            })
            .child(div().flex_1())
            .child(ui::readout(count))
            .child(crate::shell::import_menu(
                self.editor.read(cx).saving.is_some(),
            ))
    }

    fn empty(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let filtered = self.total > 0;
        let entity = cx.entity();
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .p_6()
            .child(ui::label(if filtered {
                "No matching media"
            } else if self.tab == MediaTab::Audio {
                "No audio in this pack yet"
            } else {
                "Nothing here yet"
            }))
            .child(ui::hint(if filtered {
                "Nothing matches the current search, type, tag or artist filters."
            } else {
                "Import files or a folder, or drop them onto the window."
            }))
            .when(filtered, |this| {
                this.child(
                    Button::new("empty-clear-filters", "Clear filters")
                        .size(Size::Compact)
                        .on_click(move |_, window, cx| {
                            entity.update(cx, |this, cx| this.clear_filters(window, cx))
                        }),
                )
            })
    }

    /// The thumbnail grid: rows of tiles, only the visible rows built.
    fn grid(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.grid.render(
            "media-rows",
            self.list.clone(),
            &self.selection,
            self.focus.is_focused(window),
            &self.editor,
            |_| TileMark::default(),
            |this: &mut Self, id, event, window, cx| this.click(id, event, window, cx),
            |this: &mut Self, window, cx| this.clear_selection(window, cx),
            |this: &mut Self, id, position, window, cx| this.open_context(id, position, window, cx),
            cx,
        )
    }

    /// The Audio tab's list: one row per file with its role control.
    fn audio_list(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let list = self.list.clone();
        let editor = self.editor.clone();
        let browser = cx.weak_entity();
        let selection = Rc::new(self.selection.clone());
        let focused = self.focus.is_focused(window);
        let measured = self.grid.measured_flag();
        let owner = cx.weak_entity();
        let playing = self.inspector.read(cx).playing(cx);
        let items = uniform_list_rows(list.len(), move |range, _, cx| {
            let editor_entity = editor.clone();
            let editor = editor.read(cx);
            let media = editor.session().media();
            range
                .filter_map(|index| media.get(list[index]))
                .map(|file| {
                    audio_row(
                        file,
                        &selection,
                        focused,
                        browser.clone(),
                        editor_entity.clone(),
                        playing == Some(file.id),
                    )
                    .into_any_element()
                })
                .collect()
        })
        .track_scroll(self.grid.scroll_handle());
        let clear = cx.entity();
        let background = cx.weak_entity();
        div()
            .id("audio-list")
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(c(theme::BG))
            .on_click(move |_, window, cx| {
                clear.update(cx, |this, cx| this.clear_selection(window, cx))
            })
            .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                let position = event.position;
                let _ =
                    background.update(cx, |this, cx| this.open_context(None, position, window, cx));
            })
            .child(items.size_full())
            .child(
                canvas(
                    move |_, _, cx| {
                        if !measured.replace(true) {
                            if let Some(owner) = owner.upgrade() {
                                owner.update(cx, |_, cx| cx.notify());
                            }
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .vertical_scrollbar(self.grid.scroll_handle())
    }
}

fn uniform_list_rows<R: IntoElement>(
    count: usize,
    render: impl 'static + Fn(std::ops::Range<usize>, &mut Window, &mut App) -> Vec<R>,
) -> gpui_kit::UniformList {
    gpui_kit::uniform_list("media-rows", count, render)
}

fn list_words(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// One row in the Audio list: name, length and size, and its role as a two-state control that
/// acts on this row alone (the inspector changes a whole selection).
fn audio_row(
    file: &MediaFile,
    selection: &Selection,
    focused: bool,
    browser: gpui_kit::WeakEntity<MediaBrowser>,
    editor: Entity<Editor>,
    playing: bool,
) -> impl IntoElement {
    let id = file.id;
    let selected = selection.contains(id);
    let active = focused && selection.active == Some(id);
    let popup = is_popup_audio(file);
    let duration = match file.file_info {
        FileInfo::Audio { duration } => format_duration(duration),
        _ => String::new(),
    };
    let role_button = |label: &'static str, on: bool, popup: bool| {
        let editor = editor.clone();
        div()
            .id((label, id as usize))
            .focus_ring()
            .px_2()
            .py(px(3.))
            .rounded(theme::RADIUS_SM)
            .text_size(px(11.5))
            .border_1()
            // The chosen role is raised, not red: the accent belongs to selection.
            .when(on, |this| {
                this.bg(c(theme::SURFACE_RAISED))
                    .border_color(c(theme::BORDER_STRONG))
                    .text_color(c(theme::TEXT))
            })
            .when(!on, |this| {
                this.border_color(gpui_kit::transparent_black())
                    .text_color(c(theme::MUTED))
                    .cursor_pointer()
                    .hover(|style| style.text_color(c(theme::TEXT)))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        editor.update(cx, |editor, cx| {
                            editor.apply(cx, |session| session.set_popup_audio(&[id], popup))
                        });
                    })
            })
            .child(label)
    };
    let play = {
        let browser = browser.clone();
        let name = file.file_name.clone();
        div()
            .id(("audio-play", id as usize))
            .focus_ring()
            .flex_none()
            .size(px(28.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_MD)
            .border_1()
            .border_color(c(if playing {
                theme::BORDER_STRONG
            } else {
                theme::BORDER
            }))
            .bg(c(if playing {
                theme::SURFACE_RAISED
            } else {
                theme::BG
            }))
            .text_color(c(if playing { theme::TEXT } else { theme::MUTED }))
            .cursor_pointer()
            .hover(|style| style.text_color(c(theme::TEXT)))
            .tooltip(move |window, cx| {
                // Not "Play"/"Pause": an open tooltip keeps its text, so it would read as the
                // state before the click.
                Tooltip::new(format!("Play or pause {name}")).build(window, cx)
            })
            .child(
                crate::icons::icon(if playing {
                    gpui_kit::assets::IconName::Pause
                } else {
                    gpui_kit::assets::IconName::Play
                })
                .size(px(14.)),
            )
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                let _ = browser.update(cx, |this, cx| this.toggle_row_play(id, window, cx));
            })
    };
    div()
        .id(("audio-row", id as usize))
        .relative()
        .w_full()
        .h(px(AUDIO_ROW_H))
        .px_4()
        .flex()
        .items_center()
        .gap_3()
        .border_b_1()
        .border_color(c(theme::BORDER))
        .when(selected, |this| this.bg(c(theme::SURFACE_RAISED)))
        .when(!selected, |this| {
            this.hover(|style| style.bg(c(theme::SURFACE)))
        })
        .child(
            // The selection edge, or the focus ring's left side on the active row.
            div()
                .absolute()
                .left_0()
                .top_0()
                .h_full()
                .w(px(2.))
                .when(selected, |this| this.bg(c(theme::ACCENT_HOVER)))
                .when(active, |this| this.bg(c(theme::FOCUS))),
        )
        .when(active, |this| this.border_1().border_color(c(theme::FOCUS)))
        .child(play)
        .child(
            div()
                .w(relative(0.32))
                .max_w(px(280.))
                .min_w(px(130.))
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .truncate()
                        .text_size(px(12.5))
                        .child(file.file_name.clone()),
                )
                .child(ui::readout(format!(
                    "{duration} - {}",
                    format_size(file.size)
                ))),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .gap(px(2.))
                .p(px(2.))
                .rounded(theme::RADIUS_SM)
                .border_1()
                .border_color(c(theme::BORDER))
                .bg(c(theme::BG))
                .child(role_button("Background", !popup, false))
                .child(role_button("Popup", popup, true)),
        )
        .child(div().flex_1())
        .cursor_pointer()
        .on_mouse_down(MouseButton::Right, {
            let browser = browser.clone();
            move |event, window, cx| {
                cx.stop_propagation();
                let position = event.position;
                let _ = browser.update(cx, |this, cx| {
                    this.open_context(Some(id), position, window, cx)
                });
            }
        })
        .on_click(move |event, window, cx| {
            cx.stop_propagation();
            let _ = browser.update(cx, |this, cx| this.click(id, event, window, cx));
        })
}

impl Render for MediaBrowser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.grid.measured() {
            if let Some(id) = self.reveal.take() {
                self.scroll_to(id);
            } else if let Some(offset) = self.restore_scroll.take() {
                self.grid.set_scroll_offset(offset);
            }
        }
        let body = if self.list.is_empty() {
            self.empty(cx).into_any_element()
        } else if self.tab == MediaTab::Audio {
            self.audio_list(window, cx).into_any_element()
        } else {
            self.grid(window, cx).into_any_element()
        };
        let dialog = self.removal_dialog(window, cx);
        let context_menu = self.context_menu(cx);
        let entity = cx.entity();
        let keys_up = cx.entity();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.toolbar(window, cx))
            .child(
                div()
                    .id("media-body")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .track_focus(&self.focus)
                    .focus_visible(ui::focus_ring_flat)
                    .on_key_down(move |event, window, cx| {
                        entity.update(cx, |this, cx| this.key_down(event, window, cx))
                    })
                    .on_key_up(move |event, _, cx| keys_up.update(cx, |this, _| this.key_up(event)))
                    .child(body)
                    .child(ui::resizable_sidebar(
                        "inspector",
                        ui::Side::Right,
                        px(inspector::WIDTH),
                        (px(inspector::WIDTH_RANGE.0), px(inspector::WIDTH_RANGE.1)),
                        self.inspector.clone(),
                        cx,
                    )),
            )
            .children(self.viewer.clone())
            .children(dialog)
            .children(context_menu)
    }
}
