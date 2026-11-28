use std::collections::HashMap;
use std::time::Duration;

use anyhow::Result;
use winit::event::WindowEvent;

use crate::lua::{DialogElement, DialogElementUpdate, TextStyle};
use crate::media::ImageData;
use crate::video::VideoDecoder;
use crate::window::content::{
    Content, ContentInit, ContentStatus, CpuFrame, EguiContent, GpuFrame, ImageContent, Rect,
    VideoContent,
};
use crate::window::layers::{LayerEvent, LayerStack, Mapping};
use crate::window::state::WindowState;
use crate::window::target::{FrameBatch, RenderTarget};

/// A live popup window: its content, where that content is drawn, and everything about the
/// window that isn't either of those.
pub struct Popup {
    // Declared first so it drops first: egui holds an `Arc<Window>` clone that must be released
    // before the state and target let go of theirs.
    content: Content,
    /// Paint the mode attached to the window, drawn over the content (`design/layers.md`).
    layers: LayerStack,
    /// The size of layer space: the popup media's own pixels for an image or video window, and
    /// `None` (the content area's logical size) for anything else.
    layer_space: Option<(f32, f32)>,
    pub state: WindowState,
    pub target: RenderTarget,
}

/// What one [`Popup::render`] or [`Popup::render_into`] produced.
#[derive(Default)]
pub struct RenderOutcome {
    /// The wgpu submission, when a GPU frame was actually submitted. Callers that need the frame
    /// on screen before moving the window (see [`RenderTarget::gpu_sync`]) wait on this. Always
    /// `None` from `render_into`, whose frame goes up with the rest of its batch.
    pub submission: Option<wgpu::SubmissionIndex>,
    /// The content finished (a video ran to its end) and the window should be closed.
    pub finished: bool,
}

impl Popup {
    pub fn new_image(state: WindowState, target: RenderTarget, image: ImageData) -> Result<Self> {
        let content = Content::Image(ImageContent::new(
            &ContentInit::from_window(&state, &target),
            image,
        )?);
        Ok(Self::with_content(content, state, target))
    }

    pub fn new_video(
        state: WindowState,
        target: RenderTarget,
        decoder: VideoDecoder,
    ) -> Result<Self> {
        let content = Content::Video(VideoContent::new(
            &ContentInit::from_window(&state, &target),
            decoder,
        )?);
        state.request_redraw();
        Ok(Self::with_content(content, state, target))
    }

    pub fn new_dialog<I>(
        state: WindowState,
        target: RenderTarget,
        elements: Vec<DialogElement<I>>,
        resolve_image: impl FnMut(I) -> Result<ImageData>,
    ) -> Result<Self> {
        let content = Content::Egui(EguiContent::new_dialog(
            &state,
            &target,
            elements,
            resolve_image,
        )?);
        Ok(Self::with_content(content, state, target))
    }

    pub fn new_text(
        state: WindowState,
        target: RenderTarget,
        text: String,
        style: TextStyle,
    ) -> Result<Self> {
        let content = Content::Egui(EguiContent::new_text(&state, &target, text, style)?);
        Ok(Self::with_content(content, state, target))
    }

    fn with_content(content: Content, state: WindowState, target: RenderTarget) -> Self {
        Self {
            content,
            layers: LayerStack::default(),
            layer_space: None,
            state,
            target,
        }
    }

    /// Set the size of layer space, for a window showing media of that size. Layer positions are
    /// in the media's pixels, scaled to however large the window shows it.
    pub fn set_layer_space(&mut self, width: f32, height: f32) {
        self.layer_space = Some((width, height));
        self.state.request_redraw();
    }

    /// Take over the layers set up while the window was pending.
    pub fn set_layers(&mut self, layers: LayerStack) {
        self.layers = layers;
        self.state.request_redraw();
    }

    pub fn layers_mut(&mut self) -> &mut LayerStack {
        self.state.request_redraw();
        &mut self.layers
    }

    /// Whether a layer is moving or fading, so the window needs ticking.
    pub fn layers_animating(&self) -> bool {
        self.layers.is_animating()
    }

