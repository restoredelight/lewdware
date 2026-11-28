//! Layers: paint a mode attaches to a window (`design/layers.md`), composited above the window's
//! [content](super::content::Content) and below its decorations.
//!
//! Each layer is rasterised once into its own pixmap, at the size it is displayed, and only again
//! when its appearance or the window's size changes. Compositing is then a blend per layer on the
//! software path, and a textured quad per layer on the GPU — so a layer that changes only its
//! position, opacity or stacking (which is all a move or a fade changes) costs nothing to redraw.
//!
//! Layers are clipped to the content rect, so they can never paint over the decorations.

use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use winit::dpi::PhysicalSize;

use crate::lua::{
    Color, DEFAULT_LAYER_FONT_SIZE, FadeOpts, FontSize, ImageLayer, LayerFit, LayerKind,
    LayerMoveOpts, LayerOp, LayerSpec, RectLayer, TextLayer,
};
use crate::media::ImageData;
use crate::wgpu::WgpuState;
use crate::window::content::Rect;
use crate::window::gpu_renderer::{WindowUniform, upload_texture_data};
use crate::window::surface::Buffer;

mod text;

#[cfg(test)]
mod tests;

/// The largest side a layer is rasterised at, in physical pixels. A layer asked to be bigger is
/// cut down to this rather than allocating whatever a typo asked for; it is clipped to the
/// window's content anyway, and this is comfortably past any monitor.
const MAX_LAYER_SIDE: u32 = 8192;

/// Text with no `color`, as on a text popup.
const BLACK: Color = Color {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};

/// How layer space maps onto a window's content area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mapping {
    /// Layer space's size, in its own units.
    space: (f32, f32),
    /// The content area, in physical pixels.
    content: PhysicalSize<u32>,
}

impl Mapping {
    /// `space` is the popup media's size for an image or video window, and `None` for a window
    /// with no media, whose layer space is its content area in logical pixels.
    pub fn new(space: Option<(f32, f32)>, content: PhysicalSize<u32>, scale_factor: f64) -> Self {
        let logical = (
            (content.width as f64 / scale_factor) as f32,
            (content.height as f64 / scale_factor) as f32,
        );
        let space = match space {
            Some((w, h)) if w > 0.0 && h > 0.0 => (w, h),
            _ => logical,
        };
        // A zero-size window still needs a non-degenerate space to divide by.
        let space = (space.0.max(1.0), space.1.max(1.0));

        Self { space, content }
    }

    fn sx(&self) -> f32 {
        self.content.width as f32 / self.space.0
    }

    fn sy(&self) -> f32 {
        self.content.height as f32 / self.space.1
    }

    /// The factor for lengths that belong to neither axis (font sizes, outline widths, padding).
    /// The smaller of the two, so text still fits its box on a window stretched out of its media's
    /// aspect ratio.
    fn s(&self) -> f32 {
        self.sx().min(self.sy())
    }
}

/// Where a rasterised layer sits, relative to the content origin, in physical pixels. May lie
/// partly (or wholly) outside the content, which clips it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// A layer painted at its displayed size, before it is positioned.
struct Painted {
    /// The box the mode's `x`/`y`/`anchor` place, in physical pixels.
    box_size: (u32, u32),
    /// Where the pixmap's top-left corner is relative to the box's: text keeps a margin outside
    /// its box for outlines, and a contained image covers only part of its box.
    offset: (i32, i32),
    /// Premultiplied, as tiny-skia draws.
    pixmap: Pixmap,
}

/// A layer's pixels at its displayed size, and where they go.
struct Raster {
    painted: Painted,
    /// Recomputed on every `prepare` from the spec's position, so a move never repaints.
    placement: Placement,
    /// What it was rasterised for; a different mapping (the window changed size) means redoing it.
    mapping: Mapping,
    gpu: Option<GpuLayer>,
}

/// An image layer's decoded picture.
struct LoadedImage {
    media_id: u64,
    /// Premultiplied, at the size it was decoded at (see [`LayerStack::take_media_requests`]).
    pixmap: Pixmap,
}

struct Layer {
    id: u64,
    spec: LayerSpec,
    /// Order of creation (or of the last `set_z_index`), which breaks ties in `z_index`: among
    /// equal numbers the newest is on top, as with windows.
    seq: u64,
    /// `None` until first rasterised, and after any change to how the layer looks. Also `None`
    /// for a layer with nothing to draw (empty text, a font that failed to load, an image that
    /// has not loaded yet).
    raster: Option<Raster>,
    dirty: bool,
    /// The picture an image layer draws. Until the one its spec names has loaded, this is the
    /// one it showed before (`update{ image = other }` keeps the old image up meanwhile), or none.
    image: Option<LoadedImage>,
    /// The media id last asked for, so each is requested once.
    requested: Option<u64>,
    motion: Option<Motion>,
    fade: Option<Fading>,
}

