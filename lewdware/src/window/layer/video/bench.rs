//! Where the time goes when a video plays without hardware decoding.
//!
//! Not a correctness test: it times the three stages of the software path separately on the clips
//! named in `LEWDWARE_BENCH_CLIPS` (colon-separated paths), so a change to one can be measured
//! against the others. Run it with
//!
//! ```sh
//! LEWDWARE_BENCH_CLIPS=a.mp4:b.mp4 cargo test -p lewdware --release -- --ignored --nocapture video_path_cost
//! ```
//!
//! * **decode** — the decode thread alone, single-threaded as the engine runs it.
//! * **upload** — the GPU path: `update_video` plus a draw into an offscreen target, CPU time
//!   only (submitted, not waited on), which is what a window's redraw costs the engine.
//! * **convert** — the softbuffer path's YUV → ARGB conversion at native size.

use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::{Duration, Instant};

use winit::dpi::PhysicalSize;

use super::*;
use crate::media::MediaSource;
use crate::video::spawn_video_stream;
use crate::wgpu::WgpuState;
use crate::window::gpu_renderer::GpuRenderer;
use crate::window::layer::Rect;
use crate::window::target::RenderTarget;

const PASSES: usize = 3;

fn source(path: &Path) -> MediaSource {
    MediaSource {
        path: path.to_path_buf(),
        offset: 0,
        length: std::fs::metadata(path).expect("clip exists").len(),
    }
}

fn per_frame(total: Duration, frames: usize) -> f64 {
    total.as_secs_f64() * 1000.0 / frames as f64
}

#[test]
#[ignore = "benchmark; needs LEWDWARE_BENCH_CLIPS"]
fn video_path_cost() {
    let clips = std::env::var("LEWDWARE_BENCH_CLIPS").expect("set LEWDWARE_BENCH_CLIPS");
    let wgpu = pollster::block_on(WgpuState::headless()).ok().map(Arc::new);
    if wgpu.is_none() {
        eprintln!("no GPU adapter; skipping the upload stage");
    }

    for clip in clips.split(':') {
        let path = Path::new(clip);

        // Decode: drain the stream as fast as it will go.
        let start = Instant::now();
        let stream =
            spawn_video_stream(source(path), Arc::new(AtomicBool::new(false)), false, None)
                .unwrap();
        let (width, height, full_range) =
            (stream.native_width, stream.native_height, stream.full_range);
        let frames: Vec<VideoFrame> = stream.rx.iter().collect();
        let decode = per_frame(start.elapsed(), frames.len());

        // Upload, through the same renderer a window builds.
        let upload = wgpu.as_ref().map(|wgpu| {
            let size = PhysicalSize::new(width, height);
            let mut target = RenderTarget::offscreen(wgpu.clone(), size, wgpu::Color::BLACK);
            let format = target.surface_format().unwrap();
            let mut renderer = GpuRenderer::new_video(
                wgpu,
                format,
                width,
                height,
                full_range,
                crate::video::VideoPixelFormat::Yuv420p,
                false,
                1.0,
                false,
                false,
            );
            let content = Rect {
                x: 0,
                y: 0,
                width,
                height,
            };

            let mut cpu = Duration::ZERO;
            for _ in 0..PASSES {
                for frame in &frames {
                    let start = Instant::now();
                    let GpuRendererType::Video(video) = &mut renderer.renderer_type else {
                        unreachable!()
                    };
                    video.update_video(wgpu, frame);
                    let video = &*video;
                    let window_bind_group = &renderer.window_bind_group;
                    let index = target
                        .draw_wgpu(|rpass| {
                            let (pipeline, bind_group) = video.video_pipeline_and_bind_group();
                            rpass.set_pipeline(pipeline);
                            rpass.set_bind_group(0, bind_group, &[]);
                            rpass.set_bind_group(1, window_bind_group, &[]);
                            content.set_viewport(rpass);
                            rpass.draw(0..4, 0..1);
                        })
                        .unwrap();
                    cpu += start.elapsed();
                    // Wait outside the timed region, so a slow GPU doesn't pile up submissions.
                    let _ = wgpu.device.poll(wgpu::PollType::Wait {
                        submission_index: index,
                        timeout: None,
                    });
                }
            }
            per_frame(cpu, frames.len() * PASSES)
        });

        // Convert, as the softbuffer path does.
        let mut argb = vec![0u32; (width * height) as usize];
        let start = Instant::now();
        for frame in &frames {
            render_yuv420p_to_argb(
                frame, &mut argb, width, height, width, height, full_range, false,
            );
        }
        let convert = per_frame(start.elapsed(), frames.len());

        let name = path.file_name().unwrap().to_string_lossy();
        let upload = upload.map_or("-".into(), |ms| format!("{ms:.2}"));
        eprintln!(
            "{name}: {} frames, ms/frame: decode {decode:.2}, upload {upload}, convert {convert:.2}",
            frames.len()
        );
    }
}
