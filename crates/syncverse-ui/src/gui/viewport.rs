//! GPU-accelerated video rendering viewport and aspect ratio preservation.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use egui::{
    Align2, Color32, Context, CornerRadius, FontId, Rect, RichText, Stroke, StrokeKind,
    TextureHandle, TextureOptions, Ui, Vec2,
};
use syncverse_clock::{MasterClock, PresentationAction, SpscRingBuffer};
use syncverse_codecs::{VideoFramePlanar, VideoFrameRGBA};
use crate::gui::aspect_ratio::{AspectRatioOverride, IntoDimension, ZoomMode};
use crate::gui::gpu_video::{convert_planar_frame_cpu, GpuVideoPresenter, ToneMapOperator};
use crate::gui::video_effects::VideoColorAdjustments;
use crate::overlay::TransportGlyph;

/// Type-erased consumer interface for SPSC video frame ring buffers of any capacity `N`.
pub trait VideoFrameSource: Send + Sync {
    /// Pops the next decoded RGBA frame without blocking, if available.
    fn try_pop(&self) -> Option<VideoFrameRGBA>;
    /// Returns the number of queued frames currently buffered in the ring.
    fn len(&self) -> usize;
    /// Returns the fixed capacity of the ring buffer.
    fn capacity(&self) -> usize;
    /// Returns `true` if the ring buffer is currently empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<const N: usize> VideoFrameSource for SpscRingBuffer<VideoFrameRGBA, N> {
    #[inline]
    fn try_pop(&self) -> Option<VideoFrameRGBA> {
        SpscRingBuffer::try_pop(self)
    }

    #[inline]
    fn len(&self) -> usize {
        SpscRingBuffer::len(self)
    }

    #[inline]
    fn capacity(&self) -> usize {
        N
    }
}

/// Geometric display mode for the video viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewportDisplayMode {
    /// Non-positive dimensions (empty/uninitialized).
    Empty,
    /// Exact match with viewport aspect ratio.
    Exact,
    /// Viewport taller than video: black bars top and bottom.
    Letterbox,
    /// Viewport wider than video: black bars left and right.
    Pillarbox,
}

/// Computed geometry for rendering the video frame inside the available viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportGeometry {
    /// Rendered video width in points/pixels.
    pub render_width: f32,
    /// Rendered video height in points/pixels.
    pub render_height: f32,
    /// Horizontal offset relative to available rect.
    pub offset_x: f32,
    /// Vertical offset relative to available rect.
    pub offset_y: f32,
    /// Display mode.
    pub mode: ViewportDisplayMode,
}

impl ViewportGeometry {
    /// Computes aspect-ratio preserving display rectangle centered in available space.
    pub fn compute(
        available_w: f32,
        available_h: f32,
        video_w: f32,
        video_h: f32,
    ) -> Self {
        Self::compute_with_aspect(
            available_w,
            available_h,
            video_w,
            video_h,
            AspectRatioOverride::Original,
        )
    }

    /// Computes display rectangle centered in available space using concrete `f32` dimensions and an aspect override.
    pub fn compute_with_aspect_f32(
        available_w: f32,
        available_h: f32,
        video_w: f32,
        video_h: f32,
        aspect_override: AspectRatioOverride,
    ) -> Self {
        Self::compute_with_aspect(available_w, available_h, video_w, video_h, aspect_override)
    }

    /// Computes display rectangle centered in available space using concrete `u32` dimensions and an aspect override.
    pub fn compute_with_aspect_u32(
        available_w: f32,
        available_h: f32,
        video_w: u32,
        video_h: u32,
        aspect_override: AspectRatioOverride,
    ) -> Self {
        Self::compute_with_aspect(available_w, available_h, video_w, video_h, aspect_override)
    }

    /// Computes display rectangle centered in available space taking into account an aspect ratio override.
    pub fn compute_with_aspect<W: IntoDimension, H: IntoDimension>(
        available_w: f32,
        available_h: f32,
        video_w: W,
        video_h: H,
        aspect_override: AspectRatioOverride,
    ) -> Self {
        let vw = video_w.into_dimension();
        let vh = video_h.into_dimension();

        if available_w <= 0.0 || available_h <= 0.0 || vw <= 0.0 || vh <= 0.0 {
            return Self {
                render_width: 0.0,
                render_height: 0.0,
                offset_x: 0.0,
                offset_y: 0.0,
                mode: ViewportDisplayMode::Empty,
            };
        }

        if aspect_override == AspectRatioOverride::FillStretch {
            return Self {
                render_width: available_w,
                render_height: available_h,
                offset_x: 0.0,
                offset_y: 0.0,
                mode: ViewportDisplayMode::Exact,
            };
        }

        let effective_aspect = match aspect_override {
            AspectRatioOverride::Original => vw / vh,
            AspectRatioOverride::Ratio16_9 => 16.0 / 9.0,
            AspectRatioOverride::Ratio4_3 => 4.0 / 3.0,
            AspectRatioOverride::Ratio16_10 => 16.0 / 10.0,
            AspectRatioOverride::Ratio21_9 => 21.0 / 9.0,
            AspectRatioOverride::Ratio2_35_1 => 2.35,
            AspectRatioOverride::Ratio1_1 => 1.0,
            AspectRatioOverride::FillStretch => unreachable!(),
        };

        let aspect_avail = available_w / available_h;
        let diff = aspect_avail - effective_aspect;

        if diff > 1e-5 {
            // Viewport wider than target aspect ratio -> Pillarboxing
            let render_w = available_h * effective_aspect;
            let render_h = available_h;
            let offset_x = (available_w - render_w) / 2.0;
            let offset_y = 0.0;
            Self {
                render_width: render_w,
                render_height: render_h,
                offset_x,
                offset_y,
                mode: ViewportDisplayMode::Pillarbox,
            }
        } else if diff < -1e-5 {
            // Viewport taller than target aspect ratio -> Letterboxing
            let render_w = available_w;
            let render_h = available_w / effective_aspect;
            let offset_x = 0.0;
            let offset_y = (available_h - render_h) / 2.0;
            Self {
                render_width: render_w,
                render_height: render_h,
                offset_x,
                offset_y,
                mode: ViewportDisplayMode::Letterbox,
            }
        } else {
            // Exact aspect ratio
            Self {
                render_width: available_w,
                render_height: available_h,
                offset_x: 0.0,
                offset_y: 0.0,
                mode: ViewportDisplayMode::Exact,
            }
        }
    }

