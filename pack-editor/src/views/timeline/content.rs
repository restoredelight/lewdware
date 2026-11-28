//! A stage's Content tab, below its rule: which files the stage has, as the library's thumbnail
//! grid, and putting files in or taking them out by hand. See `design/stage-content.md`.
//!
//! The tags are the stage's rule and the by-hand changes are its exceptions
//! (`ContentSelection::added` / `removed`). Outside "All", the grid shows one side of the stage;
//! tiles outside it are dimmed, and a file whose answer is the author's rather than the tags' gets
//! a corner mark. The rule itself is drawn by `stage`, above this view, since its fields belong
//! to the timeline view.

use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::*;
use gpui_kit::Focusable as _;
use gpui_kit::{
    div, px, ClickEvent, Context, Entity, FocusHandle, KeyDownEvent, SharedString, Subscription,
    Window,
};
use pack_editor_core::changes::Scope;
use pack_editor_core::session::library::{
    grid_step, search_query, KindFilter, MediaFilter, MediaTab, Selection, Step,
};
use shared::behaviour::editor as queries;

use crate::editor::{Editor, EditorEvent};
use crate::theme::{self, c};
use crate::ui::{self, Button, Select, SelectOption, Size, Variant};
use crate::views::library::grid::{MediaGrid, TileMark};
use crate::views::library::viewer::{Viewer, ViewerEvent};

/// Which side of the stage the grid lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Show {
    #[default]
    InStage,
    NotInStage,
    /// Files whose answer is the author's rather than the tags'.
    Changed,
    All,
}

/// How many files the stage has, and how many of those answers are by hand.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Counts {
    pub members: usize,
    pub total: usize,
    /// In the stage by hand: the tags alone would leave them out.
    pub added: usize,
    /// Out of the stage by hand: the tags alone would take them in.
    pub removed: usize,
}

#[derive(Clone, Copy)]
struct Membership {
    member: bool,
    /// `member` is the author's say-so: the tags alone would say otherwise.
    overridden: bool,
}

pub(super) struct StageContent {
    editor: Entity<Editor>,
    stage: String,
    show: Show,
    filter: MediaFilter,
    selection: Selection,
    /// The grid's files, in order, after `show` and the filters.
    list: Rc<Vec<u64>>,
    membership: Rc<HashMap<u64, Membership>>,
    counts: Counts,
    grid: MediaGrid,
    focus: FocusHandle,
    search: Entity<InputState>,
    viewer: Option<Entity<Viewer>>,
    _subscriptions: Vec<Subscription>,
}

impl StageContent {
    pub fn new(
        editor: Entity<Editor>,
        stage: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search files..."));
        let mut subscriptions = vec![
            cx.subscribe_in(
                &editor,
                window,
                |this, _, event: &EditorEvent, window, cx| {
                    let EditorEvent::Changed(changes) = event;
                    if changes
                        .scopes
                        .intersects(Scope::Timeline | Scope::Media | Scope::Tags)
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
                        let typed = input.read(cx).value().to_string();
                        let query = search_query(&typed);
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
        ];
        subscriptions.extend(ui::track_focus_of(&search, window, cx));
        subscriptions.push(cx.on_release_in(window, |this, window, _| {
            this.grid.release(window);
        }));
        let mut content = Self {
            editor,
            stage,
            show: Show::default(),
            filter: MediaFilter::default(),
            selection: Selection::default(),
            list: Rc::new(Vec::new()),
            membership: Rc::default(),
            counts: Counts::default(),
            grid: MediaGrid::new(),
            focus: cx.focus_handle(),
            search,
            viewer: None,
            _subscriptions: subscriptions,
        };
        content.refresh(window, cx);
        content
    }

    /// Points the view at another stage, keeping what it shows and its filters.
    pub fn set_stage(&mut self, stage: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.stage != stage {
            self.stage = stage.to_string();
            self.selection.clear();
            self.refresh(window, cx);
        }
    }

    pub fn counts(&self) -> Counts {
        self.counts
    }

    /// Shows only the files changed by hand: what the readout's "added by hand" links to.
    pub fn show_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_show(Show::Changed, window, cx);
    }

    fn set_show(&mut self, show: Show, window: &mut Window, cx: &mut Context<Self>) {
        self.show = show;
        self.refresh(window, cx);
    }

    /// Recomputes membership and the list from the pack, the stage and the filters.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        let session = self.editor.read(cx).session();
        let stage = self.stage.clone();
        let selection = session
            .read(|c| queries::stage_selection(c, &stage))
            .ok()
            .flatten()
            .unwrap_or_default();
        let matcher = selection.matcher();
        let media = session.media();
        let mut membership = HashMap::new();
        let mut counts = Counts::default();
        for file in media.iter() {
            let member = matcher.selects(file.id, &file.tags);
            let overridden = member != matcher.tags_select(&file.tags);
            counts.total += 1;
            counts.members += usize::from(member);
            counts.added += usize::from(member && overridden);
            counts.removed += usize::from(!member && overridden);
            membership.insert(file.id, Membership { member, overridden });
        }
        let show = self.show;
        let list: Vec<u64> = self
            .filter
            .apply(MediaTab::AllMedia, media.iter())
            .into_iter()
            .filter(|id| {
                let Some(state) = membership.get(id) else {
                    return false;
                };
                match show {
                    Show::InStage => state.member,
                    Show::NotInStage => !state.member,
                    Show::Changed => state.overridden,
                    Show::All => true,
                }
            })
            .collect();
        self.selection.retain(&list);
        self.list = Rc::new(list);
        self.membership = Rc::new(membership);
        self.counts = counts;
        if let Some(viewer) = &self.viewer {
            let list = self.list.clone();
            viewer.update(cx, |viewer, cx| viewer.sync(&list, window, cx));
        }
        cx.notify();
    }

