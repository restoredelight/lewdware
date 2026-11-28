//! The timeline (shown to players as the "Timeline" mode), its stages and the transitions between
//! them. Ported from `pack-editor/src/lib/Experience.svelte`, `TimelineEditor.svelte`,
//! `StageTabs.svelte`, `StageEditor.svelte`, `TransitionEditor.svelte`,
//! `EventScheduleEditor.svelte`, `MediaSlot.svelte` and `StageMembership.svelte`.
//!
//! | Module | What |
//! | --- | --- |
//! | this one | the view: header, the stage list and its structural edits (add, duplicate, move, remove) |
//! | `stage` | one stage's own fields, in tabs: Content, Start, Events, Windows, Duration |
//! | `content` | a stage's Content tab: its files as a grid, and changing them by hand |
//! | `transition` | one transition |
//! | `widgets` | cards, toggle rows, tag lists, media slots |
//! | `fields` | text and number fields that commit on Enter or blur |
//! | `membership` | "Appears in": which stages one file is in, for the library inspector |
//!
//! Everything is read from the session in `render` and redrawn when a change in the timeline's
//! scopes arrives, from wherever it came. Every write is one `Editor::apply`, one undo entry.

mod content;
mod fields;
mod membership;
mod stage;
mod transition;
mod widgets;

// For the library inspector (Media library track); see `membership`.
pub use membership::{stage_membership, StageMembership};

use std::collections::HashMap;

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::*;
use gpui_kit::{
    div, px, AnyElement, AnyView, App, Context, Entity, FocusHandle, FontWeight, SharedString,
    Subscription, Window,
};
use pack_editor_core::changes::Scope;
use pack_editor_core::session::{Applied, Session};
use shared::behaviour::editor as queries;
use shared::behaviour::{Stage, Transition};

use crate::editor::{CommitPending, Editor, EditorEvent};
use crate::shell::View;
use crate::theme::{self, c};
use crate::ui::{self, Button, DialogAction, KeyboardFocus as _, Size, Toggle, Variant};
use crate::views::media_slot::MediaSlotView;

use fields::Spec;

pub fn create(view: View, editor: Entity<Editor>, window: &mut Window, cx: &mut App) -> AnyView {
    debug_assert!(matches!(view, View::Timeline));
    cx.new(|cx| TimelineView::new(editor, window, cx)).into()
}

/// The timeline as one render reads it.
struct Snapshot {
    enabled: bool,
    label: Option<String>,
    stages: Vec<Stage>,
    transitions: Vec<Transition>,
}

impl Snapshot {
    fn read(session: &Session) -> anyhow::Result<Self> {
        Ok(match session.read(queries::timeline)? {
            Some(view) => Snapshot {
                enabled: view.enabled,
                label: view.timeline.label,
                stages: view.timeline.stages,
                transitions: view.timeline.transitions,
            },
            None => Snapshot {
                enabled: false,
                label: None,
                stages: Vec::new(),
                transitions: Vec::new(),
            },
        })
    }

    fn transition_after(&self, index: usize) -> Option<&Transition> {
        let (from, to) = (self.stages.get(index)?, self.stages.get(index + 1)?);
        self.transitions
            .iter()
            .find(|transition| transition.from_stage == from.id && transition.to_stage == to.id)
    }
}

/// The part of a stage's page that's shown. Kept when another stage is selected, so an author
/// can walk the stages comparing one thing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StageTab {
    /// Which files it shows.
    #[default]
    Content,
    /// Wallpaper and audio, and what fires once when it starts.
    Start,
    /// What it spawns, and how often.
    Events,
    /// Moving windows and mitosis.
    Windows,
    /// How long it lasts, and what comes after.
    Duration,
}

impl StageTab {
    const ALL: [(StageTab, &'static str); 5] = [
        (StageTab::Content, "Content"),
        (StageTab::Start, "Start"),
        (StageTab::Events, "Events"),
        (StageTab::Windows, "Windows"),
        (StageTab::Duration, "Duration"),
    ];
}

/// A stage the author asked to remove, waiting on the confirmation.
struct Removing {
    id: String,
    label: String,
    has_wallpaper: bool,
    has_audio: bool,
}

/// A stage being dragged in the list.
#[derive(Clone)]
struct DraggedStage {
    id: String,
    label: SharedString,
}

impl Render for DraggedStage {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .w(px(176.))
            .h(px(44.))
            .px_3()
            .flex()
            .items_center()
            .rounded(theme::RADIUS_SM)
            .border_1()
            .border_color(c(theme::BORDER_STRONG))
            .bg(c(theme::SURFACE_RAISED))
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(c(theme::TEXT))
            .opacity(0.9)
            .child(self.label.clone())
    }
}