    /// Computes display rectangle taking into account both an aspect ratio override and a zoom mode.
    pub fn compute_with_aspect_and_zoom<W: IntoDimension, H: IntoDimension>(
        available_w: f32,
        available_h: f32,
        video_w: W,
        video_h: H,
        aspect_override: AspectRatioOverride,
        zoom_mode: ZoomMode,
    ) -> Self {
        let vw = video_w.into_dimension();
        let vh = video_h.into_dimension();

        if available_w <= 0.0 || available_h <= 0.0 || vw <= 0.0 || vh <= 0.0 {
            return Self {
                render_width: 0.0,
                render_height: 0.0,
                offset_x: 0.0,
                offset_y: 0.0,
                mode: ViewportDisplayMode::Empty,
            };
        }

        if let Some(scale) = zoom_mode.scale() {
            let effective_aspect = match aspect_override {
                AspectRatioOverride::Original => vw / vh,
                AspectRatioOverride::Ratio16_9 => 16.0 / 9.0,
                AspectRatioOverride::Ratio4_3 => 4.0 / 3.0,
                AspectRatioOverride::Ratio16_10 => 16.0 / 10.0,
                AspectRatioOverride::Ratio21_9 => 21.0 / 9.0,
                AspectRatioOverride::Ratio2_35_1 => 2.35,
                AspectRatioOverride::Ratio1_1 => 1.0,
                AspectRatioOverride::FillStretch => vw / vh,
            };
            let render_h = vh * scale;
            let render_w = render_h * effective_aspect;
            let offset_x = (available_w - render_w) / 2.0;
            let offset_y = (available_h - render_h) / 2.0;
            return Self {
                render_width: render_w,
                render_height: render_h,
                offset_x,
                offset_y,
                mode: ViewportDisplayMode::Exact,
            };
        }

        Self::compute_with_aspect(available_w, available_h, video_w, video_h, aspect_override)
    }
}

/// Zero-allocation buffer managing row-stride unpacking for VideoFrameRGBA.
#[derive(Debug, Default)]
pub struct VideoTextureBuffer {
    packed_rgba: Vec<u8>,
}

impl VideoTextureBuffer {
    /// Creates a new `VideoTextureBuffer`.
    pub fn new() -> Self {
        Self {
            packed_rgba: Vec::new(),
        }
    }

    /// Returns a packed RGBA byte slice, unpacking row padding if stride exceeds `width * 4`.
    pub fn prepare<'a>(&'a mut self, frame: &'a VideoFrameRGBA) -> &'a [u8] {
        self.prepare_with_adjustments(frame, &VideoColorAdjustments::default())
    }

    /// Returns a packed RGBA byte slice applying real-time color adjustments and unpacking row padding.
    pub fn prepare_with_adjustments<'a>(
        &'a mut self,
        frame: &'a VideoFrameRGBA,
        adjustments: &VideoColorAdjustments,
    ) -> &'a [u8] {
        let w = frame.width as usize;
        let h = frame.height as usize;
        let stride = frame.stride;
        let total_packed = w * h * 4;

        if adjustments.is_identity() {
            if stride == w * 4 {
                // Fast-path: zero row padding, borrow directly
                &frame.data[..total_packed]
            } else {
                // Unpack row padding into scratch buffer
                self.packed_rgba.clear();
                self.packed_rgba.reserve(total_packed);
                let src = &frame.data;
                for y in 0..h {
                    let start = y * stride;
                    let end = start + w * 4;
                    self.packed_rgba.extend_from_slice(&src[start..end]);
                }
                &self.packed_rgba
            }
        } else {
            adjustments.apply_to_rgba(&frame.data, &mut self.packed_rgba, w, h, stride);
            &self.packed_rgba
        }
    }
}

/// Optional context passed to [`VideoViewport`] when rendering the empty-state
/// interactive Welcome Hub or in-progress media loading spinner card.
#[derive(Debug, Clone, Copy, Default)]
pub struct WelcomeHubContext<'a> {
    /// Recently opened media file paths (MRU order) displayed as quick-launch entries.
    pub recent_files: &'a [PathBuf],
    /// When `Some`, displays a sleek loading spinner card for the given filename instead of the hub.
    pub loading_filename: Option<&'a str>,
}

/// Actions emitted by the video viewport widget to the parent window application.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ViewportAction {
    /// User double-clicked: toggle fullscreen.
    pub toggle_fullscreen: bool,
    /// User clicked: toggle play/pause.
    pub toggle_play_pause: bool,
    /// User clicked empty viewport or "Open Media" hub button: open media file picker.
    pub open_file: bool,
    /// User clicked "Host Watch Party" in the empty-state Welcome Hub.
    pub host_party: bool,
    /// User clicked "Join Room" in the empty-state Welcome Hub.
    pub join_party: bool,
    /// User clicked a recent file entry at the given index in the Welcome Hub.
    pub open_recent_index: Option<usize>,
    /// User middle-clicked: toggle audio mute.
    pub toggle_mute: bool,
    /// Vertical mouse scroll delta over viewport.
    pub scroll_delta: f32,
}

/// GPU-accelerated video rendering viewport managing texture allocation and presentation.
pub struct VideoViewport {
    texture: Option<TextureHandle>,
    texture_buffer: VideoTextureBuffer,
    gpu_presenter: GpuVideoPresenter,
    planar_frame: Option<Arc<VideoFramePlanar>>,
    current_pts_ms: Option<u64>,
    last_uploaded_generation: Option<u64>,
    video_width: u32,
    video_height: u32,
    pending_frame: Option<VideoFrameRGBA>,
    last_frame: Option<VideoFrameRGBA>,
    aspect_override: AspectRatioOverride,
    zoom_mode: ZoomMode,
    pan_offset: Vec2,
    last_video_rect: Option<Rect>,
    pending_click: Option<(Instant, bool)>,
    last_double_click: Option<Instant>,
    video_adjustments: VideoColorAdjustments,
    recent_upload_times: VecDeque<Instant>,
}

impl Default for VideoViewport {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoViewport {
    /// Constructs a new `VideoViewport`.
    pub fn new() -> Self {
        Self {
            texture: None,
            texture_buffer: VideoTextureBuffer::new(),
            gpu_presenter: GpuVideoPresenter::new(false),
            planar_frame: None,
            current_pts_ms: None,
            last_uploaded_generation: None,
            video_width: 0,
            video_height: 0,
            pending_frame: None,
            last_frame: None,
            aspect_override: AspectRatioOverride::Original,
            zoom_mode: ZoomMode::Fit,
            pan_offset: Vec2::ZERO,
            last_video_rect: None,
            pending_click: None,
            last_double_click: None,
            video_adjustments: VideoColorAdjustments::default(),
            recent_upload_times: VecDeque::with_capacity(64),
        }
    }