/// A `Layer:move()` in progress. Resolved against the layer's box on its first tick, so a move
/// asked for before the window (or its image) was ready still starts from where the layer is.
struct Motion {
    id: u64,
    opts: LayerMoveOpts,
    run: Option<Run<(f32, f32)>>,
}

struct Fading {
    id: u64,
    opts: FadeOpts,
    run: Option<Run<f32>>,
}

struct Run<T> {
    from: T,
    to: T,
    start: Instant,
    duration: Duration,
}

impl<T> Run<T> {
    /// How far along it is at `now`, eased: 0 to 1, and whether that is the end.
    fn progress(&self, now: Instant, easing: crate::lua::Easing) -> (f32, bool) {
        let t = if self.duration.is_zero() {
            1.0
        } else {
            now.saturating_duration_since(self.start)
                .div_duration_f64(self.duration)
                .min(1.0)
        };
        (easing.apply(t) as f32, t >= 1.0)
    }
}

/// An animation that ran to its end, for the Lua side to run its callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerEvent {
    MoveFinished { layer: u64, move_id: u64 },
    FadeFinished { layer: u64, fade_id: u64 },
}

/// An image a layer needs decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaRequest {
    pub layer: u64,
    pub media_id: u64,
    pub width: u32,
    pub height: u32,
}

/// Every layer on one window, in stacking order (bottom first).
#[derive(Default)]
pub struct LayerStack {
    layers: Vec<Layer>,
    next_seq: u64,
    /// Set by anything that changes what the layers look like, and cleared when a frame is drawn.
    changed: bool,
}

impl LayerStack {
    /// Add a layer on top of the others with its `z_index`. `id` is the engine's handle for it,
    /// chosen by the caller (the Lua side allocates them, so a handle exists before the window
    /// does).
    pub fn add(&mut self, id: u64, spec: LayerSpec) {
        let seq = self.bump_seq();
        self.layers.push(Layer {
            id,
            spec,
            seq,
            raster: None,
            dirty: true,
            image: None,
            requested: None,
            motion: None,
            fade: None,
        });
        self.sort();
        self.changed = true;
    }

    /// Change a layer's spec in place. Returns false if no layer has this id.
    pub fn update(&mut self, id: u64, change: impl FnOnce(&mut LayerSpec)) -> bool {
        let Some(layer) = self.get_mut(id) else {
            return false;
        };
        let before = layer.spec.clone();
        change(&mut layer.spec);
        if layer.spec == before {
            return true;
        }

        // Position, opacity and stacking are applied at composite time; anything else changes
        // pixels.
        let mut appearance = layer.spec.clone();
        appearance.geometry.x = before.geometry.x;
        appearance.geometry.y = before.geometry.y;
        appearance.geometry.anchor = before.geometry.anchor;
        appearance.geometry.opacity = before.geometry.opacity;
        appearance.geometry.z_index = before.geometry.z_index;
        if appearance != before {
            layer.dirty = true;
        }

        let restack = layer.spec.geometry.z_index != before.geometry.z_index;
        if restack {
            let seq = self.bump_seq();
            if let Some(layer) = self.get_mut(id) {
                layer.seq = seq;
            }
            self.sort();
        }
        self.changed = true;
        true
    }

    /// Set a layer's opacity, stopping any fade.
    pub fn set_opacity(&mut self, id: u64, opacity: f32) -> bool {
        if let Some(layer) = self.get_mut(id) {
            layer.fade = None;
        }
        self.update(id, |spec| spec.geometry.opacity = opacity.clamp(0.0, 1.0))
    }