pub struct TimelineView {
    editor: Entity<Editor>,
    focus: FocusHandle,
    dialog_focus: FocusHandle,
    /// The stage or transition being edited, by id. Falls back to the first stage.
    active: Option<String>,
    fields: HashMap<SharedString, fields::Field>,
    /// The media slots of the stages shown so far, by `slot_key`.
    slots: HashMap<String, Entity<MediaSlotView>>,
    removing: Option<Removing>,
    /// "Switch to a specific track" was chosen for this stage, and no track is picked yet.
    audio_picker_stage: Option<String>,
    stage_tab: StageTab,
    /// The slot (by `slot_key`) a link asked to select, once its row has been drawn.
    reveal_slot: Option<String>,
    /// The Content tab's view, made the first time it's shown.
    content: Option<Entity<content::StageContent>>,
    /// How many files each stage has, by id, for the stage list. Dropped when the timeline, the
    /// media or the tags change.
    file_counts: Option<HashMap<String, usize>>,
    _changes: Subscription,
    _commit: Subscription,
    _slot_events: Vec<Subscription>,
}

impl TimelineView {
    fn new(editor: Entity<Editor>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let _commit = cx.subscribe(&editor, |this, _, _: &CommitPending, cx| {
            this.commit_changed(cx)
        });
        let _changes = cx.subscribe(&editor, |this, _, event: &EditorEvent, cx| match event {
            EditorEvent::Changed(changes) => {
                if changes
                    .scopes
                    .intersects(Scope::Timeline | Scope::Tags | Scope::Media)
                {
                    this.file_counts = None;
                }
                // Tags and media for the tag lists and the slots' file names.
                if changes
                    .scopes
                    .intersects(Scope::Timeline | Scope::Slots | Scope::Tags | Scope::Media)
                {
                    cx.notify();
                }
            }
        });
        Self {
            editor,
            focus: cx.focus_handle(),
            dialog_focus: cx.focus_handle(),
            active: None,
            fields: HashMap::new(),
            slots: HashMap::new(),
            removing: None,
            audio_picker_stage: None,
            stage_tab: StageTab::default(),
            reveal_slot: None,
            content: None,
            file_counts: None,
            _changes,
            _commit,
            _slot_events: Vec::new(),
        }
    }

    /// One write: one undo entry. Failures show in the toolbar.
    fn apply<T>(
        &self,
        cx: &mut Context<Self>,
        write: impl FnOnce(&mut Session) -> anyhow::Result<Applied<T>>,
    ) -> Option<T> {
        self.editor.update(cx, |editor, cx| editor.apply(cx, write))
    }

    fn select(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        // A field on the stage being left commits before it goes.
        self.commit_focused(window, cx);
        for slot in self.slots.values() {
            slot.update(cx, |slot, cx| slot.close_picker(cx));
        }
        self.active = Some(id);
        cx.notify();
    }

    // ── Structural edits ────────────────────────────────────────────────────────────────────

    fn add_stage(&mut self, after: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_focused(window, cx);
        // Beside the stage it follows, copying its settings: the author's expectation when adding
        // a stage next to one they've configured. Tag ownership is never copied.
        let added = self.apply(cx, |session| {
            session.add_stage(after.as_deref(), after.as_deref(), None)
        });
        if let Some(id) = added {
            self.select(id, window, cx);
        }
    }

    fn duplicate_stage(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_focused(window, cx);
        if let Some(copy) = self.apply(cx, |session| session.duplicate_stage(&id)) {
            self.select(copy, window, cx);
        }
    }

    fn move_stage(&mut self, id: String, to: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_focused(window, cx);
        self.apply(cx, |session| session.move_stage(&id, to));
    }

    fn ask_remove(&mut self, stage: &Stage, window: &mut Window, cx: &mut Context<Self>) {
        self.commit_focused(window, cx);
        self.removing = Some(Removing {
            id: stage.id.clone(),
            label: stage.label.clone(),
            has_wallpaper: stage.content.wallpaper.is_some(),
            has_audio: stage.content.audio.is_some(),
        });
        cx.notify();
    }

