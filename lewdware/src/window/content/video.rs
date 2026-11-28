use std::time::{Duration, Instant};

use anyhow::Result;

use crate::video::{NextFrame, VideoDecoder, VideoFrame, VideoPixelFormat};
use crate::window::content::{BackendInit, ContentInit, ContentStatus, CpuFrame, GpuFrame};
use crate::window::gpu_renderer::{GpuRenderer, GpuRendererType};
use crate::window::surface::Buffer;

/// A playing video.
pub struct VideoContent {
    decoder: VideoDecoder,
    backend: VideoBackend,
    last_frame_time: Instant,
    duration: Option<Duration>,
    paused: bool,
}

/// Exactly one of these exists per content, chosen from the render target it was built for — there
/// is no "GPU renderer that might be absent" to unwrap.
enum VideoBackend {
    Gpu(Box<GpuRenderer>),
    /// ARGB pixel buffer sized to the content area.
    Cpu(Vec<u32>),
}

impl VideoContent {
    pub fn new(init: &ContentInit<'_>, mut decoder: VideoDecoder) -> Result<Self> {
        let backend = Self::build_backend(init, &decoder);

        decoder.play();

        Ok(Self {
            decoder,
            backend,
            last_frame_time: Instant::now(),
            duration: None,
            paused: false,
        })
    }

    fn build_backend(init: &ContentInit<'_>, decoder: &VideoDecoder) -> VideoBackend {
        let BackendInit::Gpu {
            wgpu,
            format,
            premultiplied_alpha,
            force_opaque,
        } = init.backend
        else {
            let content = init.content;
            return VideoBackend::Cpu(vec![0u32; (content.width * content.height) as usize]);
        };

        VideoBackend::Gpu(Box::new(GpuRenderer::new_video(
            wgpu,
            format,
            decoder.native_width(),
            decoder.native_height(),
            decoder.full_range(),
            decoder.pixel_format(),
            decoder.packed_alpha(),
            init.opacity,
            premultiplied_alpha,
            force_opaque,
        )))
    }

    /// Rebuild GPU/CPU resources after the render target changed backend. The decoder is
    /// backend-independent, so playback continues uninterrupted.
    pub fn rebuild(&mut self, init: &ContentInit<'_>) -> Result<()> {
        self.backend = Self::build_backend(init, &self.decoder);
        Ok(())
    }

    pub fn prepare_gpu(&mut self, frame: &GpuFrame<'_>) -> Result<ContentStatus> {
        let VideoBackend::Gpu(renderer) = &mut self.backend else {
            return Ok(ContentStatus::Idle);
        };

        renderer.set_opacity(frame.wgpu, frame.opacity);

        match self.decoder.next_frame() {
            NextFrame::Ready(video_frame) => {
                if let GpuRendererType::Video(video) = &mut renderer.renderer_type {
                    video.update_video(frame.wgpu, &video_frame);
                }
                Ok(ContentStatus::Draw)
            }
            NextFrame::Finish => Ok(ContentStatus::Finished),
            NextFrame::None => Ok(ContentStatus::Idle),
        }
    }

    pub fn draw_gpu(&self, rpass: &mut wgpu::RenderPass<'static>, frame: &GpuFrame<'_>) {
        let VideoBackend::Gpu(renderer) = &self.backend else {
            return;
        };
        let GpuRendererType::Video(video) = &renderer.renderer_type else {
            return;
        };

        let (pipeline, bind_group) = video.video_pipeline_and_bind_group();
        rpass.set_pipeline(pipeline);
        rpass.set_bind_group(0, bind_group, &[]);
        rpass.set_bind_group(1, &renderer.window_bind_group, &[]);
        frame.content.set_viewport(rpass);
        rpass.draw(0..4, 0..1);
    }

    pub fn prepare_cpu(&mut self, frame: &CpuFrame) -> Result<ContentStatus> {
        let VideoBackend::Cpu(buffer) = &mut self.backend else {
            return Ok(ContentStatus::Idle);
        };

        match self.decoder.next_frame() {
            NextFrame::Ready(video_frame) => {
                if video_frame.frame.width() > 0 {
                    let convert = match self.decoder.pixel_format() {
                        VideoPixelFormat::Yuv420p => render_yuv420p_to_argb,
                        VideoPixelFormat::Nv12 => render_nv12_to_argb,
                    };
                    convert(
                        &video_frame,
                        buffer,
                        frame.content.width,
                        frame.content.height,
                        self.decoder.native_width(),
                        self.decoder.native_height(),
                        self.decoder.full_range(),
                        self.decoder.packed_alpha(),
                    );
                }
                Ok(ContentStatus::Draw)
            }
            NextFrame::Finish => Ok(ContentStatus::Finished),
            NextFrame::None => Ok(ContentStatus::Idle),
        }
    }