    /// Restack a layer. Like `Window:set_z_index`, it goes on top of the layers sharing its new
    /// number, even if that number is the one it already had.
    pub fn set_z_index(&mut self, id: u64, z_index: i32) -> bool {
        let seq = self.bump_seq();
        let Some(layer) = self.get_mut(id) else {
            return false;
        };
        layer.spec.geometry.z_index = z_index;
        layer.seq = seq;
        self.sort();
        self.changed = true;
        true
    }

    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.layers.len();
        self.layers.retain(|layer| layer.id != id);
        let removed = self.layers.len() != before;
        self.changed |= removed;
        removed
    }

    /// Start moving a layer, replacing any move it was making (whose event then never comes).
    pub fn start_move(&mut self, id: u64, move_id: u64, opts: LayerMoveOpts) -> bool {
        let Some(layer) = self.get_mut(id) else {
            return false;
        };
        layer.motion = Some(Motion {
            id: move_id,
            opts,
            run: None,
        });
        self.changed = true;
        true
    }

    /// Start fading a layer, replacing any fade it was making.
    pub fn start_fade(&mut self, id: u64, fade_id: u64, opts: FadeOpts) -> bool {
        let Some(layer) = self.get_mut(id) else {
            return false;
        };
        layer.fade = Some(Fading {
            id: fade_id,
            opts,
            run: None,
        });
        self.changed = true;
        true
    }

    /// Apply one operation from Lua. Returns false if it named a layer that does not exist (or,
    /// for `Add`, one that already does), which the Lua side reads as the layer being dead.
    pub fn apply(&mut self, id: u64, op: LayerOp) -> bool {
        match op {
            LayerOp::Add(spec) => {
                if self.layers.iter().any(|layer| layer.id == id) {
                    return false;
                }
                self.add(id, spec);
                true
            }
            LayerOp::Replace {
                mut spec,
                position,
                opacity,
            } => {
                let Some(layer) = self.get_mut(id) else {
                    return false;
                };
                if position {
                    layer.motion = None;
                } else {
                    spec.geometry.x = layer.spec.geometry.x;
                    spec.geometry.y = layer.spec.geometry.y;
                    spec.geometry.anchor = layer.spec.geometry.anchor;
                }
                if opacity {
                    layer.fade = None;
                } else {
                    spec.geometry.opacity = layer.spec.geometry.opacity;
                }
                self.update(id, |current| *current = spec)
            }
            LayerOp::SetOpacity(opacity) => self.set_opacity(id, opacity),
            LayerOp::SetZIndex(z_index) => self.set_z_index(id, z_index),
            LayerOp::Move { id: move_id, opts } => self.start_move(id, move_id, opts),
            LayerOp::Fade { id: fade_id, opts } => self.start_fade(id, fade_id, opts),
            LayerOp::Remove => self.remove(id),
        }
    }

    /// A stack holding the layers a window was spawned with.
    pub fn with_layers(layers: impl IntoIterator<Item = (u64, LayerSpec)>) -> Self {
        let mut stack = Self::default();
        for (id, spec) in layers {
            stack.add(id, spec);
        }
        stack
    }

    /// Whether anything has changed since the last frame, clearing the flag.
    pub fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    // ── Media ───────────────────────────────────────────────────────────────────────────────

    /// The images layers need that nobody has asked for yet. Each is decoded at a size that
    /// covers `bound` (the window's content, in physical pixels) and no larger than the image
    /// itself: enough for a layer that fills the window however it fits, with no full-resolution
    /// copy of a large picture per window.
    pub fn take_media_requests(&mut self, bound: PhysicalSize<u32>) -> Vec<MediaRequest> {
        let mut requests = Vec::new();
        for layer in &mut self.layers {
            let LayerKind::Image(image) = &layer.spec.kind else {
                continue;
            };
            let media_id = image.image.id;
            let loaded = layer.image.as_ref().map(|image| image.media_id);
            if loaded == Some(media_id) || layer.requested == Some(media_id) {
                continue;
            }
            layer.requested = Some(media_id);

            let (width, height) = decode_size(image.native_size(), bound);
            requests.push(MediaRequest {
                layer: layer.id,
                media_id,
                width,
                height,
            });
        }
        requests
    }

    /// Whether some layer is still waiting for the image its spec names. A pending window waits
    /// for this, so its layers are complete on its first frame.
    pub fn is_loading(&self) -> bool {
        self.layers.iter().any(|layer| {
            layer.spec.media_id().is_some()
                && layer.spec.media_id() != layer.image.as_ref().map(|image| image.media_id)
        })
    }

    /// An image a layer asked for has been decoded. Ignored (returning false) if the layer is
    /// gone or has moved on to another image since.
    pub fn set_image(&mut self, id: u64, media_id: u64, image: &ImageData) -> bool {
        let Some(layer) = self.get_mut(id) else {
            return false;
        };
        if layer.spec.media_id() != Some(media_id) {
            return false;
        }
        let Some(pixmap) = premultiplied_pixmap(image) else {
            return false;
        };
        layer.image = Some(LoadedImage { media_id, pixmap });
        layer.requested = None;
        layer.dirty = true;
        self.changed = true;
        true
    }

    /// An image a layer asked for failed to load: the layer is removed, as `design/layers.md`
    /// says. Returns whether it was (false if it had already moved on to another image).
    pub fn media_failed(&mut self, id: u64, media_id: u64) -> bool {
        let wanted = self
            .layers
            .iter()
            .find(|layer| layer.id == id)
            .and_then(|layer| layer.spec.media_id());
        wanted == Some(media_id) && self.remove(id)
    }

    // ── Animation ───────────────────────────────────────────────────────────────────────────

    /// Whether any layer is moving or fading, so the window needs ticking.
    pub fn is_animating(&self) -> bool {
        self.layers
            .iter()
            .any(|layer| layer.motion.is_some() || layer.fade.is_some())
    }

    /// Step every move and fade to `now`. Returns the ones that finished.
    pub fn tick(&mut self, now: Instant, mapping: Mapping) -> Vec<LayerEvent> {
        let mut events = Vec::new();
        for layer in &mut self.layers {
            if layer.motion.is_some() {
                let size = box_in_layer_space(layer, mapping);
                let motion = layer.motion.as_mut().expect("checked above");
                let run = motion.run.get_or_insert_with(|| {
                    plan_move(&layer.spec, &motion.opts, size, mapping, now)
                });
                let (t, done) = run.progress(now, motion.opts.easing);
                let x = run.from.0 + (run.to.0 - run.from.0) * t;
                let y = run.from.1 + (run.to.1 - run.from.1) * t;
                layer.spec.geometry.x = Some(crate::lua::LayerCoord::Value(x));
                layer.spec.geometry.y = Some(crate::lua::LayerCoord::Value(y));
                self.changed = true;
                if done {
                    events.push(LayerEvent::MoveFinished {
                        layer: layer.id,
                        move_id: motion.id,
                    });
                    layer.motion = None;
                }
            }

            if let Some(fade) = &mut layer.fade {
                let from = layer.spec.geometry.opacity;
                let run = fade.run.get_or_insert_with(|| Run {
                    from,
                    to: fade.opts.opacity.clamp(0.0, 1.0),
                    start: now,
                    duration: Duration::from_millis(fade.opts.duration),
                });
                let (t, done) = run.progress(now, fade.opts.easing);
                layer.spec.geometry.opacity = run.from + (run.to - run.from) * t;
                self.changed = true;
                if done {
                    events.push(LayerEvent::FadeFinished {
                        layer: layer.id,
                        fade_id: fade.id,
                    });
                    layer.fade = None;
                }
            }
        }
        events
    }

    // ── Drawing ─────────────────────────────────────────────────────────────────────────────

    /// Rasterise every layer that needs it for `mapping`, and place every layer. Returns whether
    /// any layer's pixels changed, which means a frame is due.
    pub fn prepare(&mut self, mapping: Mapping) -> bool {
        let mut repainted = false;
        for layer in &mut self.layers {
            let stale = layer.dirty
                || layer
                    .raster
                    .as_ref()
                    .is_some_and(|raster| raster.mapping != mapping);
            if stale {
                let previous_gpu = layer.raster.take().and_then(|raster| raster.gpu);
                let image = layer.image.as_ref().map(|image| &image.pixmap);
                layer.raster = rasterise(&layer.spec, image, mapping).map(|painted| Raster {
                    painted,
                    placement: Placement {
                        x: 0,
                        y: 0,
                        width: 0,
                        height: 0,
                    },
                    mapping,
                    // Kept so that a same-sized texture can be refilled rather than reallocated.
                    gpu: previous_gpu,
                });
                if let Some(raster) = &mut layer.raster {
                    if let Some(gpu) = &raster.gpu
                        && !gpu.fits(&raster.painted.pixmap)
                    {
                        raster.gpu = None;
                    }
                    if let Some(gpu) = &mut raster.gpu {
                        gpu.stale = true;
                    }
                }
                layer.dirty = false;
                repainted = true;
            }

            if let Some(raster) = &mut layer.raster {
                let painted = &raster.painted;
                let mut placement = place(&layer.spec, mapping, painted.box_size);
                placement.x += painted.offset.0;
                placement.y += painted.offset.1;
                placement.width = painted.pixmap.width();
                placement.height = painted.pixmap.height();
                raster.placement = placement;
            }
        }
        repainted
    }

    /// Create or refill each layer's texture, and set its opacity (the window's times its own).
    pub fn prepare_gpu(&mut self, wgpu: &WgpuState, window_opacity: f32) {
        for layer in &mut self.layers {
            let opacity = window_opacity * layer.spec.geometry.opacity;
            let Some(raster) = &mut layer.raster else {
                continue;
            };
            let pixmap = &raster.painted.pixmap;
            let gpu = raster
                .gpu
                .get_or_insert_with(|| GpuLayer::new(wgpu, pixmap));
            if std::mem::take(&mut gpu.stale) {
                gpu.upload(wgpu, pixmap);
            }
            gpu.set_opacity(wgpu, opacity);
        }
    }

    /// Forget every GPU resource, after the render target switched backend.
    pub fn drop_gpu(&mut self) {
        for raster in self
            .layers
            .iter_mut()
            .filter_map(|layer| layer.raster.as_mut())
        {
            raster.gpu = None;
        }
    }

    /// Draw each layer as a quad over what is already in the pass, clipped to `content`.
    /// `pipeline` must blend (the target's overlay pipeline). Leaves the scissor reset to the
    /// whole of `outer`, for the decorations that follow.
    pub fn draw_gpu(
        &self,
        rpass: &mut wgpu::RenderPass<'static>,
        pipeline: &wgpu::RenderPipeline,
        content: Rect,
        outer: PhysicalSize<u32>,
    ) {
        if self.layers.is_empty() || content.width == 0 || content.height == 0 {
            return;
        }

        rpass.set_scissor_rect(content.x, content.y, content.width, content.height);
        rpass.set_pipeline(pipeline);

        for layer in &self.layers {
            let Some(raster) = &layer.raster else {
                continue;
            };
            let Some(gpu) = &raster.gpu else {
                continue;
            };
            let placement = raster.placement;
            if !intersects(placement, content) {
                continue;
            }

            rpass.set_bind_group(0, &gpu.bind_group, &[]);
            rpass.set_bind_group(1, &gpu.window_bind_group, &[]);
            // Viewports may extend past the target (wgpu only bounds them at twice the maximum
            // texture size), so a layer partly outside the content needs only the scissor.
            rpass.set_viewport(
                (content.x as i32 + placement.x) as f32,
                (content.y as i32 + placement.y) as f32,
                placement.width as f32,
                placement.height as f32,
                0.0,
                1.0,
            );
            rpass.draw(0..4, 0..1);
        }

        rpass.set_scissor_rect(0, 0, outer.width, outer.height);
    }

    /// Blend each layer into a software buffer over the content already in it, clipped to
    /// `content`.
    ///
    /// Unlike window opacity — which the software path cannot show — a layer's own opacity is
    /// honoured here, because the blend is done by hand.
    pub fn draw_cpu(&self, buffer: &mut Buffer, content: Rect) {
        for layer in &self.layers {
            let Some(raster) = &layer.raster else {
                continue;
            };
            let placement = raster.placement;
            buffer.blend_pixmap(
                &raster.painted.pixmap,
                content.x as i32 + placement.x,
                content.y as i32 + placement.y,
                layer.spec.geometry.opacity,
                content,
            );
        }
    }

    fn get_mut(&mut self, id: u64) -> Option<&mut Layer> {
        self.layers.iter_mut().find(|layer| layer.id == id)
    }

    fn bump_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    fn sort(&mut self) {
        self.layers
            .sort_by_key(|layer| (layer.spec.geometry.z_index, layer.seq));
    }

    /// Engine ids, bottom first.
    #[cfg(test)]
    fn order(&self) -> Vec<u64> {
        self.layers.iter().map(|layer| layer.id).collect()
    }

    #[cfg(test)]
    fn placement(&self, id: u64) -> Option<Placement> {
        self.layers
            .iter()
            .find(|layer| layer.id == id)
            .and_then(|layer| layer.raster.as_ref())
            .map(|raster| raster.placement)
    }

    #[cfg(test)]
    fn spec(&self, id: u64) -> Option<&LayerSpec> {
        self.layers
            .iter()
            .find(|layer| layer.id == id)
            .map(|layer| &layer.spec)
    }
}