    fn confirm_remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(removing) = self.removing.take() else {
            return;
        };
        // Then the stage after it (or before, for the last), as the Tauri editor does.
        let stages = self
            .editor
            .read(cx)
            .session()
            .read(queries::stages)
            .unwrap_or_default();
        let next = stages
            .iter()
            .position(|stage| stage.id == removing.id)
            .and_then(|index| {
                stages
                    .get(index + 1)
                    .or_else(|| index.checked_sub(1).and_then(|before| stages.get(before)))
            })
            .map(|stage| stage.id.clone());
        if self
            .apply(cx, |session| session.remove_stage(&removing.id))
            .is_some()
        {
            self.active = next;
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn cancel_remove(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.removing = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    // ── Rendering ───────────────────────────────────────────────────────────────────────────

    fn header(
        &mut self,
        snapshot: &Snapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let enabled = snapshot.enabled;
        let view = cx.entity();
        let toggle = div()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .child(ui::readout(if enabled { "Enabled" } else { "Disabled" }))
            .child(
                Toggle::new("timeline-enabled", enabled).on_change(move |on, window, cx| {
                    view.update(cx, |this, cx| {
                        this.commit_focused(window, cx);
                        this.apply(cx, |session| session.set_timeline_enabled(on));
                    })
                }),
            );
        let mut bar = div()
            .flex_none()
            .min_h(px(48.))
            .px_4()
            .py_2()
            .flex()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(c(theme::BORDER));
        if enabled {
            let key: SharedString = "mode-name".into();
            let input = self.field(
                Spec::new(key.clone(), snapshot.label.clone().unwrap_or_default())
                    .placeholder("Timeline"),
                |this, text, cx| {
                    // Blank means no override: the mode keeps its own name.
                    let text = text.to_string();
                    this.apply(cx, |session| session.set_timeline_label(Some(&text)));
                },
                window,
                cx,
            );
            bar = bar
                .child(
                    div()
                        .flex_none()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Mode name"),
                )
                .child(self.field_box(&key, &input, None, window, cx).w(px(224.)));
        }
        bar.child(div().flex_1()).child(toggle)
    }

    fn switched_off(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .p_8()
            .child(
                div()
                    .max_w(px(448.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(ui::section_title("Timeline is off"))
                    .child(
                        ui::hint(
                            "A timeline allows you to create a more interactive experience for \
                             your pack, without writing your own mode.",
                        )
                        .text_size(px(13.))
                        .text_center(),
                    )
                    .child(
                        div().mt_2().child(
                            Button::new("timeline-turn-on", "Turn on timeline")
                                .size(Size::Compact)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.apply(cx, |session| session.set_timeline_enabled(true));
                                })),
                        ),
                    ),
            )
            .into_any_element()
    }

    /// How many files each stage has, from the cache or worked out now.
    fn file_counts(
        &mut self,
        snapshot: &Snapshot,
        cx: &mut Context<Self>,
    ) -> HashMap<String, usize> {
        if let Some(counts) = &self.file_counts {
            return counts.clone();
        }
        let media = self.editor.read(cx).session().media();
        let counts: HashMap<String, usize> = snapshot
            .stages
            .iter()
            .map(|stage| {
                let matcher = stage.content.matcher();
                let count = media
                    .iter()
                    .filter(|file| matcher.selects(file.id, &file.tags))
                    .count();
                (stage.id.clone(), count)
            })
            .collect();
        self.file_counts = Some(counts.clone());
        counts
    }

    fn stage_list(
        &mut self,
        snapshot: &Snapshot,
        active: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let count = snapshot.stages.len();
        let files = self.file_counts(snapshot, cx);
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, stage) in snapshot.stages.iter().enumerate() {
            let stage_files = files.get(&stage.id).copied().unwrap_or(0);
            rows.push(self.stage_row(index, count, stage, stage_files, active == stage.id, cx));
            if let Some(transition) = snapshot.transition_after(index) {
                rows.push(self.transition_row(index, transition, active == transition.id, cx));
            }
        }
        // With a transition selected, a new stage goes after its first stage; otherwise after the
        // selected stage.
        let after = snapshot
            .stages
            .iter()
            .find(|stage| stage.id == active)
            .or_else(|| {
                let transition = snapshot.transitions.iter().find(|item| item.id == active)?;
                snapshot
                    .stages
                    .iter()
                    .find(|stage| stage.id == transition.from_stage)
            })
            .or(snapshot.stages.last())
            .map(|stage| stage.id.clone());

        let list = div()
            .size_full()
            .p_3()
            .flex()
            .flex_col()
            .gap_3()
            .bg(c(theme::SURFACE))
            .child(
                div()
                    .id("stage-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(div().flex().flex_col().gap(px(2.)).children(rows)),
            )
            .child(
                Button::new("add-stage", "Add stage")
                    .icon(gpui_kit::assets::IconName::Plus)
                    .size(Size::Compact)
                    .full_width()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.add_stage(after.clone(), window, cx)
                    })),
            );
        ui::resizable_sidebar(
            "stage-sidebar",
            ui::Side::Left,
            px(200.),
            (px(160.), px(400.)),
            list,
            cx,
        )
        .into_any_element()
    }

    fn stage_row(
        &self,
        index: usize,
        count: usize,
        stage: &Stage,
        files: usize,
        active: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let files = format!("{files} {}", if files == 1 { "file" } else { "files" });
        let duration = match (&stage.end, index + 1 == count) {
            (Some(end), false) => match end.duration_seconds {
                Some(seconds) => format_seconds(seconds),
                None => "on events".to_string(),
            },
            _ => "until end".to_string(),
        };
        let label: SharedString = if stage.label.is_empty() {
            format!("Stage {}", index + 1).into()
        } else {
            stage.label.clone().into()
        };
        let dragged = DraggedStage {
            id: stage.id.clone(),
            label: label.clone(),
        };
        let select_id = stage.id.clone();
        div()
            .id(SharedString::from(format!("stage-row-{}", stage.id)))
            .relative()
            .flex_none()
            .h(px(48.))
            .pl_2()
            .pr_3()
            .flex()
            .items_center()
            .gap_2()
            .rounded(theme::RADIUS_SM)
            .border_1()
            .border_color(c(if active {
                theme::BORDER_STRONG
            } else {
                theme::BORDER
            }))
            .bg(c(if active {
                theme::SURFACE_RAISED
            } else {
                theme::BG
            }))
            .cursor_pointer()
            .hover(|style| style.bg(c(theme::SURFACE_RAISED)))
            // The active stage is a raised, filled row, like the sidebar's tabs (no edge).
            .child(
                div()
                    .flex_none()
                    .text_size(px(12.))
                    .text_color(c(theme::MUTED))
                    .child(gpui_kit::assets::IconName::Menu),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .when(active, |this| this.font_weight(FontWeight::SEMIBOLD))
                            .child(label),
                    )
                    // An empty stage shows as one, without opening it.
                    .child(ui::readout(files).truncate()),
            )
            .child(ui::readout(duration).flex_none())
            .on_click(
                cx.listener(move |this, _, window, cx| this.select(select_id.clone(), window, cx)),
            )
            .on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
            .drag_over::<DraggedStage>(|style, _, _, _| style.border_color(c(theme::FOCUS)))
            .on_drop(
                cx.listener(move |this, dragged: &DraggedStage, window, cx| {
                    this.move_stage(dragged.id.clone(), index, window, cx)
                }),
            )
            .into_any_element()
    }

    fn transition_row(
        &self,
        index: usize,
        transition: &Transition,
        active: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = if transition.duration_seconds == 0.0 {
            "immediate".to_string()
        } else {
            format_seconds(transition.duration_seconds)
        };
        let id = transition.id.clone();
        div()
            .id(("transition-row", index))
            .focus_ring_flat()
            .flex_none()
            .h(px(26.))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .h(px(22.))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .border_1()
                    .border_color(c(if active {
                        theme::ACCENT_HOVER
                    } else {
                        theme::BORDER
                    }))
                    .bg(c(if active {
                        theme::SURFACE_RAISED
                    } else {
                        theme::SURFACE
                    }))
                    .hover(|style| style.bg(c(theme::SURFACE_RAISED)))
                    .child(ui::readout(text).text_color(c(if active {
                        theme::TEXT
                    } else {
                        theme::MUTED
                    }))),
            )
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| this.select(id.clone(), window, cx)))
            .into_any_element()
    }

    fn removal_dialog(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let removing = self.removing.as_ref()?;
        let mut description = String::from(
            "This stage and its settings will be removed. Transitions to its neighbours will be \
             reset.",
        );
        if removing.has_wallpaper {
            description.push_str(" Its wallpaper is cleared with it.");
        }
        if removing.has_audio {
            description.push_str(" Its audio slot is cleared with it.");
        }
        let view = cx.entity();
        let mut actions = vec![DialogAction::new("Cancel", Variant::Secondary, {
            let view = view.clone();
            move |_, window, cx| view.update(cx, |this, cx| this.cancel_remove(window, cx))
        })];
        actions.push(DialogAction::new("Remove stage", Variant::Destructive, {
            let view = view.clone();
            move |_, window, cx| view.update(cx, |this, cx| this.confirm_remove(window, cx))
        }));
        Some(
            ui::dialog(
                format!("Remove \"{}\"?", removing.label),
                description,
                actions,
                move |window, cx| view.update(cx, |this, cx| this.cancel_remove(window, cx)),
                &self.dialog_focus,
                window,
            )
            .into_any_element(),
        )
    }
}

