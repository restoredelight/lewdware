//! A time of day as two segments, hours and minutes, that can't hold an invalid time. Each
//! segment takes focus on its own: ↑/↓ or the scroll wheel step it (minutes in fives), typing
//! digits fills it, and Tab, `:` or ←/→ move between the two (Tab through the window's
//! focus order, as both segments are tab stops). Every change is emitted at once;
//! there is no half-typed state to commit later.

use gpui_kit::prelude::*;
use gpui_kit::{
    div, px, Context, EventEmitter, FocusHandle, KeyDownEvent, ScrollDelta, ScrollEvent,
    SharedString, Window,
};

use crate::theme::{self, c};

/// Minutes step in fives from the keyboard and wheel; typing still reaches any minute.
const MINUTE_STEP: i32 = 5;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Hour,
    Minute,
}

pub struct TimeChanged {
    pub hour: u32,
    pub minute: u32,
}

pub struct TimeField {
    hour: u32,
    minute: u32,
    focus: [FocusHandle; 2],
    /// Digits typed into the focused segment so far, so "1" then "7" makes 17.
    typed: String,
    /// Wheel travel not yet turned into a step, for touchpads that scroll in fractions.
    wheel: f32,
}

impl EventEmitter<TimeChanged> for TimeField {}

impl TimeField {
    pub fn new(hour: u32, minute: u32, cx: &mut Context<Self>) -> Self {
        Self {
            hour: hour.min(23),
            minute: minute.min(59),
            // Tab stops, so the window's Tab handling (which runs before a key reaches the
            // field) moves hours → minutes → whatever follows.
            focus: [
                cx.focus_handle().tab_stop(true),
                cx.focus_handle().tab_stop(true),
            ],
            typed: String::new(),
            wheel: 0.,
        }
    }

    /// Shows a value from outside (the config changed) without emitting it back. A segment being
    /// typed into keeps what's typed.
    pub fn set_value(&mut self, hour: u32, minute: u32, cx: &mut Context<Self>) {
        if (self.hour, self.minute) != (hour, minute) {
            self.hour = hour.min(23);
            self.minute = minute.min(59);
            self.typed.clear();
            cx.notify();
        }
    }

    fn handle(&self, part: Part) -> &FocusHandle {
        &self.focus[part as usize]
    }

    fn set(&mut self, part: Part, value: i32, cx: &mut Context<Self>) {
        match part {
            Part::Hour => self.hour = value.rem_euclid(24) as u32,
            Part::Minute => self.minute = value.rem_euclid(60) as u32,
        }
        cx.emit(TimeChanged {
            hour: self.hour,
            minute: self.minute,
        });
        cx.notify();
    }

    fn step(&mut self, part: Part, up: bool, cx: &mut Context<Self>) {
        self.typed.clear();
        let sign = if up { 1 } else { -1 };
        match part {
            Part::Hour => self.set(part, self.hour as i32 + sign, cx),
            // Off-grid minutes (typed 07) step to the grid first: 07 → 10 up, 05 down.
            Part::Minute => {
                let minute = self.minute as i32;
                let next = if up {
                    (minute / MINUTE_STEP + 1) * MINUTE_STEP
                } else {
                    (minute + MINUTE_STEP - 1) / MINUTE_STEP * MINUTE_STEP - MINUTE_STEP
                };
                self.set(part, next, cx)
            }
        }
    }

    fn move_to(&mut self, part: Part, window: &mut Window, cx: &mut Context<Self>) {
        self.typed.clear();
        window.focus(self.handle(part), cx);
        cx.notify();
    }

    fn on_key(
        &mut self,
        part: Part,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keystroke = &event.keystroke;
        let other = match part {
            Part::Hour => Part::Minute,
            Part::Minute => Part::Hour,
        };
        match keystroke.key.as_str() {
            "up" => self.step(part, true, cx),
            "down" => self.step(part, false, cx),
            "right" if part == Part::Hour => self.move_to(other, window, cx),
            "left" if part == Part::Minute => self.move_to(other, window, cx),
            ":" | "." if part == Part::Hour => self.move_to(other, window, cx),
            "backspace" | "delete" => {
                self.typed.clear();
                self.set(part, 0, cx);
            }
            key if key.len() == 1 && key.as_bytes()[0].is_ascii_digit() => {
                let max = if part == Part::Hour { 23 } else { 59 };
                self.typed.push_str(key);
                if self.typed.len() > 2 || self.typed.parse::<i32>().unwrap_or(0) > max {
                    self.typed = key.to_string();
                }
                let value = self.typed.parse().unwrap_or(0);
                // A digit that can't start a longer value ("3" in hours) is complete.
                let complete = self.typed.len() == 2 || value * 10 > max;
                self.set(part, value, cx);
                if complete && part == Part::Hour {
                    self.move_to(other, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn on_wheel(
        &mut self,
        part: Part,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Only the focused segment scrolls, so wheeling down the page past one changes nothing.
        if !self.handle(part).is_focused(window) {
            return;
        }
        let dy = match event.delta {
            ScrollDelta::Lines(delta) => delta.y,
            ScrollDelta::Pixels(delta) => f32::from(delta.y) / 20.,
        };
        self.wheel += dy;
        while self.wheel.abs() >= 1. {
            let up = self.wheel > 0.;
            self.wheel -= self.wheel.signum();
            self.step(part, up, cx);
        }
        cx.stop_propagation();
    }

    fn segment(&self, part: Part, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.handle(part).is_focused(window);
        let value = match part {
            Part::Hour => self.hour,
            Part::Minute => self.minute,
        };
        div()
            .id(match part {
                Part::Hour => "hour",
                Part::Minute => "minute",
            })
            .track_focus(self.handle(part))
            .w(px(22.))
            .py(px(1.))
            .flex()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .font_features(theme::tabular())
            .when(focused, |this| this.bg(c(theme::ACCENT)))
            .child(SharedString::from(format!("{value:02}")))
            .on_key_down(
                cx.listener(move |this, event, window, cx| this.on_key(part, event, window, cx)),
            )
            .on_scroll(
                cx.listener(move |this, event, window, cx| this.on_wheel(part, event, window, cx)),
            )
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    this.move_to(part, window, cx);
                    cx.stop_propagation();
                }),
            )
    }
}

impl Render for TimeField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus.iter().any(|handle| handle.is_focused(window));
        if !focused {
            self.typed.clear();
        }
        div()
            .h(theme::CONTROL_NORMAL)
            .px(px(8.))
            .flex()
            .flex_none()
            .items_center()
            .rounded(theme::RADIUS_MD)
            .border_1()
            .border_color(crate::ui::field_border(focused))
            .bg(c(theme::BG))
            .text_size(px(13.))
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(c(theme::TEXT))
            .cursor(gpui_kit::CursorStyle::PointingHand)
            .child(self.segment(Part::Hour, window, cx))
            .child(div().text_color(c(theme::MUTED)).child(":"))
            .child(self.segment(Part::Minute, window, cx))
    }
}