    /// Enables or disables the `wgpu` custom shader paint path for planar video frames.
    pub fn set_wgpu_enabled(&mut self, enabled: bool) {
        self.gpu_presenter.set_wgpu_available(enabled);
    }

    /// Returns `true` when GPU `wgpu` custom shader presentation is enabled.
    pub fn is_wgpu_enabled(&self) -> bool {
        self.gpu_presenter.is_wgpu_available()
    }

    /// Sets the HDR-to-SDR tone-mapping operator used for planar HDR frames.
    pub fn set_tonemap_operator(&mut self, op: ToneMapOperator) {
        self.gpu_presenter.set_tonemap_operator(op);
    }

    /// Returns the active HDR-to-SDR tone-mapping operator.
    pub fn tonemap_operator(&self) -> ToneMapOperator {
        self.gpu_presenter.tonemap_operator()
    }

    /// Uploads a planar YUV/NV12/P010LE frame for direct GPU shader rendering
    /// (with automatic CPU RGBA fallback when `wgpu` is unavailable).
    pub fn upload_planar_frame(&mut self, frame: Arc<VideoFramePlanar>) {
        if self.current_pts_ms == Some(frame.pts_ms)
            && self.last_uploaded_generation == Some(frame.generation)
            && self.planar_frame.is_some()
        {
            return;
        }
        let now = Instant::now();
        self.recent_upload_times.push_back(now);
        while let Some(&front) = self.recent_upload_times.front() {
            if now.saturating_duration_since(front) > Duration::from_secs(1)
                || self.recent_upload_times.len() > 120
            {
                self.recent_upload_times.pop_front();
            } else {
                break;
            }
        }
        self.current_pts_ms = Some(frame.pts_ms);
        self.last_uploaded_generation = Some(frame.generation);
        self.video_width = frame.width;
        self.video_height = frame.height;
        self.planar_frame = Some(frame);
        self.last_frame = None;
    }

    /// Consumes incoming video frames from an SPSC ring buffer of any capacity `N`
    /// according to `MasterClock` pacing.
    ///
    /// Filters frames against `clock.seek_generation()` so stale pre-seek frames are discarded
    /// immediately without flashing, never mutates `MasterClock` from the UI thread, and avoids
    /// busy repaint loops when paused or waiting for frames.
    pub fn update_playback<const N: usize>(
        &mut self,
        ctx: &Context,
        video_ring: &SpscRingBuffer<VideoFrameRGBA, N>,
        clock: &MasterClock,
        now: Instant,
    ) {
        self.update_playback_source(ctx, video_ring, clock, now);
    }

    /// Consumes incoming video frames from any [`VideoFrameSource`] according to `MasterClock` pacing.
    pub fn update_playback_source(
        &mut self,
        ctx: &Context,
        video_ring: &dyn VideoFrameSource,
        clock: &MasterClock,
        now: Instant,
    ) {
        let current_gen = clock.seek_generation();

        if self
            .pending_frame
            .as_ref()
            .is_some_and(|f| f.generation != current_gen)
        {
            self.pending_frame = None;
        }

        if !clock.is_playing() {
            if self.last_uploaded_generation != Some(current_gen) || self.texture.is_none() {
                let next_frame = if let Some(pending) = self.pending_frame.take() {
                    Some(pending)
                } else {
                    let mut found = None;
                    while let Some(candidate) = video_ring.try_pop() {
                        if candidate.generation == current_gen {
                            found = Some(candidate);
                            break;
                        }
                    }
                    found
                };
                if let Some(frame) = next_frame {
                    self.upload_frame(ctx, frame);
                    ctx.request_repaint();
                }
            }
            return;
        }

        loop {
            if self.pending_frame.is_none() {
                self.pending_frame = video_ring.try_pop();
            }

            let frame = match self.pending_frame.take() {
                Some(f) => f,
                None => {
                    let delay = if self.video_width > 0 {
                        Duration::from_millis(16)
                    } else {
                        Duration::from_millis(100)
                    };
                    ctx.request_repaint_after(delay);
                    break;
                }
            };

            if frame.generation != current_gen {
                continue;
            }

            // First frame presentation: upload and present immediately without racing MasterClock.
            if self.texture.is_none() {
                self.upload_frame(ctx, frame);
                ctx.request_repaint();
                break;
            }

            let action = clock.evaluate_presentation_timing(frame.pts_ms, now);
            match action {
                PresentationAction::Wait(duration) => {
                    if duration > Duration::from_millis(1500) {
                        // Frame timestamp is abnormally far in the future (e.g. stale frame from prior seek or discontinuity).
                        // Discard it so the viewport does not freeze.
                        continue;
                    }
                    self.pending_frame = Some(frame);
                    ctx.request_repaint_after(
                        duration.clamp(Duration::from_millis(1), Duration::from_millis(40)),
                    );
                    break;
                }
                PresentationAction::PresentNow | PresentationAction::PresentNowLate => {
                    self.upload_frame(ctx, frame);
                    ctx.request_repaint();
                    break;
                }
                PresentationAction::DropLateFrame => {
                    continue;
                }
            }
        }
    }

    /// Discards any pending video frame waiting for presentation.
    pub fn clear_pending(&mut self) {
        self.pending_frame = None;
        self.current_pts_ms = None;
        self.last_uploaded_generation = None;
    }

    /// Resets the viewport state and texture handle for a newly opened media stream.
    pub fn reset(&mut self) {
        self.texture = None;
        self.gpu_presenter.reset();
        self.planar_frame = None;
        self.pending_frame = None;
        self.last_frame = None;
        self.current_pts_ms = None;
        self.last_uploaded_generation = None;
        self.video_width = 0;
        self.video_height = 0;
        self.zoom_mode = ZoomMode::Fit;
        self.pan_offset = Vec2::ZERO;
        self.last_video_rect = None;
        self.pending_click = None;
        self.last_double_click = None;
        self.recent_upload_times.clear();
    }

    /// Returns `true` when at least one video frame texture or planar GPU frame has been uploaded for the current stream.
    pub fn has_texture(&self) -> bool {
        self.texture.is_some() || self.planar_frame.is_some()
    }

    /// Returns the live measured presentation frame rate (FPS) over the trailing 1-second window.
    pub fn measured_fps(&self, now: Instant) -> f32 {
        let count = self
            .recent_upload_times
            .iter()
            .filter(|&&t| now.saturating_duration_since(t) <= Duration::from_secs(1))
            .count();
        count as f32
    }

