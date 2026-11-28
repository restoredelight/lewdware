//! Text and number fields that commit on Enter or when they lose focus, as
//! `design/editor-model.md` section 5 has it, and cancel on Escape.
//!
//! A field is created the first time it's rendered and kept by key while it stays on screen. It
//! always shows what the pack holds, except while it's focused: then it shows what's being typed,
//! until the edit commits (and the field takes the stored value back, which may be the canonical
//! form of what was typed, or the old value if the edit was refused) or is cancelled.

use std::rc::Rc;

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::*;
use gpui_kit::{
    div, px, App, Context, Entity, FocusHandle, Focusable, SharedString, Subscription, Window,
};

use super::TimelineView;
use crate::theme::{self, c};
use crate::ui;

type Commit = Rc<dyn Fn(&mut TimelineView, &str, &mut Context<TimelineView>)>;

/// A field's input: one line, or a few rows.
#[derive(Clone)]
pub(super) enum FieldInput {
    Line(Entity<InputState>),
    Multi(Entity<TextareaState>),
}

impl FieldInput {
    pub fn value(&self, cx: &App) -> String {
        match self {
            FieldInput::Line(input) => input.read(cx).value().to_string(),
            FieldInput::Multi(input) => input.read(cx).value().to_string(),
        }
    }

    pub fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            FieldInput::Line(input) => input.read(cx).focus_handle(cx),
            FieldInput::Multi(input) => input.read(cx).focus_handle(cx),
        }
    }

    pub fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle(cx).is_focused(window)
    }

    pub fn set_value(&self, value: String, window: &mut Window, cx: &mut App) {
        match self {
            FieldInput::Line(input) => {
                input.update(cx, |input, cx| input.set_value(value, window, cx))
            }
            FieldInput::Multi(input) => {
                input.update(cx, |input, cx| input.set_value(value, window, cx))
            }
        }
    }
}

pub(super) struct Field {
    input: FieldInput,
    /// The stored value as text, as of the last render.
    shown: String,
    /// Take the stored value back on the next render even if focused: an edit just committed.
    resync: bool,
    /// Rendered this frame. Fields that weren't are dropped at the end of it.
    used: bool,
    /// Whether leaving the field commits it, or only Enter does.
    on_blur: bool,
    commit: Commit,
    _events: Vec<Subscription>,
}

/// What a field shows and how it reads back.
pub(super) struct Spec {
    pub key: SharedString,
    pub current: String,
    pub placeholder: &'static str,
    pub on_blur: bool,
    /// A box of this many rows (it grows to the second number as text is typed) instead of a
    /// line. Enter then adds a line only with Shift; plain Enter commits, as in a line.
    pub rows: Option<(usize, usize)>,
}

impl Spec {
    pub fn new(key: impl Into<SharedString>, current: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            current: current.into(),
            placeholder: "",
            on_blur: true,
            rows: None,
        }
    }

    /// A text area of `min` rows, growing to `max`.
    pub fn rows(mut self, min: usize, max: usize) -> Self {
        self.rows = Some((min, max));
        self
    }

    pub fn placeholder(mut self, placeholder: &'static str) -> Self {
        self.placeholder = placeholder;
        self
    }

    /// Only Enter commits: for an "add" field next to suggestions, where clicking a suggestion
    /// moves focus out of the field and mustn't add what was half-typed.
    pub fn enter_only(mut self) -> Self {
        self.on_blur = false;
        self
    }
}

/// A number the way a field shows it: `300`, `0.5`.
pub(super) fn number_text(value: f64) -> String {
    format!("{value}")
}

/// Reads a number field: `None` for blank, `Err` for anything that isn't a finite number.
pub(super) fn parse_number(text: &str) -> Result<Option<f64>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<f64>() {
        Ok(value) if value.is_finite() => Ok(Some(value)),
        _ => Err(()),
    }
}

impl TimelineView {
    pub(super) fn begin_fields(&mut self) {
        for field in self.fields.values_mut() {
            field.used = false;
        }
    }

    pub(super) fn end_fields(&mut self) {
        self.fields.retain(|_, field| field.used);
    }

