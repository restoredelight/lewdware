//! A button that opens a small menu of actions below it: the toolbar's "Import" and "More"
//! menus (`shared-ui/Popover.svelte` with a list of menu items in the Tauri editor). Styled like
//! `ui::Select`'s list. A candidate for `shared-gpui` once something else needs it.

use std::rc::Rc;

use gpui_kit::prelude::*;
use gpui_kit::{div, px, App, ElementId, SharedString, Window};

use crate::theme::{self, c};
use gpui_kit::assets::IconName;

use crate::ui::{Button, IconButton, Size, Variant};

type Handler = Rc<dyn Fn(&mut Window, &mut App) + 'static>;

pub enum MenuEntry {
    Item {
        label: SharedString,
        /// Mono, muted, at the right edge: a shortcut.
        hint: Option<SharedString>,
        /// Coral: it throws something away.
        destructive: bool,
        disabled: bool,
        on_click: Handler,
    },
    Separator,
}

impl MenuEntry {
    pub fn item(
        label: impl Into<SharedString>,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        MenuEntry::Item {
            label: label.into(),
            hint: None,
            destructive: false,
            disabled: false,
            on_click: Rc::new(on_click),
        }
    }

    pub fn hint(mut self, text: impl Into<SharedString>) -> Self {
        if let MenuEntry::Item { hint, .. } = &mut self {
            *hint = Some(text.into());
        }
        self
    }

    #[allow(dead_code)] // Nothing destructive in a menu since "Discard changes" went.
    pub fn destructive(mut self) -> Self {
        if let MenuEntry::Item { destructive, .. } = &mut self {
            *destructive = true;
        }
        self
    }

    pub fn disabled(mut self, value: bool) -> Self {
        if let MenuEntry::Item { disabled, .. } = &mut self {
            *disabled = value;
        }
        self
    }
}

#[derive(IntoElement)]
pub struct Menu {
    id: ElementId,
    label: SharedString,
    icon: Option<IconName>,
    /// The trigger is just the icon, with the label as its tooltip.
    icon_only: bool,
    variant: Variant,
    disabled: bool,
    entries: Vec<MenuEntry>,
}

impl Menu {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            icon_only: false,
            variant: Variant::Quiet,
            disabled: false,
            entries: Vec::new(),
        }
    }

    pub fn variant(mut self, variant: Variant) -> Self {
        self.variant = variant;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// An icon before the trigger's label.
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    /// The trigger is `icon` alone, named by the label in a tooltip.
    pub fn icon_only(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self.icon_only = true;
        self
    }

    pub fn entry(mut self, entry: MenuEntry) -> Self {
        self.entries.push(entry);
        self
    }
}

impl RenderOnce for Menu {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let open_state = window.use_keyed_state(self.id.clone(), cx, |_, _| false);
        let open = *open_state.read(cx) && !self.disabled;
        let toggle = open_state.clone();
        let on_toggle = move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut App| {
            toggle.update(cx, |open, cx| {
                *open = !*open;
                cx.notify();
            })
        };
        let trigger = match self.icon {
            Some(icon) if self.icon_only => {
                let button = IconButton::new("trigger", icon, self.label)
                    .disabled(self.disabled)
                    .on_click(on_toggle);
                // The tooltip would sit over the menu it opened.
                if open {
                    button.without_tooltip()
                } else {
                    button
                }
                .into_any_element()
            }
            icon => {
                let button = Button::new("trigger", self.label)
                    .variant(self.variant)
                    .size(Size::Compact)
                    .disabled(self.disabled)
                    .on_click(on_toggle);
                match icon {
                    Some(icon) => button.icon(icon),
                    None => button,
                }
                .into_any_element()
            }
        };

        let menu = open.then(|| {
            let close = open_state.clone();
            let items = {
                let open_state = open_state.clone();
                entry_elements(self.entries, move |_, cx| {
                    open_state.update(cx, |open, cx| {
                        *open = false;
                        cx.notify();
                    })
                })
            };
            let menu = crate::ui::floating(
                theme::CONTROL_COMPACT + px(4.),
                true,
                surface().children(items),
            );
            // Clicking anywhere else closes it, the trigger included (so that click doesn't
            // reopen it straight away).
            let viewport = window.viewport_size();
            let backdrop = gpui_kit::deferred(
                gpui_kit::anchored()
                    .position(gpui_kit::point(px(0.), px(0.)))
                    .child(
                        div()
                            .id("menu-backdrop")
                            .block_mouse_except_scroll()
                            .w(viewport.width)
                            .h(viewport.height)
                            .on_mouse_down(gpui_kit::MouseButton::Left, move |_, _, cx| {
                                close.update(cx, |open, cx| {
                                    *open = false;
                                    cx.notify();
                                })
                            }),
                    ),
            )
            .with_priority(crate::ui::POPOVER_BACKDROP_PRIORITY);
            [backdrop.into_any_element(), menu.into_any_element()]
        });

