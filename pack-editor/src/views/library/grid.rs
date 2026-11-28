//! The thumbnail grid, shared by the library's media tabs (`browser`) and a stage's Content tab
//! (`views::timeline::content`).
//!
//! A `uniform_list` of fixed-height rows, `columns` tiles wide, measured from the space it had
//! last frame, so only what's on screen is built whatever the size of the pack. Thumbnails come
//! from `thumbs`. The grid owns neither the list nor the selection: its owner passes them in each
//! render, with what to say about each tile (`TileMark`) and what a click does.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::*;
use gpui_kit::{
    canvas, div, img, px, App, ClickEvent, Context, Entity, ImageSource, MouseButton, ObjectFit,
    Pixels, Point, ScrollStrategy, SharedString, UniformListScrollHandle, Window,
};
use pack_editor_core::pack::MediaFile;
use pack_editor_core::session::library::Selection;
use shared::encode::FileInfo;

use super::format_duration;
use super::thumbs::Thumbnails;
use crate::editor::Editor;
use crate::theme::{self, c};
use crate::ui;

pub(crate) const TILE_W: f32 = 148.;
const THUMB_H: f32 = 132.;
pub(crate) const ROW_H: f32 = 196.;
pub(crate) const GRID_PAD: f32 = 12.;
pub(crate) const GRID_GAP: f32 = 12.;

/// What the grid's owner says about one tile, beyond whether it's selected.
#[derive(Clone, Default)]
pub(crate) struct TileMark {
    /// Drawn faded: the tile is listed but isn't in what the owner is showing (a file outside the
    /// stage).
    pub dimmed: bool,
    /// A small mark in the thumbnail's top-right corner, with its tooltip.
    pub corner: Option<(&'static str, SharedString)>,
}

type Mark = Rc<dyn Fn(&MediaFile) -> TileMark>;
type ContextHandler<V> =
    Rc<dyn Fn(&mut V, Option<u64>, Point<Pixels>, &mut Window, &mut Context<V>)>;
type Click<V> = Rc<dyn Fn(&mut V, u64, &ClickEvent, &mut Window, &mut Context<V>)>;

/// One grid's layout and thumbnails. Its owner keeps it, and draws it with [`MediaGrid::render`].
pub(crate) struct MediaGrid {
    columns: Rc<Cell<usize>>,
    measured: Rc<Cell<bool>>,
    scroll: UniformListScrollHandle,
    thumbs: Rc<RefCell<Thumbnails>>,
}

impl MediaGrid {
    pub fn new() -> Self {
        Self {
            columns: Rc::new(Cell::new(1)),
            measured: Rc::new(Cell::new(false)),
            scroll: UniformListScrollHandle::new(),
            thumbs: Rc::default(),
        }
    }

    /// Tiles per row, as measured from last frame's width.
    pub fn columns(&self) -> usize {
        self.columns.get().max(1)
    }

    /// Whether the grid has been laid out once, so scrolling to a row means something.
    pub fn measured(&self) -> bool {
        self.measured.get()
    }

    /// The flag [`Self::measured`] reads, for a list drawn in the grid's place (the Audio tab's)
    /// to set.
    pub fn measured_flag(&self) -> Rc<Cell<bool>> {
        self.measured.clone()
    }

    pub fn scroll_handle(&self) -> &UniformListScrollHandle {
        &self.scroll
    }

    /// How far the grid is scrolled down, in pixels.
    pub fn scroll_offset(&self) -> f32 {
        -f32::from(self.scroll.0.borrow().base_handle.offset().y).min(0.)
    }

    /// Scrolls to `offset` pixels down. It takes hold once the grid has been laid out, which
    /// limits it to what the list holds.
    pub fn set_scroll_offset(&self, offset: f32) {
        self.scroll
            .0
            .borrow()
            .base_handle
            .set_offset(gpui_kit::point(px(0.), px(-offset)));
    }

    /// Scrolls the row holding the `index`th tile into view.
    pub fn scroll_to_index(&self, index: usize) {
        self.scroll
            .scroll_to_item(index / self.columns(), ScrollStrategy::Nearest);
    }