    /// The input for `spec`, made on first use. `commit` runs with the typed text when it differs
    /// from the stored value.
    pub(super) fn field(
        &mut self,
        spec: Spec,
        commit: impl Fn(&mut Self, &str, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> FieldInput {
        let Spec {
            key,
            current,
            placeholder,
            on_blur,
            rows,
        } = spec;
        if !self.fields.contains_key(&key) {
            let events_key = key.clone();
            let on_event = move |this: &mut Self, event: &InputEvent, cx: &mut Context<Self>| {
                match event {
                    InputEvent::PressEnter { .. } => this.commit_field(&events_key, cx),
                    InputEvent::Blur => {
                        if this.fields.get(&events_key).is_some_and(|f| f.on_blur) {
                            this.commit_field(&events_key, cx);
                        }
                    }
                    // Suggestions and the like follow what's typed.
                    InputEvent::Change => cx.notify(),
                    InputEvent::Focus => {}
                }
            };
            let (input, mut _events) = match rows {
                None => {
                    let input = cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder(placeholder)
                            .default_value(current.clone())
                    });
                    let mut events = Vec::from(ui::track_focus_of(&input, window, cx));
                    events.push(cx.subscribe_in(
                        &input,
                        window,
                        move |this, _, event: &InputEvent, _, cx| on_event(this, event, cx),
                    ));
                    (FieldInput::Line(input), events)
                }
                Some((min, max)) => {
                    let input = cx.new(|cx| {
                        TextareaState::new(window, cx)
                            .auto_grow(min, max)
                            .submit_on_enter(true)
                            .placeholder(placeholder)
                            .default_value(current.clone())
                    });
                    let mut events = Vec::from(ui::track_focus_of(&input, window, cx));
                    events.push(cx.subscribe_in(
                        &input,
                        window,
                        move |this, _, event: &InputEvent, _, cx| on_event(this, event, cx),
                    ));
                    (FieldInput::Multi(input), events)
                }
            };
            // gpui's own blur, which always arrives: leaving a field commits it even when the
            // input doesn't report the blur, rather than the next render putting the stored value
            // back over what was typed.
            let handle = input.focus_handle(cx);
            let blur_key = key.clone();
            _events.push(cx.on_blur(&handle, window, move |this, _, cx| {
                if this.fields.get(&blur_key).is_some_and(|f| f.on_blur) {
                    this.commit_field(&blur_key, cx);
                }
            }));
            self.fields.insert(
                key.clone(),
                Field {
                    input,
                    shown: current.clone(),
                    resync: false,
                    used: true,
                    on_blur,
                    commit: Rc::new(commit),
                    _events,
                },
            );
        } else if let Some(field) = self.fields.get_mut(&key) {
            field.commit = Rc::new(commit);
            field.on_blur = on_blur;
        }

        let field = self.fields.get_mut(&key).expect("inserted above");
        field.used = true;
        let input = field.input.clone();
        let focused = input.is_focused(window, cx);
        let typed = input.value(cx);
        // Focus just left with an edit in it. gpui reports the blur only after drawing the frame
        // this render is for, so putting the stored value back here would leave the blur nothing
        // to commit: commit it now instead (once the render is over), and keep what was typed
        // on screen until it has.
        let left_with_edit =
            !focused && !field.resync && field.on_blur && typed.trim() != field.shown.trim();
        if left_with_edit {
            let key = key.clone();
            cx.defer_in(window, move |this, _, cx| this.commit_field(&key, cx));
        } else if (field.resync || !focused) && typed != current {
            input.set_value(current.clone(), window, cx);
        }
        field.resync = false;
        field.shown = current;
        input
    }

    fn commit_field(&mut self, key: &SharedString, cx: &mut Context<Self>) {
        let Some(field) = self.fields.get_mut(key) else {
            return;
        };
        let text = field.input.value(cx);
        field.resync = true;
        let changed = text.trim() != field.shown.trim();
        // Counts as shown until the next render says otherwise, so a second commit of the same
        // edit (the render's and the blur's) does nothing.
        field.shown = text.clone();
        let commit = field.commit.clone();
        if changed {
            commit(self, &text, cx);
        }
        cx.notify();
    }

