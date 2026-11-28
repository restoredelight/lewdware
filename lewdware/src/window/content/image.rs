use anyhow::Result;
use tiny_skia::{IntSize, Pixmap};

use crate::media::ImageData;
use crate::window::content::{BackendInit, ContentInit, ContentStatus, CpuFrame, GpuFrame, Rect};
use crate::window::gpu_renderer::{GpuRenderer, GpuRendererType};
use crate::window::surface::Buffer;

/// A still image.
///
/// The decoded pixels are kept even on the GPU path: they are what a rebuild after a
/// GPU-to-software fallback re-uploads from, and they are cheap relative to the surface.
pub struct ImageContent {
    pixmap: Pixmap,
    backend: ImageBackend,
}

enum ImageBackend {
    Gpu(Box<GpuRenderer>),
    Cpu,
}

impl ImageContent {
    pub fn new(init: &ContentInit<'_>, image: ImageData) -> Result<Self> {
        let width = image.width();
        let height = image.height();
        let pixmap =
            Pixmap::from_vec(image.into_vec(), IntSize::from_wh(width, height).unwrap()).unwrap();

        let backend = Self::build_backend(init, &pixmap);

        Ok(Self { pixmap, backend })
    }

    fn build_backend(init: &ContentInit<'_>, pixmap: &Pixmap) -> ImageBackend {
        let BackendInit::Gpu {
            wgpu,
            premultiplied_alpha,
            force_opaque,
            ..
        } = init.backend
        else {
            return ImageBackend::Cpu;
        };

        let renderer = GpuRenderer::new_image(
            wgpu,
            pixmap.width(),
            pixmap.height(),
            init.opacity,
            premultiplied_alpha,
            force_opaque,
        );
        // The image never changes, so this is the only upload it ever needs.
        renderer.upload_image(&wgpu.queue, pixmap.data(), pixmap.width(), pixmap.height());

        ImageBackend::Gpu(Box::new(renderer))
    }

    /// Rebuild GPU/CPU resources after the render target changed backend.
    pub fn rebuild(&mut self, init: &ContentInit<'_>) -> Result<()> {
        self.backend = Self::build_backend(init, &self.pixmap);
        Ok(())
    }

    /// Where the image sits: its own size, at the content origin. Normally identical to the
    /// content rect, since the window is sized to the image.
    fn rect(&self, content: Rect) -> Rect {
        Rect {
            x: content.x,
            y: content.y,
            width: self.pixmap.width(),
            height: self.pixmap.height(),
        }
    }

    pub fn prepare_gpu(&mut self, frame: &GpuFrame<'_>) -> Result<ContentStatus> {
        if let ImageBackend::Gpu(renderer) = &self.backend {
            renderer.set_opacity(frame.wgpu, frame.opacity);
        }
        Ok(ContentStatus::Draw)
    }

    pub fn draw_gpu(&self, rpass: &mut wgpu::RenderPass<'static>, frame: &GpuFrame<'_>) {
        let ImageBackend::Gpu(renderer) = &self.backend else {
            return;
        };
        let GpuRendererType::Image { bind_group, .. } = &renderer.renderer_type else {
            return;
        };

        rpass.set_pipeline(frame.pipeline);
        rpass.set_bind_group(0, bind_group, &[]);
        rpass.set_bind_group(1, &renderer.window_bind_group, &[]);
        self.rect(frame.content).set_viewport(rpass);
        rpass.draw(0..4, 0..1);
    }

    pub fn prepare_cpu(&mut self, _frame: &CpuFrame) -> Result<ContentStatus> {
        Ok(ContentStatus::Draw)
    }

