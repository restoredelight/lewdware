//! Small components that carry the design guide's rules (`shared-ui/DESIGN.md`), ported from
//! `shared-ui/*.svelte`. gpui-component is still used for the heavier widgets (inputs, selects,
//! scrolling); these are the pieces whose look is specific enough to be worth owning.

use gpui_kit::assets::IconName;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::*;
use gpui_kit::{div, px, App, ClickEvent, ElementId, FontWeight, Pixels, SharedString, Window};

use crate::icons::icon;
use crate::theme::{self, c};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

// ── Keyboard focus ──────────────────────────────────────────────────────────────────────────
//
// Every control here is a tab stop and draws a focus ring for keyboard focus only (gpui's
// `focus_visible`: a click focuses a control without ringing it). Tab and Shift+Tab walk the
// controls in tree order, which is visual order, text inputs included. gpui activates a focused
// element's `on_click` on Space/Enter by itself, so buttons, toggles and nav items need nothing
// more; the controls that choose among options (`radio_group`, `Select`, `segmented_toggles`)
// add arrow keys.
//
// An app opts in once, by calling `ui::init(cx)` at startup. Dialogs trap Tab themselves.

gpui_kit::actions!(shared_gpui, [FocusNext, FocusPrev]);

/// Binds Tab and Shift+Tab to moving focus. Call once at startup, before opening a window.
///
/// A single-line text field gets the keystroke first (its Indent action) but passes it on, so Tab
/// leaves the field instead of typing a tab; a multi-line field keeps it for indenting. Nothing
/// else needs to handle it: an action no element took moves focus in the active window, which
/// includes the case where nothing is focused, so Tab always has somewhere to start. A dialog
/// takes it first and keeps focus inside (see [`dialog_window`]).
pub fn init(cx: &mut App) {
    cx.bind_keys([
        gpui_kit::KeyBinding::new("tab", FocusNext, None),
        gpui_kit::KeyBinding::new("shift-tab", FocusPrev, None),
    ]);
    cx.on_action(|_: &FocusNext, cx| move_focus(cx, Window::focus_next));
    cx.on_action(|_: &FocusPrev, cx| move_focus(cx, Window::focus_prev));
}

/// Moves focus in the active window. Deferred: an app-level action runs while its window is
/// still borrowed by the key dispatch.
fn move_focus(cx: &mut App, advance: fn(&mut Window, &mut App)) {
    cx.defer(move |cx| {
        let Some(window) = cx.active_window().or_else(|| cx.windows().first().copied()) else {
            return;
        };
        window.update(cx, |_, window, cx| advance(window, cx)).ok();
    });
}

fn ring_shadow(color: gpui_kit::Hsla, spread: Pixels) -> Vec<gpui_kit::BoxShadow> {
    // A hard ring, not a glow: no blur, one flat colour (`shared-ui/DESIGN.md`, Keyboard focus).
    // Inset, so it takes no room, can't be clipped by a parent, and shows on a control with no
    // background of its own.
    vec![gpui_kit::BoxShadow {
        color,
        offset: gpui_kit::point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: spread,
        inset: true,
    }]
}

/// The keyboard focus ring for a control that has a 1px border: the border turns hot pink and a
/// 1px ring inside it makes the edge 2px. Use as `.focus_visible(ui::focus_ring)`.
pub fn focus_ring(style: gpui_kit::StyleRefinement) -> gpui_kit::StyleRefinement {
    style
        .border_color(c(theme::FOCUS))
        .shadow(ring_shadow(c(theme::FOCUS), px(1.)))
}

/// [`focus_ring`] in bone, for the carmine primary button, where hot pink on carmine barely shows.
fn focus_ring_on_accent(style: gpui_kit::StyleRefinement) -> gpui_kit::StyleRefinement {
    style
        .border_color(c(theme::TEXT))
        .shadow(ring_shadow(c(theme::TEXT), px(1.)))
}

/// [`focus_ring`] for a control with no border (a nav row, an icon button): a 2px ring inside.
pub fn focus_ring_flat(style: gpui_kit::StyleRefinement) -> gpui_kit::StyleRefinement {
    style.shadow(ring_shadow(c(theme::FOCUS), px(2.)))
}

/// Makes a clickable element reachable by keyboard: a tab stop with the focus ring, which Space
/// and Enter then click (gpui does that for any focused element with an `on_click`). The element
/// needs an `.id(..)`. For the ad-hoc clickable rows that aren't one of the components here.
pub trait KeyboardFocus: InteractiveElement {
    /// For an element with a 1px border.
    fn focus_ring(self) -> Self {
        self.tab_index(0).focus_visible(focus_ring)
    }

    /// For an element with no border.
    fn focus_ring_flat(self) -> Self {
        self.tab_index(0).focus_visible(focus_ring_flat)
    }

    /// The arrow keys move focus to the previous or next tab stop, for a list of rows that are
    /// each a tab stop (the mode picker, the theme cards).
    fn arrows_move_focus(self) -> Self {
        self.on_key_down(|event, window, cx| {
            let Some(delta) = arrow_delta(event) else {
                return;
            };
            cx.stop_propagation();
            if delta > 0 {
                window.focus_next(cx);
            } else {
                window.focus_prev(cx);
            }
        })
    }
}

impl<E: InteractiveElement> KeyboardFocus for E {}

/// Whether `handle` has the keyboard's focus, which is when its ring shows.
pub fn focus_visible(handle: &gpui_kit::FocusHandle, window: &Window) -> bool {
    handle.is_focused(window) && window.last_input_was_keyboard()
}

/// The focus handle of a control with element id `id`, kept in window state for as long as the
/// control is drawn. A tab stop unless `tab_stop` is false.
fn use_focus(
    id: &ElementId,
    tab_stop: bool,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::FocusHandle {
    window
        .use_keyed_state(SharedString::from(format!("{id:?}-focus")), cx, |_, cx| {
            cx.focus_handle()
        })
        .read(cx)
        .clone()
        .tab_stop(tab_stop)
}

/// A child for a focusable control (which must be `.relative()`) that, when keyboard focus
/// arrives on it, asks the scrolling area around it to bring it into view (see [`page`]).
fn reveal_on_focus(
    id: &ElementId,
    handle: &gpui_kit::FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Canvas<()> {
    let seen = window.use_keyed_state(SharedString::from(format!("{id:?}-seen")), cx, |_, _| false);
    let handle = handle.clone();
    gpui_kit::canvas(
        move |bounds, window, cx| {
            let focused = focus_visible(&handle, window);
            let was = seen.update(cx, |seen, _| std::mem::replace(seen, focused));
            if focused && !was {
                window.request_autoscroll(bounds.dilate(px(8.)));
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    /// Carmine fill: the single primary action on a surface.
    Primary,
    /// Bordered.
    Secondary,
    /// Transparent, muted until hovered.
    Quiet,
    /// Coral outline and text, never filled.
    Destructive,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Size {
    Compact,
    Normal,
}

/// `shared-ui/Button.svelte`. A loading button locks at once; its spinner appears after 250ms and
/// stays at least 300ms (`busy::Gate`), replacing the icon, or the label if there's no icon, in
/// place so the control never changes size.
#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    icon: Option<IconName>,
    variant: Variant,
    size: Size,
    disabled: bool,
    loading: bool,
    full_width: bool,
    on_click: Option<ClickHandler>,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            variant: Variant::Secondary,
            size: Size::Normal,
            disabled: false,
            loading: false,
            full_width: false,
            on_click: None,
        }
    }

    pub fn variant(mut self, variant: Variant) -> Self {
        self.variant = variant;
        self
    }

    /// An icon before the label.
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn size(mut self, size: Size) -> Self {
        self.size = size;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn loading(mut self, loading: bool) -> Self {
        self.loading = loading;
        self
    }

    pub fn full_width(mut self) -> Self {
        self.full_width = true;
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Button {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let inert = self.disabled || self.loading;
        let handle = use_focus(&self.id, true, window, cx);
        let reveal = (!inert).then(|| reveal_on_focus(&self.id, &handle, window, cx));
        let spinning = crate::busy::use_busy(
            ElementId::from((self.id.clone(), "busy")),
            self.loading,
            window,
            cx,
        );
        let (bg, hover_bg, border, fg, hover_fg) = match self.variant {
            Variant::Primary => (
                c(theme::ACCENT),
                c(theme::ACCENT_HOVER),
                c(theme::ACCENT),
                c(theme::TEXT),
                c(theme::TEXT),
            ),
            Variant::Secondary => (
                c(theme::SURFACE),
                c(theme::SURFACE_RAISED),
                c(theme::BORDER_STRONG),
                c(theme::TEXT),
                c(theme::TEXT),
            ),
            Variant::Quiet => (
                gpui_kit::transparent_black(),
                c(theme::SURFACE_RAISED),
                gpui_kit::transparent_black(),
                c(theme::MUTED),
                c(theme::TEXT),
            ),
            Variant::Destructive => (
                gpui_kit::transparent_black(),
                c(theme::DANGER_BG),
                c(theme::DANGER_BORDER),
                c(theme::DANGER),
                c(theme::DANGER),
            ),
        };

        div()
            .id(self.id)
            .focus_visible(if self.variant == Variant::Primary {
                focus_ring_on_accent
            } else {
                focus_ring
            })
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.))
            .px_3()
            .h(match self.size {
                Size::Compact => theme::CONTROL_COMPACT,
                Size::Normal => theme::CONTROL_NORMAL,
            })
            .when(self.full_width, |this| this.w_full())
            .rounded(theme::RADIUS_MD)
            .border_1()
            .border_color(border)
            .bg(bg)
            .text_color(fg)
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .relative()
            .when(spinning, |this| {
                // Over the icon's place if there is one; else over the centred label.
                if self.icon.is_some() {
                    this.child(Spinner::new().size(px(14.)))
                } else {
                    this.child(
                        div()
                            .absolute()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Spinner::new().size(px(14.))),
                    )
                }
            })
            .when(!(spinning && self.icon.is_some()), |this| {
                this.children(self.icon.map(|name| icon(name).size(px(14.))))
            })
            .child(
                div()
                    .when(spinning && self.icon.is_none(), |this| this.opacity(0.))
                    .child(self.label),
            )
            .when(self.disabled, |this| this.opacity(0.45))
            .children(reveal)
            .when(!inert, |this| {
                this.track_focus(&handle)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover_bg).text_color(hover_fg))
                    .when_some(self.on_click, |this, handler| {
                        this.on_click(move |event, window, cx| handler(event, window, cx))
                    })
            })
    }
}