        div()
            .id(self.id)
            .relative()
            .flex_none()
            .child(trigger)
            .children(menu.into_iter().flatten())
    }
}

/// The entries as rows. `close` runs when one is chosen, before its action.
fn entry_elements(
    entries: Vec<MenuEntry>,
    close: impl Fn(&mut Window, &mut App) + Clone + 'static,
) -> Vec<gpui_kit::AnyElement> {
    entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| match entry {
            MenuEntry::Separator => div()
                .my_1()
                .h(px(1.))
                .bg(c(theme::BORDER))
                .into_any_element(),
            MenuEntry::Item {
                label,
                hint,
                destructive,
                disabled,
                on_click,
            } => {
                let close = close.clone();
                div()
                    .id(index)
                    .px_2()
                    .py(px(6.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .rounded(theme::RADIUS_SM)
                    .text_size(px(12.))
                    .text_color(c(if destructive {
                        theme::DANGER
                    } else {
                        theme::TEXT
                    }))
                    .child(label)
                    .children(hint.map(|hint| {
                        div()
                            .text_size(px(11.))
                            .text_color(c(theme::MUTED))
                            .child(hint)
                    }))
                    .when(disabled, |this| this.opacity(0.45))
                    .when(!disabled, |this| {
                        this.cursor_pointer()
                            .hover(move |style| {
                                style.bg(c(if destructive {
                                    theme::DANGER_BG
                                } else {
                                    theme::SURFACE_HIGHLIGHT
                                }))
                            })
                            .on_click(move |_, window, cx| {
                                close(window, cx);
                                on_click(window, cx);
                            })
                    })
                    .into_any_element()
            }
        })
        .collect()
}

/// The raised surface a menu's rows sit on.
fn surface() -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id("menu")
        .w(px(200.))
        .p_1()
        .flex()
        .flex_col()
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
        .occlude()
}

/// A menu opened at a point, by a right click: it keeps inside the window, and a press anywhere
/// else (or choosing an entry) calls `on_close`.
#[derive(IntoElement)]
pub struct ContextMenu {
    position: gpui_kit::Point<gpui_kit::Pixels>,
    entries: Vec<MenuEntry>,
    on_close: Handler,
}

impl ContextMenu {
    pub fn new(
        position: gpui_kit::Point<gpui_kit::Pixels>,
        entries: Vec<MenuEntry>,
        on_close: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            position,
            entries,
            on_close: Rc::new(on_close),
        }
    }
}

impl RenderOnce for ContextMenu {
    fn render(self, window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let viewport = window.viewport_size();
        let on_close = self.on_close;
        let close_for_entry = {
            let on_close = on_close.clone();
            move |window: &mut Window, cx: &mut App| on_close(window, cx)
        };
        let items = entry_elements(self.entries, close_for_entry);
        let dismiss = on_close;
        let backdrop = gpui_kit::deferred(
            gpui_kit::anchored()
                .position(gpui_kit::point(px(0.), px(0.)))
                .child(
                    div()
                        .id("context-menu-backdrop")
                        .block_mouse_except_scroll()
                        .w(viewport.width)
                        .h(viewport.height)
                        .on_mouse_down(gpui_kit::MouseButton::Left, {
                            let dismiss = dismiss.clone();
                            move |_, window, cx| dismiss(window, cx)
                        })
                        .on_mouse_down(gpui_kit::MouseButton::Right, move |_, window, cx| {
                            dismiss(window, cx)
                        }),
                ),
        )
        .with_priority(crate::ui::POPOVER_BACKDROP_PRIORITY);
        let menu = gpui_kit::deferred(
            gpui_kit::anchored()
                .position(self.position)
                .snap_to_window_with_margin(px(8.))
                .child(surface().children(items)),
        )
        .with_priority(crate::ui::POPOVER_PRIORITY);
        div().child(backdrop).child(menu)
    }
}