    pub fn draw_cpu(&mut self, buffer: &mut Buffer, frame: &CpuFrame) {
        let VideoBackend::Cpu(pixels) = &self.backend else {
            return;
        };

        buffer.copy_from_u32_buf(
            pixels,
            frame.content.width,
            frame.content.x,
            frame.content.y,
        );
    }

    /// When this video next needs rendering for playback to keep up; see
    /// [`VideoDecoder::next_wakeup`].
    pub fn next_wakeup(&mut self) -> Option<Instant> {
        if self.paused {
            return None;
        }
        self.decoder.next_wakeup()
    }

    pub fn pause(&mut self) {
        self.decoder.pause();
        self.paused = true;

        if let Some(duration) = self.duration.take() {
            self.duration = Some(duration - self.last_frame_time.elapsed());
        }
    }

    pub fn play(&mut self) {
        self.paused = false;
        self.last_frame_time = Instant::now();

        self.decoder.play();
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.decoder.set_volume(volume);
    }

    pub fn start_volume_fade(&mut self, id: u64, opts: Option<crate::lua::VolumeFadeOpts>) {
        self.decoder.start_volume_fade(id, opts);
    }

    pub fn update_volume_fade(&mut self) -> Option<u64> {
        self.decoder.update_volume_fade()
    }
    pub fn is_fading_volume(&self) -> bool {
        self.decoder.is_fading_volume()
    }

    pub fn set_loop(&self, loop_video: bool) {
        self.decoder.set_loop(loop_video);
    }

    pub fn add_cue(&mut self, cue_id: u64, time: Duration) {
        self.decoder.add_cue(cue_id, time);
    }

    pub fn take_fired_cues(&mut self) -> std::vec::Drain<'_, u64> {
        self.decoder.take_fired_cues()
    }
}

/// BT.709 YCbCr → RGB in 16.16 fixed point, for one colour range. Each coefficient already folds in
/// the range expansion, so a pixel is a handful of integer multiply-adds: limited range scales Y
/// from [16, 235] and Cb/Cr from [16, 240]; full range (JPEG / yuvj420p) takes [0, 255] as is.
#[derive(Clone, Copy)]
struct YuvToRgb {
    y_offset: i32,
    y: i32,
    r_cr: i32,
    g_cb: i32,
    g_cr: i32,
    b_cb: i32,
}

impl YuvToRgb {
    const ONE: f32 = 65536.0;

    fn new(full_range: bool) -> Self {
        let (y_offset, y_scale, c_scale) = if full_range {
            (0, 1.0, 1.0)
        } else {
            (16, 255.0 / 219.0, 255.0 / 224.0)
        };
        let fixed = |coefficient: f32| (coefficient * Self::ONE).round() as i32;
        Self {
            y_offset,
            y: fixed(y_scale),
            r_cr: fixed(1.57480 * c_scale),
            g_cb: fixed(0.18732 * c_scale),
            g_cr: fixed(0.46812 * c_scale),
            b_cb: fixed(1.85560 * c_scale),
        }
    }

    #[inline(always)]
    fn argb(&self, y: u8, cb: u8, cr: u8, alpha: u8) -> u32 {
        // Rounds rather than truncates: half a unit, in fixed point.
        let y = (y as i32 - self.y_offset) * self.y + (1 << 15);
        let cb = cb as i32 - 128;
        let cr = cr as i32 - 128;
        let channel = |value: i32| (value >> 16).clamp(0, 255) as u32;
        let r = channel(y + self.r_cr * cr);
        let g = channel(y - self.g_cb * cb - self.g_cr * cr);
        let b = channel(y + self.b_cb * cb);
        ((alpha as u32) << 24) | (r << 16) | (g << 8) | b
    }
}

/// Where each destination column samples from: its luma column, and its chroma column already in
/// units of `chroma_step` bytes (1 for a planar Cb or Cr plane, 2 for NV12's interleaved pairs).
/// Worked out once per frame rather than divided out again for every pixel of every row.
fn sample_columns(src_w: usize, dst_w: usize, chroma_step: usize) -> Vec<(usize, usize)> {
    (0..dst_w)
        .map(|dx| {
            let sx = dx * src_w / dst_w;
            (sx, sx / 2 * chroma_step)
        })
        .collect()
}

/// Nearest-neighbour scale and convert one 4:2:0 frame, given how to read a chroma pair from a
/// chroma row. `packed_alpha`: top half = colour, bottom half = alpha-as-luma (same layout as
/// packed MP4).
#[allow(clippy::too_many_arguments)]
fn render_420_to_argb<'a>(
    dst: &mut [u32],
    dst_w: usize,
    dst_h: usize,
    src_w: usize,
    src_h: usize,
    full_range: bool,
    packed_alpha: bool,
    chroma_step: usize,
    luma_row: impl Fn(usize) -> &'a [u8],
    chroma: impl Fn(usize, usize) -> (u8, u8),
) {
    if dst_w == 0 || dst_h == 0 || src_w == 0 || src_h == 0 {
        return;
    }
    let convert = YuvToRgb::new(full_range);
    let columns = sample_columns(src_w, dst_w, chroma_step);

    for (dy, out) in dst.chunks_exact_mut(dst_w).take(dst_h).enumerate() {
        let sy = dy * src_h / dst_h;
        let y_row = luma_row(sy);
        let cy = sy / 2;
        if packed_alpha {
            let a_row = luma_row(sy + src_h);
            for (px, &(sx, cx)) in out.iter_mut().zip(&columns) {
                let (cb, cr) = chroma(cy, cx);
                *px = convert.argb(y_row[sx], cb, cr, a_row[sx]);
            }
        } else {
            for (px, &(sx, cx)) in out.iter_mut().zip(&columns) {
                let (cb, cr) = chroma(cy, cx);
                *px = convert.argb(y_row[sx], cb, cr, 255);
            }
        }
    }
}