    pub fn draw_cpu(&mut self, buffer: &mut Buffer, frame: &CpuFrame) {
        let rect = self.rect(frame.content);
        // Decoded images are straight RGBA (the GPU path tells its shader so, too).
        buffer.copy_from_straight_pixmap(&self.pixmap, rect.x, rect.y);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use winit::dpi::PhysicalSize;

    use super::*;
    use crate::media::ImageData;
    use crate::wgpu::WgpuState;
    use crate::window::content::Rect;
    use crate::window::decorations::Decorations;
    use crate::window::redraw::RedrawRequester;
    use crate::window::target::RenderTarget;
    use crate::window::theme::{Appearance, Metrics, Theme};

    const IMG_W: u32 = 8;
    const IMG_H: u32 = 6;
    const BORDER: u32 = Metrics::PLAIN.border_width;
    // Matches the decorated layout: border on every side, header above the content.
    const OUTER_W: u32 = IMG_W + BORDER * 2;
    const OUTER_H: u32 = IMG_H + HEADER_PX + BORDER * 2;
    const HEADER_PX: u32 = Metrics::PLAIN.header_height;

    const CONTENT: Rect = Rect {
        x: BORDER,
        y: BORDER + HEADER_PX,
        width: IMG_W,
        height: IMG_H,
    };

    /// A headless device. `None` when no adapter is available, so the tests skip rather than
    /// fail on a machine without one.
    fn wgpu_state() -> Option<Arc<WgpuState>> {
        pollster::block_on(WgpuState::headless()).ok().map(Arc::new)
    }

    fn solid_image(rgba: [u8; 4]) -> ImageData {
        let pixels: Vec<u8> = rgba
            .iter()
            .copied()
            .cycle()
            .take((IMG_W * IMG_H * 4) as usize)
            .collect();
        ImageData::from_raw(IMG_W, IMG_H, pixels).unwrap()
    }

    fn pixel_at(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
        let i = ((y * OUTER_W + x) * 4) as usize;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    }

    /// Render image content through the production `draw_wgpu` path into an offscreen target,
    /// with decorations composited on top, and read the result back.
    fn render_decorated_image(rgba: [u8; 4]) -> Option<Vec<u8>> {
        render_window(rgba, 1.0, false, true)
    }

    /// The same, for a window at `opacity` on a transparent surface of the given alpha mode.
    /// Mirrors `Popup::render_gpu`: content with the content pipeline, then the decorations (if
    /// any) with the overlay pipeline.
    fn render_window(
        rgba: [u8; 4],
        opacity: f32,
        premultiplied_alpha: bool,
        decorated: bool,
    ) -> Option<Vec<u8>> {
        render_window_with(
            rgba,
            opacity,
            premultiplied_alpha,
            decorated,
            Theme::Plain.chrome(Appearance::Light),
        )
    }

    fn render_window_with(
        rgba: [u8; 4],
        opacity: f32,
        premultiplied_alpha: bool,
        decorated: bool,
        chrome: shared::theme::Chrome,
    ) -> Option<Vec<u8>> {
        let wgpu = wgpu_state()?;

        let mut target = RenderTarget::offscreen(
            wgpu.clone(),
            PhysicalSize::new(OUTER_W, OUTER_H),
            wgpu::Color::TRANSPARENT,
        )
        .with_premultiplied_alpha(premultiplied_alpha);

        let init = ContentInit {
            backend: BackendInit::Gpu {
                wgpu: &wgpu,
                format: target.surface_format().unwrap(),
                premultiplied_alpha,
                force_opaque: false,
            },
            content: CONTENT,
            opacity,
        };

        let mut content = ImageContent::new(&init, solid_image(rgba)).unwrap();

        let mut decorations = Decorations::new(
            decorated,
            Theme::Plain.metrics(),
            chrome,
            PhysicalSize::new(IMG_W, IMG_H),
            1.0,
            None,
            true,
            RedrawRequester::detached(),
        );
        decorations.attach(&target, PhysicalSize::new(OUTER_W, OUTER_H), opacity);
        decorations.prepare_gpu(&wgpu.queue, opacity);

        let pipeline = target.rgba_pipeline();
        let overlay_pipeline = target.overlay_pipeline();
        let frame = GpuFrame {
            wgpu: &wgpu,
            pipeline: &pipeline,
            content: CONTENT,
            opacity,
        };
        content.prepare_gpu(&frame).unwrap();

        target
            .draw_wgpu(|rpass| {
                content.draw_gpu(rpass, &frame);
                decorations.draw_gpu(rpass, &overlay_pipeline);
            })
            .unwrap();

        Some(target.read_back())
    }

    /// sRGB encode/decode of one 8-bit channel: the offscreen target is `Rgba8UnormSrgb`, so the
    /// shader's linear output is stored encoded, while alpha is stored as is.
    fn to_linear(v: u8) -> f32 {
        let c = v as f32 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn to_srgb(l: f32) -> u8 {
        let c = if l <= 0.0031308 {
            l * 12.92
        } else {
            1.055 * l.powf(1.0 / 2.4) - 0.055
        };
        (c.clamp(0.0, 1.0) * 255.0).round() as u8
    }

    fn assert_near(actual: [u8; 4], expected: [u8; 4], what: &str) {
        for (i, (a, e)) in actual.iter().zip(expected).enumerate() {
            assert!(
                a.abs_diff(e) <= 3,
                "{what}: channel {i} was {actual:?}, expected {expected:?}"
            );
        }
    }

    /// A white image at half opacity on a premultiplied transparent surface must store
    /// `rgb * 0.5` with alpha 0.5. Blending the shader's already-premultiplied output with
    /// straight alpha blending stored `rgb * 0.25`.
    #[test]
    fn faded_image_on_premultiplied_surface_is_not_darkened() {
        let Some(pixels) = render_window([255, 255, 255, 255], 0.5, true, false) else {
            eprintln!("no wgpu adapter; skipping");
            return;
        };

        let half = to_srgb(0.5);
        assert_near(
            pixel_at(&pixels, CONTENT.x + 2, CONTENT.y + 2),
            [half, half, half, 128],
            "premultiplied, opacity 0.5",
        );
    }

    /// The straight-alpha surface wants the colour untouched and only the alpha scaled; the
    /// blend used to scale the colour by alpha as well.
    #[test]
    fn faded_image_on_straight_surface_keeps_its_colour() {
        let Some(pixels) = render_window([255, 255, 255, 255], 0.5, false, false) else {
            eprintln!("no wgpu adapter; skipping");
            return;
        };

        assert_near(
            pixel_at(&pixels, CONTENT.x + 2, CONTENT.y + 2),
            [255, 255, 255, 128],
            "straight, opacity 0.5",
        );
    }

    /// A soft PNG edge (alpha 0.5 texel) at full window opacity is the same case as a fade.
    #[test]
    fn soft_edge_pixels_follow_the_surface_alpha_mode() {
        let half = to_srgb(0.5);

        let Some(pre) = render_window([255, 255, 255, 128], 1.0, true, false) else {
            eprintln!("no wgpu adapter; skipping");
            return;
        };
        let [r, ..] = pixel_at(&pre, CONTENT.x, CONTENT.y);
        // 128/255 is not exactly 0.5, so allow a little more than `assert_near`.
        assert!(r.abs_diff(half) <= 4, "premultiplied soft edge was {r}");

        let Some(straight) = render_window([255, 255, 255, 128], 1.0, false, false) else {
            return;
        };
        assert_near(
            pixel_at(&straight, CONTENT.x, CONTENT.y),
            [255, 255, 255, 128],
            "straight soft edge",
        );
    }

    /// Opaque content at full opacity is stored as it is, whatever the alpha mode.
    #[test]
    fn opaque_image_is_unchanged() {
        for premultiplied in [false, true] {
            let Some(pixels) = render_window([255, 0, 0, 255], 1.0, premultiplied, false) else {
                eprintln!("no wgpu adapter; skipping");
                return;
            };
            assert_near(
                pixel_at(&pixels, CONTENT.x + 1, CONTENT.y + 1),
                [255, 0, 0, 255],
                "opaque",
            );
        }
    }

    /// Draw one texel as a full-target quad with the content pipeline and read it back, with the
    /// shader's flags set directly: egui content and the decoration overlay differ from an
    /// image only in these.
    fn render_texel(
        texel: [u8; 4],
        source_premultiplied: bool,
        opacity: f32,
        premultiplied_alpha: bool,
        force_opaque: bool,
    ) -> Option<[u8; 4]> {
        use wgpu::util::DeviceExt;

        use crate::window::gpu_renderer::WindowUniform;

        let wgpu = wgpu_state()?;
        let size = PhysicalSize::new(4, 4);
        let mut target = RenderTarget::offscreen(wgpu.clone(), size, wgpu::Color::TRANSPARENT)
            .with_premultiplied_alpha(premultiplied_alpha);

        let texture = wgpu.device.create_texture_with_data(
            &wgpu.queue,
            &wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8UnormSrgb,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
            wgpu::util::TextureDataOrder::LayerMajor,
            &texel,
        );
        let view = texture.create_view(&Default::default());
        let bind_group = wgpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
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
        let uniform = wgpu
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: None,
                contents: bytemuck::bytes_of(&WindowUniform {
                    opacity,
                    premultiplied: premultiplied_alpha as u32,
                    force_opaque: force_opaque as u32,
                    source_premultiplied: source_premultiplied as u32,
                }),
                usage: wgpu::BufferUsages::UNIFORM,
            });
        let window_bind_group = wgpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &wgpu.window_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform.as_entire_binding(),
            }],
        });

        let pipeline = target.rgba_pipeline();
        target
            .draw_wgpu(|rpass| {
                rpass.set_pipeline(&pipeline);
                rpass.set_bind_group(0, &bind_group, &[]);
                rpass.set_bind_group(1, &window_bind_group, &[]);
                rpass.draw(0..4, 0..1);
            })
            .unwrap();

        let pixels = target.read_back();
        let i = ((size.width + 1) * 4) as usize;
        Some([pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]])
    }

    /// A translucent white texel (alpha 128/255) as a straight texture stores it, and as a
    /// premultiplied one does (every channel scaled by alpha).
    const WHITE_STRAIGHT: [u8; 4] = [255, 255, 255, 128];
    const WHITE_PREMULTIPLIED: [u8; 4] = [128, 128, 128, 128];
    const A: f32 = 128.0 / 255.0;

    fn grey(v: u8, a: u8) -> [u8; 4] {
        [v, v, v, a]
    }

    /// egui and the header store premultiplied texels. On a premultiplied surface that is
    /// `rgb * a` once, not `rgb * a * a` (which came out at 95 rather than 189).
    #[test]
    fn premultiplied_source_is_not_premultiplied_twice() {
        let Some(px) = render_texel(WHITE_PREMULTIPLIED, true, 1.0, true, false) else {
            eprintln!("no wgpu adapter; skipping");
            return;
        };
        assert_near(
            px,
            grey(to_srgb(A), 128),
            "premultiplied source, premultiplied surface",
        );

        let faded = render_texel(WHITE_PREMULTIPLIED, true, 0.5, true, false).unwrap();
        assert_near(faded, grey(to_srgb(A * 0.5), 64), "the same, faded");
    }

    /// A straight surface wants the colour back un-premultiplied, with only alpha scaled.
    #[test]
    fn premultiplied_source_on_a_straight_surface_is_unpremultiplied() {
        let Some(px) = render_texel(WHITE_PREMULTIPLIED, true, 1.0, false, false) else {
            eprintln!("no wgpu adapter; skipping");
            return;
        };
        assert_near(px, WHITE_STRAIGHT, "premultiplied source, straight surface");

        let faded = render_texel(WHITE_PREMULTIPLIED, true, 0.5, false, false).unwrap();
        assert_near(faded, [255, 255, 255, 64], "the same, faded");
    }

    /// Straight and premultiplied texels describing the same colour must store the same thing.
    #[test]
    fn both_source_kinds_agree() {
        for premultiplied_alpha in [false, true] {
            let Some(straight) =
                render_texel(WHITE_STRAIGHT, false, 1.0, premultiplied_alpha, false)
            else {
                eprintln!("no wgpu adapter; skipping");
                return;
            };
            let premultiplied =
                render_texel(WHITE_PREMULTIPLIED, true, 1.0, premultiplied_alpha, false).unwrap();
            assert_near(premultiplied, straight, "same colour, either source kind");
        }
    }

    /// Opaque and fully transparent texels are the same either way, and a non-transparent
    /// window (alpha forced to 1) shows the colour scaled onto black.
    #[test]
    fn opaque_transparent_and_forced_opaque_texels() {
        for source_premultiplied in [false, true] {
            for premultiplied_alpha in [false, true] {
                let Some(px) = render_texel(
                    [255, 0, 0, 255],
                    source_premultiplied,
                    1.0,
                    premultiplied_alpha,
                    false,
                ) else {
                    eprintln!("no wgpu adapter; skipping");
                    return;
                };
                assert_near(px, [255, 0, 0, 255], "opaque texel");

                let none = render_texel(
                    [0, 0, 0, 0],
                    source_premultiplied,
                    1.0,
                    premultiplied_alpha,
                    false,
                )
                .unwrap();
                assert_near(none, [0, 0, 0, 0], "transparent texel");
            }

            let texel = if source_premultiplied {
                WHITE_PREMULTIPLIED
            } else {
                WHITE_STRAIGHT
            };
            let forced = render_texel(texel, source_premultiplied, 1.0, false, true).unwrap();
            assert_near(forced, grey(to_srgb(A), 255), "forced opaque");
        }
    }

    /// An anti-aliased header edge is a translucent premultiplied texel in the overlay. A
    /// half-transparent white border over the cleared background must store `rgb * a` once on a
    /// premultiplied surface, and plain white at half alpha on a straight one.
    #[test]
    fn translucent_decoration_edge_is_stored_once() {
        use shared::theme::{BorderRing, Chrome};

        const RING: BorderRing = BorderRing::Uniform(crate::lua::Color {
            r: 1.0,
            g: 1.0,
            b: 1.0,
            a: 0.5,
        });
        static RINGS: [BorderRing; BORDER as usize] = [RING; BORDER as usize];
        let chrome = || Chrome {
            border: &RINGS[..],
            ..Theme::Plain.chrome(Appearance::Light)
        };

        let Some(pre) = render_window_with([255, 0, 0, 255], 1.0, true, true, chrome()) else {
            eprintln!("no wgpu adapter; skipping");
            return;
        };
        let half = to_srgb(128.0 / 255.0);
        assert_near(
            pixel_at(&pre, 0, 3),
            grey(half, 128),
            "premultiplied border",
        );

        let straight = render_window_with([255, 0, 0, 255], 1.0, false, true, chrome()).unwrap();
        assert_near(pixel_at(&straight, 0, 3), WHITE_STRAIGHT, "straight border");
    }

    /// The decoration overlay is drawn over the content and over the cleared background, at the
    /// window's opacity. Against the same window rendered fully opaque, every pixel must be
    /// that, faded once: premultiplied surfaces store `rgb * 0.5`, straight ones the same rgb
    /// with half the alpha. Pixels inside the content rect (where the overlay is empty) must
    /// still show the content rather than be dimmed or erased by the overlay quad.
    #[test]
    fn overlay_is_composited_once_over_content_and_background() {
        const OPACITY: f32 = 0.5;
        let image = [255, 255, 255, 255];

        let Some(full) = render_window(image, 1.0, false, true) else {
            eprintln!("no wgpu adapter; skipping");
            return;
        };
        let pre = render_window(image, OPACITY, true, true).unwrap();
        let straight = render_window(image, OPACITY, false, true).unwrap();

        let mut checked_header = false;
        for y in 0..OUTER_H {
            for x in 0..OUTER_W {
                let [r, g, b, a] = pixel_at(&full, x, y);
                if a != 255 {
                    continue; // anti-aliased corners: skip, they are exercised by the above
                }
                let fade = |c: u8| to_srgb(to_linear(c) * OPACITY);
                assert_near(
                    pixel_at(&pre, x, y),
                    [fade(r), fade(g), fade(b), 128],
                    &format!("premultiplied overlay ({x}, {y})"),
                );
                assert_near(
                    pixel_at(&straight, x, y),
                    [r, g, b, 128],
                    &format!("straight overlay ({x}, {y})"),
                );
                checked_header |= (BORDER..BORDER + HEADER_PX).contains(&y);
            }
        }
        assert!(checked_header, "no header pixels were compared");
    }

    /// Render image content alone into a target larger than it, so anything drawn outside its
    /// rect is visible against the transparent clear colour.
    fn render_image_only(target_size: PhysicalSize<u32>, content: Rect) -> Option<Vec<u8>> {
        let wgpu = wgpu_state()?;

        let mut target =
            RenderTarget::offscreen(wgpu.clone(), target_size, wgpu::Color::TRANSPARENT);

        let init = ContentInit {
            backend: BackendInit::Gpu {
                wgpu: &wgpu,
                format: target.surface_format().unwrap(),
                premultiplied_alpha: false,
                force_opaque: false,
            },
            content,
            opacity: 1.0,
        };

        let image = ImageContent::new(&init, solid_image([255, 0, 0, 255])).unwrap();

        let pipeline = target.rgba_pipeline();
        let frame = GpuFrame {
            wgpu: &wgpu,
            pipeline: &pipeline,
            content,
            opacity: 1.0,
        };

        target
            .draw_wgpu(|rpass| image.draw_gpu(rpass, &frame))
            .unwrap();

        Some(target.read_back())
    }

    /// The image must be confined to its rect rather than stretched over the whole window — the
    /// difference between an outer-sized texture blitted 1:1 and a viewport-positioned one.
    ///
    /// Uses a target twice the image's size with no decorations, so an image that overflows has
    /// nowhere to hide: a decorated window sized exactly to its image is fully covered by
    /// content plus chrome, and would pass either way.
    #[test]
    fn image_does_not_spill_outside_its_rect() {
        let size = PhysicalSize::new(IMG_W * 2, IMG_H * 2);
        let content = Rect {
            x: 2,
            y: 3,
            width: IMG_W,
            height: IMG_H,
        };

        let Some(pixels) = render_image_only(size, content) else {
            eprintln!("no wgpu adapter; skipping");
            return;
        };

        let at = |x: u32, y: u32| {
            let i = ((y * size.width + x) * 4) as usize;
            [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
        };

        for y in 0..size.height {
            for x in 0..size.width {
                let inside = x >= content.x
                    && x < content.x + content.width
                    && y >= content.y
                    && y < content.y + content.height;
                let [r, g, b, a] = at(x, y);

                if inside {
                    assert!(
                        r > 200 && g < 55 && b < 55 && a > 200,
                        "({x}, {y}) inside the rect was {:?}, expected red",
                        [r, g, b, a]
                    );
                } else {
                    assert!(
                        a < 55,
                        "({x}, {y}) outside the rect was {:?}, expected untouched",
                        [r, g, b, a]
                    );
                }
            }
        }
    }

    /// The image must land inside the content rect, not fill the whole window — this is what the
    /// switch from an outer-sized texture to a viewport-positioned one changed.
    #[test]
    fn image_fills_the_content_rect() {
        let Some(pixels) = render_decorated_image([255, 0, 0, 255]) else {
            eprintln!("no wgpu adapter; skipping");
            return;
        };

        for y in CONTENT.y..CONTENT.y + CONTENT.height {
            for x in CONTENT.x..CONTENT.x + CONTENT.width {
                let [r, g, b, a] = pixel_at(&pixels, x, y);
                assert!(
                    r > 200 && g < 55 && b < 55 && a > 200,
                    "content ({x}, {y}) was {:?}, expected red",
                    [r, g, b, a]
                );
            }
        }
    }

    #[test]
    fn decorations_are_composited_over_the_image() {
        let Some(pixels) = render_decorated_image([255, 0, 0, 255]) else {
            eprintln!("no wgpu adapter; skipping");
            return;
        };

        // Border: opaque black on every edge.
        for x in 0..OUTER_W {
            for y in [0, OUTER_H - 1] {
                let [r, g, b, a] = pixel_at(&pixels, x, y);
                assert!(
                    r < 55 && g < 55 && b < 55 && a > 200,
                    "border ({x}, {y}) was {:?}, expected black",
                    [r, g, b, a]
                );
            }
        }

        // The header band sits above the content and must not be showing the image through.
        for y in BORDER..BORDER + HEADER_PX {
            for x in BORDER..OUTER_W - BORDER {
                let [r, g, b, _] = pixel_at(&pixels, x, y);
                assert!(
                    !(r > 200 && g < 55 && b < 55),
                    "image leaked into the header at ({x}, {y})"
                );
            }
        }
    }
}