/// The size to decode an image at: scaled down to the smallest size that still covers `bound`,
/// keeping its aspect ratio, and never scaled up.
fn decode_size(native: (u32, u32), bound: PhysicalSize<u32>) -> (u32, u32) {
    let (w, h) = (native.0.max(1) as f32, native.1.max(1) as f32);
    let cover = (bound.width as f32 / w).max(bound.height as f32 / h);
    let scale = cover.clamp(f32::MIN_POSITIVE, 1.0);
    let side = |v: f32| ((v * scale).round() as u32).clamp(1, MAX_LAYER_SIDE);
    (side(w), side(h))
}

/// Straight RGBA, as images decode, to the premultiplied pixmap tiny-skia draws from.
fn premultiplied_pixmap(image: &ImageData) -> Option<Pixmap> {
    let mut data = image.as_raw().clone();
    for px in data.as_chunks_mut::<4>().0 {
        let a = px[3] as u16;
        if a != 255 {
            for c in &mut px[..3] {
                *c = ((*c as u16 * a + 127) / 255) as u8;
            }
        }
    }
    Pixmap::from_vec(
        data,
        tiny_skia::IntSize::from_wh(image.width(), image.height())?,
    )
}

/// The size of the box a layer's `x`/`y`/`anchor` place, in layer-space units, for moves to
/// reason about. Text is as large as it was last laid out (nothing, before that).
fn box_in_layer_space(layer: &Layer, mapping: Mapping) -> (f32, f32) {
    let spec = &layer.spec;
    match &spec.kind {
        LayerKind::Rect(_) => sized_box(spec, mapping),
        LayerKind::Image(image) => image_box(spec, image, mapping),
        LayerKind::Text(_) => match &layer.raster {
            Some(raster) => {
                let (w, h) = raster.painted.box_size;
                (w as f32 / mapping.sx(), h as f32 / mapping.sy())
            }
            None => (
                spec.geometry
                    .width
                    .map_or(0.0, |w| w.resolve(mapping.space.0)),
                0.0,
            ),
        },
    }
}