/// Convert a YUV420P `VideoFrame` into ARGB u32 pixels scaled to `(dst_w, dst_h)`.
#[allow(clippy::too_many_arguments)]
fn render_yuv420p_to_argb(
    frame: &VideoFrame,
    dst: &mut [u32],
    dst_w: u32,
    dst_h: u32,
    src_display_w: u32,
    src_display_h: u32,
    full_range: bool,
    packed_alpha: bool,
) {
    let f = &frame.frame;
    let (y_data, y_stride) = (f.data(0), f.stride(0));
    let (cb_data, cb_stride) = (f.data(1), f.stride(1));
    let (cr_data, cr_stride) = (f.data(2), f.stride(2));

    render_420_to_argb(
        dst,
        dst_w as usize,
        dst_h as usize,
        src_display_w as usize,
        src_display_h as usize,
        full_range,
        packed_alpha,
        1,
        |row| &y_data[row * y_stride..],
        |row, cx| (cb_data[row * cb_stride + cx], cr_data[row * cr_stride + cx]),
    );
}

/// Convert an NV12 `VideoFrame` into ARGB u32 pixels scaled to `(dst_w, dst_h)`.
/// Handles both software NV12 (from `av_hwframe_transfer_data`) and the packed-alpha layout.
#[allow(clippy::too_many_arguments)]
fn render_nv12_to_argb(
    frame: &VideoFrame,
    dst: &mut [u32],
    dst_w: u32,
    dst_h: u32,
    src_display_w: u32,
    src_display_h: u32,
    full_range: bool,
    packed_alpha: bool,
) {
    let f = &frame.frame;
    let (y_data, y_stride) = (f.data(0), f.stride(0));
    let (uv_data, uv_stride) = (f.data(1), f.stride(1));

    render_420_to_argb(
        dst,
        dst_w as usize,
        dst_h as usize,
        src_display_w as usize,
        src_display_h as usize,
        full_range,
        packed_alpha,
        2,
        |row| &y_data[row * y_stride..],
        |row, cx| {
            let at = row * uv_stride + cx;
            (uv_data[at], uv_data[at + 1])
        },
    );
}

#[cfg(test)]
mod bench;

#[cfg(test)]
mod tests {
    use super::YuvToRgb;

    /// The conversion as it was first written, in floats: what the fixed-point one stands in for.
    fn reference(y: u8, cb: u8, cr: u8, full_range: bool) -> [f32; 3] {
        let (y, cb, cr) = if full_range {
            (
                y as f32 / 255.0,
                (cb as f32 - 128.0) / 255.0,
                (cr as f32 - 128.0) / 255.0,
            )
        } else {
            (
                (y as f32 - 16.0) / 219.0,
                (cb as f32 - 128.0) / 224.0,
                (cr as f32 - 128.0) / 224.0,
            )
        };
        [
            y + 1.57480 * cr,
            y - 0.18732 * cb - 0.46812 * cr,
            y + 1.85560 * cb,
        ]
        .map(|channel| channel.clamp(0.0, 1.0) * 255.0)
    }

    #[test]
    fn fixed_point_conversion_matches_the_float_formula() {
        for full_range in [false, true] {
            let convert = YuvToRgb::new(full_range);
            for y in (0..=255u8).step_by(3) {
                for cb in (0..=255u8).step_by(5) {
                    for cr in (0..=255u8).step_by(5) {
                        let argb = convert.argb(y, cb, cr, 7);
                        assert_eq!(argb >> 24, 7, "alpha passes through");
                        let got = [(argb >> 16) & 0xff, (argb >> 8) & 0xff, argb & 0xff];
                        for (got, want) in got.into_iter().zip(reference(y, cb, cr, full_range)) {
                            assert!(
                                (got as f32 - want).abs() <= 0.51,
                                "yuv ({y}, {cb}, {cr}) full_range {full_range}: {got} vs {want}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn limited_range_black_and_white_are_exact() {
        let convert = YuvToRgb::new(false);
        assert_eq!(convert.argb(16, 128, 128, 255), 0xff00_0000);
        assert_eq!(convert.argb(235, 128, 128, 255), 0xffff_ffff);
    }
}
