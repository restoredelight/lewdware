//! One stage's own fields: what it shows, what it fires, and how long it lasts. Ported from
//! `StageEditor.svelte` and `EventScheduleEditor.svelte`.
//!
//! Five tabs (`StageTab`): Content (the tag rule over the stage's files, `content::StageContent`),
//! Start (wallpaper, audio and what fires when the stage starts), Events, Windows (moving windows
//! and mitosis) and Duration.
//!
//! Every control writes one field of this stage, addressed by its id. Values that depend on the
//! stage's current state (an event schedule's other fields, the end condition's count) are read
//! from the pack when the edit commits, not from what this render saw.

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::*;
use gpui_kit::{div, px, AnyElement, Context, Entity, FontWeight, SharedString, Window};
use pack_editor_core::pack::ops::timeline::{self as ops, StageAudioMode};
use shared::behaviour::editor as queries;
use shared::behaviour::{EndStrategy, EventKind, EventSchedule, Interval, MediaSlot, Stage};

use super::content::{Counts, StageContent};
use super::fields::{labelled, number_text, parse_number, Spec};
use super::widgets::{field_grid, listen_bool, note, section, toggle_row, SlotSpec};
use super::{Snapshot, StageTab, TimelineView};
use crate::theme::{self, c};
use crate::ui::{self, Button, KeyboardFocus as _, Select, SelectOption, Size, Toggle, Variant};

/// Whether a stage shows the whole pack or the files its tags pick.
#[derive(Clone, Copy, PartialEq)]
enum Include {
    All,
    Tagged,
}

/// The event kinds a stage schedules, their names and the interval each starts at.
const EVENTS: [(EventKind, &str, f64); 5] = [
    (EventKind::Popup, "Popups", 30.0),
    (EventKind::Web, "Web links", 300.0),
    (EventKind::Notification, "Notifications", 300.0),
    (EventKind::Prompt, "Prompts", 90.0),
    (EventKind::Sound, "Sounds", 90.0),
];

fn event_name(kind: EventKind) -> &'static str {
    EVENTS
        .iter()
        .find(|(event, _, _)| *event == kind)
        .map_or("Events", |(_, name, _)| name)
}

/// `every 30s`, `every 20-40s`.
fn schedule_text(schedule: &EventSchedule) -> String {
    match schedule.interval {
        Interval::Fixed { seconds } => format!("every {}s", number_text(seconds)),
        Interval::Random {
            minimum_seconds,
            maximum_seconds,
        } => format!(
            "every {}-{}s",
            number_text(minimum_seconds),
            number_text(maximum_seconds)
        ),
    }
}

fn optional_text(value: Option<f64>) -> String {
    value.map(number_text).unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq)]
enum AudioChoice {
    Keep,
    Random,
    Specific,
}

#[derive(Clone, Copy, PartialEq)]
enum IntervalKind {
    Fixed,
    Random,
}