    /// Takes the thumbnails out of the atlas: the grid is going away.
    pub fn release(&self, window: &mut Window) {
        self.thumbs.borrow_mut().clear(window);
    }

    /// The grid of `list`, filling its parent.
    #[allow(clippy::too_many_arguments)]
    pub fn render<V: 'static>(
        &self,
        id: &'static str,
        list: Rc<Vec<u64>>,
        selection: &Selection,
        focused: bool,
        editor: &Entity<Editor>,
        mark: impl Fn(&MediaFile) -> TileMark + 'static,
        on_click: impl Fn(&mut V, u64, &ClickEvent, &mut Window, &mut Context<V>) + 'static,
        on_background: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
        on_context: impl Fn(&mut V, Option<u64>, Point<Pixels>, &mut Window, &mut Context<V>) + 'static,
        cx: &mut Context<V>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let columns = self.columns();
        let rows = list.len().div_ceil(columns);
        let thumbs = self.thumbs.clone();
        let owner = cx.weak_entity();
        let selection = Rc::new(selection.clone());
        let mark: Mark = Rc::new(mark);
        let on_click: Click<V> = Rc::new(on_click);
        let on_context: ContextHandler<V> = Rc::new(on_context);
        thumbs.borrow_mut().begin_frame();

        let items = {
            let editor = editor.clone();
            let thumbs = thumbs.clone();
            let owner = owner.clone();
            let on_context = on_context.clone();
            gpui_kit::uniform_list(id, rows, move |range, _, cx: &mut App| {
                let editor = editor.read(cx);
                let media = editor.session().media();
                let mut thumbs = thumbs.borrow_mut();
                range
                    .map(|row| {
                        let start = row * columns;
                        let end = (start + columns).min(list.len());
                        // Full width, so `justify_between` spreads the tiles across the row, with
                        // any leftover width going between them.
                        div()
                            .w_full()
                            .h(px(ROW_H))
                            .px(px(GRID_PAD))
                            .pt(px(GRID_GAP))
                            .flex()
                            .justify_between()
                            .children((start..start + columns).map(|index| {
                                let file = (index < end).then(|| media.get(list[index])).flatten();
                                let Some(file) = file else {
                                    return div().w(px(TILE_W)).into_any_element();
                                };
                                let thumbnail = match file.file_info {
                                    FileInfo::Audio { .. } => None,
                                    _ => thumbs.want(file.id),
                                };
                                let missing = thumbs.is_missing(file.id);
                                let id = file.id;
                                let owner = owner.clone();
                                let on_click = on_click.clone();
                                let context_owner = owner.clone();
                                let on_context = on_context.clone();
                                tile(file, thumbnail, missing, &selection, focused, mark(file))
                                    .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                                        cx.stop_propagation();
                                        let on_context = on_context.clone();
                                        let position = event.position;
                                        let _ = context_owner.update(cx, |this, cx| {
                                            on_context(this, Some(id), position, window, cx)
                                        });
                                    })
                                    .on_click(move |event, window, cx| {
                                        cx.stop_propagation();
                                        let on_click = on_click.clone();
                                        let _ = owner.update(cx, |this, cx| {
                                            on_click(this, id, event, window, cx)
                                        });
                                    })
                                    .into_any_element()
                            }))
                    })
                    .collect()
            })
            .track_scroll(&self.scroll)
        };

        let width_columns = self.columns.clone();
        let measured = self.measured.clone();
        let pack = editor.read(cx).pack().clone();
        let background = owner.clone();
        let context_background = owner.clone();
        div()
            .id(SharedString::from(format!("{id}-grid")))
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(c(theme::BG))
            .on_click(move |_, window, cx| {
                let _ = background.update(cx, |this, cx| on_background(this, window, cx));
            })
            .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                let position = event.position;
                let _ = context_background
                    .update(cx, |this, cx| on_context(this, None, position, window, cx));
            })
            .child(items.size_full())
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let usable = f32::from(bounds.size.width) - GRID_PAD * 2. + GRID_GAP;
                        let fit = ((usable / (TILE_W + GRID_GAP)).floor() as usize).max(1);
                        let first = !measured.replace(true);
                        if fit != width_columns.get() || first {
                            width_columns.set(fit);
                            if let Some(owner) = owner.upgrade() {
                                owner.update(cx, |_, cx| cx.notify());
                            }
                        }
                        Thumbnails::end_frame(&thumbs, &pack, owner.clone(), window, cx);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .vertical_scrollbar(&self.scroll)
    }
}

