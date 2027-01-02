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
use syncverse_codecs::{
    SpectrumSnapshot, VideoColorimetry, VideoFramePlanar, VideoFrameRGBA, SPECTRUM_BAR_COUNT,
};
use crate::gui::aspect_ratio::{AspectRatioOverride, IntoDimension, ZoomMode};
use crate::gui::cube_lut::CubeLut3D;
use crate::gui::gpu_video::{
    normalize_rotation_degrees, paint_transformed_texture, GpuVideoPresenter, ToneMapOperator,
};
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

/// Type-erased consumer interface for SPSC planar YUV/NV12/P010LE frame ring buffers of any capacity `N`.
pub trait PlanarVideoFrameSource: Send + Sync {
    /// Pops the next decoded planar frame without blocking, if available.
    fn try_pop(&self) -> Option<VideoFramePlanar>;
    /// Returns the number of queued planar frames currently buffered in the ring.
    fn len(&self) -> usize;
    /// Returns the fixed capacity of the ring buffer.
    fn capacity(&self) -> usize;
    /// Returns `true` if the ring buffer is currently empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<const N: usize> PlanarVideoFrameSource for SpscRingBuffer<VideoFramePlanar, N> {
    #[inline]
    fn try_pop(&self) -> Option<VideoFramePlanar> {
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

/// Polymorphic video frame ring source supporting either packed RGBA or GPU-native planar YUV/NV12/P010LE rings.
#[derive(Clone)]
pub enum VideoRingSource {
    /// Legacy packed RGBA8888 frame ring buffer.
    Rgba(Arc<dyn VideoFrameSource>),
    /// Zero-copy planar YUV420p / NV12 / P010LE GPU frame ring buffer.
    Planar(Arc<dyn PlanarVideoFrameSource>),
}

impl VideoRingSource {
    /// Wraps a typed packed-RGBA SPSC ring buffer.
    pub fn from_rgba<const N: usize>(ring: Arc<SpscRingBuffer<VideoFrameRGBA, N>>) -> Self {
        Self::Rgba(ring)
    }

    /// Wraps a typed planar YUV/NV12/P010LE SPSC ring buffer.
    pub fn from_planar<const N: usize>(ring: Arc<SpscRingBuffer<VideoFramePlanar, N>>) -> Self {
        Self::Planar(ring)
    }

    /// Returns the number of frames currently queued in the underlying ring buffer.
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::Rgba(r) => r.len(),
            Self::Planar(r) => r.len(),
        }
    }

    /// Returns the fixed capacity of the underlying ring buffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        match self {
            Self::Rgba(r) => r.capacity(),
            Self::Planar(r) => r.capacity(),
        }
    }

    /// Returns `true` if the underlying ring buffer currently holds zero frames.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns `true` when this source delivers planar GPU frames.
    #[inline]
    pub fn is_planar(&self) -> bool {
        matches!(self, Self::Planar(_))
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

    /// Returns the most recently unpacked tightly-packed RGBA scratch buffer, if populated.
    #[inline]
    pub fn packed_slice(&self) -> &[u8] {
        &self.packed_rgba
    }

    /// Returns a packed RGBA byte slice, unpacking row padding if stride exceeds `width * 4`.
    pub fn prepare<'a>(&'a mut self, frame: &'a VideoFrameRGBA) -> &'a [u8] {
        self.prepare_with_adjustments(frame, &VideoColorAdjustments::default())
    }

    /// Returns a packed RGBA byte slice applying real-time color adjustments, optional 3D Cube LUT
    /// grading, and unpacking row padding.
    pub fn prepare_with_adjustments_and_lut<'a>(
        &'a mut self,
        frame: &'a VideoFrameRGBA,
        adjustments: &VideoColorAdjustments,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
    ) -> &'a [u8] {
        let has_lut = cube_lut.is_some() && lut_intensity > 0.0;
        if !has_lut {
            return self.prepare_with_adjustments(frame, adjustments);
        }

        let w = frame.width as usize;
        let h = frame.height as usize;
        let stride = frame.stride;
        let total_packed = w * h * 4;

        if adjustments.is_identity() {
            self.packed_rgba.clear();
            self.packed_rgba.reserve(total_packed);
            if stride == w * 4 {
                self.packed_rgba.extend_from_slice(&frame.data[..total_packed]);
            } else {
                let src = &frame.data;
                for y in 0..h {
                    let start = y * stride;
                    let end = start + w * 4;
                    self.packed_rgba.extend_from_slice(&src[start..end]);
                }
            }
        } else {
            adjustments.apply_to_rgba(&frame.data, &mut self.packed_rgba, w, h, stride);
        }

        if let Some(lut) = cube_lut {
            lut.apply_to_rgba_in_place(&mut self.packed_rgba, lut_intensity);
        }
        &self.packed_rgba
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

/// Metadata for the native Audio-Only Now-Playing viewport card rendered when an
/// audio-only file is loaded (`duration_ms > 0`, no video frame, and not loading).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioNowPlayingContext<'a> {
    /// Display filename of the loaded audio track.
    pub filename: &'a str,
    /// Whether playback is currently active (`true` = Playing, `false` = Paused).
    pub is_playing: bool,
    /// Pre-formatted audio stream specification (e.g. `"FLAC · Stereo · 48.0 kHz"`), if known.
    pub stream_spec: Option<&'a str>,
    /// Optional decoded album cover art texture handle id.
    pub cover_texture: Option<egui::TextureId>,
}