    /// Uploads an owned frame's RGBA data to the `egui::TextureHandle` with zero heap clones.
    pub fn upload_frame(&mut self, ctx: &Context, frame: VideoFrameRGBA) {
        if self.current_pts_ms == Some(frame.pts_ms)
            && self.last_uploaded_generation == Some(frame.generation)
            && self.texture.is_some()
        {
            return;
        }

        let w = frame.width as usize;
        let h = frame.height as usize;
        let bytes = self
            .texture_buffer
            .prepare_with_adjustments(&frame, &self.video_adjustments);
        let color_image = egui::ColorImage::from_rgba_unmultiplied([w, h], bytes);

        if let Some(ref mut handle) = self.texture {
            if handle.size() == [w, h] {
                handle.set(color_image, TextureOptions::LINEAR);
            } else {
                *handle = ctx.load_texture("video_surface", color_image, TextureOptions::LINEAR);
            }
        } else {
            self.texture = Some(ctx.load_texture("video_surface", color_image, TextureOptions::LINEAR));
        }

        let now = Instant::now();
        self.recent_upload_times.push_back(now);
        while let Some(&front) = self.recent_upload_times.front() {
            if now.saturating_duration_since(front) > Duration::from_secs(1)
                || self.recent_upload_times.len() > 120
            {
                self.recent_upload_times.pop_front();
            } else {
                break;
            }
        }

        self.current_pts_ms = Some(frame.pts_ms);
        self.last_uploaded_generation = Some(frame.generation);
        self.video_width = frame.width;
        self.video_height = frame.height;
        self.planar_frame = None;
        self.last_frame = Some(frame);
    }

    /// Uploads frame RGBA data to the `egui::TextureHandle`.
    pub fn upload_texture(&mut self, ctx: &Context, frame: &VideoFrameRGBA) {
        if self.current_pts_ms == Some(frame.pts_ms)
            && self.last_uploaded_generation == Some(frame.generation)
            && self.texture.is_some()
        {
            return;
        }
        self.upload_frame(ctx, frame.clone());
    }

    /// Sets video color adjustments and immediately refreshes the current frame texture.
    pub fn set_video_adjustments(&mut self, ctx: &Context, adjustments: VideoColorAdjustments) {
        self.video_adjustments = adjustments;
        if let Some(frame) = self.last_frame.take() {
            self.current_pts_ms = None;
            self.last_uploaded_generation = None;
            self.upload_frame(ctx, frame);
            ctx.request_repaint();
        }
    }

    /// Returns the currently active video color adjustments.
    pub fn video_adjustments(&self) -> VideoColorAdjustments {
        self.video_adjustments
    }

    /// Returns a copy of the most recently presented video frame for lossless screenshot saving.
    pub fn capture_frame(&self) -> Option<VideoFrameRGBA> {
        if let Some(ref frame) = self.last_frame {
            return Some(frame.clone());
        }
        self.planar_frame.as_ref().map(|planar| {
            convert_planar_frame_cpu(
                planar,
                &self.video_adjustments,
                self.gpu_presenter.tonemap_operator(),
            )
        })
    }

    /// Returns the currently active video dimensions `(width, height)`.
    pub fn video_dimensions(&self) -> (u32, u32) {
        (self.video_width, self.video_height)
    }

    /// Returns the currently active aspect ratio override.
    pub fn aspect_override(&self) -> AspectRatioOverride {
        self.aspect_override
    }

    /// Sets the active aspect ratio override.
    pub fn set_aspect_override(&mut self, aspect_override: AspectRatioOverride) {
        self.aspect_override = aspect_override;
    }

    /// Cycles sequentially to the next aspect ratio preset and returns the new preset.
    pub fn cycle_aspect_override(&mut self) -> AspectRatioOverride {
        self.aspect_override = self.aspect_override.cycle_next();
        self.aspect_override
    }

    /// Returns the currently active zoom mode.
    pub fn zoom_mode(&self) -> ZoomMode {
        self.zoom_mode
    }

    /// Sets the active zoom mode.
    pub fn set_zoom_mode(&mut self, zoom_mode: ZoomMode) {
        self.zoom_mode = zoom_mode;
        if zoom_mode == ZoomMode::Fit {
            self.pan_offset = Vec2::ZERO;
        }
    }

    /// Cycles sequentially to the next zoom mode preset and returns the new mode.
    pub fn cycle_zoom_mode(&mut self) -> ZoomMode {
        self.zoom_mode = self.zoom_mode.cycle_next();
        if self.zoom_mode == ZoomMode::Fit {
            self.pan_offset = Vec2::ZERO;
        }
        self.zoom_mode
    }

    /// Resets video frame pan offset to zero.
    pub fn reset_pan(&mut self) {
        self.pan_offset = Vec2::ZERO;
    }

    /// Sets active video dimensions `(width, height)`.
    pub fn set_video_dimensions(&mut self, width: u32, height: u32) {
        self.video_width = width;
        self.video_height = height;
    }

    /// Sets current video frame pan offset.
    pub fn set_pan_offset(&mut self, offset: Vec2) {
        self.pan_offset = offset;
    }

    /// Returns current video frame pan offset.
    pub fn pan_offset(&self) -> Vec2 {
        self.pan_offset
    }

    /// Returns the active video frame rectangle computed during the last frame presentation, if any.
    pub fn last_video_rect(&self) -> Option<Rect> {
        self.last_video_rect
    }

    /// Computes the active video rectangle for a given available bounding rectangle and current video dimensions.
    pub fn compute_video_rect(&self, available_rect: Rect) -> Option<Rect> {
        if self.video_width == 0 || self.video_height == 0 {
            return None;
        }
        let geom = ViewportGeometry::compute_with_aspect_and_zoom(
            available_rect.width(),
            available_rect.height(),
            self.video_width,
            self.video_height,
            self.aspect_override,
            self.zoom_mode,
        );
        if geom.mode == ViewportDisplayMode::Empty {
            None
        } else {
            let max_pan_x = ((geom.render_width - available_rect.width()) / 2.0).max(0.0);
            let max_pan_y = ((geom.render_height - available_rect.height()) / 2.0).max(0.0);
            let pan = if self.zoom_mode == ZoomMode::Fit {
                Vec2::ZERO
            } else {
                egui::vec2(
                    self.pan_offset.x.clamp(-max_pan_x, max_pan_x),
                    self.pan_offset.y.clamp(-max_pan_y, max_pan_y),
                )
            };
            Some(Rect::from_min_size(
                available_rect.min + egui::vec2(geom.offset_x + pan.x, geom.offset_y + pan.y),
                Vec2::new(geom.render_width, geom.render_height),
            ))
        }
    }

