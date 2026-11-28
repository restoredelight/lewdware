//! Layers: paint a mode attaches to a window (`design/layers.md`), composited above the window's
//! [content](super::content::Content) and below its decorations.
//!
//! Each layer is rasterised once into its own pixmap, at the size it is displayed, and only again
//! when its appearance or the window's size changes. Compositing is then a blend per layer on the
//! software path, and a textured quad per layer on the GPU — so a layer that changes only its
//! opacity or stacking costs nothing to redraw.
//!
//! Layers are clipped to the content rect, so they can never paint over the decorations.

use tiny_skia::Pixmap;
use winit::dpi::PhysicalSize;

use crate::lua::{
    Color, DEFAULT_LAYER_FONT_SIZE, FontSize, LayerKind, LayerOp, LayerSpec, RectLayer, TextLayer,
};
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

/// A layer's pixels at its displayed size, and where they go.
struct Raster {
    placement: Placement,
    /// Premultiplied, as tiny-skia draws.
    pixmap: Pixmap,
    /// What it was rasterised for; a different mapping (the window changed size) means redoing it.
    mapping: Mapping,
    gpu: Option<GpuLayer>,
}

struct Layer {
    id: u64,
    spec: LayerSpec,
    /// Order of creation (or of the last `set_z_index`), which breaks ties in `z_index`: among
    /// equal numbers the newest is on top, as with windows.
    seq: u64,
    /// `None` until first rasterised, and after any change to how the layer looks. Also `None`
    /// for a layer with nothing to draw (empty text, or a font that failed to load).
    raster: Option<Raster>,
    dirty: bool,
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

        // Opacity and stacking are applied at composite time; anything else changes pixels.
        let mut appearance = layer.spec.clone();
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

    pub fn set_opacity(&mut self, id: u64, opacity: f32) -> bool {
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
            LayerOp::Replace(spec) => self.update(id, |current| *current = spec),
            LayerOp::SetOpacity(opacity) => self.set_opacity(id, opacity),
            LayerOp::SetZIndex(z_index) => self.set_z_index(id, z_index),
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

    /// Rasterise every layer that needs it for `mapping`. Returns whether any layer's pixels
    /// changed, which means a frame is due.
    pub fn prepare(&mut self, mapping: Mapping) -> bool {
        let mut repainted = false;
        for layer in &mut self.layers {
            let stale = layer.dirty
                || layer
                    .raster
                    .as_ref()
                    .is_some_and(|raster| raster.mapping != mapping);
            if !stale {
                continue;
            }

            let previous_gpu = layer.raster.take().and_then(|raster| raster.gpu);
            layer.raster = rasterise(&layer.spec, mapping).map(|(placement, pixmap)| Raster {
                placement,
                pixmap,
                mapping,
                // Kept so that a same-sized texture can be refilled rather than reallocated.
                gpu: previous_gpu,
            });
            if let Some(raster) = &mut layer.raster {
                if let Some(gpu) = &raster.gpu
                    && !gpu.fits(&raster.pixmap)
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
        repainted
    }

    /// Create or refill each layer's texture, and set its opacity (the window's times its own).
    pub fn prepare_gpu(&mut self, wgpu: &WgpuState, window_opacity: f32) {
        for layer in &mut self.layers {
            let opacity = window_opacity * layer.spec.geometry.opacity;
            let Some(raster) = &mut layer.raster else {
                continue;
            };
            let gpu = raster
                .gpu
                .get_or_insert_with(|| GpuLayer::new(wgpu, &raster.pixmap));
            if std::mem::take(&mut gpu.stale) {
                gpu.upload(wgpu, &raster.pixmap);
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
                &raster.pixmap,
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
}

fn intersects(placement: Placement, content: Rect) -> bool {
    placement.x < content.width as i32
        && placement.y < content.height as i32
        && placement.x + placement.width as i32 > 0
        && placement.y + placement.height as i32 > 0
}

/// Lay a layer out and paint it. `None` when there is nothing to draw.
fn rasterise(spec: &LayerSpec, mapping: Mapping) -> Option<(Placement, Pixmap)> {
    match &spec.kind {
        LayerKind::Rect(rect) => rasterise_rect(spec, rect, mapping),
        LayerKind::Text(text) => rasterise_text(spec, text, mapping),
    }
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

fn rasterise_rect(
    spec: &LayerSpec,
    rect: &RectLayer,
    mapping: Mapping,
) -> Option<(Placement, Pixmap)> {
    let geometry = &spec.geometry;
    let width = geometry
        .width
        .map_or(mapping.space.0, |w| w.resolve(mapping.space.0))
        * mapping.sx();
    let height = geometry
        .height
        .map_or(mapping.space.1, |h| h.resolve(mapping.space.1))
        * mapping.sy();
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

    Some((place(spec, mapping, size), pixmap))
}

fn rasterise_text(
    spec: &LayerSpec,
    layer: &TextLayer,
    mapping: Mapping,
) -> Option<(Placement, Pixmap)> {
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
    let mut placement = place(spec, mapping, box_size);
    placement.x -= margin as i32;
    placement.y -= margin as i32;
    placement.width = size.0;
    placement.height = size.1;
    Some((placement, pixmap))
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