/// Where a move takes a layer, in the layer's own anchor's terms (what its `x`/`y` mean), from
/// where it is now.
fn plan_move(
    spec: &LayerSpec,
    opts: &LayerMoveOpts,
    size: (f32, f32),
    mapping: Mapping,
    now: Instant,
) -> Run<(f32, f32)> {
    let space = mapping.space;
    let own = spec.geometry.anchor.fractions();
    let from = (
        spec.geometry.x.map_or(0.0, |x| x.resolve(space.0)),
        spec.geometry.y.map_or(0.0, |y| y.resolve(space.1)),
    );
    // Top-left corners, where the move's anchor and the layer's can meet.
    let corner = (from.0 - own.0 * size.0, from.1 - own.1 * size.1);

    let theirs = opts.anchor.fractions();
    let axis = |current: f32, target: Option<crate::lua::LayerCoord>, total: f32, k: f32, len| {
        match target {
            Some(target) if opts.relative => current + target.resolve(total),
            Some(target) => target.resolve(total) - k * len,
            None => current,
        }
    };
    let mut target = (
        axis(corner.0, opts.x, space.0, theirs.0, size.0),
        axis(corner.1, opts.y, space.1, theirs.1, size.1),
    );
    if opts.clamp {
        let keep_in = |v: f32, total: f32, len: f32| {
            let room = total - len;
            v.clamp(room.min(0.0), room.max(0.0))
        };
        target = (
            keep_in(target.0, space.0, size.0),
            keep_in(target.1, space.1, size.1),
        );
    }

    Run {
        from,
        to: (target.0 + own.0 * size.0, target.1 + own.1 * size.1),
        start: now,
        duration: Duration::from_millis(opts.duration),
    }
}