impl Render for TimelineView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A link to a stage's wallpaper (the inspector's "Used as"): select the stage, show its
        // Start tab, and select the slot once it has drawn.
        let revealed = crate::shell::take_reveal(cx, |reveal| {
            matches!(reveal, crate::shell::Reveal::StageWallpaper(_))
        });
        if let Some(crate::shell::Reveal::StageWallpaper(stage)) = revealed {
            self.select(stage.clone(), window, cx);
            self.stage_tab = StageTab::Start;
            self.reveal_slot = Some(crate::views::media_slot::slot_key(
                &shared::behaviour::MediaSlot::StageWallpaper { stage },
            ));
        }
        self.begin_fields();
        let snapshot = match Snapshot::read(self.editor.read(cx).session()) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.end_fields();
                return div()
                    .size_full()
                    .p_8()
                    .child(ui::hint(format!("Couldn't read the timeline: {error:#}")))
                    .into_any_element();
            }
        };

        // Nothing selected, or a selection the timeline no longer has: the first stage.
        let known = |id: &String| {
            snapshot.stages.iter().any(|stage| &stage.id == id)
                || snapshot.transitions.iter().any(|item| &item.id == id)
        };
        if !self.active.as_ref().is_some_and(known) {
            self.active = snapshot.stages.first().map(|stage| stage.id.clone());
        }
        let active = self.active.clone().unwrap_or_default();

        let header = self.header(&snapshot, window, cx);
        let body = if !snapshot.enabled {
            self.switched_off(cx)
        } else {
            let editor =
                if let Some(index) = snapshot.stages.iter().position(|stage| stage.id == active) {
                    self.stage_editor(&snapshot, index, window, cx)
                } else if let Some(transition) =
                    snapshot.transitions.iter().find(|item| item.id == active)
                {
                    self.transition_editor(&snapshot, transition, window, cx)
                } else {
                    div()
                        .flex_1()
                        .p_8()
                        .child(ui::hint("Add a stage to start the timeline."))
                        .into_any_element()
                };
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(self.stage_list(&snapshot, &active, cx))
                .child(editor)
                .into_any_element()
        };
        let dialog = self.removal_dialog(window, cx);
        self.end_fields();

        div()
            .id("timeline-view")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .bg(c(theme::BG))
            .child(header)
            .child(body)
            .children(dialog)
            .into_any_element()
    }
}

/// `45 s`, `5 min`, `2.5 min`.
fn format_seconds(seconds: f64) -> String {
    if seconds < 60.0 {
        return format!("{} s", fields::number_text(seconds));
    }
    let minutes = (seconds / 60.0 * 10.0).round() / 10.0;
    format!("{} min", fields::number_text(minutes))
}

/// The panel a stage or transition is edited in: scrolls, capped at 800px. Keyed by what it shows,
/// so another stage starts at the top.
fn editor_panel(id: &str, children: Vec<AnyElement>) -> AnyElement {
    div()
        .id(SharedString::from(format!("timeline-editor-{id}")))
        .flex_1()
        .min_w_0()
        .h_full()
        .overflow_y_scrollbar()
        .child(
            div()
                .mx_auto()
                .w_full()
                .max_w(px(800.))
                .p_6()
                .flex()
                .flex_col()
                .gap(px(14.))
                .children(children),
        )
        .into_any_element()
}