/// One file in the grid: its thumbnail (or what stands in for one) and its name.
fn tile(
    file: &MediaFile,
    thumbnail: Option<std::sync::Arc<gpui_kit::RenderImage>>,
    missing: bool,
    selection: &Selection,
    focused: bool,
    mark: TileMark,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let id = file.id;
    let selected = selection.contains(id);
    let active = focused && selection.active == Some(id);
    let picture = match (&file.file_info, thumbnail) {
        (_, Some(image)) => img(ImageSource::Render(image))
            .max_w_full()
            .max_h_full()
            .object_fit(ObjectFit::Contain)
            .into_any_element(),
        (FileInfo::Audio { duration }, None) => div()
            .flex()
            .flex_col()
            .items_center()
            .gap_2()
            .child(
                div()
                    .text_color(c(theme::MUTED))
                    .child(crate::icons::icon(gpui_kit::assets::IconName::Music).size(px(36.))),
            )
            .child(ui::readout(format_duration(*duration)))
            .into_any_element(),
        (_, None) if missing => ui::readout("No preview").into_any_element(),
        // Still decoding: an empty frame, so nothing jumps when it lands.
        (_, None) => div().into_any_element(),
    };
    let video = matches!(file.file_info, FileInfo::Video { .. });
    let corner = mark.corner.map(|(glyph, tooltip)| {
        div()
            .id(("tile-mark", id as usize))
            .absolute()
            .top(px(4.))
            .right(px(4.))
            .size(px(16.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(theme::RADIUS_SM)
            .border_1()
            .border_color(c(theme::BORDER_STRONG))
            .bg(c(theme::SURFACE_RAISED))
            .text_size(px(12.))
            .line_height(px(12.))
            .text_color(c(theme::MUTED))
            .child(glyph)
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
    });
    div()
        .id(("tile", id as usize))
        .w(px(TILE_W))
        .h(px(ROW_H - GRID_GAP))
        .p(px(4.))
        .flex()
        .flex_col()
        .gap(px(4.))
        .rounded(theme::RADIUS_MD)
        .border_2()
        .border_color(if active {
            c(theme::FOCUS)
        } else if selected {
            c(theme::ACCENT_HOVER)
        } else {
            gpui_kit::transparent_black()
        })
        .when(selected, |this| this.bg(c(theme::SURFACE_RAISED)))
        .when(!selected, |this| {
            this.hover(|style| style.bg(c(theme::SURFACE)))
        })
        .cursor_pointer()
        .child(
            div()
                .relative()
                .h(px(THUMB_H))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .child(
                    div()
                        .size_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(mark.dimmed, |this| this.opacity(0.3))
                        .child(picture),
                )
                .when(video, |this| {
                    this.child(
                        div()
                            .absolute()
                            .left(px(4.))
                            .bottom(px(4.))
                            .px(px(4.))
                            .py(px(2.))
                            .rounded(theme::RADIUS_SM)
                            .bg(gpui_kit::rgba(0x000000a8))
                            .text_size(px(10.))
                            .text_color(c(theme::TEXT))
                            .child(gpui_kit::assets::IconName::Play),
                    )
                })
                .children(corner),
        )
        .child(
            div()
                .px_1()
                .text_size(px(11.))
                .line_height(px(14.))
                .text_center()
                .line_clamp(2)
                .when(mark.dimmed, |this| this.text_color(c(theme::MUTED)))
                .child(file.file_name.clone()),
        )
}