    /// Renders a transient centered/third-aligned [`TransportGlyph`] indicator over `viewport_rect`.
    ///
    /// Uses the 600ms exponential opacity fade (`0.8 * e^(-5t)`) with a subtle scale-up (`0.9 -> 1.15`),
    /// clipped strictly to `viewport_rect` so it never bleeds across panel borders.
    pub fn render_transport_glyph(
        ui: &Ui,
        viewport_rect: Rect,
        glyph: TransportGlyph,
        current_time_secs: f64,
    ) {
        Self::render_transport_glyph_with_caption(ui, viewport_rect, glyph, current_time_secs, None);
    }

    /// Renders a transient [`TransportGlyph`] indicator with an optional short caption
    /// (e.g. `"85%"`, `"1.25x"`, `"+1f"`) clipped strictly to `viewport_rect`.
    pub fn render_transport_glyph_with_caption(
        ui: &Ui,
        viewport_rect: Rect,
        glyph: TransportGlyph,
        current_time_secs: f64,
        caption: Option<&str>,
    ) {
        if viewport_rect.width() < 24.0 || viewport_rect.height() < 24.0 {
            return;
        }
        let alpha = glyph.opacity(current_time_secs);
        if alpha <= 0.001 {
            return;
        }
        let scale = glyph.scale(current_time_secs);
        let symbol = glyph.kind.symbol();
        let center = if glyph.kind.is_left_aligned() {
            egui::pos2(
                viewport_rect.left() + viewport_rect.width() * 0.28,
                viewport_rect.center().y,
            )
        } else if glyph.kind.is_right_aligned() {
            egui::pos2(
                viewport_rect.left() + viewport_rect.width() * 0.72,
                viewport_rect.center().y,
            )
        } else {
            viewport_rect.center()
        };

        let max_radius = (viewport_rect.width().min(viewport_rect.height()) * 0.22).max(12.0);
        let radius = (34.0 * scale).min(max_radius);
        let bg_alpha = (alpha * 195.0).round().clamp(0.0, 255.0) as u8;
        let fg_alpha = ((alpha / 0.8) * 255.0).round().clamp(0.0, 255.0) as u8;

        let painter = ui.painter().with_clip_rect(viewport_rect);
        painter.circle_filled(
            center,
            radius,
            Color32::from_rgba_unmultiplied(15, 23, 42, bg_alpha),
        );
        painter.circle_stroke(
            center,
            radius,
            Stroke::new(1.5, Color32::from_rgba_unmultiplied(56, 189, 248, bg_alpha)),
        );
        let symbol_pos = if caption.is_some() {
            egui::pos2(center.x, center.y - radius * 0.14)
        } else {
            center
        };
        painter.text(
            symbol_pos,
            Align2::CENTER_CENTER,
            symbol,
            FontId::proportional((radius * 0.85).clamp(12.0, 34.0)),
            Color32::from_rgba_unmultiplied(248, 250, 252, fg_alpha),
        );
        if let Some(text) = caption {
            painter.text(
                egui::pos2(center.x, center.y + radius * 0.45),
                Align2::CENTER_CENTER,
                text,
                FontId::monospace((radius * 0.34).clamp(10.0, 14.0)),
                Color32::from_rgba_unmultiplied(226, 232, 240, fg_alpha),
            );
        }
    }

    /// Renders the video viewport widget into egui with automatic pillarbox/letterbox fill.
    pub fn show(&mut self, ui: &mut Ui) -> ViewportAction {
        self.show_with_hub_and_context_menu(ui, WelcomeHubContext::default(), |_| {})
    }

    /// Renders the video viewport widget into egui with an optional right-click context menu.
    pub fn show_with_context_menu<F: FnOnce(&mut Ui)>(
        &mut self,
        ui: &mut Ui,
        context_menu: F,
    ) -> ViewportAction {
        self.show_with_hub_and_context_menu(ui, WelcomeHubContext::default(), context_menu)
    }

    /// Renders the video viewport widget with the interactive Welcome Hub / loading spinner
    /// when no video frame is active, and an optional right-click context menu.
    pub fn show_with_hub_and_context_menu<F: FnOnce(&mut Ui)>(
        &mut self,
        ui: &mut Ui,
        hub: WelcomeHubContext<'_>,
        context_menu: F,
    ) -> ViewportAction {
        let mut action = ViewportAction::default();
        let available_rect = ui.available_rect_before_wrap();
        let available_w = available_rect.width().max(0.0);
        let available_h = available_rect.height().max(0.0);

        // 1. Allocate full interactive space (drag only active when zoomed so clicks in Fit mode aren't swallowed)
        let sense = if self.zoom_mode == ZoomMode::Fit {
            egui::Sense::click()
        } else {
            egui::Sense::click_and_drag()
        };
        let (rect, response) = ui.allocate_exact_size(Vec2::new(available_w, available_h), sense);

        // Context menu on right click
        response.context_menu(context_menu);

        // 2. Black background fill (letterbox/pillarbox margins)
        ui.painter().rect_filled(rect, 0.0, Color32::BLACK);

        // 3. Aspect ratio and zoom calculation
        let geom = ViewportGeometry::compute_with_aspect_and_zoom(
            available_w,
            available_h,
            self.video_width,
            self.video_height,
            self.aspect_override,
            self.zoom_mode,
        );

        let max_pan_x = ((geom.render_width - available_w) / 2.0).max(0.0);
        let max_pan_y = ((geom.render_height - available_h) / 2.0).max(0.0);

        if self.zoom_mode == ZoomMode::Fit {
            self.pan_offset = Vec2::ZERO;
        } else {
            if response.dragged() {
                self.pan_offset += response.drag_delta();
                self.pending_click = None;
            }
            self.pan_offset.x = self.pan_offset.x.clamp(-max_pan_x, max_pan_x);
            self.pan_offset.y = self.pan_offset.y.clamp(-max_pan_y, max_pan_y);
        }

        let video_rect = if geom.mode != ViewportDisplayMode::Empty {
            let pan = if self.zoom_mode == ZoomMode::Fit { Vec2::ZERO } else { self.pan_offset };
            let video_min = rect.min + egui::vec2(geom.offset_x + pan.x, geom.offset_y + pan.y);
            Some(Rect::from_min_size(
                video_min,
                Vec2::new(geom.render_width, geom.render_height),
            ))
        } else {
            None
        };
        self.last_video_rect = video_rect;

        // 4. Render video frame (planar GPU shader or RGBA texture) if available, else loading card or interactive Welcome Hub
        let mut hub_button_clicked = false;
        let has_frame = self.planar_frame.is_some() || self.texture.is_some();
        if has_frame {
            if let Some(v_rect) = video_rect {
                if let Some(ref planar) = self.planar_frame {
                    self.gpu_presenter
                        .paint_planar(ui, rect, v_rect, planar, self.video_adjustments);
                } else if let Some(ref texture) = self.texture {
                    let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
                    ui.painter()
                        .with_clip_rect(rect)
                        .image(texture.id(), v_rect, uv, Color32::WHITE);
                }
            }
            // Grab / Grabbing cursor cue when zoomed and panning
            if self.zoom_mode != ZoomMode::Fit {
                if response.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                } else if response.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                }
            }
        } else if available_w >= 48.0 && available_h >= 48.0 {
            if let Some(loading_name) = hub.loading_filename {
                self.render_loading_card(ui, rect, loading_name);
            } else {
                hub_button_clicked = self.render_welcome_hub(ui, rect, hub.recent_files, &mut action);
            }
        }