/// A spinning arc in the muted text colour (or the surrounding colour with `.color`), for work in
/// flight. Not gated: wrap it with `busy::use_busy` so it never flashes (`Button` and
/// [`busy_status`] already do).
#[derive(IntoElement)]
pub struct Spinner {
    size: Pixels,
    color: Option<gpui_kit::Hsla>,
}

impl Spinner {
    pub fn new() -> Self {
        Self {
            size: px(14.),
            color: None,
        }
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: gpui_kit::Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl Default for Spinner {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Spinner {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        use gpui_kit::{percentage, Animation, AnimationExt as _, Transformation};
        div().flex_none().child(
            icon(IconName::LoaderCircle)
                .size(self.size)
                .when_some(self.color, |this, color| this.text_color(color))
                .with_animation(
                    "spin",
                    Animation::new(std::time::Duration::from_millis(900)).repeat(),
                    |this, delta| this.transform(Transformation::rotate(percentage(delta))),
                ),
        )
    }
}

/// A status line for a load in progress: a spinner and a message, drawn only once the work has
/// run for 250ms and kept for at least 300ms. Draws nothing in between, so the caller needs no
/// placeholder of its own. `id` must be unique among its siblings.
pub fn busy_status(
    id: impl Into<ElementId>,
    busy: bool,
    message: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Div {
    let visible = crate::busy::use_busy(id, busy, window, cx);
    div().when(visible, |this| {
        this.flex()
            .items_center()
            .gap_2()
            .text_size(px(12.))
            .text_color(c(theme::MUTED))
            .child(Spinner::new().size(px(14.)))
            .child(message.into())
    })
}

/// A square, borderless button holding one icon, named by a tooltip (the Svelte `IconButton`).
/// Muted until hovered, like a quiet button.
#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    icon: IconName,
    tooltip: Option<SharedString>,
    disabled: bool,
    on_click: Option<ClickHandler>,
}

impl IconButton {
    pub fn new(id: impl Into<ElementId>, icon: IconName, tooltip: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            icon,
            tooltip: Some(tooltip.into()),
            disabled: false,
            on_click: None,
        }
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// No tooltip: what it opens (a menu) is showing.
    pub fn without_tooltip(mut self) -> Self {
        self.tooltip = None;
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let tooltip = self.tooltip;
        let handle = use_focus(&self.id, true, window, cx);
        let reveal = (!self.disabled).then(|| reveal_on_focus(&self.id, &handle, window, cx));
        div()
            .id(self.id)
            .relative()
            .focus_visible(focus_ring_flat)
            .flex_none()
            .size(theme::CONTROL_COMPACT)
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_MD)
            .text_color(c(theme::MUTED))
            .child(icon(self.icon).size(px(16.)))
            .when_some(tooltip, |this, tooltip| {
                this.tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            })
            .when(self.disabled, |this| this.opacity(0.45))
            .children(reveal)
            .when(!self.disabled, |this| {
                this.track_focus(&handle)
                    .cursor_pointer()
                    .hover(|style| {
                        style
                            .bg(c(theme::SURFACE_RAISED))
                            .text_color(c(theme::TEXT))
                    })
                    .when_some(self.on_click, |this, handler| {
                        this.on_click(move |event, window, cx| handler(event, window, cx))
                    })
            })
    }
}

/// One entry in a vertical nav. Active is a raised, filled row with white text; the rest are
/// muted until hovered. (The 2px carmine edge was dropped from the nav in November 2026; see
/// `shared-ui/DESIGN.md`.)
#[derive(IntoElement)]
pub struct NavItem {
    id: ElementId,
    label: SharedString,
    icon: Option<IconName>,
    active: bool,
    on_click: Option<ClickHandler>,
}

impl NavItem {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            active,
            on_click: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for NavItem {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let handle = use_focus(&self.id, true, window, cx);
        let reveal = reveal_on_focus(&self.id, &handle, window, cx);
        div()
            .id(self.id)
            .track_focus(&handle)
            .focus_visible(focus_ring_flat)
            .relative()
            .w_full()
            .flex()
            .items_center()
            .gap(px(10.))
            .px_2()
            .py(px(7.))
            .rounded(theme::RADIUS_MD)
            .text_size(px(12.))
            .font_weight(FontWeight::SEMIBOLD)
            .cursor_pointer()
            .map(|this| {
                if self.active {
                    this.bg(c(theme::SURFACE_RAISED)).text_color(c(theme::TEXT))
                } else {
                    this.text_color(c(theme::MUTED))
                }
            })
            // On the active row too, where it changes nothing: gpui only tracks hover on an
            // element with a hover style, so a row clicked while hovered would otherwise come
            // back from being active still drawn hovered, until the pointer next moved.
            .hover(|style| style.text_color(c(theme::TEXT)))
            .children(self.icon.map(|name| icon(name).size(px(15.))))
            .child(div().min_w_0().truncate().child(self.label))
            .child(reveal)
            .when_some(self.on_click, |this, handler| {
                this.on_click(move |event, window, cx| handler(event, window, cx))
            })
    }
}

/// `.ui-page-title`: 17px / 650.
pub fn page_title(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .text_size(px(17.))
        .font_weight(FontWeight(650.))
        .text_color(c(theme::TEXT))
        .child(text.into())
}

/// The readout layer: statuses, counts, sizes, timestamps. Small, muted Inter with tabular
/// figures, so numbers keep their width as they change and line up when stacked.
pub fn readout(text: impl Into<SharedString>) -> gpui_kit::Div {
    div()
        .font_features(theme::tabular())
        .text_size(px(11.5))
        .text_color(c(theme::MUTED))
        .child(text.into())
}

/// A file path, the one readout that stays monospaced: it is literally machine text, and the
/// mono keeps similar names apart.
pub fn path_text(text: impl Into<SharedString>) -> gpui_kit::Div {
    div()
        .font_family(theme::FONT_MONO)
        .text_size(px(11.))
        .text_color(c(theme::MUTED))
        .child(text.into())
}

/// One key of a shortcut, drawn as a keycap.
pub fn keycap(key: impl Into<SharedString>) -> gpui_kit::Div {
    div()
        .flex_none()
        .min_w(px(20.))
        .h(px(20.))
        .px(px(5.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(theme::RADIUS_MD)
        .border_1()
        .border_b_2()
        .border_color(c(theme::BORDER_STRONG))
        .bg(c(theme::SURFACE_RAISED))
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c(theme::TEXT))
        .child(key.into())
}

/// A shortcut written `Ctrl+Shift+Q` (or `Ctrl + Q`), as a row of keycaps. A desktop can bind
/// several (`Shift+E, Shift+Escape`, or `... or ...`): each is its own group, with "or" between.
pub fn keycaps(shortcut: &str) -> gpui_kit::Div {
    let mut row = div().flex().flex_wrap().items_center().gap(px(3.));
    for (index, combo) in shortcut_alternatives(shortcut).into_iter().enumerate() {
        if index > 0 {
            row = row.child(
                div()
                    .px(px(3.))
                    .text_size(px(11.))
                    .text_color(c(theme::MUTED))
                    .child("or"),
            );
        }
        row = row.children(combo_keys(combo).into_iter().map(keycap));
    }
    row
}

/// `Shift+E, Shift+Escape` or `Shift+E or Shift+Escape` as its combos. A comma straight after a
/// `+` is the comma key (`Ctrl+,`), not a separator.
fn shortcut_alternatives(shortcut: &str) -> Vec<&str> {
    let mut combos = Vec::new();
    for part in shortcut.split(" or ") {
        let mut start = 0;
        for (index, _) in part.match_indices(", ") {
            if part[..index].ends_with('+') {
                continue;
            }
            combos.push(&part[start..index]);
            start = index + 2;
        }
        combos.push(&part[start..]);
    }
    combos
        .into_iter()
        .map(str::trim)
        .filter(|combo| !combo.is_empty())
        .collect()
}

fn combo_keys(combo: &str) -> Vec<String> {
    if combo.trim() == "+" {
        return vec!["+".into()];
    }
    // A trailing "++" is the plus key itself.
    let (body, plus) = match combo.strip_suffix("++") {
        Some(body) => (body, true),
        None => (combo, false),
    };
    body.split('+')
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
        .chain(plus.then(|| "+".to_string()))
        .collect()
}

#[cfg(test)]
mod focus_tests {
    use super::step_enabled;

    #[test]
    fn arrows_skip_disabled_and_wrap() {
        let enabled = |i: usize| i != 1;
        assert_eq!(step_enabled(0, 1, 4, enabled), Some(2));
        assert_eq!(step_enabled(3, 1, 4, enabled), Some(0));
        assert_eq!(step_enabled(0, -1, 4, enabled), Some(3));
        assert_eq!(step_enabled(2, -1, 4, enabled), Some(0));
        assert_eq!(step_enabled(0, 1, 1, |_| true), None);
        assert_eq!(step_enabled(0, 1, 2, |i| i == 0), None);
    }
}

#[cfg(test)]
mod keycap_tests {
    use super::*;

    #[test]
    fn splits_alternatives_and_keys() {
        assert_eq!(
            shortcut_alternatives("Shift+E, Shift+Esc"),
            ["Shift+E", "Shift+Esc"]
        );
        assert_eq!(
            shortcut_alternatives("Ctrl+, or Alt+Q"),
            ["Ctrl+,", "Alt+Q"]
        );
        assert_eq!(shortcut_alternatives("Ctrl+, , Alt+Q"), ["Ctrl+,", "Alt+Q"]);
        assert_eq!(shortcut_alternatives("Shift+Q"), ["Shift+Q"]);
        assert_eq!(combo_keys("Ctrl++"), ["Ctrl", "+"]);
        assert_eq!(combo_keys("Ctrl + Q"), ["Ctrl", "Q"]);
    }
}

/// `.ui-section-title`: sans, 14px / 700, sentence case.
pub fn section_title(text: impl Into<SharedString>) -> gpui_kit::Div {
    div()
        .text_size(px(14.))
        .font_weight(FontWeight::BOLD)
        .text_color(c(theme::TEXT))
        .child(text.into())
}

/// Secondary prose under a heading.
pub fn hint(text: impl Into<SharedString>) -> gpui_kit::Div {
    div()
        .text_size(px(12.))
        .text_color(c(theme::MUTED))
        .child(text.into())
}

/// A row or block heading inside a card: 13px / 500.
pub fn label(text: impl Into<SharedString>) -> gpui_kit::Div {
    div()
        .text_size(px(13.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(c(theme::TEXT))
        .child(text.into())
}

/// `shared-ui/Card.svelte`: a seamed panel, not a floating one.
pub fn card() -> gpui_kit::Div {
    div()
        .flex()
        .flex_col()
        .rounded(theme::RADIUS_MD)
        .border_1()
        .border_color(c(theme::BORDER))
        .bg(c(theme::SURFACE))
}

/// A horizontal seam between rows inside a card.
pub fn seam() -> gpui_kit::Div {
    div().h(px(1.)).w_full().bg(c(theme::BORDER))
}

/// A page's scrolling column. It owns its scroll position so that a control or text field that
/// takes keyboard focus out of view can scroll it back (`Window::request_autoscroll`, which the
/// controls here and gpui-component's inputs call).
#[derive(IntoElement)]
struct Page {
    id: &'static str,
    title: Option<(&'static str, &'static str)>,
    sections: Vec<gpui_kit::AnyElement>,
}

impl RenderOnce for Page {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let scroll = window
            .use_keyed_state(
                SharedString::from(format!("{}-scroll", self.id)),
                cx,
                |_, _| gpui_kit::ScrollHandle::new(),
            )
            .read(cx)
            .clone();
        let handle = scroll.clone();
        let title = self.title;
        div()
            .id(self.id)
            .flex_1()
            .min_h_0()
            .relative()
            .child(
                div()
                    .id(SharedString::from(format!("{}-area", self.id)))
                    .size_full()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .child(
                        div()
                            .mx_auto()
                            .w_full()
                            .max_w(px(896.))
                            .p_8()
                            .flex()
                            .flex_col()
                            .gap_6()
                            .when_some(title, |this, (title, lede)| {
                                this.child(
                                    div()
                                        .max_w(px(672.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(6.))
                                        .child(page_title(title))
                                        .when(!lede.is_empty(), |this| {
                                            this.child(hint(lede).text_size(px(13.)))
                                        }),
                                )
                            })
                            .children(self.sections),
                    ),
            )
            // After the content, so the content has asked by the time this looks.
            .child(
                gpui_kit::canvas(
                    move |_, window, _| {
                        if let Some(wanted) = window.take_autoscroll() {
                            reveal(&handle, wanted, window);
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .vertical_scrollbar(&scroll)
    }
}

/// Scrolls `area` by the least that brings `wanted` (window coordinates) into view.
fn reveal(area: &gpui_kit::ScrollHandle, wanted: gpui_kit::Bounds<Pixels>, window: &mut Window) {
    let view = area.bounds();
    let mut offset = area.offset();
    let before = offset.y;
    if wanted.top() < view.top() {
        offset.y += view.top() - wanted.top();
    } else if wanted.bottom() > view.bottom() {
        offset.y -= wanted.bottom() - view.bottom();
    }
    offset.y = offset.y.clamp(-area.max_offset().y, px(0.));
    if offset.y != before {
        area.set_offset(offset);
        window.refresh();
    }
}

/// A scrolling page of sections with no title over them: the pack editor's tabs, whose names
/// the sidebar already shows.
pub fn page_body(
    id: &'static str,
    sections: impl IntoIterator<Item = gpui_kit::AnyElement>,
) -> impl IntoElement {
    Page {
        id,
        title: None,
        sections: sections.into_iter().collect(),
    }
}

/// The standard page frame: a scrolling column with a title and lede, capped at 896px wide.
pub fn page(
    id: &'static str,
    title: &'static str,
    lede: &'static str,
    sections: impl IntoIterator<Item = gpui_kit::AnyElement>,
) -> impl IntoElement {
    Page {
        id,
        title: Some((title, lede)),
        sections: sections.into_iter().collect(),
    }
}

type ChoiceHandler<T> = std::rc::Rc<dyn Fn(T, &mut Window, &mut App) + 'static>;
type ToggleIndexHandler = std::rc::Rc<dyn Fn(usize, &mut Window, &mut App) + 'static>;
type ToggleHandler = Box<dyn Fn(bool, &mut Window, &mut App) + 'static>;

/// `shared-ui/Toggle.svelte`. The track fills with the accent when on -- the one place outside
/// the primary button that carmine fills, because it is a state indicator inside a control.
#[derive(IntoElement)]
pub struct Toggle {
    id: ElementId,
    checked: bool,
    disabled: bool,
    on_change: Option<ToggleHandler>,
}

impl Toggle {
    pub fn new(id: impl Into<ElementId>, checked: bool) -> Self {
        Self {
            id: id.into(),
            checked,
            disabled: false,
            on_change: None,
        }
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn on_change(mut self, handler: impl Fn(bool, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Toggle {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let checked = self.checked;
        let interactive = !self.disabled && self.on_change.is_some();
        let handle = use_focus(&self.id, true, window, cx);
        let reveal = interactive.then(|| reveal_on_focus(&self.id, &handle, window, cx));
        div()
            .id(self.id)
            .relative()
            .focus_visible(focus_ring)
            .flex_none()
            .w(px(34.))
            .h(px(20.))
            .p(px(2.))
            .rounded_full()
            .border_1()
            .border_color(c(if checked {
                theme::ACCENT
            } else {
                theme::BORDER_STRONG
            }))
            .bg(c(if checked { theme::ACCENT } else { theme::BG }))
            .flex()
            .when(checked, |this| this.justify_end())
            .child(div().size(px(14.)).rounded_full().bg(c(if checked {
                theme::TEXT
            } else {
                theme::MUTED
            })))
            .children(reveal)
            .when(self.disabled, |this| this.opacity(0.45))
            .when(!self.disabled, |this| {
                this.cursor_pointer()
                    .when_some(self.on_change, |this, handler| {
                        this.track_focus(&handle)
                            .on_click(move |_, window, cx| handler(!checked, window, cx))
                    })
            })
    }
}

pub struct RadioOption<T> {
    pub value: T,
    pub label: SharedString,
    pub description: Option<SharedString>,
    pub disabled: bool,
}

impl<T> RadioOption<T> {
    pub fn new(value: T, label: impl Into<SharedString>) -> Self {
        Self {
            value,
            label: label.into(),
            description: None,
            disabled: false,
        }
    }

    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// The circle in front of a radio option: a ring, filling with the accent and a check when
/// chosen. Shared so every one-of-many list draws the same mark.
pub fn radio_mark(checked: bool) -> gpui_kit::Div {
    div()
        .size(px(16.))
        .flex_none()
        .rounded_full()
        .border_1()
        .border_color(c(if checked {
            theme::ACCENT
        } else {
            theme::BORDER_STRONG
        }))
        .bg(c(if checked { theme::ACCENT } else { theme::BG }))
        .flex()
        .items_center()
        .justify_center()
        .text_color(c(theme::TEXT))
        .when(checked, |this| {
            this.child(icon(IconName::Check).size(px(10.)))
        })
}

/// `shared-ui/RadioGroup.svelte`: a column of options, the mark filling with the accent.
///
/// By keyboard it is one tab stop, on the chosen option (the first, when none is); the arrow
/// keys move the choice to the next or previous enabled option, wrapping, as native radios do.
/// Space or Enter on an option chooses it.
pub fn radio_group<T: PartialEq + Clone + 'static>(
    id: &'static str,
    selected: &T,
    options: Vec<RadioOption<T>>,
    on_change: impl Fn(T, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    RadioGroup {
        id,
        selected: selected.clone(),
        options,
        on_change: std::rc::Rc::new(on_change),
    }
}

#[derive(IntoElement)]
struct RadioGroup<T: PartialEq + Clone + 'static> {
    id: &'static str,
    selected: T,
    options: Vec<RadioOption<T>>,
    on_change: ChoiceHandler<T>,
}

/// Where the arrow keys take a roving-focus group from `from`, one step in `delta` (1 or -1),
/// skipping what `enabled` rules out and wrapping at the ends. `None` when nowhere else is
/// enabled.
pub fn step_enabled(
    from: usize,
    delta: isize,
    count: usize,
    enabled: impl Fn(usize) -> bool,
) -> Option<usize> {
    (1..count)
        .map(|step| (from as isize + delta * step as isize).rem_euclid(count as isize) as usize)
        .find(|&index| enabled(index))
}

/// What a key does to an open menu of rows (a [`Select`]'s, the pack editor's `Menu`).
pub enum MenuKey {
    /// Not a menu key: let it through.
    Ignore,
    /// Ours but nothing to do (Enter with nothing highlighted).
    Swallow,
    Close,
    /// Move the highlight to this row.
    Highlight(usize),
    /// Run this row and close.
    Pick(usize),
}

/// Up/Down move the highlight over the `enabled` rows of `count`, wrapping, from `highlight` (or
/// to the first row when there is none); Home/End jump to the ends; Enter or Space picks the
/// highlighted row; Escape closes. Modified keys are not ours.
pub fn menu_key(
    key: &gpui_kit::Keystroke,
    highlight: Option<usize>,
    count: usize,
    enabled: impl Fn(usize) -> bool,
) -> MenuKey {
    if key.modifiers.control || key.modifiers.platform {
        return MenuKey::Ignore;
    }
    let first = (0..count).find(|&index| enabled(index));
    match key.key.as_str() {
        "escape" => MenuKey::Close,
        "down" | "up" => {
            let delta = if key.key == "down" { 1 } else { -1 };
            let next = match highlight {
                Some(from) => step_enabled(from, delta, count, &enabled),
                None => first,
            };
            next.map_or(MenuKey::Swallow, MenuKey::Highlight)
        }
        "home" => first.map_or(MenuKey::Swallow, MenuKey::Highlight),
        "end" => (0..count)
            .rev()
            .find(|&index| enabled(index))
            .map_or(MenuKey::Swallow, MenuKey::Highlight),
        "enter" | "space" => highlight
            .filter(|&index| enabled(index))
            .map_or(MenuKey::Swallow, MenuKey::Pick),
        _ => MenuKey::Ignore,
    }
}

/// The arrow keys' direction: down and right step forward, up and left back.
fn arrow_delta(event: &gpui_kit::KeyDownEvent) -> Option<isize> {
    if event.keystroke.modifiers.modified() {
        return None;
    }
    match event.keystroke.key.as_str() {
        "down" | "right" => Some(1),
        "up" | "left" => Some(-1),
        _ => None,
    }
}

impl<T: PartialEq + Clone + 'static> RenderOnce for RadioGroup<T> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            selected,
            options,
            on_change,
        } = self;
        let count = options.len();
        let chosen = options.iter().position(|option| option.value == selected);
        // The one tab stop: the chosen option, or the first enabled when nothing is chosen.
        let stop = chosen.or_else(|| options.iter().position(|option| !option.disabled));
        let handles: Vec<gpui_kit::FocusHandle> = (0..count)
            .map(|index| {
                window
                    .use_keyed_state(
                        (SharedString::from(format!("{id}-focus")), index),
                        cx,
                        |_, cx| cx.focus_handle(),
                    )
                    .read(cx)
                    .clone()
                    .tab_stop(stop == Some(index))
            })
            .collect();
        let reveals: Vec<_> = handles
            .iter()
            .enumerate()
            .map(|(index, handle)| {
                reveal_on_focus(&ElementId::from((id, index)), handle, window, cx)
            })
            .collect();
        let mut reveals = reveals.into_iter().map(Some).collect::<Vec<_>>();
        let handles = std::rc::Rc::new(handles);
        let values: std::rc::Rc<Vec<(T, bool)>> = std::rc::Rc::new(
            options
                .iter()
                .map(|option| (option.value.clone(), option.disabled))
                .collect(),
        );
        div()
            .flex()
            .flex_col()
            .gap_1()
            .children(options.into_iter().enumerate().map(move |(index, option)| {
                let checked = chosen == Some(index);
                let click = on_change.clone();
                let keys = on_change.clone();
                let value = option.value.clone();
                let values = values.clone();
                let handles = handles.clone();
                let handle = handles[index].clone();
                div()
                    .id((id, index))
                    .track_focus(&handle)
                    .focus_visible(focus_ring_flat)
                    .relative()
                    .w_full()
                    .min_h(theme::CONTROL_NORMAL)
                    .px_3()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded(theme::RADIUS_MD)
                    .when(checked, |this| this.bg(c(theme::SURFACE_RAISED)))
                    .child(radio_mark(checked))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .when(checked, |this| this.font_weight(FontWeight::MEDIUM))
                                    .child(option.label),
                            )
                            .when_some(option.description, |this, description| {
                                this.child(hint(description))
                            }),
                    )
                    .children(reveals[index].take())
                    .when(option.disabled, |this| this.opacity(0.45))
                    .when(!option.disabled && !checked, |this| {
                        this.cursor_pointer()
                            .hover(|style| style.bg(c(theme::SURFACE_RAISED)))
                            .on_click(move |_, window, cx| click(value.clone(), window, cx))
                    })
                    .when(!option.disabled, |this| {
                        this.on_key_down(move |event, window, cx| {
                            let Some(delta) = arrow_delta(event) else {
                                return;
                            };
                            cx.stop_propagation();
                            let Some(next) =
                                step_enabled(index, delta, values.len(), |i| !values[i].1)
                            else {
                                return;
                            };
                            keys(values[next].0.clone(), window, cx);
                            window.focus(&handles[next], cx);
                        })
                    })
            }))
    }
}

pub struct SelectOption<T> {
    pub value: T,
    pub label: SharedString,
    /// Shown under the label in the open menu, never in the trigger: the trigger names the
    /// current choice, it doesn't re-explain it.
    pub description: Option<SharedString>,
    pub disabled: bool,
}

impl<T> SelectOption<T> {
    pub fn new(value: T, label: impl Into<SharedString>) -> Self {
        Self {
            value,
            label: label.into(),
            description: None,
            disabled: false,
        }
    }

    pub fn description(mut self, description: Option<impl Into<SharedString>>) -> Self {
        self.description = description.map(Into::into);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

/// `shared-ui/Select.svelte`: a trigger showing the current choice and a menu under it. Whether
/// the menu is open is kept in keyed window state, so callers only own the value.
///
/// By keyboard the trigger is a tab stop. Space, Enter, Down, Up and Alt+Down open the menu;
/// focus stays on the trigger while it is open, and the arrow keys (and Home and End) move a
/// highlight through the enabled options, Enter or Space picks the highlighted one, and Escape
/// closes the menu. Tabbing away closes it too.
#[derive(IntoElement)]
pub struct Select<T: PartialEq + Clone + 'static> {
    id: ElementId,
    selected: T,
    options: Vec<SelectOption<T>>,
    placeholder: SharedString,
    disabled: bool,
    on_change: Option<SelectHandler<T>>,
}

type SelectHandler<T> = std::rc::Rc<dyn Fn(T, &mut Window, &mut App) + 'static>;

impl<T: PartialEq + Clone + 'static> Select<T> {
    pub fn new(id: impl Into<ElementId>, selected: T, options: Vec<SelectOption<T>>) -> Self {
        Self {
            id: id.into(),
            selected,
            options,
            placeholder: "Select...".into(),
            disabled: false,
            on_change: None,
        }
    }

    /// What the trigger says when the current value is none of the options.
    pub fn placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn on_change(mut self, handler: impl Fn(T, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Some(std::rc::Rc::new(handler));
        self
    }
}

impl<T: PartialEq + Clone + 'static> RenderOnce for Select<T> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let open_state = window.use_keyed_state(self.id.clone(), cx, |_, _| false);
        // The trigger holds focus the whole time, the menu open or not, so the keys reach it and
        // Escape closes the menu with focus still on the trigger.
        let focus = window.use_keyed_state(
            SharedString::from(format!("{:?}-focus", self.id)),
            cx,
            |_, cx| cx.focus_handle(),
        );
        let focus = focus.read(cx).clone().tab_stop(!self.disabled);
        // A menu doesn't outlive the focus: tabbing away from an open one closes it.
        let wanted = *open_state.read(cx);
        let open = wanted && !self.disabled && focus.is_focused(window);
        if wanted && !open {
            let stale = open_state.clone();
            window.defer(cx, move |_, cx| {
                stale.update(cx, |open, cx| {
                    *open = false;
                    cx.notify();
                })
            });
        }
        // The option the keyboard is on while the menu is open; `None` when it was opened by
        // mouse, which highlights by hover.
        let highlight_state = window.use_keyed_state(
            SharedString::from(format!("{:?}-highlight", self.id)),
            cx,
            |_, _| None::<usize>,
        );
        let highlight = if open {
            *highlight_state.read(cx)
        } else {
            None
        };
        // Scrolls the highlighted option into view.
        let scroll = window.use_keyed_state(
            SharedString::from(format!("{:?}-scroll", self.id)),
            cx,
            |_, _| gpui_kit::ScrollHandle::new(),
        );
        let scroll = scroll.read(cx).clone();
        // Where the select was last drawn, so the menu can open leftwards from its right edge
        // when there's no room to the right. (gpui's own fit flips it to end at the select's
        // left edge, a menu-width away from it.)
        let bounds_state = window.use_keyed_state(
            SharedString::from(format!("{:?}-bounds", self.id)),
            cx,
            |_, _| None::<gpui_kit::Bounds<Pixels>>,
        );
        let align_right = bounds_state.read(cx).is_some_and(|bounds| {
            bounds.left() + MENU_MAX_WIDTH > window.viewport_size().width - px(8.)
        });
        let current = self
            .options
            .iter()
            .find(|option| option.value == self.selected)
            .map(|option| option.label.clone())
            .unwrap_or_else(|| self.placeholder.clone());

        // The value and a chevron in a bordered box, the size of a compact button, so it sits
        // level with the buttons and fields around it. (It was bare text for a while; beside
        // boxed controls that read as a stray label.)
        let toggle_state = open_state.clone();
        let choices: std::rc::Rc<Vec<(T, bool)>> = std::rc::Rc::new(
            self.options
                .iter()
                .map(|option| (option.value.clone(), option.disabled))
                .collect(),
        );
        let selected_index = self
            .options
            .iter()
            .position(|option| option.value == self.selected);
        let reveal = reveal_on_focus(&self.id, &focus, window, cx);
        let trigger = div()
            .id("trigger")
            .track_focus(&focus)
            .focus_visible(focus_ring)
            .relative()
            .h(theme::CONTROL_COMPACT)
            .px(px(10.))
            .flex()
            .items_center()
            .gap(px(6.))
            .max_w_full()
            .rounded(theme::RADIUS_MD)
            .border_1()
            .border_color(c(theme::BORDER_STRONG))
            .bg(c(if open {
                theme::SURFACE_RAISED
            } else {
                theme::SURFACE
            }))
            .text_size(px(13.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(c(theme::TEXT))
            .when(!self.disabled, |this| {
                this.hover(|style| style.bg(c(theme::SURFACE_RAISED)))
            })
            .child(div().min_w_0().truncate().child(current))
            .child(
                div().flex_none().text_color(c(theme::MUTED)).child(
                    icon(if open {
                        IconName::ChevronUp
                    } else {
                        IconName::ChevronDown
                    })
                    .size(px(14.)),
                ),
            )
            .child(reveal)
            .when(self.disabled, |this| this.opacity(0.45))
            .when(!self.disabled, |this| {
                let focus = focus.clone();
                let on_change = self.on_change.clone();
                let key_state = open_state.clone();
                let key_highlight = highlight_state.clone();
                let key_scroll = scroll.clone();
                this.cursor_pointer()
                    .on_click(move |event, window, cx| {
                        // Space and Enter open it on key down (below); the click they make on
                        // release would close it again.
                        if matches!(event, ClickEvent::Keyboard(_)) {
                            return;
                        }
                        let opening = !*toggle_state.read(cx);
                        toggle_state.update(cx, |open, cx| {
                            *open = opening;
                            cx.notify();
                        });
                        highlight_state.update(cx, |highlight, _| *highlight = None);
                        if opening {
                            window.focus(&focus, cx);
                        }
                    })
                    .on_key_down(move |event, window, cx| {
                        let key = event.keystroke.key.as_str();
                        let modifiers = event.keystroke.modifiers;
                        let set_open = |cx: &mut App, open: bool| {
                            key_state.update(cx, |state, cx| {
                                *state = open;
                                cx.notify();
                            });
                        };
                        let set_highlight = |cx: &mut App, index: Option<usize>| {
                            key_highlight.update(cx, |state, cx| {
                                *state = index;
                                cx.notify();
                            });
                            if let Some(index) = index {
                                key_scroll.scroll_to_item(index);
                            }
                        };
                        let enabled = |index: usize| !choices[index].1;
                        if !open {
                            let opens = match key {
                                "space" | "enter" => !modifiers.modified(),
                                "up" | "down" => {
                                    !(modifiers.control || modifiers.platform || modifiers.shift)
                                }
                                _ => false,
                            };
                            if opens {
                                cx.stop_propagation();
                                set_open(cx, true);
                                // From the current choice, or the first one there is.
                                let start = selected_index
                                    .filter(|&index| enabled(index))
                                    .or_else(|| (0..choices.len()).find(|&index| enabled(index)));
                                set_highlight(cx, start);
                            }
                            return;
                        }
                        if modifiers.control || modifiers.platform {
                            return;
                        }
                        match menu_key(&event.keystroke, highlight, choices.len(), enabled) {
                            MenuKey::Ignore => {}
                            MenuKey::Swallow => cx.stop_propagation(),
                            // Only the menu closes, not a dialog the select sits in.
                            MenuKey::Close => {
                                cx.stop_propagation();
                                set_open(cx, false);
                            }
                            MenuKey::Highlight(index) => {
                                cx.stop_propagation();
                                set_highlight(cx, Some(index));
                            }
                            MenuKey::Pick(index) => {
                                cx.stop_propagation();
                                set_open(cx, false);
                                if let Some(on_change) = &on_change {
                                    on_change(choices[index].0.clone(), window, cx);
                                }
                            }
                        }
                    })
            });

        let menu = open.then(|| {
            let close_state = open_state.clone();
            // The scroll area is tracked here, rather than by `overflow_y_scrollbar`, so the
            // keyboard can scroll the highlighted row into view.
            let area = div()
                .id("menu-list")
                .max_h(px(280.))
                .p_1()
                .flex()
                .flex_col()
                .overflow_y_scroll()
                .track_scroll(&scroll)
                .children(self.options.into_iter().enumerate().map(|(index, option)| {
                    let selected = option.value == self.selected;
                    // The keyboard's row once it has one; else the current choice.
                    let raised = highlight.map_or(selected, |highlighted| highlighted == index);
                    let on_change = self.on_change.clone();
                    let open_state = open_state.clone();
                    let value = option.value;
                    div()
                        .id(index)
                        .px_2()
                        .py(px(6.))
                        .rounded(theme::RADIUS_SM)
                        .text_size(px(13.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        // The current choice is a raised row, as in the sidebar.
                        .when(raised, |this| this.bg(c(theme::SURFACE_HIGHLIGHT)))
                        .when(selected, |this| this.font_weight(FontWeight::MEDIUM))
                        // Only the description wraps; the label stays on one line, so a long
                        // explanation grows the row down instead of squeezing the name it
                        // belongs to.
                        .child(div().min_w_0().truncate().child(option.label))
                        .when_some(option.description, |this, description| {
                            this.child(
                                hint(description)
                                    .text_size(px(11.))
                                    .font_weight(FontWeight::NORMAL),
                            )
                        })
                        .when(option.disabled, |this| this.text_color(c(theme::MUTED)))
                        .when(!option.disabled, |this| {
                            this.cursor_pointer()
                                .hover(|style| style.bg(c(theme::SURFACE_HIGHLIGHT)))
                                .on_click(move |_, window, cx| {
                                    open_state.update(cx, |open, cx| {
                                        *open = false;
                                        cx.notify();
                                    });
                                    if let Some(on_change) = &on_change {
                                        on_change(value.clone(), window, cx);
                                    }
                                })
                        })
                }));
            let list = div()
                .relative()
                .min_w(px(200.))
                .max_w(MENU_MAX_WIDTH)
                .child(area)
                .vertical_scrollbar(&scroll);
            // Scrolled by an inner box, framed by an outer one: the scrollbar wrapper keeps the
            // caller's size but not its other styles.
            let menu = floating(
                theme::CONTROL_COMPACT,
                align_right,
                popover_surface().id("menu").child(list),
            );
            let backdrop = dismiss_layer("select-backdrop", window, move |_, cx| {
                close_state.update(cx, |open, cx| {
                    *open = false;
                    cx.notify();
                })
            });
            [backdrop.into_any_element(), menu.into_any_element()]
        });

        div()
            .id(self.id)
            .relative()
            .flex()
            .min_w_0()
            .max_w_full()
            .child(trigger)
            .child(
                gpui_kit::canvas(
                    move |bounds, _, cx| {
                        bounds_state.update(cx, |stored, _| *stored = Some(bounds));
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .children(menu.into_iter().flatten())
    }
}

/// The widest a [`Select`]'s menu gets.
const MENU_MAX_WIDTH: Pixels = px(360.);

/// A row of joined buttons, each its own on/off switch (the days of a week): any number can be
/// on, and a click flips one. An "on" segment is raised with a carmine underline. For picking
/// one of several options use [`Select`], or [`radio_group`] when every option should show.
///
/// By keyboard every segment is a tab stop, the arrow keys move focus along the row, and Space or
/// Enter flips the focused one.
pub fn segmented_toggles(
    id: impl Into<SharedString>,
    options: Vec<(SharedString, bool)>,
    on_toggle: impl Fn(usize, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    SegmentedToggles {
        id: id.into(),
        options,
        on_toggle: std::rc::Rc::new(on_toggle),
    }
}

#[derive(IntoElement)]
struct SegmentedToggles {
    id: SharedString,
    options: Vec<(SharedString, bool)>,
    on_toggle: ToggleIndexHandler,
}

impl RenderOnce for SegmentedToggles {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            options,
            on_toggle,
        } = self;
        let count = options.len();
        let handles: std::rc::Rc<Vec<gpui_kit::FocusHandle>> = std::rc::Rc::new(
            (0..count)
                .map(|index| {
                    window
                        .use_keyed_state(
                            (SharedString::from(format!("{id}-focus")), index),
                            cx,
                            |_, cx| cx.focus_handle(),
                        )
                        .read(cx)
                        .clone()
                        .tab_stop(true)
                })
                .collect(),
        );
        let reveals: Vec<_> = handles
            .iter()
            .enumerate()
            .map(|(index, handle)| {
                reveal_on_focus(&ElementId::from((id.clone(), index)), handle, window, cx)
            })
            .collect();
        let mut reveals = reveals.into_iter().map(Some).collect::<Vec<_>>();
        segment_row().children(
            options
                .into_iter()
                .enumerate()
                .map(move |(index, (label, on))| {
                    let on_toggle = on_toggle.clone();
                    let handle = handles[index].clone();
                    let handles = handles.clone();
                    segment((id.clone(), index), index + 1 == count, label, on)
                        .track_focus(&handle)
                        .focus_visible(focus_ring_flat)
                        .children(reveals[index].take())
                        .cursor_pointer()
                        .on_click(move |_, window, cx| on_toggle(index, window, cx))
                        .on_key_down(move |event, window, cx| {
                            let Some(delta) = arrow_delta(event) else {
                                return;
                            };
                            cx.stop_propagation();
                            let next = index as isize + delta;
                            if (0..handles.len() as isize).contains(&next) {
                                window.focus(&handles[next as usize], cx);
                            }
                        })
                }),
        )
    }
}

fn segment_row() -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        // As wide as its segments, even in a column that stretches its children.
        .self_start()
        .h(theme::CONTROL_NORMAL)
        .rounded(theme::RADIUS_MD)
        .border_1()
        .border_color(c(theme::BORDER_STRONG))
        .overflow_hidden()
}

fn segment(
    id: impl Into<ElementId>,
    last: bool,
    label: SharedString,
    on: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .relative()
        .px(px(12.))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(13.))
        .when(!last, |this| {
            this.border_r_1().border_color(c(theme::BORDER))
        })
        .map(|this| {
            if on {
                this.bg(c(theme::SURFACE_RAISED))
                    .text_color(c(theme::TEXT))
                    .font_weight(FontWeight::MEDIUM)
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .h(px(2.))
                            .bg(c(theme::ACCENT_HOVER)),
                    )
            } else {
                this.text_color(c(theme::MUTED))
                    .cursor_pointer()
                    .hover(|style| style.text_color(c(theme::TEXT)))
            }
        })
        .child(label)
}

/// Redraws the view when `input` gains or loses focus, so a field box around it can light its
/// border: focusing an input redraws the input, not the view that draws the box. gpui's own focus
/// events, which (unlike gpui-component's `InputEvent::Blur`) always arrive.
pub fn track_focus_of<T: 'static, E: gpui_kit::Focusable>(
    input: &gpui_kit::Entity<E>,
    window: &mut Window,
    cx: &mut gpui_kit::Context<T>,
) -> [gpui_kit::Subscription; 2] {
    let handle = input.read(cx).focus_handle(cx);
    [
        cx.on_focus(&handle, window, |_, _, cx| cx.notify()),
        cx.on_blur(&handle, window, |_, _, cx| cx.notify()),
    ]
}

/// Keeps the view's `slot` naming `input` while it has focus, and redraws the view on each change,
/// so a field box drawn around it can light its border without needing the `Window` at render
/// time. Blur only clears the slot if it still names this input, so the order the old field's
/// blur and the new one's focus arrive in doesn't matter.
pub fn track_focused_input<T: 'static, E: gpui_kit::Focusable>(
    input: &gpui_kit::Entity<E>,
    slot: fn(&mut T) -> &mut Option<gpui_kit::EntityId>,
    window: &mut Window,
    cx: &mut gpui_kit::Context<T>,
) -> [gpui_kit::Subscription; 2] {
    let handle = input.read(cx).focus_handle(cx);
    let id = input.entity_id();
    [
        cx.on_focus(&handle, window, move |this, _, cx| {
            *slot(this) = Some(id);
            cx.notify();
        }),
        cx.on_blur(&handle, window, move |this, _, cx| {
            let focused = slot(this);
            if *focused == Some(id) {
                *focused = None;
            }
            cx.notify();
        }),
    ]
}

/// Takes focus out of a text field when a press lands outside it, as a web page does: the field
/// commits (fields listen for blur) and its border goes out. Focus goes to `root`, the handle the
/// window's key bindings are on, rather than nowhere, so shortcuts keep working. Attach it to the
/// window's root element. It runs before anything under the press, so a press on another field
/// still focuses that one. Presses on popovers and dialogs (which occlude the root) don't
/// reach it, so picking a suggestion under a field leaves the field focused.
pub fn leave_field_on_outside_press<E: InteractiveElement>(
    element: E,
    root: gpui_kit::FocusHandle,
) -> E {
    element.capture_any_mouse_down(move |event, window, cx| {
        use gpui_kit::component::WindowExt as _;
        let Some(input) = window.focused_input(cx) else {
            return;
        };
        let bounds = if let Some(state) = input.as_input() {
            state.read(cx).input_bounds()
        } else if let Some(state) = input.as_textarea() {
            state.read(cx).input_bounds()
        } else {
            return;
        };
        if !bounds.contains(&event.position) {
            window.focus(&root, cx);
        }
    })
}

/// Makes a double-click in a one-line text field select all of it, rather than the word (or the
/// lone `.`) under the pointer: the fields here hold names and numbers, which are replaced whole
/// far more often than edited a word at a time. Multi-line fields keep word selection. Attach it
/// to the window's root element.
pub fn select_all_on_double_click<E: InteractiveElement>(element: E) -> E {
    element.capture_any_mouse_down(|event, window, cx| {
        if event.button != gpui_kit::MouseButton::Left || event.click_count != 2 {
            return;
        }
        let position = event.position;
        // After the field has handled the press (selecting the word), so this has the last say.
        window.defer(cx, move |window, cx| {
            use gpui_kit::component::WindowExt as _;
            let Some(input) = window.focused_input(cx) else {
                return;
            };
            let Some(state) = input.as_input().cloned() else {
                return;
            };
            if state.read(cx).input_bounds().contains(&position) {
                state.update(cx, |state, cx| state.select_all(window, cx));
            }
        });
    })
}

/// The border of a box drawn around a text input: lit while the input has focus.
pub fn field_border(focused: bool) -> gpui_kit::Hsla {
    c(if focused {
        theme::FOCUS
    } else {
        theme::BORDER_STRONG
    })
}

/// A search box: a magnifier, then the input, the border lit while it has focus. Size it (`w`)
/// at the call site.
pub fn search_field(
    input: &gpui_kit::Entity<gpui_kit::component::input::InputState>,
    focused: bool,
) -> gpui_kit::Div {
    div()
        .h(theme::CONTROL_COMPACT)
        .pl_2()
        .flex()
        .items_center()
        .rounded(theme::RADIUS_MD)
        .border_1()
        .border_color(c(if focused {
            theme::FOCUS
        } else {
            theme::BORDER_STRONG
        }))
        .bg(c(theme::BG))
        .child(
            div()
                .flex_none()
                .text_color(c(theme::MUTED))
                .child(icon(IconName::Search).size(px(14.))),
        )
        .child(
            gpui_kit::component::input::Input::new(input)
                .appearance(false)
                .text_size(px(12.))
                .flex_1(),
        )
}

/// The horizontal padding gpui-component puts inside an input even with its frame off. A box
/// drawn around an input adds none of its own, so the text sits where a label above it starts
/// plus this.
pub const INPUT_PAD: gpui_kit::Pixels = px(10.);

/// Deferred priorities for floating layers. Popovers go above the media viewer (which is drawn at
/// 2), so a dropdown opened from the viewer's rail isn't hidden behind it.
pub const POPOVER_BACKDROP_PRIORITY: usize = 10;
pub const POPOVER_PRIORITY: usize = 11;
/// Dialogs are modal: above everything, an open popover included.
pub const DIALOG_PRIORITY: usize = 20;

/// The box a popover's content sits in: raised, bordered, with the hard offset shadow. Takes
/// presses itself, so a click in it doesn't fall through to the [`dismiss_layer`] under it.
pub fn popover_surface() -> gpui_kit::Div {
    div()
        .occlude()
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
}

/// Floats `content` over the page, `top` below the top of the element this is a child of (which
/// must be `.relative()`), lined up with its left edge, or its right with `align_right`. It takes
/// no room in the layout and draws above everything but dialogs. Where there's no room for it
/// below, it opens above the element instead, and it's kept inside the window either way.
pub fn floating(
    top: gpui_kit::Pixels,
    align_right: bool,
    content: impl IntoElement,
) -> gpui_kit::Div {
    // The gap between the element and the layer, as padding: the layer is anchored at the
    // element's top and pushed down, so flipping it puts its bottom at the element's top, and
    // the padding keeps the same gap there. It's not part of the surface, so a press in it
    // still lands on the dismiss layer.
    const GAP: f32 = 4.;
    let layer = gpui_kit::anchored()
        .anchor(if align_right {
            gpui_kit::Anchor::TopRight
        } else {
            gpui_kit::Anchor::TopLeft
        })
        .offset(gpui_kit::point(px(0.), top - px(GAP)))
        .child(div().py(px(GAP)).child(content));
    div()
        .absolute()
        .top_0()
        .map(|this| {
            if align_right {
                this.right_0()
            } else {
                this.left_0()
            }
        })
        .child(gpui_kit::deferred(layer).with_priority(POPOVER_PRIORITY))
}

/// An invisible layer over the whole window, under an open popover: a press anywhere else lands
/// on it and closes the popover. Including the popover's own trigger, so a second click on the
/// trigger closes it rather than closing it on press and reopening it on release.
pub fn dismiss_layer(
    id: &'static str,
    window: &Window,
    on_dismiss: impl Fn(&mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let viewport = window.viewport_size();
    gpui_kit::deferred(
        gpui_kit::anchored()
            .position(gpui_kit::point(px(0.), px(0.)))
            .child(
                div()
                    .id(id)
                    .block_mouse_except_scroll()
                    .w(viewport.width)
                    .h(viewport.height)
                    .on_mouse_down(gpui_kit::MouseButton::Left, move |_, window, cx| {
                        on_dismiss(window, cx)
                    }),
            ),
    )
    .with_priority(POPOVER_BACKDROP_PRIORITY)
}

/// `shared-ui/Checkbox.svelte`: the box fills with the accent when checked.
pub fn checkbox(checked: bool) -> gpui_kit::Div {
    div()
        .flex_none()
        .size(px(16.))
        .rounded(theme::RADIUS_SM)
        .border_1()
        .border_color(c(if checked {
            theme::ACCENT
        } else {
            theme::BORDER_STRONG
        }))
        .bg(c(if checked { theme::ACCENT } else { theme::BG }))
        .flex()
        .items_center()
        .justify_center()
        .text_color(c(theme::TEXT))
        .when(checked, |this| {
            this.child(icon(IconName::Check).size(px(12.)))
        })
}

pub struct DialogAction {
    pub label: SharedString,
    pub variant: Variant,
    pub on_click: ClickHandler,
}

impl DialogAction {
    pub fn new(
        label: impl Into<SharedString>,
        variant: Variant,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            variant,
            on_click: Box::new(on_click),
        }
    }
}

/// `shared-ui/Dialog.svelte`: a modal styled as a spawned popup window -- the one bold motif in
/// the design. A slim titlebar with a carmine dot and a mono title, sharp corners, a hard offset
/// shadow, and one faded echo frame behind it, as though an earlier popup were still there.
///
/// Drawn over the whole window. `on_close` runs for the backdrop, the close button and Escape.
/// Focus moves to `focus` (the dialog's own handle, which the caller holds) when it opens, so Escape
/// reaches it and Tab starts inside it; it stays inside while the dialog is up; and it goes back to
/// where it was when the dialog stops being drawn. A caller that focuses `focus` itself when
/// opening makes this start from the dialog and so skips the return; leave that to this.
pub fn dialog(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    actions: Vec<DialogAction>,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
    focus: &gpui_kit::FocusHandle,
    window: &mut Window,
) -> impl IntoElement {
    let body =
        div()
            .p_4()
            .flex()
            .flex_col()
            .child(hint(description).text_size(px(13.)).mb(px(18.)))
            .child(div().flex().justify_end().gap_2().children(
                actions.into_iter().enumerate().map(|(index, action)| {
                    let on_click = action.on_click;
                    Button::new(("dialog-action", index), action.label)
                        .variant(action.variant)
                        .size(Size::Compact)
                        .on_click(move |event, window, cx| on_click(event, window, cx))
                }),
            ));
    dialog_window(title, px(400.), body, on_close, focus, window)
}

/// Moves focus with `advance` (next or previous tab stop) but keeps it inside `container`, a
/// dialog's handle: a modal's controls are the only ones Tab reaches. gpui offers no list of the
/// tab stops to pick from, so this advances until focus lands inside, which only the last
/// published focus is seen of.
fn trap_focus(
    container: &gpui_kit::FocusHandle,
    window: &mut Window,
    cx: &mut App,
    advance: fn(&mut Window, &mut App),
) {
    advance(window, cx);
    let mut visited = Vec::new();
    while !container.contains_focused(window, cx) {
        let focused = window.focused(cx);
        // Round the whole window and never inside (a dialog with nothing to tab to).
        if visited.contains(&focused) {
            window.focus(container, cx);
            break;
        }
        visited.push(focused);
        advance(window, cx);
    }
}

/// Moves focus into a dialog when it first draws, and back to where it was when it stops
/// drawing. Lives in the dialog's element tree so its state exists exactly as long as the dialog.
#[derive(IntoElement)]
struct DialogFocusScope {
    focus: gpui_kit::FocusHandle,
}

struct DialogFocusState;

impl RenderOnce for DialogFocusScope {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let focus = self.focus;
        window.use_keyed_state("dialog-focus-scope", cx, move |window, cx| {
            // What had focus before, unless the caller already moved it into the dialog.
            let previous = window
                .focused(cx)
                .filter(|handle| *handle != focus)
                .map(|handle| handle.downgrade());
            let window_handle = window.window_handle();
            let target = focus.clone();
            window.defer(cx, move |window, cx| {
                if !target.contains_focused(window, cx) {
                    window.focus(&target, cx);
                }
            });
            cx.on_release(move |_, cx| {
                cx.defer(move |cx| {
                    window_handle
                        .update(cx, |_, window, cx| {
                            // Only if nothing took focus since: the dialog's own controls are gone
                            // by now, so focus is on the dialog's handle or nowhere.
                            let adrift = window.focused(cx).is_none_or(|now| now == focus);
                            if let Some(previous) = previous.and_then(|weak| weak.upgrade()) {
                                if adrift {
                                    window.focus(&previous, cx);
                                }
                            }
                        })
                        .ok();
                });
            })
            .detach();
            DialogFocusState
        });
        div().absolute().size_0()
    }
}

/// Takes keyboard focus for `focus` when it first draws and gives it back to what had it when it
/// stops drawing: the same hand-over a dialog does, for any popup that holds focus while open (a
/// context menu). Put it in the popup's element tree; `focus` must be tracked by the popup.
pub fn focus_scope(focus: &gpui_kit::FocusHandle) -> impl IntoElement {
    DialogFocusScope {
        focus: focus.clone(),
    }
}

/// The width a [`dialog_window`] of `width` actually gets in this window: it keeps a margin.
pub fn dialog_width(width: Pixels, window: &Window) -> Pixels {
    width.min(window.viewport_size().width - px(48.))
}

/// The spawned-popup frame of [`dialog`] around any body: titlebar, hard shadow, echo frame,
/// backdrop. `width` is the most it takes; see [`dialog_width`].
pub fn dialog_window(
    title: impl Into<SharedString>,
    width: Pixels,
    body: impl IntoElement,
    on_close: impl Fn(&mut Window, &mut App) + 'static,
    focus: &gpui_kit::FocusHandle,
    window: &mut Window,
) -> impl IntoElement {
    let on_close = std::rc::Rc::new(on_close);
    let viewport = window.viewport_size();
    let backdrop_close = on_close.clone();
    let button_close = on_close.clone();
    let key_close = on_close.clone();
    let panel_width = dialog_width(width, window);
    let (next_focus, prev_focus) = (focus.clone(), focus.clone());

    let panel = div()
        .id("dialog-panel")
        .relative()
        .w(panel_width)
        .flex()
        .flex_col()
        .rounded(theme::RADIUS_MD)
        .border_1()
        .border_color(c(theme::BORDER_STRONG))
        .bg(c(theme::SURFACE))
        .shadow(vec![gpui_kit::BoxShadow {
            color: theme::shadow_pop(),
            offset: gpui_kit::point(px(6.), px(6.)),
            blur_radius: px(0.),
            spread_radius: px(0.),
            inset: false,
        }])
        // Clicks inside the panel must not reach the backdrop. One that took focus out of a
        // field (to the window's root) gives it back to the dialog, so Escape still closes it.
        .on_mouse_down(gpui_kit::MouseButton::Left, {
            let focus = focus.clone();
            move |_, window, cx| {
                cx.stop_propagation();
                if !focus.contains_focused(window, cx) {
                    window.focus(&focus, cx);
                }
            }
        })
        .child(
            div()
                .h(px(32.))
                .px(px(10.))
                .flex()
                .items_center()
                .gap_2()
                .border_b_1()
                .border_color(c(theme::BORDER))
                .bg(c(theme::SURFACE_RAISED))
                .rounded_t(theme::RADIUS_MD)
                .child(
                    div()
                        .size(px(8.))
                        .flex_none()
                        .rounded_full()
                        .bg(c(theme::ACCENT)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c(theme::TEXT))
                        .child(title.into()),
                )
                .child(
                    div()
                        .id("dialog-close")
                        .focus_ring_flat()
                        .size(px(24.))
                        .mr(px(-4.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(theme::RADIUS_SM)
                        .text_color(c(theme::MUTED))
                        .cursor_pointer()
                        .hover(|style| {
                            style
                                .bg(c(theme::SURFACE_HIGHLIGHT))
                                .text_color(c(theme::TEXT))
                        })
                        .child(gpui_kit::assets::IconName::Close)
                        .text_size(px(12.))
                        .on_click(move |_, window, cx| button_close(window, cx)),
                ),
        )
        .child(body);

    gpui_kit::deferred(
        gpui_kit::anchored()
            .position(gpui_kit::point(px(0.), px(0.)))
            .child(
                div()
                    .id("dialog-backdrop")
                    .track_focus(focus)
                    .on_action(move |_: &FocusNext, window, cx| {
                        trap_focus(&next_focus, window, cx, Window::focus_next)
                    })
                    .on_action(move |_: &FocusPrev, window, cx| {
                        trap_focus(&prev_focus, window, cx, Window::focus_prev)
                    })
                    .occlude()
                    .w(viewport.width)
                    .h(viewport.height)
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(gpui_kit::rgba(0x0000009e))
                    .on_mouse_down(gpui_kit::MouseButton::Left, move |_, window, cx| {
                        backdrop_close(window, cx)
                    })
                    .on_key_down(move |event, window, cx| {
                        if event.keystroke.key == "escape" {
                            key_close(window, cx);
                        }
                    })
                    .child(DialogFocusScope {
                        focus: focus.clone(),
                    })
                    .child(
                        div()
                            .relative()
                            // The echo frame: one earlier spawn, behind the live window.
                            .child(
                                div()
                                    .absolute()
                                    .top(px(-10.))
                                    .left(px(-10.))
                                    .right(px(10.))
                                    .bottom(px(10.))
                                    .rounded(theme::RADIUS_MD)
                                    .border_1()
                                    .border_color(c(theme::BORDER))
                                    .bg(gpui_kit::rgba(0x0a080966)),
                            )
                            .child(panel),
                    ),
            ),
    )
    .with_priority(DIALOG_PRIORITY)
}

// ── Resizable sidebars ──────────────────────────────────────────────────────────────────────

/// Which side of the window's content a [`resizable_sidebar`] sits on.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

/// Every sidebar's dragged width, by id, so it survives the view being dropped and made again.
#[derive(Default)]
struct SidebarWidths(std::collections::HashMap<&'static str, Pixels>);

impl gpui_kit::Global for SidebarWidths {}

/// The payload of a sidebar's resize drag. It draws nothing: the sidebar itself follows it.
#[derive(Clone)]
struct ResizeSidebar(&'static str);

impl gpui_kit::Render for ResizeSidebar {
    fn render(&mut self, _: &mut Window, _: &mut gpui_kit::Context<Self>) -> impl IntoElement {
        gpui_kit::Empty
    }
}

/// A sidebar `default` wide whose inner edge drags between `min` and `max` (double-click resets
/// it). `content` fills it; the edge draws the dividing hairline, so `content` needs no border
/// on that side. The width is remembered by `id` for as long as the app runs.
pub fn resizable_sidebar(
    id: &'static str,
    side: Side,
    default: Pixels,
    (min, max): (Pixels, Pixels),
    content: impl IntoElement,
    cx: &App,
) -> impl IntoElement {
    use gpui_kit::component::resizable::{resize_handle, HandleEdge};
    use gpui_kit::component::InteractiveElementExt as _;

    let width = cx
        .try_global::<SidebarWidths>()
        .and_then(|widths| widths.0.get(id).copied())
        .unwrap_or(default)
        .clamp(min, max);
    let edge = match side {
        Side::Left => HandleEdge::Trailing,
        Side::Right => HandleEdge::Leading,
    };
    div()
        .id(id)
        .relative()
        .flex_none()
        .w(width)
        .h_full()
        .flex()
        .child(div().flex_1().min_w_0().h_full().flex().child(content))
        .child(
            resize_handle::<ResizeSidebar, ResizeSidebar>(
                SharedString::from(format!("{id}-edge")),
                gpui_kit::Axis::Horizontal,
            )
            .inside(edge)
            .on_drag(ResizeSidebar(id), |drag, _, _, cx| {
                cx.stop_propagation();
                cx.new(|_| drag.clone())
            })
            .on_double_click(move |_, window, cx| {
                cx.default_global::<SidebarWidths>().0.remove(id);
                window.refresh();
            }),
        )
        .on_drag_move::<ResizeSidebar>(move |event, window, cx| {
            if event.drag(cx).0 != id {
                return;
            }
            let x = event.event.position.x;
            let width = match side {
                Side::Left => x - event.bounds.left(),
                Side::Right => event.bounds.right() - x,
            };
            cx.default_global::<SidebarWidths>()
                .0
                .insert(id, width.clamp(min, max));
            window.refresh();
        })
}

/// `child` with its text fields' caret drawn in `color`, for a field on a light ground: the theme's
/// caret is bone, which vanishes on white. gpui-component has no per-field caret, but an `Input`
/// copies the theme's into its state when it lays out and paints from that copy, so the theme's
/// is swapped for just this child's layout.
pub fn with_caret(color: gpui_kit::Hsla, child: impl IntoElement) -> impl IntoElement {
    WithCaret {
        color,
        child: child.into_any_element(),
    }
}

struct WithCaret {
    color: gpui_kit::Hsla,
    child: gpui_kit::AnyElement,
}

impl IntoElement for WithCaret {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

impl gpui_kit::Element for WithCaret {
    type RequestLayoutState = ();
    type PrepaintState = ();
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&gpui_kit::GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (gpui_kit::LayoutId, ()) {
        use gpui_kit::component::Theme;
        let caret = std::mem::replace(&mut Theme::global_mut(cx).caret, self.color);
        let layout = self.child.request_layout(window, cx);
        Theme::global_mut(cx).caret = caret;
        (layout, ())
    }
    fn prepaint(
        &mut self,
        _: Option<&gpui_kit::GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        _: gpui_kit::Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }
    fn paint(
        &mut self,
        _: Option<&gpui_kit::GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        _: gpui_kit::Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.paint(window, cx);
    }
}