    /// Escape: put the stored value back and leave the field, which then has nothing to commit.
    pub(super) fn cancel_field(
        &mut self,
        key: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(field) = self.fields.get(key) else {
            return;
        };
        let (input, shown) = (field.input.clone(), field.shown.clone());
        input.set_value(shown, window, cx);
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Commits every field that leaving commits and whose text differs from what's stored,
    /// focused or not: a click elsewhere can take focus without the input reporting a blur.
    pub(super) fn commit_changed(&mut self, cx: &mut Context<Self>) {
        let changed: Vec<SharedString> = self
            .fields
            .iter()
            .filter(|(_, field)| {
                field.on_blur && field.input.value(cx).trim() != field.shown.trim()
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in changed {
            self.commit_field(&key, cx);
        }
    }

    /// Commits whichever field has focus, before the view switches away from it.
    pub(super) fn commit_focused(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self
            .fields
            .iter()
            .find(|(_, field)| field.input.is_focused(window, cx))
            .map(|(key, field)| (key.clone(), field.on_blur));
        if let Some((key, on_blur)) = focused {
            if on_blur {
                self.commit_field(&key, cx);
            }
            window.focus(&self.focus, cx);
        }
    }

    /// The bordered box an input sits in, with Escape wired to cancel. `suffix` is a unit.
    pub(super) fn field_box(
        &self,
        key: &SharedString,
        input: &FieldInput,
        suffix: Option<&'static str>,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui_kit::Div {
        self.field_box_sized(key, input, suffix, px(13.), window, cx)
    }

    /// [`Self::field_box`] with another text size: the stage name is a title.
    pub(super) fn field_box_sized(
        &self,
        key: &SharedString,
        input: &FieldInput,
        suffix: Option<&'static str>,
        text_size: gpui_kit::Pixels,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui_kit::Div {
        let focused = input.is_focused(window, cx);
        let view = cx.entity();
        let key = key.clone();
        // No padding of its own: the input brings it (`ui::INPUT_PAD`).
        let multi = matches!(input, FieldInput::Multi(_));
        div()
            .min_w_0()
            .flex()
            .items_center()
            .map(|this| {
                if multi {
                    this.min_h(theme::CONTROL_COMPACT)
                } else {
                    this.h(theme::CONTROL_COMPACT)
                }
            })
            .gap_2()
            .rounded(theme::RADIUS_SM)
            .border_1()
            .border_color(c(if focused { theme::FOCUS } else { theme::BORDER }))
            .bg(c(theme::BG))
            .on_key_down(move |event, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    view.update(cx, |this, cx| this.cancel_field(&key, window, cx));
                }
            })
            .child(match input {
                FieldInput::Line(input) => Input::new(input)
                    .appearance(false)
                    .text_size(text_size)
                    .flex_1()
                    .into_any_element(),
                FieldInput::Multi(input) => Textarea::new(input)
                    .appearance(false)
                    .text_size(text_size)
                    .flex_1()
                    .into_any_element(),
            })
            .children(suffix.map(|suffix| ui::readout(suffix).pr_2()))
    }

    /// A labelled text field. Returns the field's box under its label.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn text_field(
        &mut self,
        label: &'static str,
        spec: Spec,
        commit: impl Fn(&mut Self, &str, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let key = spec.key.clone();
        let input = self.field(spec, commit, window, cx);
        labelled(label, None, self.field_box(&key, &input, None, window, cx))
    }

    /// A labelled number field. `apply` gets the parsed value (`None` for blank); text that isn't a
    /// number is refused, and the field shows the stored value again.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn number_field(
        &mut self,
        label: &'static str,
        description: Option<SharedString>,
        spec: Spec,
        suffix: Option<&'static str>,
        apply: impl Fn(&mut Self, Option<f64>, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let key = spec.key.clone();
        let input = self.field(
            spec,
            move |this, text, cx| {
                if let Ok(value) = parse_number(text) {
                    apply(this, value, cx);
                }
            },
            window,
            cx,
        );
        labelled(
            label,
            description,
            self.field_box(&key, &input, suffix, window, cx),
        )
    }
}

/// A control under a small label, with an optional note under it.
pub(super) fn labelled(
    label: impl Into<SharedString>,
    description: Option<SharedString>,
    control: impl IntoElement,
) -> gpui_kit::Div {
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(5.))
        .child(
            div()
                .text_size(px(12.))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(c(theme::TEXT))
                .child(label.into()),
        )
        .child(control)
        .children(description.map(|description| ui::hint(description).text_size(px(11.))))
}