    // ── Changing membership ─────────────────────────────────────────────────────────────────

    fn selected(&self) -> Vec<u64> {
        self.selection.ordered(&self.list)
    }

    fn set_members(&mut self, member: bool, cx: &mut Context<Self>) {
        let ids = self.selected();
        if ids.is_empty() {
            return;
        }
        let stage = self.stage.clone();
        self.editor.update(cx, |editor, cx| {
            editor.apply(cx, |session| {
                session.set_stage_membership(&ids, &stage, member)
            })
        });
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        let ids = self.selected();
        if ids.is_empty() {
            return;
        }
        let stage = self.stage.clone();
        self.editor.update(cx, |editor, cx| {
            editor.apply(cx, |session| session.reset_stage_membership(&ids, &stage))
        });
    }

    /// Space: takes the selection out if it's all in the stage, and puts it in otherwise.
    fn toggle(&mut self, cx: &mut Context<Self>) {
        let all_in = self
            .selected()
            .iter()
            .all(|id| self.membership.get(id).is_some_and(|state| state.member));
        self.set_members(!all_in, cx);
    }

    // ── Selection and keys ──────────────────────────────────────────────────────────────────

    fn click(&mut self, id: u64, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if event.click_count() >= 2 {
            self.selection.select_single(id);
            self.open_viewer(id, window, cx);
            return;
        }
        let modifiers = event.modifiers();
        self.selection
            .click(&self.list, id, modifiers.shift, modifiers.secondary(cx));
        cx.notify();
    }

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.selection.clear();
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) {
            return;
        }
        let keystroke = &event.keystroke;
        let secondary = keystroke.modifiers.secondary(cx);
        let step = match keystroke.key.as_str() {
            "left" => Some(Step::Left),
            "right" => Some(Step::Right),
            "up" => Some(Step::Up),
            "down" => Some(Step::Down),
            "home" => Some(Step::Home),
            "end" => Some(Step::End),
            _ => None,
        };
        if let Some(step) = step {
            cx.stop_propagation();
            let from = self
                .selection
                .active
                .and_then(|id| self.list.iter().position(|&other| other == id));
            if let Some(to) = grid_step(step, from, self.list.len(), self.grid.columns()) {
                self.selection
                    .move_to(&self.list, to, keystroke.modifiers.shift, secondary);
                self.grid.scroll_to_index(to);
                cx.notify();
            }
            return;
        }
        match keystroke.key.as_str() {
            "escape" => {
                cx.stop_propagation();
                self.clear_selection(cx);
            }
            "space" if !self.selection.is_empty() => {
                cx.stop_propagation();
                self.toggle(cx);
            }
            "a" if secondary => {
                cx.stop_propagation();
                self.selection.select_all(&self.list);
                cx.notify();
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

    // ── The viewer ──────────────────────────────────────────────────────────────────────────

    fn open_viewer(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        // Opened over a selection of several, it walks the selection; otherwise the whole list.
        let selected = self.selected();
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
        let viewer = cx.new(|cx| {
            Viewer::new(
                editor,
                MediaTab::AllMedia,
                ids,
                id,
                walking_selection,
                window,
                cx,
            )
        });
        let subscription = cx.subscribe_in(
            &viewer,
            window,
            |this, _, event: &ViewerEvent, window, cx| match event {
                ViewerEvent::Close => {
                    this.viewer = None;
                    window.focus(&this.focus, cx);
                    cx.notify();
                }
                ViewerEvent::Moved(id) => {
                    this.selection.active = Some(*id);
                    if this.selection.len() <= 1 {
                        this.selection.select_single(*id);
                    }
                    if let Some(index) = this.list.iter().position(|other| other == id) {
                        this.grid.scroll_to_index(index);
                    }
                    cx.notify();
                }
            },
        );
        self._subscriptions.push(subscription);
        viewer.update(cx, |viewer, cx| viewer.focus(window, cx));
        self.viewer = Some(viewer);
        cx.notify();
    }

    // ── Rendering ───────────────────────────────────────────────────────────────────────────

    fn toolbar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let search_focused = self.search.read(cx).focus_handle(cx).is_focused(window);
        let entity = cx.entity();
        let show = {
            let entity = entity.clone();
            Select::new(
                "stage-content-show",
                self.show,
                vec![
                    SelectOption::new(Show::InStage, "In stage"),
                    SelectOption::new(Show::NotInStage, "Not in stage"),
                    SelectOption::new(Show::Changed, "Changed by hand"),
                    SelectOption::new(Show::All, "All files"),
                ],
            )
            .on_change(move |show, window, cx| {
                entity.update(cx, |this, cx| this.set_show(show, window, cx))
            })
        };
        let kind = {
            let entity = entity.clone();
            Select::new(
                "stage-content-kind",
                self.filter.kind,
                vec![
                    SelectOption::new(KindFilter::All, "All types"),
                    SelectOption::new(KindFilter::Image, "Images"),
                    SelectOption::new(KindFilter::Video, "Videos"),
                    SelectOption::new(KindFilter::Audio, "Audio"),
                ],
            )
            .on_change(move |kind, window, cx| {
                entity.update(cx, |this, cx| {
                    this.filter.kind = kind;
                    this.refresh(window, cx)
                })
            })
        };

        let states: Vec<Membership> = self
            .selected()
            .iter()
            .filter_map(|id| self.membership.get(id).copied())
            .collect();
        let any_out = states.iter().any(|state| !state.member);
        let any_in = states.iter().any(|state| state.member);
        let any_overridden = states.iter().any(|state| state.overridden);
        let action = |id: &'static str, label: &'static str| {
            Button::new(id, label)
                .variant(Variant::Secondary)
                .size(Size::Compact)
        };
        let (add, remove, reset) = (entity.clone(), entity.clone(), entity.clone());
        // One line whatever is selected: the search gives up width, nothing wraps or moves.
        div()
            .flex_none()
            .h(px(48.))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(c(theme::BORDER))
            .child(div().flex_none().flex().child(show))
            .child(div().flex_none().flex().child(kind))
            .child(
                ui::search_field(&self.search, search_focused)
                    .flex_1()
                    .min_w(px(110.))
                    .max_w(px(220.)),
            )
            .child(
                div()
                    .ml_auto()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        action("stage-content-add", "Add to stage")
                            .disabled(!any_out)
                            .on_click(move |_, _, cx| {
                                add.update(cx, |this, cx| this.set_members(true, cx))
                            }),
                    )
                    .child(
                        action("stage-content-remove", "Remove from stage")
                            .disabled(!any_in)
                            .on_click(move |_, _, cx| {
                                remove.update(cx, |this, cx| this.set_members(false, cx))
                            }),
                    )
                    .when(any_overridden, |this| {
                        this.child(
                            action("stage-content-reset", "Reset to tags")
                                .variant(Variant::Quiet)
                                .on_click(move |_, _, cx| {
                                    reset.update(cx, |this, cx| this.reset(cx))
                                }),
                        )
                    }),
            )
    }

    fn empty(&self) -> impl IntoElement {
        let (title, hint) = match self.show {
            _ if self.counts.total == 0 => (
                "No files in this pack yet",
                "Import files in the library, then choose which this stage shows.",
            ),
            _ if self.filter.is_active() => (
                "No matching files",
                "Nothing here matches the search or type filter.",
            ),
            Show::InStage => (
                "Nothing in this stage",
                "Pick tags above, or add files by hand from \"Not in stage\".",
            ),
            Show::NotInStage => ("Every file is in this stage", ""),
            Show::Changed => (
                "Nothing changed by hand",
                "Every file here is in or out because of the stage's tags.",
            ),
            Show::All => ("No files", ""),
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .p_6()
            .child(ui::label(title))
            .when(!hint.is_empty(), |this| this.child(ui::hint(hint)))
    }
}