fn intersects(placement: Placement, content: Rect) -> bool {
    placement.x < content.width as i32
        && placement.y < content.height as i32
        && placement.x + placement.width as i32 > 0
        && placement.y + placement.height as i32 > 0
}

/// Lay a layer out and paint it. `None` when there is nothing to draw.
fn rasterise(spec: &LayerSpec, image: Option<&Pixmap>, mapping: Mapping) -> Option<Painted> {
    match &spec.kind {
        LayerKind::Rect(rect) => rasterise_rect(spec, rect, mapping),
        LayerKind::Text(text) => rasterise_text(spec, text, mapping),
        LayerKind::Image(layer) => rasterise_image(spec, layer, image?, mapping),
    }
}

/// A box sized by the spec's `width`/`height`, covering layer space along an axis without one.
fn sized_box(spec: &LayerSpec, mapping: Mapping) -> (f32, f32) {
    let geometry = &spec.geometry;
    (
        geometry
            .width
            .map_or(mapping.space.0, |w| w.resolve(mapping.space.0)),
        geometry
            .height
            .map_or(mapping.space.1, |h| h.resolve(mapping.space.1)),
    )
}

/// An image layer's box, in layer-space units: layer space without a `width` or `height`, and the
/// image's aspect ratio for the one of the two that is missing.
fn image_box(spec: &LayerSpec, layer: &ImageLayer, mapping: Mapping) -> (f32, f32) {
    let geometry = &spec.geometry;
    let (iw, ih) = layer.native_size();
    let aspect = iw.max(1) as f32 / ih.max(1) as f32;
    let width = geometry.width.map(|w| w.resolve(mapping.space.0));
    let height = geometry.height.map(|h| h.resolve(mapping.space.1));
    match (width, height) {
        (Some(w), Some(h)) => (w, h),
        (Some(w), None) => (w, w / aspect),
        (None, Some(h)) => (h * aspect, h),
        (None, None) => mapping.space,
    }
}

fn rasterise_image(
    spec: &LayerSpec,
    layer: &ImageLayer,
    source: &Pixmap,
    mapping: Mapping,
) -> Option<Painted> {
    let (bw, bh) = image_box(spec, layer, mapping);
    let (bw, bh) = (bw * mapping.sx(), bh * mapping.sy());
    if bw <= 0.0 || bh <= 0.0 {
        return None;
    }
    let box_size = pixmap_size(bw, bh);
    let (bw, bh) = (box_size.0 as f32, box_size.1 as f32);

    // The picture's rect within the box.
    let (sw, sh) = (source.width() as f32, source.height() as f32);
    let (dw, dh) = match layer.fit {
        LayerFit::Stretch => (bw, bh),
        LayerFit::Contain => {
            let scale = (bw / sw).min(bh / sh);
            (sw * scale, sh * scale)
        }
        LayerFit::Cover => {
            let scale = (bw / sw).max(bh / sh);
            (sw * scale, sh * scale)
        }
    };
    let (dx, dy) = ((bw - dw) / 2.0, (bh - dh) / 2.0);

    // Only the part inside the box is kept: a contained picture leaves the rest of the box empty,
    // so it is not worth a pixmap, and a covering one is cropped to the box.
    let x0 = dx.max(0.0).floor();
    let y0 = dy.max(0.0).floor();
    let x1 = (dx + dw).min(bw).ceil();
    let y1 = (dy + dh).min(bh).ceil();
    let size = pixmap_size(x1 - x0, y1 - y0);
    let mut pixmap = Pixmap::new(size.0, size.1)?;

    let transform = tiny_skia::Transform::from_row(dw / sw, 0.0, 0.0, dh / sh, dx - x0, dy - y0);
    pixmap.draw_pixmap(
        0,
        0,
        source.as_ref(),
        &tiny_skia::PixmapPaint {
            quality: tiny_skia::FilterQuality::Bicubic,
            ..Default::default()
        },
        transform,
        None,
    );

    Some(Painted {
        box_size,
        offset: (x0 as i32, y0 as i32),
        pixmap,
    })
}

