//! The pack's icon, at the top of the Metadata view (`design/pack-icons.md`, "Pack editor"): the
//! icon at 96px with "Choose from pack...", "Choose file..." and "Remove".
//!
//! Choosing either way ends in the crop dialog: the picture with a square on it, which drags to
//! move and scrolls to resize. "Set icon" renders that square to the icon (a 512×512 WebP at
//! most, `pack_editor_core::icon`) and sets it as one undoable edit. Reading the picture and
//! rendering it run on the background runtime (ffmpeg); the view shows as busy only once a file
//! is chosen, since choosing isn't loading (`shared-ui/DESIGN.md`).

use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::*;
use gpui_kit::{
    div, img, px, AnyElement, Context, Entity, FocusHandle, Image, ImageFormat, MouseButton,
    ObjectFit, Pixels, Point, SharedString, Subscription, Task, Window,
};
use pack_editor_core::changes::Scope;
use pack_editor_core::icon::IconSource;
use pack_editor_core::pack::ops::lifecycle::MetadataField;
use pack_editor_core::pack::MediaFile;
use shared::encode::{FileInfo, IconCrop};

use crate::editor::{Editor, EditorEvent};
use crate::icons::icon;
use crate::runtime;
use crate::theme::{self, c};
use crate::ui::{self, Button, KeyboardFocus as _, Size, Variant};

/// The icon as the view shows it.
const ICON: f32 = 96.;
/// More than this and the picker asks for a search instead of laying out every file.
const PICKER_LIMIT: usize = 120;
const PICKER_W: f32 = 680.;
const PICKER_PAD: f32 = 16.;
const TILE_MIN_W: f32 = 112.;
const TILE_GAP: f32 = 8.;
const TILE_THUMB_H: f32 = 88.;
/// The crop dialog's widest, and the most room the picture gets in it.
const CROP_W: f32 = 560.;
const CROP_BOX_W: f32 = 512.;
const CROP_BOX_H: f32 = 384.;
/// The smallest square, in the picture's pixels (or the picture's shorter side, if less).
const MIN_CROP: u32 = 32;

/// Images the file dialog offers: what ffmpeg reads, and `.ico`.
const FILE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "avif", "bmp", "gif", "ico"];

/// The picker dialog, while it's open.
struct Picker {
    search: Entity<InputState>,
    _events: Subscription,
}

/// The crop dialog, while it's open.
struct Crop {
    source: Arc<IconSource>,
    preview: Arc<Image>,
    crop: IconCrop,
    /// Where a drag started, and the crop then.
    drag: Option<(Point<Pixels>, IconCrop)>,
    rendering: bool,
}