    /// Step the layers' moves and fades, and tell Lua about the ones that finished.
    pub fn tick_layers(&mut self, now: std::time::Instant) {
        let mapping = self.layer_mapping();
        let events = self.layers.tick(now, mapping);
        self.state.request_redraw();

        let id = self.state.popup_id();
        for event in events {
            let event = match event {
                LayerEvent::MoveFinished { layer, move_id } => {
                    crate::lua::Event::LayerMoveFinish { id, layer, move_id }
                }
                LayerEvent::FadeFinished { layer, fade_id } => {
                    crate::lua::Event::LayerFadeFinish { id, layer, fade_id }
                }
            };
            if self.state.lua_event_tx().try_send(event).is_err() {
                tracing::debug!("Couldn't send a layer event: Lua thread has shut down");
            }
        }
    }

    fn layer_mapping(&self) -> Mapping {
        Mapping::new(
            self.layer_space,
            self.state.inner_size(),
            self.state.window().scale_factor(),
        )
    }

    fn content_rect(&self) -> Rect {
        let (x, y) = self.state.inner_offset();
        let size = self.state.inner_size();
        Rect {
            x,
            y,
            width: size.width,
            height: size.height,
        }
    }

    /// Draw one frame and submit it straight away, for a frame that has to be on screen before
    /// something else happens (a window's first frame, before it is shown). Everything else is
    /// drawn with [`Self::render_into`], batched with every other window due a frame.
    pub fn render(&mut self) -> Result<RenderOutcome> {
        let mut batch = FrameBatch::default();
        let outcome = self.render_into(&mut batch)?;
        Ok(RenderOutcome {
            submission: batch.submit(),
            ..outcome
        })
    }

    /// Draw one frame into `batch`: prepare the content and the decorations, then — if
    /// either has something new to show — record a frame with the content underneath the
    /// decorations. A GPU frame goes up when the batch is submitted; a CPU one is presented now.
    pub fn render_into(&mut self, batch: &mut FrameBatch) -> Result<RenderOutcome> {
        // A wgpu device loss silently swaps the surface for a software one. The content's GPU
        // resources are meaningless against the new surface, so rebuild them before drawing;
        // without this the window renders nothing ever again.
        if self.target.start_render()? {
            tracing::info!("render target changed backend; rebuilding content");
            self.content.rebuild(&self.state, &self.target)?;
            self.layers.drop_gpu();
            self.state.attach_decorations(&self.target);
        }

        let content = self.content_rect();
        let opacity = self.state.opacity;

        if self.target.is_gpu() {
            let outcome = self.render_gpu(content, opacity, batch);
            batch.end_window();
            outcome
        } else {
            self.render_cpu(content)
        }
    }

    fn render_gpu(
        &mut self,
        content: Rect,
        opacity: f32,
        batch: &mut FrameBatch,
    ) -> Result<RenderOutcome> {
        let wgpu = self.target.wgpu_state().clone();
        let pipeline = self.target.rgba_pipeline();
        let overlay_pipeline = self.target.overlay_pipeline();

        let frame = GpuFrame {
            wgpu: &wgpu,
            pipeline: &pipeline,
            content,
            opacity,
        };

        let status = self.content.prepare_gpu(&self.state, &frame, batch)?;
        let mapping = self.layer_mapping();
        self.layers.prepare(mapping);
        let layers_changed = self.layers.take_changed();
        self.layers.prepare_gpu(&wgpu, opacity);
        self.send_fired_cues();
        if status == ContentStatus::Finished {
            return Ok(RenderOutcome {
                submission: None,
                finished: true,
            });
        }

        // A header change must force a frame too: otherwise it would sit in the overlay texture
        // unseen until the content next happened to change.
        let decorations_changed = self
            .state
            .decorations_mut()
            .prepare_gpu(&wgpu.queue, opacity);

        if status != ContentStatus::Draw && !decorations_changed && !layers_changed {
            return Ok(RenderOutcome::default());
        }

        let content = &self.content;
        let layers = &self.layers;
        let outer = self.target.gpu_size();
        let decorations = self.state.decorations();
        self.target.draw_wgpu_into(batch, |rpass| {
            content.draw_gpu(rpass, &frame);
            layers.draw_gpu(rpass, &overlay_pipeline, frame.content, outer);
            decorations.draw_gpu(rpass, &overlay_pipeline);
        })?;

        self.content.flush_events(&self.state);

        Ok(RenderOutcome::default())
    }