/// Optional context passed to [`VideoViewport`] when rendering the empty-state
/// interactive Welcome Hub, audio-only Now-Playing card, or in-progress media loading spinner card.
#[derive(Debug, Clone, Copy, Default)]
pub struct WelcomeHubContext<'a> {
    /// Recently opened media file paths (MRU order) displayed as quick-launch entries.
    pub recent_files: &'a [PathBuf],
    /// Optional cached resume progress `(pos_ms, dur_ms)` per entry in `recent_files`.
    pub recent_progress: &'a [Option<(u64, u64)>],
    /// When `Some`, displays a sleek loading spinner card for the given filename instead of the hub.
    pub loading_filename: Option<&'a str>,
    /// When `Some`, upgrades the empty-state Welcome Hub to prompt a Watch Party late-joiner
    /// with the host's currently loaded media (e.g. `"🎬 Host is watching: movie.mkv (01:42:10)"`).
    pub host_watching_prompt: Option<&'a str>,
    /// When `Some`, renders the native Audio-Only Now-Playing card instead of the Welcome Hub.
    pub audio_now_playing: Option<AudioNowPlayingContext<'a>>,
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
    pending_planar_frame: Option<VideoFramePlanar>,
    current_pts_ms: Option<u64>,
    last_uploaded_generation: Option<u64>,
    frame_seq: u64,
    video_width: u32,
    video_height: u32,
    sample_aspect_ratio: (u32, u32),
    rotation_degrees: i32,
    pending_frame: Option<VideoFrameRGBA>,
    last_frame: Option<VideoFrameRGBA>,
    aspect_override: AspectRatioOverride,
    zoom_mode: ZoomMode,
    pan_offset: Vec2,
    last_video_rect: Option<Rect>,
    pending_click: Option<(Instant, bool)>,
    last_double_click: Option<Instant>,
    video_adjustments: VideoColorAdjustments,
    cube_lut: Option<Arc<CubeLut3D>>,
    lut_intensity: f32,
    recent_upload_times: VecDeque<Instant>,
    dropped_frames: u64,
    bitmap_subtitle: Option<crate::gui::subtitle_overlay::BitmapSubtitleOverlay>,
    bitmap_subtitle_generation: u64,
    bitmap_subtitle_renderer: crate::gui::subtitle_overlay::SubtitleOverlay,
    audio_spectrum: SpectrumSnapshot,
    audio_visualizer_enabled: bool,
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
            pending_planar_frame: None,
            current_pts_ms: None,
            last_uploaded_generation: None,
            frame_seq: 0,
            video_width: 0,
            video_height: 0,
            sample_aspect_ratio: (1, 1),
            rotation_degrees: 0,
            pending_frame: None,
            last_frame: None,
            aspect_override: AspectRatioOverride::Original,
            zoom_mode: ZoomMode::Fit,
            pan_offset: Vec2::ZERO,
            last_video_rect: None,
            pending_click: None,
            last_double_click: None,
            video_adjustments: VideoColorAdjustments::default(),
            cube_lut: None,
            lut_intensity: 0.0,
            recent_upload_times: VecDeque::with_capacity(64),
            dropped_frames: 0,
            bitmap_subtitle: None,
            bitmap_subtitle_generation: 0,
            bitmap_subtitle_renderer: crate::gui::subtitle_overlay::SubtitleOverlay::default(),
            audio_spectrum: SpectrumSnapshot::default(),
            audio_visualizer_enabled: false,
        }
    }

    /// Updates the latest 32-band FFT audio spectrum snapshot rendered by the visualizer.
    pub fn set_audio_spectrum(&mut self, snapshot: SpectrumSnapshot) {
        self.audio_spectrum = snapshot;
    }

    /// Returns the latest 32-band FFT audio spectrum snapshot.
    pub fn audio_spectrum(&self) -> &SpectrumSnapshot {
        &self.audio_spectrum
    }

    /// Enables or disables the translucent bottom audio spectrum visualizer overlay during video playback.
    pub fn set_audio_visualizer_enabled(&mut self, enabled: bool) {
        self.audio_visualizer_enabled = enabled;
        if !enabled {
            self.audio_spectrum = SpectrumSnapshot::default();
        }
    }

    /// Returns `true` when the optional video-overlay audio spectrum visualizer is enabled.
    pub fn is_audio_visualizer_enabled(&self) -> bool {
        self.audio_visualizer_enabled
    }

    /// Paints a sleek 32-bar gradient audio spectrum with floating peak-hold ticks and subtle RMS
    /// pulse strictly inside `rect`.
    pub fn paint_spectrum_bars(
        painter: &egui::Painter,
        rect: Rect,
        snapshot: &SpectrumSnapshot,
        translucent_backdrop: bool,
    ) {
        if !rect.width().is_finite()
            || !rect.height().is_finite()
            || rect.width() < 24.0
            || rect.height() < 10.0
        {
            return;
        }

        let rms = if snapshot.rms_level.is_finite() {
            snapshot.rms_level.clamp(0.0, 1.0)
        } else {
            0.0
        };

        let bar_area = if translucent_backdrop {
            let border_alpha = (55.0 + rms * 115.0).round().clamp(0.0, 255.0) as u8;
            painter.rect_filled(
                rect,
                CornerRadius::same(8),
                Color32::from_rgba_unmultiplied(10, 14, 24, 160),
            );
            painter.rect_stroke(
                rect,
                CornerRadius::same(8),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(56, 189, 248, border_alpha)),
                StrokeKind::Inside,
            );
            rect.shrink2(Vec2::new(8.0, 6.0))
        } else {
            rect
        };

        if bar_area.width() < 16.0 || bar_area.height() < 6.0 {
            return;
        }

        // Subtle RMS-reactive baseline glow
        let base_alpha = (45.0 + rms * 145.0).round().clamp(0.0, 255.0) as u8;
        painter.line_segment(
            [
                egui::pos2(bar_area.left(), bar_area.bottom()),
                egui::pos2(bar_area.right(), bar_area.bottom()),
            ],
            Stroke::new(
                1.0 + rms * 1.2,
                Color32::from_rgba_unmultiplied(56, 189, 248, base_alpha),
            ),
        );

        let count = SPECTRUM_BAR_COUNT;
        let gap = if bar_area.width() >= 220.0 { 2.0 } else { 1.0 };
        let total_gap = gap * (count.saturating_sub(1) as f32);
        let bar_w = ((bar_area.width() - total_gap) / (count as f32)).max(1.0);
        let max_h = (bar_area.height() - 3.0).max(2.0);
        let denom = (count.saturating_sub(1)).max(1) as f32;

        for idx in 0..count {
            let raw_bar = snapshot.bars[idx];
            let level = if raw_bar.is_finite() {
                raw_bar.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let raw_peak = snapshot.peaks[idx];
            let peak = if raw_peak.is_finite() {
                raw_peak.clamp(level, 1.0)
            } else {
                level
            };

            let x0 = bar_area.left() + (idx as f32) * (bar_w + gap);
            let x1 = (x0 + bar_w).min(bar_area.right());
            if x1 <= x0 {
                continue;
            }

            // Frequency-band gradient: cyan (#38BDF8) -> indigo (#818CF8) -> fuchsia (#E879F9)
            let t = (idx as f32) / denom;
            let (r, g, b) = if t < 0.5 {
                let u = t * 2.0;
                (
                    56.0 + (129.0 - 56.0) * u,
                    189.0 + (140.0 - 189.0) * u,
                    248.0,
                )
            } else {
                let u = (t - 0.5) * 2.0;
                (
                    129.0 + (232.0 - 129.0) * u,
                    140.0 + (121.0 - 140.0) * u,
                    248.0 + (249.0 - 248.0) * u,
                )
            };

            if level > 0.002 {
                let bar_h = (level * max_h).clamp(2.0, max_h);
                let bar_rect = Rect::from_min_max(
                    egui::pos2(x0, bar_area.bottom() - bar_h),
                    egui::pos2(x1, bar_area.bottom()),
                );
                let fill_alpha = (165.0 + level * 85.0).round().clamp(0.0, 255.0) as u8;
                painter.rect_filled(
                    bar_rect,
                    CornerRadius::same(2),
                    Color32::from_rgba_unmultiplied(r as u8, g as u8, b as u8, fill_alpha),
                );
            } else {
                // Quiet anchor pip so the 32-band analyzer remains crisp at rest
                let pip_rect = Rect::from_min_max(
                    egui::pos2(x0, bar_area.bottom() - 2.0),
                    egui::pos2(x1, bar_area.bottom()),
                );
                painter.rect_filled(
                    pip_rect,
                    CornerRadius::same(1),
                    Color32::from_rgba_unmultiplied(148, 163, 184, 52),
                );
            }

            if peak > 0.01 {
                let peak_y = (bar_area.bottom() - peak * max_h - 2.0)
                    .clamp(bar_area.top(), bar_area.bottom() - 2.0);
                let tick_rect = Rect::from_min_max(
                    egui::pos2(x0, peak_y),
                    egui::pos2(x1, (peak_y + 2.0).min(bar_area.bottom())),
                );
                painter.rect_filled(
                    tick_rect,
                    CornerRadius::same(1),
                    Color32::from_rgba_unmultiplied(241, 245, 249, 232),
                );
            }
        }
    }

    /// Sets or replaces the active bitmap subtitle overlay (PGS / VobSub / DVB) rendered over the video rect.
    pub fn set_bitmap_subtitle(
        &mut self,
        overlay: Option<crate::gui::subtitle_overlay::BitmapSubtitleOverlay>,
    ) {
        self.bitmap_subtitle = overlay;
        self.bitmap_subtitle_generation = self.bitmap_subtitle_generation.wrapping_add(1);
    }

    /// Clears the active bitmap subtitle overlay.
    pub fn clear_bitmap_subtitle(&mut self) {
        if self.bitmap_subtitle.is_some() {
            self.bitmap_subtitle = None;
            self.bitmap_subtitle_generation = self.bitmap_subtitle_generation.wrapping_add(1);
        }
    }

    /// Returns a reference to the currently staged bitmap subtitle overlay, if any.
    pub fn bitmap_subtitle(&self) -> Option<&crate::gui::subtitle_overlay::BitmapSubtitleOverlay> {
        self.bitmap_subtitle.as_ref()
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

    /// Sets the SDR reference diffuse white luminance in nits (`80.0..=400.0`, default `203.0`).
    pub fn set_sdr_white_nits(&mut self, nits: f32) {
        self.gpu_presenter.set_sdr_white_nits(nits);
    }

    /// Returns the active SDR reference diffuse white luminance in nits.
    pub fn sdr_white_nits(&self) -> f32 {
        self.gpu_presenter.sdr_white_nits()
    }

    /// Sets an optional 2-bit primaries gamut override tag (`0=BT.709`, `1=BT.2020`, `2=DisplayP3`).
    pub fn set_primaries_override(&mut self, primaries: Option<u32>) {
        self.gpu_presenter.set_primaries_override(primaries);
    }

    /// Returns the active optional 2-bit primaries gamut override tag, if any.
    pub fn primaries_override(&self) -> Option<u32> {
        self.gpu_presenter.primaries_override()
    }

    /// Returns the active planar frame currently bound for GPU/fallback presentation, if any.
    pub fn current_planar_frame(&self) -> Option<&Arc<VideoFramePlanar>> {
        self.planar_frame.as_ref()
    }

    /// Returns the most recently uploaded packed RGBA video frame, if any.
    pub fn last_rgba_frame(&self) -> Option<&VideoFrameRGBA> {
        self.last_frame.as_ref()
    }

    /// Returns the monotonic sequence counter incremented on every newly uploaded frame or reset.
    ///
    /// Used by the zero-allocation video histogram HUD to analyze each presented frame at most once.
    #[inline]
    pub fn frame_seq(&self) -> u64 {
        self.frame_seq
    }

    /// Analyzes the currently presented planar or RGBA video frame into `hist` with zero heap
    /// allocations, clearing `hist` if no frame is currently loaded.
    pub fn analyze_active_frame_histogram(&self, hist: &mut crate::histogram::VideoHistogram) {
        if let Some(ref planar) = self.planar_frame {
            hist.analyze_planar(planar);
        } else if let Some(ref rgba) = self.last_frame {
            let row_bytes = (rgba.width as usize).saturating_mul(4);
            let expected = row_bytes.saturating_mul(rgba.height as usize);
            let slice = if rgba.stride == row_bytes && rgba.data.len() >= expected {
                rgba.data.as_slice()
            } else if self.texture_buffer.packed_slice().len() >= expected {
                self.texture_buffer.packed_slice()
            } else {
                rgba.data.as_slice()
            };
            hist.analyze_rgba(rgba.width, rgba.height, slice);
        } else {
            hist.clear();
        }
    }

    /// Returns the [`VideoColorimetry`] metadata of the active planar frame, if any.
    pub fn current_colorimetry(&self) -> Option<VideoColorimetry> {
        self.planar_frame.as_ref().map(|f| f.colorimetry)
    }

    /// Returns `true` when the CPU software fallback texture for planar frames is currently populated.
    pub fn has_fallback_texture(&self) -> bool {
        self.gpu_presenter.has_fallback_texture()
    }

    /// Uploads a planar YUV/NV12/P010LE frame (`VideoFramePlanar` or `Arc<VideoFramePlanar>`)
    /// for direct GPU shader rendering (with automatic CPU RGBA fallback when `wgpu` is unavailable).
    pub fn upload_planar_frame(&mut self, frame: impl Into<Arc<VideoFramePlanar>>) {
        let frame = frame.into();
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
        self.texture = None;
        self.last_frame = None;
        self.frame_seq = self.frame_seq.wrapping_add(1);
    }

    /// Uploads a planar YUV/NV12/P010LE frame alongside an `egui::Context`, eagerly preparing
    /// the software CPU fallback `egui::TextureHandle` when `wgpu` is inactive and requesting a repaint.
    pub fn upload_planar_frame_with_ctx(
        &mut self,
        ctx: &Context,
        frame: impl Into<Arc<VideoFramePlanar>>,
    ) {
        self.upload_planar_frame(frame);
        if !self.gpu_presenter.is_wgpu_available() {
            if let Some(ref planar) = self.planar_frame {
                self.gpu_presenter
                    .prepare_fallback_texture(ctx, planar, self.video_adjustments);
            }
        }
        ctx.request_repaint();
    }

    /// Consumes incoming planar frames from an SPSC ring buffer of any capacity `N`
    /// according to `MasterClock` pacing.
    pub fn update_playback_planar<const N: usize>(
        &mut self,
        ctx: &Context,
        video_ring: &SpscRingBuffer<VideoFramePlanar, N>,
        clock: &MasterClock,
        now: Instant,
    ) {
        self.update_playback_planar_source(ctx, video_ring, clock, now);
    }

    /// Consumes incoming planar frames from any [`PlanarVideoFrameSource`] according to
    /// `MasterClock` pacing, discarding stale pre-seek generations.
    pub fn update_playback_planar_source(
        &mut self,
        ctx: &Context,
        video_ring: &dyn PlanarVideoFrameSource,
        clock: &MasterClock,
        now: Instant,
    ) {
        let current_gen = clock.seek_generation();

        if self
            .pending_planar_frame
            .as_ref()
            .is_some_and(|f| f.generation != current_gen)
        {
            self.pending_planar_frame = None;
        }

        if !clock.is_playing() {
            if self.last_uploaded_generation != Some(current_gen) || self.planar_frame.is_none() {
                let next_frame = if let Some(pending) = self.pending_planar_frame.take() {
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
                    self.upload_planar_frame_with_ctx(ctx, frame);
                }
            }
            return;
        }

        loop {
            if self.pending_planar_frame.is_none() {
                self.pending_planar_frame = video_ring.try_pop();
            }

            let frame = match self.pending_planar_frame.take() {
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

            if self.planar_frame.is_none() {
                self.upload_planar_frame_with_ctx(ctx, frame);
                break;
            }

            let action = clock.evaluate_presentation_timing(frame.pts_ms, now);
            match action {
                PresentationAction::Wait(duration) => {
                    if duration > Duration::from_millis(1500) {
                        continue;
                    }
                    self.pending_planar_frame = Some(frame);
                    ctx.request_repaint_after(
                        duration.clamp(Duration::from_millis(1), Duration::from_millis(40)),
                    );
                    break;
                }
                PresentationAction::PresentNow | PresentationAction::PresentNowLate => {
                    self.upload_planar_frame_with_ctx(ctx, frame);
                    break;
                }
                PresentationAction::DropLateFrame => {
                    self.dropped_frames = self.dropped_frames.saturating_add(1);
                    continue;
                }
            }
        }
    }

    /// Consumes incoming video frames from a polymorphic [`VideoRingSource`] (either RGBA or
    /// planar GPU frames) according to `MasterClock` pacing.
    pub fn update_playback_ring(
        &mut self,
        ctx: &Context,
        video_ring: &VideoRingSource,
        clock: &MasterClock,
        now: Instant,
    ) {
        match video_ring {
            VideoRingSource::Rgba(ring) => {
                self.update_playback_source(ctx, ring.as_ref(), clock, now);
            }
            VideoRingSource::Planar(ring) => {
                self.update_playback_planar_source(ctx, ring.as_ref(), clock, now);
            }
        }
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
                    self.dropped_frames = self.dropped_frames.saturating_add(1);
                    continue;
                }
            }
        }
    }

    /// Discards any pending video frame waiting for presentation.
    pub fn clear_pending(&mut self) {
        self.pending_frame = None;
        self.pending_planar_frame = None;
        self.current_pts_ms = None;
        self.last_uploaded_generation = None;
    }

    /// Resets the viewport state and texture handle for a newly opened media stream.
    pub fn reset(&mut self) {
        self.texture = None;
        self.gpu_presenter.reset();
        self.planar_frame = None;
        self.pending_planar_frame = None;
        self.pending_frame = None;
        self.last_frame = None;
        self.current_pts_ms = None;
        self.last_uploaded_generation = None;
        self.video_width = 0;
        self.video_height = 0;
        self.sample_aspect_ratio = (1, 1);
        self.rotation_degrees = 0;
        self.zoom_mode = ZoomMode::Fit;
        self.pan_offset = Vec2::ZERO;
        self.last_video_rect = None;
        self.pending_click = None;
        self.last_double_click = None;
        self.recent_upload_times.clear();
        self.dropped_frames = 0;
        self.clear_bitmap_subtitle();
        self.frame_seq = self.frame_seq.wrapping_add(1);
    }

    /// Returns the cumulative count of late video frames dropped during presentation pacing.
    #[inline]
    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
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
        let bytes = self.texture_buffer.prepare_with_adjustments_and_lut(
            &frame,
            &self.video_adjustments,
            self.cube_lut.as_deref(),
            self.lut_intensity,
        );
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
        if self.planar_frame.take().is_some() {
            self.gpu_presenter.reset();
        }
        self.last_frame = Some(frame);
        self.frame_seq = self.frame_seq.wrapping_add(1);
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
    ///
    /// When `wgpu` planar rendering is active, updates uniforms with zero CPU pixel processing
    /// and schedules a repaint. In software fallback or RGBA mode, refreshes the `egui` texture.
    pub fn set_video_adjustments(&mut self, ctx: &Context, adjustments: VideoColorAdjustments) {
        self.video_adjustments = adjustments;
        if let Some(frame) = self.last_frame.take() {
            self.current_pts_ms = None;
            self.last_uploaded_generation = None;
            self.upload_frame(ctx, frame);
            ctx.request_repaint();
        } else if let Some(ref planar) = self.planar_frame {
            if !self.gpu_presenter.is_wgpu_available() {
                self.gpu_presenter
                    .prepare_fallback_texture(ctx, planar, self.video_adjustments);
            }
            ctx.request_repaint();
        }
    }

    /// Returns the currently active video color adjustments.
    pub fn video_adjustments(&self) -> VideoColorAdjustments {
        self.video_adjustments
    }

    /// Sets the active 3D Cube LUT and blend intensity (`[0.0, 1.0]`), forwarding to
    /// [`GpuVideoPresenter`] and refreshing the active frame immediately.
    pub fn set_cube_lut(
        &mut self,
        ctx: &Context,
        lut: Option<Arc<CubeLut3D>>,
        intensity: f32,
    ) {
        let clamped_intensity = if intensity.is_finite() {
            intensity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.cube_lut = lut.clone();
        self.lut_intensity = clamped_intensity;
        self.gpu_presenter.set_cube_lut(lut, clamped_intensity);

        if let Some(frame) = self.last_frame.take() {
            self.current_pts_ms = None;
            self.last_uploaded_generation = None;
            self.upload_frame(ctx, frame);
            ctx.request_repaint();
        } else if let Some(ref planar) = self.planar_frame {
            if !self.gpu_presenter.is_wgpu_available() {
                self.gpu_presenter
                    .prepare_fallback_texture(ctx, planar, self.video_adjustments);
            }
            ctx.request_repaint();
        }
    }

    /// Returns a reference to the currently active 3D Cube LUT, if any.
    #[inline]
    pub fn cube_lut(&self) -> Option<&Arc<CubeLut3D>> {
        self.cube_lut.as_ref()
    }

    /// Returns the active 3D Cube LUT blend intensity (`[0.0, 1.0]`).
    #[inline]
    pub fn lut_intensity(&self) -> f32 {
        self.lut_intensity
    }

    /// Returns a copy of the most recently presented video frame for lossless screenshot saving,
    /// applying active video color adjustments, 3D Cube LUT grading, clockwise rotation
    /// (`0°`/`90°`/`180°`/`270°`), and horizontal/vertical flips consistently across both
    /// RGBA and planar GPU paths.
    ///
    /// When the viewport holds a planar GPU frame, performs on-demand CPU color/HDR conversion
    /// only when invoked (zero overhead during normal playback).
    pub fn capture_frame(&self) -> Option<VideoFrameRGBA> {
        let mut frame = if let Some(ref frame) = self.last_frame {
            if self.video_adjustments.is_identity() {
                frame.clone()
            } else {
                let w = frame.width as usize;
                let h = frame.height as usize;
                let mut packed = Vec::with_capacity(w * h * 4);
                self.video_adjustments.apply_to_rgba(
                    &frame.data,
                    &mut packed,
                    w,
                    h,
                    frame.stride,
                );
                let mut adjusted = VideoFrameRGBA::new(frame.width, frame.height, frame.pts_ms);
                adjusted.generation = frame.generation;
                let row_bytes = w * 4;
                if adjusted.stride == row_bytes {
                    adjusted.data[..row_bytes * h].copy_from_slice(&packed[..row_bytes * h]);
                } else {
                    for y in 0..h {
                        let src_start = y * row_bytes;
                        let dst_start = y * adjusted.stride;
                        adjusted.data[dst_start..dst_start + row_bytes]
                            .copy_from_slice(&packed[src_start..src_start + row_bytes]);
                    }
                }
                adjusted
            }
        } else {
            self.planar_frame.as_ref().map(|planar| {
                super::gpu_video::convert_planar_frame_cpu_with_options(
                    planar,
                    &self.video_adjustments,
                    self.gpu_presenter.tonemap_operator(),
                    self.gpu_presenter.sdr_white_nits(),
                    self.gpu_presenter.primaries_override(),
                )
            })?
        };
        if let Some(ref lut) = self.cube_lut {
            if self.lut_intensity > 0.0 {
                let w = frame.width as usize;
                let h = frame.height as usize;
                let row_bytes = w * 4;
                if frame.stride == row_bytes {
                    lut.apply_to_rgba_in_place(&mut frame.data[..row_bytes * h], self.lut_intensity);
                } else {
                    for y in 0..h {
                        let start = y * frame.stride;
                        lut.apply_to_rgba_in_place(
                            &mut frame.data[start..start + row_bytes],
                            self.lut_intensity,
                        );
                    }
                }
            }
        }
        let rot = super::gpu_video::normalize_rotation_degrees(self.effective_rotation_degrees());
        let flip_h = self.video_adjustments.flip_horizontal;
        let flip_v = self.video_adjustments.flip_vertical;
        if rot != 0 || flip_h || flip_v {
            frame = transform_rgba_frame(&frame, rot, flip_h, flip_v);
        }
        Some(frame)
    }

    /// Alias for [`Self::capture_frame`], returning a packed RGBA frame from either the active
    /// RGBA frame or on-demand converted planar GPU frame.
    pub fn take_screenshot_rgba(&self) -> Option<VideoFrameRGBA> {
        self.capture_frame()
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

    /// Returns the active Sample Aspect Ratio `(sar_num, sar_den)` (default `(1, 1)`).
    pub fn sample_aspect_ratio(&self) -> (u32, u32) {
        self.sample_aspect_ratio
    }

    /// Sets the anamorphic Sample Aspect Ratio `(num, den)`.
    ///
    /// Invalid ratios with a zero numerator or denominator are normalized to `(1, 1)`.
    pub fn set_sample_aspect_ratio(&mut self, num: u32, den: u32) {
        if num == 0 || den == 0 {
            self.sample_aspect_ratio = (1, 1);
        } else {
            self.sample_aspect_ratio = (num, den);
        }
    }

    /// Returns the active clockwise display rotation in degrees (`0`, `90`, `180`, or `270`).
    pub fn rotation_degrees(&self) -> i32 {
        self.rotation_degrees
    }

    /// Sets the clockwise display rotation in degrees, normalized to `0`, `90`, `180`, or `270`.
    pub fn set_rotation_degrees(&mut self, degrees: i32) {
        self.rotation_degrees = normalize_rotation_degrees(degrees);
    }

    /// Rotates display orientation by `+90°` clockwise and returns the updated angle (`0 | 90 | 180 | 270`).
    pub fn rotate_cw_90(&mut self) -> i32 {
        self.rotation_degrees = normalize_rotation_degrees(self.rotation_degrees + 90);
        self.rotation_degrees
    }

    /// Returns the combined clockwise display rotation (`0`, `90`, `180`, or `270`) merging
    /// container metadata rotation with user-configured `video_adjustments.user_rotation_degrees`.
    #[inline]
    pub fn effective_rotation_degrees(&self) -> i32 {
        let container_rot = normalize_rotation_degrees(self.rotation_degrees) as u16;
        i32::from(self.video_adjustments.effective_rotation(container_rot))
    }

    /// Returns the effective display dimensions `(display_w, display_h)` after applying
    /// `sample_aspect_ratio` (`display_w = frame_w * sar_num / sar_den`) and swapping
    /// width/height when effective rotation (`container + user`) is `90` or `270`.
    pub fn effective_display_dimensions(&self) -> (f32, f32) {
        if self.video_width == 0 || self.video_height == 0 {
            return (0.0, 0.0);
        }
        let (sar_num, sar_den) = match self.sample_aspect_ratio {
            (n, d) if n > 0 && d > 0 => (n as f64, d as f64),
            _ => (1.0, 1.0),
        };
        let display_w = (self.video_width as f64 * sar_num / sar_den) as f32;
        let display_h = self.video_height as f32;
        let eff_rot = self.effective_rotation_degrees();
        if eff_rot == 90 || eff_rot == 270 {
            (display_h, display_w)
        } else {
            (display_w, display_h)
        }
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

    /// Computes the active video rectangle for a given available bounding rectangle and current
    /// effective display dimensions (including SAR and `90°`/`270°` rotation swaps).
    pub fn compute_video_rect(&self, available_rect: Rect) -> Option<Rect> {
        let (display_w, display_h) = self.effective_display_dimensions();
        if display_w <= 0.0 || display_h <= 0.0 {
            return None;
        }
        let geom = ViewportGeometry::compute_with_aspect_and_zoom(
            available_rect.width(),
            available_rect.height(),
            display_w,
            display_h,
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

        // 3. Aspect ratio, SAR, rotation, and zoom calculation
        let (display_w, display_h) = self.effective_display_dimensions();
        let geom = ViewportGeometry::compute_with_aspect_and_zoom(
            available_w,
            available_h,
            display_w,
            display_h,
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
                    self.gpu_presenter.paint_planar_rotated_with_seq(
                        ui,
                        rect,
                        v_rect,
                        planar,
                        self.frame_seq,
                        self.video_adjustments,
                        self.rotation_degrees,
                    );
                } else if let Some(ref texture) = self.texture {
                    let painter = ui.painter().with_clip_rect(rect);
                    let eff_rot = self.effective_rotation_degrees();
                    paint_transformed_texture(
                        &painter,
                        texture.id(),
                        v_rect,
                        eff_rot,
                        self.video_adjustments.flip_horizontal,
                        self.video_adjustments.flip_vertical,
                    );
                }
                if let Some(ref bmp) = self.bitmap_subtitle {
                    let view = bmp.as_view(self.bitmap_subtitle_generation);
                    self.bitmap_subtitle_renderer.render_bitmap(ui, v_rect, view);
                }
            }
            // Optional translucent bottom audio spectrum overlay when toggled on during video playback
            if self.audio_visualizer_enabled && available_w >= 80.0 && available_h >= 64.0 {
                let pad_x = 12.0;
                let max_w = (available_w - pad_x * 2.0).max(40.0);
                let overlay_w = (available_w * 0.68).clamp(140.0, 560.0).min(max_w);
                let overlay_h = (available_h * 0.16).clamp(32.0, 74.0).min((available_h - 16.0).max(24.0));
                let overlay_rect = Rect::from_min_size(
                    egui::pos2(
                        rect.center().x - overlay_w * 0.5,
                        (rect.bottom() - overlay_h - 12.0).max(rect.top() + 4.0),
                    ),
                    Vec2::new(overlay_w, overlay_h),
                )
                .intersect(rect);
                let painter = ui.painter().with_clip_rect(rect);
                Self::paint_spectrum_bars(&painter, overlay_rect, &self.audio_spectrum, true);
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
            } else if let Some(audio) = hub.audio_now_playing {
                self.render_audio_now_playing_card(ui, rect, audio);
            } else {
                hub_button_clicked = self.render_welcome_hub(
                    ui,
                    rect,
                    hub.recent_files,
                    hub.recent_progress,
                    hub.host_watching_prompt,
                    &mut action,
                );
            }
        }

        // 5. Handle mouse click and scroll events
        let is_empty = !has_frame && hub.audio_now_playing.is_none();
        if response.hovered() {
            action.scroll_delta = ui.input(|i| i.smooth_scroll_delta.y);
            if response.clicked_by(egui::PointerButton::Middle) {
                action.toggle_mute = true;
            }
            if is_empty && hub.loading_filename.is_none() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
        }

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

    /// Renders a native Audio-Only Now-Playing card clipped cleanly inside `viewport_rect`
    /// when an audio-only file is loaded with no active video frame.
    fn render_audio_now_playing_card(
        &self,
        ui: &mut Ui,
        viewport_rect: Rect,
        audio: AudioNowPlayingContext<'_>,
    ) {
        let pad = if viewport_rect.width() < 400.0 || viewport_rect.height() < 240.0 {
            8.0
        } else {
            16.0
        };
        let avail_w = (viewport_rect.width() - pad * 2.0).max(40.0);
        let avail_h = (viewport_rect.height() - pad * 2.0).max(40.0);
        let compact = avail_w < 360.0 || avail_h < 180.0;

        let has_cover = audio.cover_texture.is_some();
        let card_w = if has_cover && !compact {
            avail_w.min(540.0)
        } else {
            avail_w.min(480.0)
        };
        let spectrum_h = if compact { 32.0 } else { 54.0 };
        let show_spectrum = avail_h >= 120.0;
        let extra_spec_h = if show_spectrum { spectrum_h + 10.0 } else { 0.0 };
        let desired_h = if compact {
            avail_h.min((if has_cover { 155.0 } else { 130.0 }) + extra_spec_h)
        } else if has_cover {
            avail_h.min(196.0 + extra_spec_h)
        } else if audio.stream_spec.is_some() {
            avail_h.min(180.0 + extra_spec_h)
        } else {
            avail_h.min(150.0 + extra_spec_h)
        };
        let card_rect = Rect::from_center_size(viewport_rect.center(), Vec2::new(card_w, desired_h))
            .intersect(viewport_rect);

        let rms_pulse = if self.audio_spectrum.rms_level.is_finite() {
            self.audio_spectrum.rms_level.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let border_color = if audio.is_playing {
            let r = (56.0 + rms_pulse * 75.0).round().clamp(0.0, 255.0) as u8;
            let g = (189.0 + rms_pulse * 35.0).round().clamp(0.0, 255.0) as u8;
            Color32::from_rgb(r, g, 248)
        } else {
            Color32::from_rgb(71, 85, 105)
        };

        let painter = ui.painter().with_clip_rect(viewport_rect);
        painter.rect_filled(
            card_rect,
            CornerRadius::same(14),
            Color32::from_rgba_unmultiplied(15, 23, 42, 238),
        );
        painter.rect_stroke(
            card_rect,
            CornerRadius::same(14),
            Stroke::new(1.25 + rms_pulse * 0.85, border_color),
            StrokeKind::Inside,
        );

        let inner_margin = if compact { 10.0 } else { 18.0 };
        let inner_rect = card_rect.shrink(inner_margin);
        if inner_rect.width() < 24.0 || inner_rect.height() < 24.0 {
            return;
        }

        let (meta_rect, spec_rect) = if show_spectrum && inner_rect.height() >= spectrum_h + 44.0 {
            let split_y = inner_rect.bottom() - spectrum_h;
            (
                Rect::from_min_max(inner_rect.min, egui::pos2(inner_rect.right(), split_y - 8.0)),
                Some(Rect::from_min_max(
                    egui::pos2(inner_rect.left(), split_y),
                    inner_rect.max,
                )),
            )
        } else {
            (inner_rect, None)
        };

        let render_meta = |ui: &mut Ui| {
            ui.label(
                RichText::new("🎵 Audio Now Playing")
                    .size(if compact { 13.0 } else { 15.0 })
                    .strong()
                    .color(Color32::from_rgb(56, 189, 248)),
            );
            ui.add_space(if compact { 4.0 } else { 8.0 });

            ui.add(
                egui::Label::new(
                    RichText::new(audio.filename)
                        .size(if compact { 14.0 } else { 18.0 })
                        .strong()
                        .color(Color32::from_rgb(241, 245, 249)),
                )
                .truncate(),
            );
            ui.add_space(if compact { 4.0 } else { 8.0 });

            let (state_text, state_color) = if audio.is_playing {
                ("▶ Playing", Color32::from_rgb(74, 222, 128))
            } else {
                ("⏸ Paused", Color32::from_rgb(251, 191, 36))
            };
            ui.label(
                RichText::new(state_text)
                    .size(if compact { 12.0 } else { 14.0 })
                    .strong()
                    .color(state_color),
            );

            if let Some(spec) = audio.stream_spec {
                if !spec.is_empty() && ui.available_height() >= 18.0 {
                    ui.add_space(if compact { 2.0 } else { 6.0 });
                    ui.add(
                        egui::Label::new(
                            RichText::new(spec)
                                .small()
                                .color(Color32::from_rgb(148, 163, 184)),
                        )
                        .truncate(),
                    );
                }
            }
        };

        let paint_cover = |ui: &mut Ui, tex_id: egui::TextureId, size: f32, radius: u8| {
            let (art_rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
            let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
            ui.painter().add(
                egui::epaint::RectShape::filled(art_rect, CornerRadius::same(radius), Color32::from_rgb(30, 41, 59)),
            );
            ui.painter()
                .image(tex_id, art_rect, uv, Color32::WHITE);
            ui.painter().rect_stroke(
                art_rect,
                CornerRadius::same(radius),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(148, 163, 184, 90)),
                StrokeKind::Inside,
            );
        };

        ui.scope_builder(egui::UiBuilder::new().max_rect(meta_rect), |ui| {
            ui.shrink_clip_rect(meta_rect.intersect(viewport_rect));
            if let Some(tex_id) = audio.cover_texture {
                if compact {
                    ui.vertical_centered(|ui| {
                        let art_size = (meta_rect.height() * 0.36).clamp(32.0, 56.0);
                        paint_cover(ui, tex_id, art_size, 8);
                        ui.add_space(4.0);
                        render_meta(ui);
                    });
                } else {
                    ui.horizontal_centered(|ui| {
                        let art_size = (meta_rect.height() - 8.0).clamp(64.0, 128.0);
                        paint_cover(ui, tex_id, art_size, 10);
                        ui.add_space(16.0);
                        ui.vertical(|ui| {
                            ui.add_space(6.0);
                            render_meta(ui);
                        });
                    });
                }
            } else {
                ui.vertical_centered(|ui| {
                    render_meta(ui);
                });
            }
        });

        if let Some(s_rect) = spec_rect {
            let clipped = s_rect.intersect(viewport_rect);
            let spec_painter = ui.painter().with_clip_rect(viewport_rect);
            Self::paint_spectrum_bars(&spec_painter, clipped, &self.audio_spectrum, false);
        }
    }

    /// Renders the responsive empty-state Interactive Welcome Hub clipped cleanly inside `viewport_rect`.
    ///
    /// Returns `true` if the user clicked an interactive button inside the hub.
    fn render_welcome_hub(
        &self,
        ui: &mut Ui,
        viewport_rect: Rect,
        recent_files: &[PathBuf],
        recent_progress: &[Option<(u64, u64)>],
        host_watching_prompt: Option<&str>,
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

        let card_w = avail_w.min(500.0);
        let desired_h = if ultra_compact {
            avail_h
        } else if compact {
            avail_h.min(240.0)
        } else if recent_files.is_empty() {
            avail_h.min(if host_watching_prompt.is_some() { 240.0 } else { 210.0 })
        } else {
            avail_h.min(if host_watching_prompt.is_some() { 360.0 } else { 340.0 })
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
        let border_color = if host_watching_prompt.is_some() {
            Color32::from_rgb(56, 189, 248)
        } else {
            Color32::from_rgb(51, 65, 85)
        };
        painter.rect_stroke(
            card_rect,
            CornerRadius::same(12),
            Stroke::new(1.0, border_color),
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
                if let Some(prompt) = host_watching_prompt {
                    ui.add_space(if compact { 3.0 } else { 6.0 });
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(14, 165, 233, 30))
                        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(56, 189, 248, 120)))
                        .corner_radius(CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(prompt)
                                    .strong()
                                    .color(Color32::from_rgb(186, 230, 253)),
                            );
                        });
                } else if !compact {
                    ui.label(
                        RichText::new("Standalone Media Player & Watch Party")
                            .small()
                            .color(Color32::from_rgb(148, 163, 184)),
                    );
                }
            });

            ui.add_space(if compact { 6.0 } else { 12.0 });

            // Primary Action Buttons
            if host_watching_prompt.is_some() {
                ui.vertical_centered(|ui| {
                    let open_match_btn = egui::Button::new(
                        RichText::new("📂 Open Matching File")
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(14, 165, 233));
                    if ui
                        .add(open_match_btn)
                        .on_hover_text("Open the matching local media file to sync with the Host (Ctrl+O)")
                        .clicked()
                    {
                        action.open_file = true;
                        interacted = true;
                    }
                });
            } else {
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
            }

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
                    let progress = recent_progress.get(idx).copied().flatten().filter(|&(_, d)| d > 0);
                    let hover_tip = if let Some((pos_ms, dur_ms)) = progress {
                        let pct = ((pos_ms as f64 / dur_ms as f64).clamp(0.0, 1.0) * 100.0).round() as u32;
                        let pos_s = pos_ms / 1000;
                        format!(
                            "{}\nResume at {:02}:{:02}:{:02} ({pct}%)",
                            path.to_string_lossy(),
                            pos_s / 3600,
                            (pos_s % 3600) / 60,
                            pos_s % 60
                        )
                    } else {
                        path.to_string_lossy().into_owned()
                    };
                    let btn = ui.add(
                        egui::Button::new(
                            RichText::new(format!("📄 {}", name))
                                .small()
                                .color(Color32::from_rgb(203, 213, 225)),
                        )
                        .truncate()
                        .frame(false),
                    );
                    if btn.on_hover_text(&hover_tip).clicked() {
                        action.open_recent_index = Some(idx);
                        interacted = true;
                    }
                    if let Some((pos_ms, dur_ms)) = progress {
                        let frac = (pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0);
                        let bar_w = ui.available_width().max(24.0);
                        let (bar_rect, bar_resp) =
                            ui.allocate_exact_size(Vec2::new(bar_w, 3.0), egui::Sense::hover());
                        let bar_painter = ui.painter();
                        bar_painter.rect_filled(
                            bar_rect,
                            CornerRadius::same(2),
                            Color32::from_rgb(51, 65, 85),
                        );
                        if frac > 0.0 {
                            let fill_rect = Rect::from_min_size(
                                bar_rect.min,
                                Vec2::new((bar_rect.width() * frac).max(2.0), bar_rect.height()),
                            );
                            bar_painter.rect_filled(
                                fill_rect,
                                CornerRadius::same(2),
                                Color32::from_rgb(56, 189, 248),
                            );
                        }
                        let pct = (frac * 100.0).round() as u32;
                        bar_resp.on_hover_text(format!("{pct}% watched"));
                        ui.add_space(2.0);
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

/// Applies clockwise quarter-turn rotation (`0°`/`90°`/`180°`/`270°`) and optional
/// horizontal/vertical mirror flips to a packed RGBA frame, matching the GPU shader
/// `transform_uv` mapping so screenshots reflect on-screen geometry.
fn transform_rgba_frame(
    src: &VideoFrameRGBA,
    rotation_degrees: i32,
    flip_horizontal: bool,
    flip_vertical: bool,
) -> VideoFrameRGBA {
    let src_w = src.width as usize;
    let src_h = src.height as usize;
    if src_w == 0 || src_h == 0 {
        return src.clone();
    }

    let rot = super::gpu_video::normalize_rotation_degrees(rotation_degrees);
    let (dst_w, dst_h) = if rot == 90 || rot == 270 {
        (src_h, src_w)
    } else {
        (src_w, src_h)
    };

    let mut dst = VideoFrameRGBA::new(dst_w as u32, dst_h as u32, src.pts_ms);
    dst.generation = src.generation;

    for dy in 0..dst_h {
        let fy = if flip_vertical { dst_h - 1 - dy } else { dy };
        let dst_row = dy * dst.stride;
        for dx in 0..dst_w {
            let fx = if flip_horizontal { dst_w - 1 - dx } else { dx };
            let (sx, sy) = match rot {
                90 => (fy, src_h - 1 - fx),
                180 => (src_w - 1 - fx, src_h - 1 - fy),
                270 => (src_w - 1 - fy, fx),
                _ => (fx, fy),
            };
            let s_off = sy * src.stride + sx * 4;
            let d_off = dst_row + dx * 4;
            dst.data[d_off..d_off + 4].copy_from_slice(&src.data[s_off..s_off + 4]);
        }
    }

    dst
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

    #[test]
    fn test_sar_anamorphic_display_aspect_calculation() {
        let mut vp = VideoViewport::new();
        assert_eq!(vp.sample_aspect_ratio(), (1, 1));
        assert_eq!(vp.rotation_degrees(), 0);

        // Canonical NTSC anamorphic DVD: 720x480 with SAR 32:27 -> 853.3333x480 = exact 16:9
        vp.set_video_dimensions(720, 480);
        vp.set_sample_aspect_ratio(32, 27);
        assert_eq!(vp.sample_aspect_ratio(), (32, 27));
        let (dw, dh) = vp.effective_display_dimensions();
        assert!((dw / dh - (16.0 / 9.0)).abs() < 1e-5);

        let avail_16_9 = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1920.0, 1080.0));
        let rect = vp.compute_video_rect(avail_16_9).expect("must compute SAR rect");
        assert!((rect.width() - 1920.0).abs() < 1e-2);
        assert!((rect.height() - 1080.0).abs() < 1e-2);
        assert!(rect.min.x.abs() < 1e-2 && rect.min.y.abs() < 1e-2);

        // PAL anamorphic DVD: 720x576 with SAR 64:45 -> 1024x576 = exact 16:9
        vp.set_video_dimensions(720, 576);
        vp.set_sample_aspect_ratio(64, 45);
        let (pal_w, pal_h) = vp.effective_display_dimensions();
        assert!((pal_w - 1024.0).abs() < 1e-3);
        assert!((pal_h - 576.0).abs() < 1e-3);

        // Zero numerator/denominator safely normalizes to (1, 1)
        vp.set_sample_aspect_ratio(0, 27);
        assert_eq!(vp.sample_aspect_ratio(), (1, 1));
        vp.set_sample_aspect_ratio(32, 0);
        assert_eq!(vp.sample_aspect_ratio(), (1, 1));
    }

    #[test]
    fn test_rotation_dimension_swap_and_egui_mesh_uvs() {
        let mut vp = VideoViewport::new();
        vp.set_video_dimensions(1920, 1080);

        // Normalization & cycling
        vp.set_rotation_degrees(-90);
        assert_eq!(vp.rotation_degrees(), 270);
        assert_eq!(vp.rotate_cw_90(), 0);
        assert_eq!(vp.rotate_cw_90(), 90);

        // 90° swaps 1920x1080 -> 1080x1920 (portrait 9:16), pillarboxed in 1920x1080
        let (w90, h90) = vp.effective_display_dimensions();
        assert_eq!((w90, h90), (1080.0, 1920.0));
        let avail = Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1920.0, 1080.0));
        let rect90 = vp.compute_video_rect(avail).expect("must compute 90° rect");
        assert!((rect90.height() - 1080.0).abs() < 1e-3);
        assert!((rect90.width() - 607.5).abs() < 1e-2);
        assert!((rect90.min.x - 656.25).abs() < 1e-2);

        // 180° keeps 1920x1080 landscape dimensions
        vp.set_rotation_degrees(180);
        assert_eq!(vp.effective_display_dimensions(), (1920.0, 1080.0));
        let rect180 = vp.compute_video_rect(avail).expect("must compute 180° rect");
        assert!((rect180.width() - 1920.0).abs() < 1e-3);
        assert!((rect180.height() - 1080.0).abs() < 1e-3);

        // 270° swaps 1920x1080 -> 1080x1920
        vp.set_rotation_degrees(270);
        assert_eq!(vp.effective_display_dimensions(), (1080.0, 1920.0));

        // Combined SAR (720x480 @ 32:27 -> 16:9) + 90° rotation -> 9:16 portrait
        vp.set_video_dimensions(720, 480);
        vp.set_sample_aspect_ratio(32, 27);
        vp.set_rotation_degrees(90);
        let (sar_rot_w, sar_rot_h) = vp.effective_display_dimensions();
        assert!((sar_rot_w / sar_rot_h - (9.0 / 16.0)).abs() < 1e-5);

        // RGBA texture path renders rotated Mesh UVs cleanly for 90°/180°/270°
        let ctx = Context::default();
        let rgba = VideoFrameRGBA::new(8, 4, 100);
        vp.set_sample_aspect_ratio(1, 1);
        vp.upload_frame(&ctx, rgba);
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(320.0, 180.0));
        for deg in [90, 180, 270] {
            vp.set_rotation_degrees(deg);
            let raw = egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                vp.show(ui);
            });
            out.textures_delta.clear();
            let expected_uvs = crate::gui::gpu_video::rotated_quad_uvs(deg);
            let has_rotated_mesh = out.shapes.iter().any(|cs| {
                if let egui::epaint::Shape::Mesh(ref mesh) = cs.shape {
                    mesh.vertices.len() == 4
                        && mesh
                            .vertices
                            .iter()
                            .zip(expected_uvs.iter())
                            .all(|(v, &eu)| (v.uv - eu).length() < 1e-5)
                } else {
                    false
                }
            });
            assert!(
                has_rotated_mesh,
                "RGBA path must emit rotated Mesh UVs for {deg}°"
            );
        }

        // reset() restores default SAR (1, 1) and rotation 0°
        vp.reset();
        assert_eq!(vp.sample_aspect_ratio(), (1, 1));
        assert_eq!(vp.rotation_degrees(), 0);
    }

    #[test]
    fn test_planar_i420_nv12_p010le_upload_and_cpu_fallback() {
        use syncverse_codecs::{
            PlanarPixelFormat, VideoColorPrimaries, VideoColorRange, VideoColorSpace,
            VideoTransferFunction,
        };

        let ctx = Context::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(320.0, 180.0));
        let mut vp = VideoViewport::new();
        assert!(!vp.is_wgpu_enabled());

        // 1. Owned I420 upload via upload_planar_frame_with_ctx -> eager CPU fallback texture
        let bt601 = VideoColorimetry {
            color_space: VideoColorSpace::Bt601,
            color_range: VideoColorRange::Limited,
            transfer: VideoTransferFunction::Sdr,
            primaries: VideoColorPrimaries::Bt601Ntsc,
            bit_depth: 8,
            ..Default::default()
        };
        let mut i420 = VideoFramePlanar::new(8, 8, 100, 1, PlanarPixelFormat::Yuv420p8, bt601);
        for y in 0..8 {
            for x in 0..8 {
                i420.y_plane[y * i420.stride_y + x] = 200;
            }
        }
        vp.upload_planar_frame_with_ctx(&ctx, i420);
        assert!(vp.has_texture());
        assert!(vp.has_fallback_texture());
        assert_eq!(vp.video_dimensions(), (8, 8));
        assert_eq!(vp.current_colorimetry(), Some(bt601));
        assert!(vp.capture_frame().is_some());

        // 2. NV12 upload via upload_planar_frame (owned)
        let bt709 = crate::gui::gpu_video::sdr_bt709_colorimetry();
        let mut nv12 = VideoFramePlanar::new(16, 8, 200, 1, PlanarPixelFormat::Nv12, bt709);
        for y in 0..8 {
            for x in 0..16 {
                nv12.y_plane[y * nv12.stride_y + x] = 140;
            }
        }
        vp.upload_planar_frame(nv12);
        assert_eq!(vp.video_dimensions(), (16, 8));
        assert_eq!(vp.current_colorimetry(), Some(bt709));
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            vp.show(ui);
        });
        out.textures_delta.clear();
        assert!(vp.has_fallback_texture());

        // 3. P010LE HDR upload via Arc<VideoFramePlanar> + wgpu mode (zero CPU fallback)
        let hdr_pq = VideoColorimetry {
            color_space: VideoColorSpace::Bt2020Ncl,
            color_range: VideoColorRange::Limited,
            transfer: VideoTransferFunction::Pq,
            primaries: VideoColorPrimaries::Bt2020,
            bit_depth: 10,
            ..Default::default()
        };
        let p010 = Arc::new(VideoFramePlanar::new(
            16,
            16,
            300,
            2,
            PlanarPixelFormat::P010Le,
            hdr_pq,
        ));
        vp.reset();
        vp.set_wgpu_enabled(true);
        vp.upload_planar_frame_with_ctx(&ctx, p010);
        assert!(vp.has_texture());
        assert!(!vp.has_fallback_texture());
        assert_eq!(vp.current_colorimetry(), Some(hdr_pq));

        let adj = VideoColorAdjustments {
            enabled: true,
            brightness: 0.15,
            contrast: 1.1,
            saturation: 1.2,
            gamma: 1.1,
            ..Default::default()
        };
        vp.set_video_adjustments(&ctx, adj);
        assert!(
            !vp.has_fallback_texture(),
            "wgpu mode must apply VideoColorAdjustments on GPU without CPU fallback"
        );
        let raw_gpu = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut out_gpu = ctx.run_ui(raw_gpu, |ui| {
            vp.show(ui);
        });
        out_gpu.textures_delta.clear();
        assert!(
            out_gpu
                .shapes
                .iter()
                .any(|cs| matches!(cs.shape, egui::epaint::Shape::Callback(_))),
            "wgpu planar viewport must emit PaintCallback"
        );

        // 4. SPSC ring buffer planar playback consumption respects seek generation
        let ring: SpscRingBuffer<VideoFramePlanar, 4> = SpscRingBuffer::new();
        let now = Instant::now();
        let clock = MasterClock::new(0.0, 1.0, syncverse_clock::PlaybackState::Paused);
        clock.seek_to(500.0, now);
        let target_gen = clock.seek_generation();
        let stale = VideoFramePlanar::new(8, 8, 100, target_gen.saturating_sub(1), PlanarPixelFormat::Yuv420p8, bt709);
        let fresh = VideoFramePlanar::new(12, 8, 500, target_gen, PlanarPixelFormat::Nv12, bt709);
        assert!(ring.try_push(stale).is_ok());
        assert!(ring.try_push(fresh).is_ok());

        vp.reset();
        vp.set_wgpu_enabled(false);
        vp.update_playback_planar(&ctx, &ring, &clock, now);
        assert_eq!(vp.video_dimensions(), (12, 8));
        assert!(vp.has_fallback_texture());
    }
}