/// `(width, height)` clamped to what a pixmap can be: at least 1, at most [`MAX_LAYER_SIDE`].
fn pixmap_size(width: f32, height: f32) -> (u32, u32) {
    let side = |v: f32| (v.round().max(1.0) as u32).min(MAX_LAYER_SIDE);
    (side(width), side(height))
}

/// Where a box of `size` physical pixels goes, from the spec's `x`/`y`/`anchor`.
fn place(spec: &LayerSpec, mapping: Mapping, size: (u32, u32)) -> Placement {
    let geometry = &spec.geometry;
    let x = geometry.x.map_or(0.0, |x| x.resolve(mapping.space.0)) * mapping.sx();
    let y = geometry.y.map_or(0.0, |y| y.resolve(mapping.space.1)) * mapping.sy();

    Placement {
        x: geometry.anchor.resolve_x(x.round() as i32, size.0),
        y: geometry.anchor.resolve_y(y.round() as i32, size.1),
        width: size.0,
        height: size.1,
    }
}

fn rasterise_rect(spec: &LayerSpec, rect: &RectLayer, mapping: Mapping) -> Option<Painted> {
    let (width, height) = sized_box(spec, mapping);
    let (width, height) = (width * mapping.sx(), height * mapping.sy());
    if width <= 0.0 || height <= 0.0 {
        return None;
    }

    let size = pixmap_size(width, height);
    let mut pixmap = Pixmap::new(size.0, size.1)?;
    let (w, h) = (size.0 as f32, size.1 as f32);
    let radius = rect.corner_radius * mapping.s();

    if let Some(color) = rect.color
        && let Some(path) = rounded_rect(0.0, 0.0, w, h, radius)
    {
        pixmap.fill_path(
            &path,
            &solid(color),
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }

    if let Some(color) = rect.outline_color {
        // Inset by half the stroke, so the whole outline lands inside the layer's box.
        let stroke = (rect.outline_width * mapping.s()).min(w.min(h) / 2.0);
        let half = stroke / 2.0;
        if stroke > 0.0
            && let Some(path) =
                rounded_rect(half, half, w - stroke, h - stroke, (radius - half).max(0.0))
        {
            pixmap.stroke_path(
                &path,
                &solid(color),
                &tiny_skia::Stroke {
                    width: stroke,
                    ..Default::default()
                },
                tiny_skia::Transform::identity(),
                None,
            );
        }
    }

    Some(Painted {
        box_size: size,
        offset: (0, 0),
        pixmap,
    })
}

fn rasterise_text(spec: &LayerSpec, layer: &TextLayer, mapping: Mapping) -> Option<Painted> {
    let style = &layer.style;
    let font = crate::text_font::chrome_font(style.font)?;

    let font_units = layer_font_size(style.font_size.unwrap_or(DEFAULT_LAYER_FONT_SIZE), mapping);
    let px = (font_units * mapping.s()).max(1.0);
    let padding = layer
        .padding
        .unwrap_or(if layer.background_color.is_some() {
            font_units / 4.0
        } else {
            0.0
        })
        * mapping.s();
    let padding = padding.max(0.0);

    let wrap = spec
        .geometry
        .width
        .map(|w| w.resolve(mapping.space.0) * mapping.sx());
    let max_line = wrap.unwrap_or(mapping.content.width as f32) - 2.0 * padding;
    let layout = text::TextLayout::new(&layer.text, &font, px, Some(max_line));

    let box_width = wrap.unwrap_or(layout.width() + 2.0 * padding);
    let box_height = layout.height() + 2.0 * padding;
    let box_size = pixmap_size(box_width, box_height);

    // The outline (and bold) reach outside the glyphs, and glyph ink can overhang the advance
    // box, so leave a margin around the text box for them rather than cutting them off.
    let outline = style.outline_color.map(|color| {
        (
            to_tiny_skia(color),
            (style.outline_width * mapping.s()).max(0.0),
        )
    });
    let embolden = if style.bold { px * 0.03 } else { 0.0 };
    let margin = (outline.map_or(0.0, |(_, width)| width) + embolden + px * 0.1).ceil() as u32;

    let size = pixmap_size(
        (box_size.0 + 2 * margin) as f32,
        (box_size.1 + 2 * margin) as f32,
    );
    let mut pixmap = Pixmap::new(size.0, size.1)?;
    let m = margin as f32;

    if let Some(color) = layer.background_color
        && let Some(path) = rounded_rect(
            m,
            m,
            box_size.0 as f32,
            box_size.1 as f32,
            layer.corner_radius * mapping.s(),
        )
    {
        pixmap.fill_path(
            &path,
            &solid(color),
            tiny_skia::FillRule::Winding,
            tiny_skia::Transform::identity(),
            None,
        );
    }

    if let Some(path) = layout.path(
        &font,
        m + padding,
        m + padding,
        box_size.0 as f32 - 2.0 * padding,
        style.align,
    ) {
        text::paint(
            &mut pixmap,
            &path,
            &text::TextPaint {
                color: to_tiny_skia(style.color.unwrap_or(BLACK)),
                outline,
                embolden,
            },
        );
    }

    // Placed by the text box, not the margin: the margin is overhang room, not part of the box
    // the mode anchored.
    Some(Painted {
        box_size,
        offset: (-(margin as i32), -(margin as i32)),
        pixmap,
    })
}

/// A font size in layer-space units. Inside a layer, `{ percent }` is of the layer space's height
/// — so a caption scales with its image — rather than of the monitor's, as it is on a text popup.
fn layer_font_size(size: FontSize, mapping: Mapping) -> f32 {
    match size {
        FontSize::Value(value) => value,
        FontSize::Percent { percent } => percent as f32 / 100.0 * mapping.space.1,
    }
}

fn to_tiny_skia(color: Color) -> tiny_skia::Color {
    tiny_skia::Color::from_rgba(
        color.r.clamp(0.0, 1.0),
        color.g.clamp(0.0, 1.0),
        color.b.clamp(0.0, 1.0),
        color.a.clamp(0.0, 1.0),
    )
    .unwrap_or(tiny_skia::Color::BLACK)
}

fn solid(color: Color) -> tiny_skia::Paint<'static> {
    let mut paint = tiny_skia::Paint::default();
    paint.set_color(to_tiny_skia(color));
    paint.anti_alias = true;
    paint
}