        // 5. Handle mouse click and scroll events
        if response.hovered() {
            action.scroll_delta = ui.input(|i| i.smooth_scroll_delta.y);
            if response.clicked_by(egui::PointerButton::Middle) {
                action.toggle_mute = true;
            }
            if !has_frame && hub.loading_filename.is_none() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
        }

        let is_empty = !has_frame;
        if !hub_button_clicked {
            if response.double_clicked() {
                // Double-click toggles fullscreen: cancel any pending single-click
                self.pending_click = None;
                self.last_double_click = Some(Instant::now());
                action.toggle_fullscreen = true;
            } else if response.clicked() {
                let is_trailing_click = self
                    .last_double_click
                    .map(|t| t.elapsed() < Duration::from_millis(300))
                    .unwrap_or(false);
                if !is_trailing_click {
                    if is_empty {
                        // Instant (0ms) click-to-open when viewport is empty and idle
                        if hub.loading_filename.is_none() {
                            action.open_file = true;
                        }
                    } else {
                        // Video single-click: stage for delayed dispatch to avoid spurious toggle on double-click
                        self.pending_click = Some((Instant::now(), false));
                        ui.ctx().request_repaint_after(Duration::from_millis(260));
                    }
                }
            }
        }

        if let Some((click_time, empty)) = self.pending_click {
            if Instant::now().duration_since(click_time) >= Duration::from_millis(250) {
                self.pending_click = None;
                if empty {
                    action.open_file = true;
                } else {
                    action.toggle_play_pause = true;
                }
            }
        }