impl Render for StageContent {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = if self.list.is_empty() {
            self.empty().into_any_element()
        } else {
            let membership = self.membership.clone();
            let dim = self.show == Show::Changed || self.show == Show::All;
            self.grid
                .render(
                    "stage-content-rows",
                    self.list.clone(),
                    &self.selection,
                    self.focus.is_focused(window),
                    &self.editor,
                    move |file| {
                        let Some(state) = membership.get(&file.id) else {
                            return TileMark::default();
                        };
                        TileMark {
                            // Where both sides are listed, which side a tile is on is the point.
                            dimmed: dim && !state.member,
                            corner: state.overridden.then(|| {
                                if state.member {
                                    ("+", SharedString::from("Added by hand"))
                                } else {
                                    ("\u{2212}", SharedString::from("Removed by hand"))
                                }
                            }),
                        }
                    },
                    |this: &mut Self, id, event, window, cx| this.click(id, event, window, cx),
                    |this: &mut Self, _, cx| this.clear_selection(cx),
                    |_, _, _, _, _| {},
                    cx,
                )
                .into_any_element()
        };
        let entity = cx.entity();
        div()
            .id("stage-content")
            .size_full()
            .flex()
            .flex_col()
            .child(self.toolbar(window, cx))
            .child(
                div()
                    .id("stage-content-body")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .track_focus(&self.focus)
                    .on_key_down(move |event, window, cx| {
                        entity.update(cx, |this, cx| this.key_down(event, window, cx))
                    })
                    .child(body),
            )
            .children(self.viewer.clone())
    }
}