/// A rectangle with circular corners of `radius` (clamped to fit), or a plain one at radius 0.
fn rounded_rect(x: f32, y: f32, w: f32, h: f32, radius: f32) -> Option<tiny_skia::Path> {
    let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
    if r <= 0.0 {
        return Some(tiny_skia::PathBuilder::from_rect(
            tiny_skia::Rect::from_xywh(x, y, w, h)?,
        ));
    }

    // The usual cubic approximation of a quarter circle.
    let k = r * 0.552_284_8;
    let (right, bottom) = (x + w, y + h);
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(right - r, y);
    pb.cubic_to(right - r + k, y, right, y + r - k, right, y + r);
    pb.line_to(right, bottom - r);
    pb.cubic_to(
        right,
        bottom - r + k,
        right - r + k,
        bottom,
        right - r,
        bottom,
    );
    pb.line_to(x + r, bottom);
    pb.cubic_to(x + r - k, bottom, x, bottom - r + k, x, bottom - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

/// One layer's texture and the bind groups that draw it with the shared RGBA pipeline.
struct GpuLayer {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    uniform: wgpu::Buffer,
    window_bind_group: wgpu::BindGroup,
    /// NaN until the first write, so that one always happens.
    written_opacity: f32,
    /// The pixmap changed and has to be uploaded again.
    stale: bool,
}

impl GpuLayer {
    fn new(wgpu: &WgpuState, pixmap: &Pixmap) -> Self {
        use wgpu::util::DeviceExt;

        let device = &wgpu.device;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Layer Texture"),
            size: wgpu::Extent3d {
                width: pixmap.width(),
                height: pixmap.height(),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Layer Bind Group"),
            layout: &wgpu.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&wgpu.sampler),
                },
            ],
        });

        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Layer Uniform"),
            contents: bytemuck::bytes_of(&WindowUniform {
                opacity: 1.0,
                // Always premultiplied output, whatever the surface's alpha mode: layers are
                // blended *over* the content with `src + dst * (1 - src.a)`, which is only an
                // "over" for a premultiplied source. (The decoration overlay can get away with
                // straight output because its texels over the content are empty; a layer's are
                // not.) Where the content is opaque — every non-transparent window — the result
                // is exact on either kind of surface.
                premultiplied: 1,
                // Never forced opaque: that writes alpha 1 for every texel, which through the
                // blend would replace the content under a layer's transparent pixels.
                force_opaque: 0,
                source_premultiplied: 1,
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });
        let window_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Layer Window Bind Group"),
            layout: &wgpu.window_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            }],
        });

        let mut layer = Self {
            texture,
            bind_group,
            uniform,
            window_bind_group,
            written_opacity: f32::NAN,
            stale: false,
        };
        layer.upload(wgpu, pixmap);
        layer
    }

    fn fits(&self, pixmap: &Pixmap) -> bool {
        self.texture.width() == pixmap.width() && self.texture.height() == pixmap.height()
    }

    fn upload(&mut self, wgpu: &WgpuState, pixmap: &Pixmap) {
        upload_texture_data(
            &wgpu.queue,
            &self.texture,
            pixmap.data(),
            pixmap.width(),
            pixmap.height(),
            pixmap.width() * 4,
            4,
        );
    }

    fn set_opacity(&mut self, wgpu: &WgpuState, opacity: f32) {
        if self.written_opacity == opacity {
            return;
        }
        self.written_opacity = opacity;
        wgpu.queue
            .write_buffer(&self.uniform, 0, bytemuck::cast_slice(&[opacity]));
    }
}