impl TimelineView {
    pub(super) fn stage_editor(
        &mut self,
        snapshot: &Snapshot,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let stage = snapshot.stages[index].clone();
        let previous = index
            .checked_sub(1)
            .and_then(|before| snapshot.stages.get(before))
            .cloned();
        let heading = self.stage_heading(&stage, index, snapshot.stages.len(), window, cx);
        let tabs = self.stage_tabs(&stage.id, cx);
        let previous = previous.as_ref();
        let tab = self.stage_tab;
        let body = match tab {
            StageTab::Content => {
                let content = self.stage_content(&stage.id, window, cx);
                let counts = content.read(cx).counts();
                let rule = self.rule_card(&stage, previous, counts, &content, window, cx);
                div()
                    .flex_1()
                    .min_h_0()
                    .px_6()
                    .pb_4()
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(rule)
                    .child(
                        ui::card()
                            .flex_1()
                            .min_h_0()
                            .overflow_hidden()
                            .child(content),
                    )
                    .into_any_element()
            }
            StageTab::Start => settings_panel(
                &stage.id,
                tab,
                vec![
                    self.scenery_card(snapshot, index, &stage, window, cx),
                    self.entry_card(&stage, window, cx),
                ],
            ),
            StageTab::Events => {
                let cards = self.event_cards(&stage, previous, window, cx);
                settings_panel(&stage.id, tab, cards)
            }
            StageTab::Windows => settings_panel(
                &stage.id,
                tab,
                vec![
                    self.movement_card(&stage, previous, window, cx),
                    self.mitosis_card(&stage, previous, window, cx),
                ],
            ),
            StageTab::Duration => settings_panel(
                &stage.id,
                tab,
                vec![self.duration_card(snapshot, index, &stage, window, cx)],
            ),
        };
        // The heading and the tabs stay put; only what's under them scrolls.
        div()
            .id(SharedString::from(format!("timeline-stage-{}", stage.id)))
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .px_6()
                    .pt_6()
                    .pb(px(14.))
                    .flex()
                    .flex_col()
                    .gap(px(14.))
                    .child(heading)
                    .child(tabs),
            )
            .child(body)
            .into_any_element()
    }

    /// The Content tab's view, kept across renders and pointed at `stage`.
    fn stage_content(
        &mut self,
        stage: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<StageContent> {
        if let Some(content) = &self.content {
            content.update(cx, |content, cx| content.set_stage(stage, window, cx));
            return content.clone();
        }
        let editor = self.editor.clone();
        let stage = stage.to_string();
        let content = cx.new(|cx| StageContent::new(editor, stage, window, cx));
        self.content = Some(content.clone());
        content
    }

    /// Which part of the stage is shown. Navigation rather than a choice, so the accent stays in an
    /// edge, as on the toggle strips.
    fn stage_tabs(&self, id: &str, cx: &mut Context<Self>) -> AnyElement {
        let tab = |tab: StageTab, label: &'static str| {
            let active = self.stage_tab == tab;
            div()
                .id(SharedString::from(format!("{id}-tab-{label}")))
                .focus_ring_flat()
                .h(px(32.))
                .px(px(2.))
                .flex()
                .items_center()
                .border_b_2()
                .border_color(if active {
                    c(theme::ACCENT_HOVER)
                } else {
                    gpui_kit::transparent_black()
                })
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(c(if active { theme::TEXT } else { theme::MUTED }))
                // Hover is tracked on the active tab too: gpui only follows the pointer for an
                // element with a hover style, so a tab that gained one on being left would keep
                // the hover it had when it was clicked.
                .hover(|style| style.text_color(c(theme::TEXT)))
                .when(!active, |this| this.cursor_pointer())
                .child(label)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.commit_focused(window, cx);
                    this.stage_tab = tab;
                    cx.notify();
                }))
        };
        div()
            .flex()
            .gap_5()
            .border_b_1()
            .border_color(c(theme::BORDER))
            .children(StageTab::ALL.map(|(stage_tab, label)| tab(stage_tab, label)))
            .into_any_element()
    }

    /// The stage's rule: what its tags take in and keep out, and what that comes to.
    fn rule_card(
        &mut self,
        stage: &Stage,
        previous: Option<&Stage>,
        counts: Counts,
        content: &Entity<StageContent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = stage.id.clone();
        let all_tags = self.author_tags(cx);
        let row = |label: &'static str, body: AnyElement| {
            div()
                .flex()
                .items_start()
                .gap_3()
                .child(
                    div()
                        .flex_none()
                        .w(px(64.))
                        .h(theme::CONTROL_COMPACT)
                        .flex()
                        .items_center()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(body))
        };

        let include_id = id.clone();
        let view = cx.entity();
        let include_select = Select::new(
            SharedString::from(format!("{id}-include-mode")),
            if stage.content.tags.is_some() {
                Include::Tagged
            } else {
                Include::All
            },
            vec![
                SelectOption::new(Include::All, "All content"),
                SelectOption::new(Include::Tagged, "Files with tags").description(Some(
                    match previous.and_then(|previous| previous.content.tags.as_ref()) {
                        Some(tags) if !tags.is_empty() => "Starts from the previous stage's tags",
                        _ => "Pick tags, or add files by hand",
                    },
                )),
            ],
        )
        .on_change(move |picked, _, cx| {
            let id = include_id.clone();
            view.update(cx, |this, cx| {
                let on = picked == Include::Tagged;
                this.apply(cx, |session| session.set_stage_restricts_content(&id, on));
            })
        });
        let mut include = div()
            .flex()
            .flex_wrap()
            .items_start()
            .gap_3()
            .child(div().flex_none().flex().child(include_select));
        if let Some(tags) = &stage.content.tags {
            let tag_id = id.clone();
            include = include.child(div().flex_1().min_w(px(200.)).pt(px(3.)).child(
                self.tag_list(
                    format!("{id}-include"),
                    tags,
                    &all_tags,
                    move |this, tag, present, cx| {
                        this.apply(cx, |session| {
                            session.set_stage_tag(&tag_id, &tag, false, present)
                        });
                    },
                    window,
                    cx,
                ),
            ));
        }
        let mut include = div().flex().flex_col().gap_1().child(include);
        if stage.content.tags.as_ref().is_some_and(Vec::is_empty) {
            include = include.child(note("Pick tags, or add files by hand below."));
        }

        let exclude_id = id.clone();
        let exclude = div().pt(px(3.)).child(self.tag_list(
            format!("{id}-exclude"),
            &stage.content.exclude,
            &all_tags,
            move |this, tag, present, cx| {
                this.apply(cx, |session| {
                    session.set_stage_tag(&exclude_id, &tag, true, present)
                });
            },
            window,
            cx,
        ));

        let noun = if counts.total == 1 { "file" } else { "files" };
        let mut readout = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .child(ui::readout(format!(
                "{} of {} {noun}",
                counts.members, counts.total
            )));
        let link = |key: &'static str, text: String| {
            let content = content.clone();
            ui::readout(text)
                .id(SharedString::from(format!("{id}-{key}")))
                .focus_ring_flat()
                .underline()
                .cursor_pointer()
                .hover(|style| style.text_color(c(theme::TEXT)))
                .on_click(move |_, window, cx| {
                    content.update(cx, |content, cx| content.show_changed(window, cx))
                })
        };
        if counts.added > 0 {
            readout = readout.child(ui::readout("·")).child(link(
                "show-added",
                format!("{} added by hand", counts.added),
            ));
        }
        if counts.removed > 0 {
            readout = readout
                .child(ui::readout("·"))
                .child(link("show-removed", format!("{} removed", counts.removed)));
        }

        ui::card()
            .p_4()
            .gap_3()
            .child(row("Include", include.into_any_element()))
            .child(row("Exclude", exclude.into_any_element()))
            .child(
                div()
                    .pt(px(10.))
                    .border_t_1()
                    .border_color(c(theme::BORDER))
                    .child(readout),
            )
            .into_any_element()
    }

    fn stage_heading(
        &mut self,
        stage: &Stage,
        index: usize,
        count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = stage.id.clone();
        let key: SharedString = format!("{id}-name").into();
        let rename = id.clone();
        let input = self.field(
            Spec::new(key.clone(), stage.label.clone()),
            move |this, text, cx| {
                // The tag the stage owns is renamed in the same edit.
                let text = text.to_string();
                this.apply(cx, |session| session.set_stage_label(&rename, &text));
            },
            window,
            cx,
        );
        let name_focused = input.is_focused(window, cx);
        let action = |name: &'static str, label: &'static str| {
            Button::new(SharedString::from(format!("{id}-{name}")), label)
                .variant(Variant::Quiet)
                .size(Size::Compact)
        };
        let (up, down, copy) = (id.clone(), id.clone(), id.clone());
        let removing = stage.clone();
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                self.field_box_sized(&key, &input, None, px(17.), window, cx)
                    .flex_1()
                    .h(px(38.))
                    .font_weight(FontWeight(650.))
                    // A title until it's being edited.
                    .when(!name_focused, |this| {
                        this.border_color(gpui_kit::transparent_black())
                            .bg(gpui_kit::transparent_black())
                            .hover(|style| style.border_color(c(theme::BORDER)).bg(c(theme::BG)))
                    }),
            )
            .child(
                action("move-up", "Move up")
                    .icon(gpui_kit::assets::IconName::ArrowUp)
                    .disabled(index == 0)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.move_stage(up.clone(), index.saturating_sub(1), window, cx)
                    })),
            )
            .child(
                action("move-down", "Move down")
                    .icon(gpui_kit::assets::IconName::ArrowDown)
                    .disabled(index + 1 == count)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.move_stage(down.clone(), index + 1, window, cx)
                    })),
            )
            .child(
                action("duplicate", "Duplicate")
                    .icon(gpui_kit::assets::IconName::Copy)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.duplicate_stage(copy.clone(), window, cx)
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("{id}-remove")), "Remove")
                    .icon(gpui_kit::assets::IconName::Trash)
                    .variant(Variant::Destructive)
                    .size(Size::Compact)
                    .disabled(count == 1)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.ask_remove(&removing, window, cx)
                    })),
            )
            .into_any_element()
    }

    /// The pack's tags the author can pick from: everything but Lewdware's own.
    fn author_tags(&self, cx: &Context<Self>) -> Vec<String> {
        self.editor
            .read(cx)
            .session()
            .read(ops::author_tags)
            .unwrap_or_default()
    }

    /// Wallpaper and background audio. Which files the stage shows is the Content tab's.
    fn scenery_card(
        &mut self,
        snapshot: &Snapshot,
        index: usize,
        stage: &Stage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = stage.id.clone();
        let mut card = section("Wallpaper and audio", "", None);
        // What this stage's wallpaper is if it sets none: the nearest earlier stage's, or the
        // pack's. Empty isn't "none", it's "whatever is already up", so name it.
        let session = self.editor.read(cx).session();
        let inherited = snapshot.stages[..index]
            .iter()
            .rev()
            .find_map(|earlier| earlier.content.wallpaper)
            .or_else(|| {
                session
                    .read(queries::media_slots)
                    .ok()
                    .and_then(|slots| slots.wallpaper)
            })
            .and_then(|id| session.media().get(id))
            .map(|file| file.file_name.clone());
        card = card.child(self.media_slot(
            SlotSpec {
                slot: MediaSlot::StageWallpaper { stage: id.clone() },
                title: "Wallpaper",
                description: None,
                empty_note: match inherited {
                    Some(name) => format!("Keeps \"{name}\".").into(),
                    None => "Keeps the current wallpaper".into(),
                },
            },
            stage.content.wallpaper,
            window,
            cx,
        ));

        // Background audio: keep, random from the stage's tags, or one track.
        let specific = stage.content.audio.is_some()
            || self.audio_picker_stage.as_deref() == Some(id.as_str());
        let choice = if specific {
            AudioChoice::Specific
        } else if stage.content.audio_random {
            AudioChoice::Random
        } else {
            AudioChoice::Keep
        };
        let audio_id = id.clone();
        let view = cx.entity();
        let mut audio = div()
            .flex()
            .flex_col()
            .gap_3()
            .pt(px(10.))
            .border_t_1()
            .border_color(c(theme::BORDER))
            .child(labelled(
                "Change the background audio",
                None,
                Select::new(
                    SharedString::from(format!("{id}-audio-mode")),
                    choice,
                    vec![
                        SelectOption::new(AudioChoice::Keep, "When the current track ends"),
                        SelectOption::new(AudioChoice::Random, "Switch to a random track"),
                        SelectOption::new(AudioChoice::Specific, "Switch to a specific track"),
                    ],
                )
                .on_change(move |picked, _, cx| {
                    let id = audio_id.clone();
                    view.update(cx, |this, cx| {
                        this.audio_picker_stage =
                            (picked == AudioChoice::Specific).then(|| id.clone());
                        // Whichever way, a track this stage named is let go of.
                        let mode = if picked == AudioChoice::Random {
                            StageAudioMode::Random
                        } else {
                            StageAudioMode::Keep
                        };
                        this.apply(cx, |session| session.set_stage_audio_mode(&id, mode));
                        cx.notify();
                    })
                }),
            ));
        if specific {
            audio = audio.child(self.media_slot(
                SlotSpec {
                    slot: MediaSlot::StageAudio { stage: id.clone() },
                    title: "Specific track",
                    description: Some("Choose the exact track this stage starts."),
                    empty_note: "Choose a track.".into(),
                },
                stage.content.audio,
                window,
                cx,
            ));
        }
        card.child(audio).into_any_element()
    }

    fn entry_card(
        &mut self,
        stage: &Stage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = stage.id.clone();
        let splash = self.media_slot(
            SlotSpec {
                slot: MediaSlot::StageEntrySplash { stage: id.clone() },
                title: "Splash",
                description: None,
                empty_note: "No splash is shown when the stage starts.".into(),
            },
            stage.on_enter.splash,
            window,
            cx,
        );
        let sound = self.media_slot(
            SlotSpec {
                slot: MediaSlot::StageEntrySound { stage: id.clone() },
                title: "Sound",
                description: None,
                empty_note: "No sound is played when the stage starts.".into(),
            },
            stage.on_enter.sound,
            window,
            cx,
        );
        let notify_id = id.clone();
        let notification = self.text_field(
            "Notification",
            Spec::new(
                format!("{id}-entry-notification"),
                stage.on_enter.notification.clone().unwrap_or_default(),
            )
            .placeholder("No notification")
            .rows(2, 6),
            move |this, text, cx| {
                let text = text.trim().to_string();
                this.apply(cx, |session| {
                    session.set_stage_entry_notification(&notify_id, Some(&text))
                });
            },
            window,
            cx,
        );
        let burst = stage.on_enter.popup_burst;
        let toggle_id = id.clone();
        let mut popups = div().flex().flex_col().gap_3().child(toggle_row(
            "Spawn extra popups",
            None,
            Toggle::new(
                SharedString::from(format!("{id}-entry-burst")),
                burst.is_some(),
            )
            .on_change(listen_bool(cx, move |this, on: &bool, _, cx| {
                let count = on.then_some(burst.unwrap_or(5));
                this.apply(cx, |session| {
                    session.set_stage_entry_popup_burst(&toggle_id, count)
                });
            })),
            true,
        ));
        if let Some(count) = burst {
            let count_id = id.clone();
            popups = popups.child(self.number_field(
                "Number of popups",
                None,
                Spec::new(format!("{id}-entry-burst-count"), count.to_string()),
                None,
                move |this, value, cx| {
                    if let Some(value) = value {
                        let count = value.floor().max(1.0) as u32;
                        this.apply(cx, |session| {
                            session.set_stage_entry_popup_burst(&count_id, Some(count))
                        });
                    }
                },
                window,
                cx,
            ));
        }
        section(
            "On stage start",
            "Fire these effects once, after the transition into this stage finishes.",
            None,
        )
        .child(splash)
        .child(sound)
        .child(notification)
        .child(popups)
        .into_any_element()
    }

    /// Reads the stage's current schedule for `kind`, changes it, and writes it back.
    fn edit_schedule(
        &mut self,
        id: &str,
        kind: EventKind,
        change: impl FnOnce(&mut EventSchedule),
        cx: &mut Context<Self>,
    ) {
        let current = self
            .editor
            .read(cx)
            .session()
            .read(queries::stages)
            .ok()
            .and_then(|stages| stages.into_iter().find(|stage| stage.id == id))
            .and_then(|stage| stage.events.get(kind).cloned());
        let Some(mut schedule) = current else {
            return;
        };
        change(&mut schedule);
        self.apply(cx, |session| {
            session.set_stage_event(id, kind, Some(schedule))
        });
    }

    /// A bare number field, for a schedule's fields. `suffix` is a unit.
    #[allow(clippy::too_many_arguments)]
    fn number_box(
        &mut self,
        key: String,
        current: Option<f64>,
        placeholder: &'static str,
        suffix: Option<&'static str>,
        apply: impl Fn(&mut Self, Option<f64>, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let key: SharedString = key.into();
        let input = self.field(
            Spec::new(key.clone(), optional_text(current)).placeholder(placeholder),
            move |this, text, cx| {
                if let Ok(value) = parse_number(text) {
                    apply(this, value, cx);
                }
            },
            window,
            cx,
        );
        self.field_box(&key, &input, suffix, window, cx)
    }

    /// One event kind's card: on or off in its title bar, and when it's on, how often it fires.
    fn schedule_card(
        &mut self,
        stage: &Stage,
        previous: Option<&Stage>,
        (kind, name, default): (EventKind, &'static str, f64),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let id = stage.id.clone();
        let schedule = stage.events.get(kind).cloned();
        // What the stage before did, so a ramp can be built without flicking between stages.
        let previous_note = previous
            .map(|previous| match previous.events.get(kind) {
                Some(schedule) => format!("Previous stage: {}", schedule_text(schedule)),
                None => "Previous stage: off".to_string(),
            })
            .unwrap_or_default();
        let toggle_id = id.clone();
        let toggle = Toggle::new(
            SharedString::from(format!("{id}-event-{kind:?}")),
            schedule.is_some(),
        )
        .on_change(listen_bool(cx, move |this, on: &bool, _, cx| {
            let schedule = on.then_some(EventSchedule {
                interval: Interval::Fixed { seconds: default },
                initial_delay_seconds: None,
                max_concurrent: None,
            });
            this.apply(cx, |session| {
                session.set_stage_event(&toggle_id, kind, schedule)
            });
        }));
        let card = section(name, previous_note, Some(toggle.into_any_element()));
        let Some(schedule) = schedule else {
            return card;
        };

        let interval_kind = match schedule.interval {
            Interval::Fixed { .. } => IntervalKind::Fixed,
            Interval::Random { .. } => IntervalKind::Random,
        };
        let select_id = id.clone();
        let view = cx.entity();
        let interval = labelled(
            "Interval",
            None,
            div().flex().child(
                Select::new(
                    SharedString::from(format!("{id}-event-{kind:?}-interval")),
                    interval_kind,
                    vec![
                        SelectOption::new(IntervalKind::Fixed, "Fixed interval"),
                        SelectOption::new(IntervalKind::Random, "Random range"),
                    ],
                )
                .on_change(move |picked, _, cx| {
                    let id = select_id.clone();
                    view.update(cx, |this, cx| {
                        this.edit_schedule(
                            &id,
                            kind,
                            |schedule| {
                                schedule.interval = match picked {
                                    IntervalKind::Fixed => Interval::Fixed { seconds: default },
                                    IntervalKind::Random => Interval::Random {
                                        minimum_seconds: default * 0.75,
                                        maximum_seconds: default * 1.25,
                                    },
                                }
                            },
                            cx,
                        )
                    })
                }),
            ),
        );
        let prefix = format!("{id}-event-{kind:?}");
        let timing = match schedule.interval {
            Interval::Fixed { seconds } => {
                let edit_id = id.clone();
                let every = self.number_box(
                    format!("{prefix}-every"),
                    Some(seconds),
                    "",
                    Some("s"),
                    move |this, value, cx| {
                        if let Some(seconds) = value {
                            this.edit_schedule(
                                &edit_id,
                                kind,
                                |schedule| schedule.interval = Interval::Fixed { seconds },
                                cx,
                            );
                        }
                    },
                    window,
                    cx,
                );
                labelled("Every", None, every)
            }
            Interval::Random {
                minimum_seconds,
                maximum_seconds,
            } => {
                let (min_id, max_id) = (id.clone(), id.clone());
                let minimum = self.number_box(
                    format!("{prefix}-min"),
                    Some(minimum_seconds),
                    "",
                    Some("s"),
                    move |this, value, cx| {
                        if let Some(value) = value {
                            this.edit_schedule(
                                &min_id,
                                kind,
                                |schedule| {
                                    if let Interval::Random {
                                        minimum_seconds, ..
                                    } = &mut schedule.interval
                                    {
                                        *minimum_seconds = value;
                                    }
                                },
                                cx,
                            );
                        }
                    },
                    window,
                    cx,
                );
                let maximum = self.number_box(
                    format!("{prefix}-max"),
                    Some(maximum_seconds),
                    "",
                    Some("s"),
                    move |this, value, cx| {
                        if let Some(value) = value {
                            this.edit_schedule(
                                &max_id,
                                kind,
                                |schedule| {
                                    if let Interval::Random {
                                        maximum_seconds, ..
                                    } = &mut schedule.interval
                                    {
                                        *maximum_seconds = value;
                                    }
                                },
                                cx,
                            );
                        }
                    },
                    window,
                    cx,
                );
                labelled(
                    "Between",
                    None,
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(minimum.flex_1())
                        .child(note("and"))
                        .child(maximum.flex_1()),
                )
            }
        };
        let (delay_id, active_id) = (id.clone(), id.clone());
        let delay = self.number_box(
            format!("{prefix}-delay"),
            schedule.initial_delay_seconds,
            "None",
            Some("s"),
            move |this, value, cx| {
                this.edit_schedule(
                    &delay_id,
                    kind,
                    |schedule| schedule.initial_delay_seconds = value,
                    cx,
                );
            },
            window,
            cx,
        );
        let active = self.number_box(
            format!("{prefix}-active"),
            schedule.max_concurrent.map(f64::from),
            "No limit",
            None,
            move |this, value, cx| {
                let value = value.map(|value| value.round().max(1.0) as u32);
                this.edit_schedule(
                    &active_id,
                    kind,
                    |schedule| schedule.max_concurrent = value,
                    cx,
                );
            },
            window,
            cx,
        );
        card.child(field_grid(vec![
            interval.into_any_element(),
            timing.into_any_element(),
            labelled("Initial delay", None, delay).into_any_element(),
            labelled("Maximum active", None, active).into_any_element(),
        ]))
    }

    /// The Events tab: a card per event kind, prompts with their deadlines and penalties.
    fn event_cards(
        &mut self,
        stage: &Stage,
        previous: Option<&Stage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut cards = Vec::new();
        for event in EVENTS {
            let mut card = self.schedule_card(stage, previous, event, window, cx);
            if event.0 == EventKind::Prompt && stage.events.prompt.is_some() {
                card = card.child(self.prompt_settings(stage, window, cx));
            }
            cards.push(card.into_any_element());
        }
        cards
    }

    fn prompt_settings(
        &mut self,
        stage: &Stage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = stage.id.clone();
        let prompt = &stage.prompt;
        let mut settings = div().flex().flex_col().gap_3();
        let burst = prompt.popup_burst;
        let burst_id = id.clone();
        settings = settings
            .child(ui::section_title("On a wrong answer or an expired prompt").text_size(px(13.)));
        settings = settings.child(toggle_row(
            "Spawn extra popups",
            None,
            Toggle::new(
                SharedString::from(format!("{id}-prompt-burst")),
                burst.is_some(),
            )
            .on_change(listen_bool(cx, move |this, on: &bool, _, cx| {
                let count = on.then_some(burst.unwrap_or(5));
                this.apply(cx, |session| {
                    session.set_stage_prompt_popup_burst(&burst_id, count)
                });
            })),
            false,
        ));
        if let Some(count) = burst {
            let count_id = id.clone();
            settings = settings.child(
                self.number_field(
                    "Number of popups",
                    None,
                    Spec::new(format!("{id}-prompt-burst-count"), count.to_string()),
                    None,
                    move |this, value, cx| {
                        if let Some(value) = value {
                            let count = value.floor().max(1.0) as u32;
                            this.apply(cx, |session| {
                                session.set_stage_prompt_popup_burst(&count_id, Some(count))
                            });
                        }
                    },
                    window,
                    cx,
                )
                .w(px(240.)),
            );
        }
        let sound = self.media_slot(
            SlotSpec {
                slot: MediaSlot::StagePromptSound { stage: id.clone() },
                title: "Sound",
                description: None,
                empty_note: "No sound is played.".into(),
            },
            prompt.sound,
            window,
            cx,
        );
        settings = settings.child(sound);
        // A time limit only exists when something happens on expiry, so the deadline controls
        // appear once a consequence is set. Their values are kept for when one is added back; the
        // default mode ignores them while there is no consequence.
        if prompt.popup_burst.is_some() || prompt.sound.is_some() {
            let deadline_id = id.clone();
            settings = settings.child(
                div()
                    .pt(px(10.))
                    .border_t_1()
                    .border_color(c(theme::BORDER))
                    .child(ui::section_title("Time limit").text_size(px(13.))),
            );
            settings = settings.child(toggle_row(
                "Enforce prompt deadlines",
                None,
                Toggle::new(
                    SharedString::from(format!("{id}-prompt-deadlines")),
                    prompt.timeouts_enabled,
                )
                .on_change(listen_bool(cx, move |this, on: &bool, _, cx| {
                    let on = *on;
                    this.apply(cx, |session| {
                        session.set_stage_prompt_timeouts_enabled(&deadline_id, on)
                    });
                })),
                true,
            ));
            if prompt.timeouts_enabled {
                let multiplier_id = id.clone();
                settings = settings.child(
                    self.number_field(
                        "Deadline multiplier",
                        None,
                        Spec::new(
                            format!("{id}-prompt-multiplier"),
                            number_text(prompt.timeout_multiplier),
                        ),
                        Some("x"),
                        move |this, value, cx| {
                            if let Some(value) = value {
                                let value = value.max(0.1);
                                this.apply(cx, |session| {
                                    session
                                        .set_stage_prompt_timeout_multiplier(&multiplier_id, value)
                                });
                            }
                        },
                        window,
                        cx,
                    )
                    .w(px(240.)),
                );
            }
        } else {
            settings = settings.child(
                ui::hint("With nothing set above, prompts have no time limit.").text_size(px(11.)),
            );
        }
        settings.into_any_element()
    }

    fn movement_card(
        &mut self,
        stage: &Stage,
        previous: Option<&Stage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = stage.id.clone();
        let toggle_id = id.clone();
        let toggle = Toggle::new(
            SharedString::from(format!("{id}-movement")),
            stage.movement.is_some(),
        )
        .on_change(listen_bool(cx, move |this, on: &bool, _, cx| {
            let on = *on;
            this.apply(cx, |session| session.set_stage_movement(&toggle_id, on));
        }));
        let mut card = section("Moving windows", "", Some(toggle.into_any_element()));
        if let Some(movement) = &stage.movement {
            let previous_speed = |pick: fn(&shared::behaviour::Movement) -> Option<f64>| {
                let text = previous
                    .and_then(|previous| previous.movement.as_ref())
                    .and_then(pick)
                    .map_or("off".to_string(), number_text);
                Some(format!("Previous: {text}").into())
            };
            let (min_id, max_id) = (id.clone(), id.clone());
            let minimum = self.number_field(
                "Minimum speed",
                previous_speed(|movement| movement.minimum_speed),
                Spec::new(
                    format!("{id}-speed-min"),
                    optional_text(movement.minimum_speed),
                ),
                None,
                move |this, value, cx| {
                    if value.is_some() {
                        this.apply(cx, |session| {
                            session.set_stage_movement_speed(&min_id, value, None)
                        });
                    }
                },
                window,
                cx,
            );
            let maximum = self.number_field(
                "Maximum speed",
                previous_speed(|movement| movement.maximum_speed),
                Spec::new(
                    format!("{id}-speed-max"),
                    optional_text(movement.maximum_speed),
                ),
                None,
                move |this, value, cx| {
                    if value.is_some() {
                        this.apply(cx, |session| {
                            session.set_stage_movement_speed(&max_id, None, value)
                        });
                    }
                },
                window,
                cx,
            );
            card = card.child(field_grid(vec![
                minimum.into_any_element(),
                maximum.into_any_element(),
            ]));
        }
        card.into_any_element()
    }

    fn mitosis_card(
        &mut self,
        stage: &Stage,
        previous: Option<&Stage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = stage.id.clone();
        let toggle_id = id.clone();
        let toggle = Toggle::new(
            SharedString::from(format!("{id}-mitosis")),
            stage.mitosis.is_some(),
        )
        .on_change(listen_bool(cx, move |this, on: &bool, _, cx| {
            let on = *on;
            this.apply(cx, |session| session.set_stage_mitosis(&toggle_id, on));
        }));
        let mut card = section(
            "Mitosis",
            "Closing a window has a chance of spawning more.",
            Some(toggle.into_any_element()),
        );
        if let Some(mitosis) = &stage.mitosis {
            let previous_mitosis = previous.and_then(|previous| previous.mitosis.as_ref());
            let previous_chance = previous_mitosis
                .and_then(|mitosis| mitosis.chance)
                .map_or("off".to_string(), |chance| {
                    format!("{}%", percent_text(chance))
                });
            let previous_count = previous_mitosis
                .and_then(|mitosis| mitosis.count)
                .map_or("off".to_string(), |count| count.to_string());
            let (chance_id, count_id) = (id.clone(), id.clone());
            let chance = self.number_field(
                "Chance",
                Some(format!("Previous: {previous_chance}").into()),
                Spec::new(
                    format!("{id}-mitosis-chance"),
                    mitosis.chance.map(percent_text).unwrap_or_default(),
                ),
                Some("%"),
                move |this, value, cx| {
                    if let Some(value) = value {
                        let value = value.clamp(0.0, 100.0) / 100.0;
                        this.apply(cx, |session| {
                            session.set_stage_mitosis_values(&chance_id, Some(value), None)
                        });
                    }
                },
                window,
                cx,
            );
            let copies = self.number_field(
                "Copies",
                Some(format!("Previous: {previous_count}").into()),
                Spec::new(
                    format!("{id}-mitosis-count"),
                    mitosis
                        .count
                        .map(|count| count.to_string())
                        .unwrap_or_default(),
                ),
                None,
                move |this, value, cx| {
                    if let Some(value) = value {
                        let count = value.round().max(1.0) as u32;
                        this.apply(cx, |session| {
                            session.set_stage_mitosis_values(&count_id, None, Some(count))
                        });
                    }
                },
                window,
                cx,
            );
            card = card.child(field_grid(vec![
                chance.into_any_element(),
                copies.into_any_element(),
            ]));
        }
        card.into_any_element()
    }

    fn duration_card(
        &mut self,
        snapshot: &Snapshot,
        index: usize,
        stage: &Stage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_last = index + 1 == snapshot.stages.len();
        let mut card = section(
            "Stage duration",
            if is_last {
                "The final stage continues until the session ends."
            } else {
                "Choose how long these settings stay active."
            },
            None,
        );
        let Some(end) = &stage.end else {
            return card.into_any_element();
        };
        let id = stage.id.clone();
        let has_event = end.event_count.is_some();

        let minutes_id = id.clone();
        let minutes = self.number_field(
            "Duration",
            (end.duration_seconds == Some(0.0))
                .then(|| "The transition begins as soon as this stage is reached.".into()),
            Spec::new(
                format!("{id}-duration"),
                optional_text(end.duration_seconds.map(|seconds| seconds / 60.0)),
            )
            .placeholder("None"),
            Some("min"),
            move |this, value, cx| {
                // Blank ends the stage on its event condition alone, so it needs one.
                if value.is_none() && !has_event {
                    return;
                }
                let seconds = value.map(|minutes| minutes.max(0.0) * 60.0);
                this.apply(cx, |session| {
                    session.set_stage_end_duration(&minutes_id, seconds)
                });
            },
            window,
            cx,
        );

        let event_id = id.clone();
        let view = cx.entity();
        let mut options = vec![SelectOption::new(None, "No event condition")];
        options.extend(
            EVENTS
                .iter()
                .map(|(kind, name, _)| SelectOption::new(Some(*kind), format!("{name} spawned"))),
        );
        let duration_set = end.duration_seconds.is_some();
        let condition = labelled(
            "Additional condition",
            None,
            Select::new(
                SharedString::from(format!("{id}-end-event")),
                end.event_count.as_ref().map(|condition| condition.event),
                options,
            )
            .on_change(move |picked: Option<EventKind>, _, cx| {
                let id = event_id.clone();
                view.update(cx, |this, cx| {
                    // Dropping the event condition from a stage that has no duration would leave
                    // it with no way to end: give it the default back.
                    if picked.is_none() && !duration_set {
                        this.apply(cx, |session| {
                            session.set_stage_end_duration(&id, Some(ops::DEFAULT_STAGE_SECONDS))
                        });
                    }
                    this.apply(cx, |session| session.set_stage_end_event(&id, picked));
                })
            }),
        );
        let mut fields = vec![minutes.into_any_element(), condition.into_any_element()];
        if let Some(event_count) = &end.event_count {
            let count_id = id.clone();
            fields.push(
                self.number_field(
                    "Event count",
                    Some(
                        format!("{} spawned in this stage.", event_name(event_count.event)).into(),
                    ),
                    Spec::new(format!("{id}-end-count"), event_count.count.to_string()),
                    None,
                    move |this, value, cx| {
                        if let Some(value) = value {
                            let count = value.round().max(1.0) as u32;
                            this.apply(cx, |session| {
                                session.set_stage_end_event_count(&count_id, count)
                            });
                        }
                    },
                    window,
                    cx,
                )
                .into_any_element(),
            );
            let strategy_id = id.clone();
            let view = cx.entity();
            fields.push(
                labelled(
                    "Advance when",
                    None,
                    Select::new(
                        SharedString::from(format!("{id}-end-strategy")),
                        end.strategy,
                        vec![
                            SelectOption::new(EndStrategy::Any, "Either condition is reached"),
                            SelectOption::new(EndStrategy::All, "Both conditions are reached"),
                        ],
                    )
                    .on_change(move |picked, _, cx| {
                        let id = strategy_id.clone();
                        view.update(cx, |this, cx| {
                            this.apply(cx, |session| session.set_stage_end_strategy(&id, picked));
                        })
                    }),
                )
                .into_any_element(),
            );
        }
        card = card.child(field_grid(fields));

        // "Then change to <next>", and the way to the transition between them.
        if let (Some(next), Some(outgoing)) = (
            snapshot.stages.get(index + 1),
            snapshot.transition_after(index),
        ) {
            let summary = if outgoing.duration_seconds == 0.0 {
                "Immediately".to_string()
            } else {
                let minutes = outgoing.duration_seconds / 60.0;
                if minutes.fract() == 0.0 {
                    format!(
                        "Gradually over {minutes} minute{}",
                        if minutes == 1.0 { "" } else { "s" }
                    )
                } else {
                    format!(
                        "Gradually over {} seconds",
                        number_text(outgoing.duration_seconds)
                    )
                }
            };
            let (next_id, transition_id) = (next.id.clone(), outgoing.id.clone());
            card = card.child(
                div()
                    .pt_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .border_t_1()
                    .border_color(c(theme::BORDER))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_size(px(12.))
                            .text_color(c(theme::MUTED))
                            .child("Then change to")
                            .child(
                                div()
                                    .id(SharedString::from(format!("{id}-next")))
                                    .focus_ring_flat()
                                    .text_color(c(theme::TEXT))
                                    .underline()
                                    .cursor_pointer()
                                    .child(next.label.clone())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select(next_id.clone(), window, cx)
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("{id}-transition")))
                            .focus_ring_flat()
                            .h(px(30.))
                            .px(px(9.))
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded(theme::RADIUS_SM)
                            .bg(c(theme::BG))
                            .text_size(px(12.))
                            .cursor_pointer()
                            .hover(|style| style.bg(c(theme::SURFACE_RAISED)))
                            .child(summary)
                            .child(
                                div()
                                    .text_color(c(theme::MUTED))
                                    .child(gpui_kit::assets::IconName::ArrowRight),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select(transition_id.clone(), window, cx)
                            })),
                    ),
            );
        }
        card.into_any_element()
    }
}

/// A settings tab's cards: scrolls under the pinned heading, capped at 800px and lined up with the
/// heading. Keyed by stage and tab, so each starts at the top.
fn settings_panel(stage: &str, tab: StageTab, cards: Vec<AnyElement>) -> AnyElement {
    div()
        .id(SharedString::from(format!(
            "timeline-stage-{stage}-{tab:?}"
        )))
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .child(
            div()
                .w_full()
                .max_w(px(800.))
                .px_6()
                .pb_6()
                .flex()
                .flex_col()
                .gap(px(14.))
                .children(cards),
        )
        .into_any_element()
}

/// A 0-1 chance as a percentage field shows it: `25`, `7.5`.
fn percent_text(chance: f64) -> String {
    number_text((chance * 100.0 * 1e4).round() / 1e4)
}