    fn render_cpu(&mut self, content: Rect) -> Result<RenderOutcome> {
        let frame = CpuFrame { content };

        let status = self.content.prepare_cpu(&frame)?;
        let mapping = self.layer_mapping();
        self.layers.prepare(mapping);
        self.layers.take_changed();
        self.send_fired_cues();
        if status == ContentStatus::Finished {
            return Ok(RenderOutcome {
                submission: None,
                finished: true,
            });
        }

        // Unlike the GPU path there is no persistent overlay to compare against: a softbuffer
        // frame is rebuilt from scratch every time, so draw whenever we are asked to.
        let content_rect = frame.content;
        let content = &mut self.content;
        let layers = &self.layers;
        let decorations = self.state.decorations_mut();
        self.target.draw_softbuffer(|buffer| {
            content.draw_cpu(buffer, &frame);
            layers.draw_cpu(buffer, content_rect);
            decorations.draw_cpu(buffer);
        })?;

        self.content.flush_events(&self.state);

        Ok(RenderOutcome::default())
    }

    /// Forward the cues a video fired while preparing its frame. Sent before a finished video's
    /// window is torn down, so they reach Lua ahead of its `WindowClosed`.
    fn send_fired_cues(&mut self) {
        let Content::Video(content) = &mut self.content else {
            return;
        };

        for cue_id in content.take_fired_cues() {
            let event = crate::lua::Event::Cue {
                id: self.state.popup_id(),
                cue_id,
            };
            if self.state.lua_event_tx().try_send(event).is_err() {
                tracing::debug!("Couldn't send Cue event: Lua thread has shut down");
            }
        }
    }

    pub fn handle_event(&mut self, event: &WindowEvent) {
        self.content.handle_event(&self.state, event);
    }

    /// Consume this popup, dropping its content resources and returning the window's two halves.
    pub fn into_parts(self) -> (WindowState, RenderTarget) {
        (self.state, self.target)
    }

    // ── Content-specific operations, routed from Lua ──────────────────────────
    //
    // Each returns the "not applicable" value when the popup's content is a different kind, which
    // is what the caller already does for a request aimed at the wrong window type.

    pub fn set_text(&mut self, text: String) -> bool {
        let Content::Egui(content) = &mut self.content else {
            return false;
        };

        if content.set_text(text) {
            self.state.request_redraw();
            true
        } else {
            false
        }
    }

    pub fn update_element(&mut self, id: &str, props: DialogElementUpdate) -> bool {
        let Content::Egui(content) = &mut self.content else {
            return false;
        };

        if content.update_element(id, props) {
            self.state.request_redraw();
            true
        } else {
            false
        }
    }

    pub fn value(&self, id: &str) -> Option<String> {
        match &self.content {
            Content::Egui(content) => content.value(id),
            _ => None,
        }
    }

    pub fn values(&self) -> HashMap<String, String> {
        match &self.content {
            Content::Egui(content) => content.values(),
            _ => HashMap::new(),
        }
    }

    pub fn is_video(&self) -> bool {
        matches!(self.content, Content::Video(_))
    }

    /// When a video popup next needs rendering; `None` for anything else, or a paused video.
    pub fn next_video_wakeup(&mut self) -> Option<std::time::Instant> {
        let Content::Video(content) = &mut self.content else {
            return None;
        };
        content.next_wakeup()
    }

    pub fn pause(&mut self) -> bool {
        let Content::Video(content) = &mut self.content else {
            return false;
        };
        content.pause();
        true
    }

    pub fn play(&mut self) -> bool {
        let Content::Video(content) = &mut self.content else {
            return false;
        };
        content.play();
        true
    }

    pub fn set_volume(&mut self, volume: f32) -> bool {
        let Content::Video(content) = &mut self.content else {
            return false;
        };
        content.set_volume(volume);
        true
    }

    pub fn start_volume_fade(&mut self, id: u64, opts: Option<crate::lua::VolumeFadeOpts>) -> bool {
        let Content::Video(content) = &mut self.content else {
            return false;
        };
        content.start_volume_fade(id, opts);
        true
    }

    pub fn update_volume_fade(&mut self) -> Option<u64> {
        let Content::Video(content) = &mut self.content else {
            return None;
        };
        content.update_volume_fade()
    }

    pub fn is_fading_volume(&self) -> bool {
        let Content::Video(content) = &self.content else {
            return false;
        };
        content.is_fading_volume()
    }

    pub fn set_loop(&self, loop_video: bool) -> bool {
        let Content::Video(content) = &self.content else {
            return false;
        };
        content.set_loop(loop_video);
        true
    }

    pub fn add_cue(&mut self, cue_id: u64, time: Duration) -> bool {
        let Content::Video(content) = &mut self.content else {
            return false;
        };
        content.add_cue(cue_id, time);
        true
    }
}