        action
    }

    /// Renders a centered spinner card while a newly opened media file is initializing.
    fn render_loading_card(&self, ui: &mut Ui, viewport_rect: Rect, filename: &str) {
        let pad = 12.0;
        let max_w = (viewport_rect.width() - pad * 2.0).clamp(40.0, 420.0);
        let max_h = (viewport_rect.height() - pad * 2.0).clamp(40.0, 110.0);
        let card_rect = Rect::from_center_size(viewport_rect.center(), Vec2::new(max_w, max_h))
            .intersect(viewport_rect);

        ui.scope_builder(egui::UiBuilder::new().max_rect(card_rect), |ui| {
            ui.shrink_clip_rect(viewport_rect);
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(15, 23, 42, 235))
                .stroke(Stroke::new(1.0, Color32::from_rgb(56, 189, 248)))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(egui::Margin::symmetric(16, 14))
                .show(ui, |ui| {
                    ui.set_max_width((card_rect.width() - 32.0).max(20.0));
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Loading {}...", filename))
                                    .strong()
                                    .color(Color32::from_rgb(226, 232, 240)),
                            )
                            .truncate(),
                        );
                    });
                });
        });
    }

    /// Renders the responsive empty-state Interactive Welcome Hub clipped cleanly inside `viewport_rect`.
    ///
    /// Returns `true` if the user clicked an interactive button inside the hub.
    fn render_welcome_hub(
        &self,
        ui: &mut Ui,
        viewport_rect: Rect,
        recent_files: &[PathBuf],
        action: &mut ViewportAction,
    ) -> bool {
        let mut interacted = false;
        let pad = if viewport_rect.width() < 400.0 || viewport_rect.height() < 260.0 {
            8.0
        } else {
            16.0
        };
        let avail_w = (viewport_rect.width() - pad * 2.0).max(40.0);
        let avail_h = (viewport_rect.height() - pad * 2.0).max(40.0);

        let compact = avail_w < 380.0 || avail_h < 220.0;
        let ultra_compact = avail_h < 150.0;

        let card_w = avail_w.min(480.0);
        let desired_h = if ultra_compact {
            avail_h
        } else if compact {
            avail_h.min(220.0)
        } else if recent_files.is_empty() {
            avail_h.min(210.0)
        } else {
            avail_h.min(340.0)
        };
        let card_rect = Rect::from_center_size(viewport_rect.center(), Vec2::new(card_w, desired_h))
            .intersect(viewport_rect);

        // Paint sleek card frame clipped strictly to viewport_rect
        let painter = ui.painter().with_clip_rect(viewport_rect);
        painter.rect_filled(
            card_rect,
            CornerRadius::same(12),
            Color32::from_rgba_unmultiplied(15, 23, 42, 232),
        );
        painter.rect_stroke(
            card_rect,
            CornerRadius::same(12),
            Stroke::new(1.0, Color32::from_rgb(51, 65, 85)),
            StrokeKind::Inside,
        );

        let inner_margin = if compact { 10.0 } else { 18.0 };
        let inner_rect = card_rect.shrink(inner_margin);
        if inner_rect.width() < 24.0 || inner_rect.height() < 24.0 {
            return false;
        }

        ui.scope_builder(egui::UiBuilder::new().max_rect(inner_rect), |ui| {
            ui.shrink_clip_rect(inner_rect.intersect(viewport_rect));
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);

            // Header
            let title_size = if ultra_compact {
                14.0
            } else if compact {
                16.0
            } else {
                22.0
            };
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("🎬 Syncverse")
                        .size(title_size)
                        .strong()
                        .color(Color32::from_rgb(241, 245, 249)),
                );
                if !compact {
                    ui.label(
                        RichText::new("Standalone Media Player & Watch Party")
                            .small()
                            .color(Color32::from_rgb(148, 163, 184)),
                    );
                }
            });

            ui.add_space(if compact { 6.0 } else { 12.0 });

            // Primary Action Buttons
            ui.horizontal_wrapped(|ui| {
                let open_btn = egui::Button::new(
                    RichText::new("📂 Open Media")
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(14, 165, 233));
                if ui
                    .add(open_btn)
                    .on_hover_text("Open a local video or audio file (Ctrl+O)")
                    .clicked()
                {
                    action.open_file = true;
                    interacted = true;
                }

                let host_btn = egui::Button::new(
                    RichText::new("🌐 Host Watch Party")
                        .strong()
                        .color(Color32::from_rgb(74, 222, 128)),
                );
                if ui
                    .add(host_btn)
                    .on_hover_text("Host a synchronized watch-party room")
                    .clicked()
                {
                    action.host_party = true;
                    interacted = true;
                }

                let join_btn = egui::Button::new(
                    RichText::new("🔗 Join Room")
                        .strong()
                        .color(Color32::from_rgb(96, 165, 250)),
                );
                if ui
                    .add(join_btn)
                    .on_hover_text("Join a friend's watch-party room")
                    .clicked()
                {
                    action.join_party = true;
                    interacted = true;
                }
            });

            // Clickable Recent Files (when space permits)
            if !recent_files.is_empty() && !ultra_compact && ui.available_height() >= 48.0 {
                ui.add_space(if compact { 4.0 } else { 10.0 });
                ui.separator();
                ui.label(
                    RichText::new("Recent Files")
                        .small()
                        .strong()
                        .color(Color32::from_rgb(148, 163, 184)),
                );
                let max_items = if compact { 2 } else { 4 };
                for (idx, path) in recent_files.iter().take(max_items).enumerate() {
                    if ui.available_height() < 22.0 {
                        break;
                    }
                    let name = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("Media File");
                    let btn = ui.add(
                        egui::Button::new(
                            RichText::new(format!("📄 {}", name))
                                .small()
                                .color(Color32::from_rgb(203, 213, 225)),
                        )
                        .truncate()
                        .frame(false),
                    );
                    if btn.on_hover_text(path.to_string_lossy()).clicked() {
                        action.open_recent_index = Some(idx);
                        interacted = true;
                    }
                }
            }

            // Footer Hint
            if !ultra_compact && ui.available_height() >= 20.0 {
                ui.add_space(if compact { 4.0 } else { 8.0 });
                ui.label(
                    RichText::new(
                        "F1 shortcuts · Drop media/folders/subtitles · Shift+Drop to queue",
                    )
                    .small()
                    .color(Color32::from_rgb(100, 116, 139)),
                );
            }
        });

        interacted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_viewport_geometry_exact() {
        let geom = ViewportGeometry::compute(1280.0, 720.0, 1920.0, 1080.0);
        assert_eq!(geom.mode, ViewportDisplayMode::Exact);
        assert_eq!(geom.render_width, 1280.0);
        assert_eq!(geom.render_height, 720.0);
        assert_eq!(geom.offset_x, 0.0);
        assert_eq!(geom.offset_y, 0.0);
    }

    #[test]
    fn test_viewport_geometry_letterbox() {
        let geom = ViewportGeometry::compute(1280.0, 960.0, 1920.0, 1080.0);
        assert_eq!(geom.mode, ViewportDisplayMode::Letterbox);
        assert_eq!(geom.render_width, 1280.0);
        assert_eq!(geom.render_height, 720.0);
        assert_eq!(geom.offset_x, 0.0);
        assert_eq!(geom.offset_y, 120.0);
    }

    #[test]
    fn test_viewport_geometry_pillarbox() {
        let geom = ViewportGeometry::compute(1920.0, 1080.0, 1440.0, 1080.0);
        assert_eq!(geom.mode, ViewportDisplayMode::Pillarbox);
        assert_eq!(geom.render_width, 1440.0);
        assert_eq!(geom.render_height, 1080.0);
        assert_eq!(geom.offset_x, 240.0);
        assert_eq!(geom.offset_y, 0.0);
    }

    #[test]
    fn test_viewport_geometry_empty() {
        let geom = ViewportGeometry::compute(0.0, 720.0, 1920.0, 1080.0);
        assert_eq!(geom.mode, ViewportDisplayMode::Empty);
        assert_eq!(geom.render_width, 0.0);
        assert_eq!(geom.render_height, 0.0);
    }

    #[test]
    fn test_compute_with_aspect_all_presets() {
        // 1. Original (16:9 in 1280x960 4:3 viewport -> Letterbox)
        let geom_orig = ViewportGeometry::compute_with_aspect(
            1280.0,
            960.0,
            1920u32,
            1080u32,
            AspectRatioOverride::Original,
        );
        assert_eq!(geom_orig.mode, ViewportDisplayMode::Letterbox);
        assert_eq!(geom_orig.render_width, 1280.0);
        assert_eq!(geom_orig.render_height, 720.0);
        assert_eq!(geom_orig.offset_x, 0.0);
        assert_eq!(geom_orig.offset_y, 120.0);

        // 2. Force 16:9 on 4:3 natural video (1440x1080) in 1920x1080 viewport -> Exact 16:9
        let geom_16_9 = ViewportGeometry::compute_with_aspect(
            1920.0,
            1080.0,
            1440u32,
            1080u32,
            AspectRatioOverride::Ratio16_9,
        );
        assert_eq!(geom_16_9.mode, ViewportDisplayMode::Exact);
        assert_eq!(geom_16_9.render_width, 1920.0);
        assert_eq!(geom_16_9.render_height, 1080.0);
        assert_eq!(geom_16_9.offset_x, 0.0);
        assert_eq!(geom_16_9.offset_y, 0.0);

        // 3. Force 4:3 on 16:9 natural video (1920x1080) in 1920x1080 viewport -> Pillarbox
        let geom_4_3 = ViewportGeometry::compute_with_aspect(
            1920.0,
            1080.0,
            1920u32,
            1080u32,
            AspectRatioOverride::Ratio4_3,
        );
        assert_eq!(geom_4_3.mode, ViewportDisplayMode::Pillarbox);
        assert_eq!(geom_4_3.render_width, 1440.0);
        assert_eq!(geom_4_3.render_height, 1080.0);
        assert_eq!(geom_4_3.offset_x, 240.0);
        assert_eq!(geom_4_3.offset_y, 0.0);

        // 4. Force 21:9 on 16:9 natural video (1920x1080) in 1920x1080 viewport -> Letterbox
        let geom_21_9 = ViewportGeometry::compute_with_aspect(
            1920.0,
            1080.0,
            1920u32,
            1080u32,
            AspectRatioOverride::Ratio21_9,
        );
        assert_eq!(geom_21_9.mode, ViewportDisplayMode::Letterbox);
        assert_eq!(geom_21_9.render_width, 1920.0);
        let expected_h = 1920.0 / (21.0 / 9.0);
        assert!((geom_21_9.render_height - expected_h).abs() < 1e-4);
        assert_eq!(geom_21_9.offset_x, 0.0);
        let expected_oy = (1080.0 - expected_h) / 2.0;
        assert!((geom_21_9.offset_y - expected_oy).abs() < 1e-4);

        // 5. Force 1:1 square on 16:9 video in 1920x1080 viewport -> Pillarbox
        let geom_1_1 = ViewportGeometry::compute_with_aspect(
            1920.0,
            1080.0,
            1920u32,
            1080u32,
            AspectRatioOverride::Ratio1_1,
        );
        assert_eq!(geom_1_1.mode, ViewportDisplayMode::Pillarbox);
        assert_eq!(geom_1_1.render_width, 1080.0);
        assert_eq!(geom_1_1.render_height, 1080.0);
        assert_eq!(geom_1_1.offset_x, 420.0);
        assert_eq!(geom_1_1.offset_y, 0.0);

        // 6. FillStretch mode -> Exact full viewport fill without black bars
        let geom_stretch = ViewportGeometry::compute_with_aspect(
            1920.0,
            1200.0,
            1920u32,
            1080u32,
            AspectRatioOverride::FillStretch,
        );
        assert_eq!(geom_stretch.mode, ViewportDisplayMode::Exact);
        assert_eq!(geom_stretch.render_width, 1920.0);
        assert_eq!(geom_stretch.render_height, 1200.0);
        assert_eq!(geom_stretch.offset_x, 0.0);
        assert_eq!(geom_stretch.offset_y, 0.0);
    }

    #[test]
    fn test_compute_with_aspect_concrete_helpers() {
        let geom_f32 = ViewportGeometry::compute_with_aspect_f32(
            1920.0,
            1080.0,
            1440.0,
            1080.0,
            AspectRatioOverride::Ratio4_3,
        );
        let geom_u32 = ViewportGeometry::compute_with_aspect_u32(
            1920.0,
            1080.0,
            1440,
            1080,
            AspectRatioOverride::Ratio4_3,
        );
        assert_eq!(geom_f32, geom_u32);
        assert_eq!(geom_f32.mode, ViewportDisplayMode::Pillarbox);
        assert_eq!(geom_f32.render_width, 1440.0);
    }

    #[test]
    fn test_video_viewport_aspect_ratio_state_and_cycling() {
        let mut viewport = VideoViewport::new();
        assert_eq!(viewport.aspect_override(), AspectRatioOverride::Original);

        viewport.set_aspect_override(AspectRatioOverride::Ratio16_9);
        assert_eq!(viewport.aspect_override(), AspectRatioOverride::Ratio16_9);

        let cycled = viewport.cycle_aspect_override();
        assert_eq!(cycled, AspectRatioOverride::Ratio4_3);
        assert_eq!(viewport.aspect_override(), AspectRatioOverride::Ratio4_3);
    }

    #[test]
    fn test_video_viewport_reset_clears_all_pending_and_clicks() {
        let mut viewport = VideoViewport::new();
        viewport.pending_click = Some((Instant::now(), true));
        viewport.last_double_click = Some(Instant::now());
        viewport.video_width = 1920;
        viewport.video_height = 1080;

        viewport.reset();
        assert!(viewport.pending_click.is_none());
        assert!(viewport.last_double_click.is_none());
        assert_eq!(viewport.video_width, 0);
        assert_eq!(viewport.video_height, 0);
    }

    #[test]
    fn test_viewport_action_defaults() {
        let action = ViewportAction::default();
        assert!(!action.toggle_fullscreen);
        assert!(!action.toggle_play_pause);
        assert!(!action.open_file);
        assert_eq!(action.scroll_delta, 0.0);
    }

    #[test]
    fn test_video_viewport_zoom_mode_and_geometry() {
        let mut viewport = VideoViewport::new();
        assert_eq!(viewport.zoom_mode(), ZoomMode::Fit);
        viewport.set_zoom_mode(ZoomMode::Quarter);
        assert_eq!(viewport.zoom_mode(), ZoomMode::Quarter);

        let cycled = viewport.cycle_zoom_mode();
        assert_eq!(cycled, ZoomMode::Half);
        assert_eq!(viewport.zoom_mode(), ZoomMode::Half);

        // Test zoom geometry calculation at 50% scale
        let geom = ViewportGeometry::compute_with_aspect_and_zoom(
            1920.0,
            1080.0,
            1920u32,
            1080u32,
            AspectRatioOverride::Original,
            ZoomMode::Half,
        );
        assert_eq!(geom.render_width, 960.0);
        assert_eq!(geom.render_height, 540.0);
        assert_eq!(geom.offset_x, 480.0);
        assert_eq!(geom.offset_y, 270.0);
    }

    #[test]
    fn test_video_viewport_pan_offset_and_clamping() {
        let mut viewport = VideoViewport::new();
        viewport.video_width = 1920;
        viewport.video_height = 1080;
        viewport.set_zoom_mode(ZoomMode::Double); // 200% zoom -> 3840 x 2160 in 1920x1080 viewport
        assert_eq!(viewport.pan_offset(), Vec2::ZERO);

        let available = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1920.0, 1080.0));
        let base_rect = viewport.compute_video_rect(available).expect("must compute rect");
        // Center offset: (1920 - 3840)/2 = -960, (1080 - 2160)/2 = -540
        assert_eq!(base_rect.min, egui::pos2(-960.0, -540.0));

        // When pan offset is within bounds (e.g. +200, +100)
        viewport.pan_offset = Vec2::new(200.0, 100.0);
        let panned_rect = viewport.compute_video_rect(available).expect("must compute rect");
        assert_eq!(panned_rect.min, egui::pos2(-760.0, -440.0));

        // When pan offset exceeds maximum bounds (e.g. +5000, -5000), it is clamped to +/-960 and +/-540
        viewport.pan_offset = Vec2::new(5000.0, -5000.0);
        let clamped_rect = viewport.compute_video_rect(available).expect("must compute rect");
        assert_eq!(clamped_rect.min, egui::pos2(0.0, -1080.0));

        // Returning to Fit resets pan to zero
        viewport.set_zoom_mode(ZoomMode::Fit);
        assert_eq!(viewport.pan_offset(), Vec2::ZERO);
        let fit_rect = viewport.compute_video_rect(available).expect("must compute rect");
        assert_eq!(fit_rect.min, egui::pos2(0.0, 0.0));
    }
}