pub struct IconView {
    editor: Entity<Editor>,
    /// The pack's icon as last read, and whether it's been read since the metadata changed.
    icon: Option<Arc<Image>>,
    read: bool,
    picker: Option<Picker>,
    crop: Option<Crop>,
    /// Reading a chosen picture, before the crop dialog opens.
    loading: bool,
    thumbnails: HashMap<u64, Option<Arc<Image>>>,
    dialog_focus: FocusHandle,
    _task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl IconView {
    pub fn new(editor: Entity<Editor>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let changes = cx.subscribe(&editor, |this, _, event: &EditorEvent, cx| {
            let EditorEvent::Changed(changes) = event;
            if changes.scopes.contains(Scope::Metadata) {
                this.read = false;
                cx.notify();
            }
            for id in changes.media.updated.iter().chain(&changes.media.removed) {
                this.thumbnails.remove(id);
            }
        });
        let mut this = Self {
            editor,
            icon: None,
            read: false,
            picker: None,
            crop: None,
            loading: false,
            thumbnails: HashMap::new(),
            dialog_focus: cx.focus_handle(),
            _task: None,
            _subscriptions: vec![changes],
        };
        this.check_hook(window, cx);
        this
    }

    /// The headless check can't drive the file picker, so debug builds can be pointed at a
    /// picture to open the crop dialog on when the view first shows.
    fn check_hook(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !cfg!(debug_assertions) {
            return;
        }
        let Some(path) = std::env::var_os("PACK_EDITOR_CHECK_ICON_FILE") else {
            return;
        };
        let path = std::path::PathBuf::from(path);
        self.loading = true;
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let source = runtime::run(async move { IconSource::from_file(&path).await })
                .await
                .and_then(|source| source);
            let _ = this.update_in(cx, |this, window, cx| this.open_crop(source, window, cx));
        }));
    }

    fn current_icon(&mut self, cx: &mut Context<Self>) -> Option<Arc<Image>> {
        if !self.read {
            self.read = true;
            let bytes = self
                .editor
                .read(cx)
                .session()
                .icon()
                .unwrap_or_else(|error| {
                    tracing::warn!("couldn't read the pack's icon: {error:#}");
                    None
                });
            self.icon = bytes.map(|bytes| Arc::new(Image::from_bytes(ImageFormat::Webp, bytes)));
        }
        self.icon.clone()
    }

    fn failed(&mut self, what: &str, error: anyhow::Error, cx: &mut Context<Self>) {
        tracing::warn!("{what}: {error:#}");
        self.loading = false;
        if let Some(crop) = &mut self.crop {
            crop.rendering = false;
        }
        self.editor.update(cx, |editor, cx| {
            editor.error = Some(format!("{what}: {error}").into());
            cx.notify();
        });
        cx.notify();
    }

    // ── Choosing a picture ──────────────────────────────────────────────────────────────────

    fn choose_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let picked = runtime::run(async move {
                rfd::AsyncFileDialog::new()
                    .set_title("Choose an image for the icon")
                    .add_filter("Image", FILE_EXTENSIONS)
                    .pick_file()
                    .await
                    .map(|file| file.path().to_path_buf())
            })
            .await;
            let path = match picked {
                Ok(Some(path)) => path,
                Ok(None) => return,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        this.failed("Couldn't choose a file", error, cx)
                    });
                    return;
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.loading = true;
                cx.notify();
            });
            let source = runtime::run(async move { IconSource::from_file(&path).await })
                .await
                .and_then(|source| source);
            let _ = this.update_in(cx, |this, window, cx| this.open_crop(source, window, cx));
        }));
    }

    fn choose_media(&mut self, file: MediaFile, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        self.loading = true;
        cx.notify();
        let pack = self.editor.read(cx).session().pack().clone();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let source = runtime::run(async move { IconSource::from_media(&pack, &file).await })
                .await
                .and_then(|source| source);
            let _ = this.update_in(cx, |this, window, cx| this.open_crop(source, window, cx));
        }));
    }

    fn open_crop(
        &mut self,
        source: anyhow::Result<IconSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.loading = false;
        match source {
            Ok(source) => {
                let preview =
                    Arc::new(Image::from_bytes(ImageFormat::Jpeg, source.preview.clone()));
                self.crop = Some(Crop {
                    crop: source.centred(),
                    source: Arc::new(source),
                    preview,
                    drag: None,
                    rendering: false,
                });
                window.focus(&self.dialog_focus, cx);
                cx.notify();
            }
            Err(error) => self.failed("Couldn't read that picture", error, cx),
        }
    }

    // ── Setting it ──────────────────────────────────────────────────────────────────────────

    fn set_icon(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(crop) = &mut self.crop else { return };
        if crop.rendering {
            return;
        }
        crop.rendering = true;
        let (source, square) = (crop.source.clone(), crop.crop);
        cx.notify();
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let rendered = runtime::run(source.render(square))
                .await
                .and_then(|rendered| rendered);
            let _ = this.update_in(cx, |this, window, cx| match rendered {
                Ok(bytes) => {
                    this.crop = None;
                    this.editor.update(cx, |editor, cx| {
                        editor.apply(cx, |session| {
                            session.set_metadata(MetadataField::Icon(Some(bytes)))
                        });
                    });
                    this.read = false;
                    crate::app::leave_field(window, cx);
                    cx.notify();
                }
                Err(error) => this.failed("Couldn't make the icon", error, cx),
            });
        }));
    }

    fn remove(&mut self, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.apply(cx, |session| {
                session.set_metadata(MetadataField::Icon(None))
            });
        });
        self.read = false;
        cx.notify();
    }

    fn close_dialogs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.picker = None;
        self.crop = None;
        crate::app::leave_field(window, cx);
        cx.notify();
    }

    // ── The crop square ─────────────────────────────────────────────────────────────────────

    /// How many window pixels one of the picture's is, as the crop dialog shows it.
    fn scale(source: &IconSource) -> f32 {
        (CROP_BOX_W / source.width as f32).min(CROP_BOX_H / source.height as f32)
    }

    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(crop) = &mut self.crop else { return };
        let Some((start, from)) = crop.drag else {
            return;
        };
        let scale = Self::scale(&crop.source);
        let dx = f32::from(position.x - start.x) / scale;
        let dy = f32::from(position.y - start.y) / scale;
        let max_x = (crop.source.width - from.size) as f32;
        let max_y = (crop.source.height - from.size) as f32;
        crop.crop = IconCrop {
            x: (from.x as f32 + dx).clamp(0., max_x).round() as u32,
            y: (from.y as f32 + dy).clamp(0., max_y).round() as u32,
            size: from.size,
        };
        cx.notify();
    }

    /// Grows (`by` > 1) or shrinks the square about its middle.
    fn resize(&mut self, by: f32, cx: &mut Context<Self>) {
        let Some(crop) = &mut self.crop else { return };
        let (width, height) = (crop.source.width, crop.source.height);
        let largest = width.min(height);
        let smallest = MIN_CROP.min(largest);
        let old = crop.crop;
        let size = ((old.size as f32 * by).round() as u32).clamp(smallest, largest);
        let centre = |at: u32| at as f32 + old.size as f32 / 2.;
        let place = |centre: f32, limit: u32| {
            (centre - size as f32 / 2.)
                .clamp(0., (limit - size) as f32)
                .round() as u32
        };
        crop.crop = IconCrop {
            x: place(centre(old.x), width),
            y: place(centre(old.y), height),
            size,
        };
        cx.notify();
    }

    fn thumbnail(&mut self, id: u64, cx: &mut Context<Self>) -> Option<Arc<Image>> {
        if let Some(cached) = self.thumbnails.get(&id) {
            return cached.clone();
        }
        let bytes = self
            .editor
            .read(cx)
            .session()
            .pack()
            .thumbnail(id)
            .unwrap_or_else(|error| {
                tracing::warn!("couldn't read the thumbnail of {id}: {error:#}");
                None
            });
        let image = bytes.map(|bytes| Arc::new(Image::from_bytes(ImageFormat::Webp, bytes)));
        self.thumbnails.insert(id, image.clone());
        image
    }

    fn open_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search files..."));
        let _events = cx.subscribe_in(
            &search,
            window,
            |_, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    crate::views::library::tags::clean_search_field(
                        input,
                        pack_editor_core::session::library::search_query,
                        window,
                        cx,
                    );
                    cx.notify();
                }
            },
        );
        search.update(cx, |search, cx| search.focus(window, cx));
        self.picker = Some(Picker { search, _events });
        cx.notify();
    }

    fn picker_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let search = self.picker.as_ref()?.search.clone();
        let query = search.read(cx).value().trim().to_lowercase();
        let candidates: Vec<MediaFile> = self
            .editor
            .read(cx)
            .session()
            .media()
            .iter()
            .filter(|file| matches!(file.file_info, FileInfo::Image { .. }))
            .filter(|file| query.is_empty() || file.file_name.to_lowercase().contains(&query))
            .cloned()
            .collect();
        let total = candidates.len();
        let inner = f32::from(ui::dialog_width(px(PICKER_W), window)) - 2. * PICKER_PAD - 2.;
        let columns = (((inner + TILE_GAP) / (TILE_MIN_W + TILE_GAP)).floor() as u16).max(1);

        let tiles: Vec<AnyElement> = candidates
            .into_iter()
            .take(PICKER_LIMIT)
            .map(|file| {
                let id = file.id;
                let picture = match self.thumbnail(id, cx) {
                    Some(image) => img(image)
                        .size_full()
                        .object_fit(ObjectFit::Contain)
                        .into_any_element(),
                    None => ui::readout("No preview").into_any_element(),
                };
                let name = file.file_name.clone();
                div()
                    .id(SharedString::from(format!("icon-pick-{id}")))
                    .focus_ring()
                    .min_w_0()
                    .p(px(4.))
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .rounded(theme::RADIUS_MD)
                    .border_2()
                    .border_color(gpui_kit::transparent_black())
                    .hover(|style| style.bg(c(theme::SURFACE_RAISED)))
                    .cursor_pointer()
                    .child(
                        div()
                            .h(px(TILE_THUMB_H))
                            .p(px(4.))
                            .rounded(theme::RADIUS_SM)
                            .bg(c(theme::BG))
                            .flex()
                            .items_center()
                            .justify_center()
                            .overflow_hidden()
                            .child(picture),
                    )
                    .child(
                        div()
                            .px_1()
                            .truncate()
                            .text_center()
                            .text_size(px(11.))
                            .child(name),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.choose_media(file.clone(), window, cx)
                    }))
                    .into_any_element()
            })
            .collect();

        let footer = (total > PICKER_LIMIT).then(|| {
            ui::readout(format!(
                "Showing {PICKER_LIMIT} of {total}. Search to narrow it down."
            ))
        });
        let entity = cx.entity();
        let grid_h = (f32::from(window.viewport_size().height) - 220.).clamp(160., 440.);
        let body = div()
            .p(px(PICKER_PAD))
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .h(theme::CONTROL_COMPACT)
                    .flex()
                    .items_center()
                    .rounded(theme::RADIUS_SM)
                    .border_1()
                    .border_color(c(theme::FOCUS))
                    .bg(c(theme::BG))
                    .capture_key_down({
                        let entity = entity.clone();
                        move |event, window, cx| {
                            if event.keystroke.key == "escape" {
                                cx.stop_propagation();
                                entity.update(cx, |this, cx| this.close_dialogs(window, cx));
                            }
                        }
                    })
                    .child(
                        Input::new(&search)
                            .appearance(false)
                            .text_size(px(13.))
                            .flex_1(),
                    ),
            )
            .child(if tiles.is_empty() {
                div()
                    .h(px(120.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(ui::hint(if query.is_empty() {
                        "This pack has no images yet."
                    } else {
                        "No images match."
                    }))
                    .into_any_element()
            } else {
                div()
                    .id("icon-picker-grid")
                    .max_h(px(grid_h))
                    .overflow_y_scrollbar()
                    .child(
                        div()
                            .grid()
                            .grid_cols(columns)
                            .gap(px(TILE_GAP))
                            .children(tiles),
                    )
                    .into_any_element()
            })
            .children(footer);

        Some(
            ui::dialog_window(
                "Choose a picture for the icon",
                px(PICKER_W),
                body,
                move |window, cx| entity.update(cx, |this, cx| this.close_dialogs(window, cx)),
                &self.dialog_focus,
                window,
            )
            .into_any_element(),
        )
    }

    fn crop_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let crop = self.crop.as_ref()?;
        let scale = Self::scale(&crop.source);
        let (shown_w, shown_h) = (
            crop.source.width as f32 * scale,
            crop.source.height as f32 * scale,
        );
        let (x, y, size) = (
            crop.crop.x as f32 * scale,
            crop.crop.y as f32 * scale,
            crop.crop.size as f32 * scale,
        );
        // The picture outside the square, dimmed: four bands around it.
        let shade = |left: f32, top: f32, width: f32, height: f32| {
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(width.max(0.)))
                .h(px(height.max(0.)))
                .bg(gpui_kit::black().opacity(0.6))
        };
        let rendering = crop.rendering;
        let entity = cx.entity();

        let picture = div()
            .id("icon-crop-picture")
            .relative()
            .w(px(shown_w))
            .h(px(shown_h))
            .overflow_hidden()
            .cursor_grab()
            .child(img(crop.preview.clone()).size_full())
            .child(shade(0., 0., shown_w, y))
            .child(shade(0., y + size, shown_w, shown_h - y - size))
            .child(shade(0., y, x, size))
            .child(shade(x + size, y, shown_w - x - size, size))
            .child(
                div()
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .size(px(size))
                    .border_2()
                    .border_color(c(theme::TEXT)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &gpui_kit::MouseDownEvent, _, cx| {
                    if let Some(crop) = &mut this.crop {
                        crop.drag = Some((event.position, crop.crop));
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(
                cx.listener(|this, event: &gpui_kit::MouseMoveEvent, _, cx| {
                    if event.pressed_button == Some(MouseButton::Left) {
                        this.drag_to(event.position, cx);
                    } else if let Some(crop) = &mut this.crop {
                        crop.drag = None;
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &gpui_kit::MouseUpEvent, _, cx| {
                    if let Some(crop) = &mut this.crop {
                        crop.drag = None;
                        cx.notify();
                    }
                }),
            )
            .on_scroll(cx.listener(|this, event: &gpui_kit::ScrollEvent, _, cx| {
                let delta = f32::from(event.delta.pixel_delta(px(16.)).y);
                this.resize((1. - delta / 300.).clamp(0.5, 2.), cx);
            }));

        let body = div()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .h(px(CROP_BOX_H))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(theme::RADIUS_SM)
                    .bg(c(theme::BG))
                    .child(picture),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(ui::hint("Drag the square to move it, scroll to resize it.")),
                    )
                    .child(
                        Button::new("icon-crop-cancel", "Cancel")
                            .variant(Variant::Secondary)
                            .size(Size::Compact)
                            .disabled(rendering)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_dialogs(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("icon-crop-set", "Set icon")
                            .variant(Variant::Primary)
                            .size(Size::Compact)
                            .loading(rendering)
                            .on_click(cx.listener(|this, _, window, cx| this.set_icon(window, cx))),
                    ),
            );

        Some(
            ui::dialog_window(
                "Crop the icon",
                px(CROP_W),
                body,
                move |window, cx| entity.update(cx, |this, cx| this.close_dialogs(window, cx)),
                &self.dialog_focus,
                window,
            )
            .into_any_element(),
        )
    }
}

impl Render for IconView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.current_icon(cx);
        let busy = self.loading;
        let has_icon = current.is_some();

        let shown = div()
            .flex_none()
            .size(px(ICON))
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .rounded(theme::RADIUS_SM)
            .border_1()
            .border_color(c(theme::BORDER))
            .bg(c(theme::BG))
            .child(match current {
                Some(image) => img(image)
                    .size_full()
                    .object_fit(ObjectFit::Contain)
                    .into_any_element(),
                None => div()
                    .text_color(c(theme::MUTED))
                    .child(icon(IconName::Image).size(px(28.)))
                    .into_any_element(),
            });

        let actions = div()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new("icon-from-pack", "Choose from pack...")
                    .size(Size::Compact)
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.open_picker(window, cx))),
            )
            .child(
                Button::new("icon-from-file", "Choose file...")
                    .size(Size::Compact)
                    .loading(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.choose_file(window, cx))),
            )
            .when(has_icon, |this| {
                this.child(
                    Button::new("icon-remove", "Remove")
                        .variant(Variant::Destructive)
                        .size(Size::Compact)
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.remove(cx))),
                )
            });

        let picker = self.picker_dialog(window, cx);
        let crop = self.crop_dialog(window, cx);
        div()
            .flex()
            .items_center()
            .gap_4()
            .child(shown)
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                            .text_color(c(theme::TEXT))
                            .child("Icon"),
                    )
                    .child(ui::hint(if has_icon {
                        "Shown beside the pack's title in Lewdware, and on the pack's file."
                    } else {
                        "Without one, Lewdware shows a picture from the pack."
                    }))
                    .child(actions),
            )
            .children(picker)
            .children(crop)
    }
}
