//! Synchronized subtitle overlay rendering, proportional typography, and binary search cue lookup.

use egui::{
    pos2, vec2, Color32, CornerRadius, FontId, Painter, Rect, Stroke, StrokeKind, Ui, Vec2,
};

/// Inline styling attributes for a contiguous substring of a [`SubtitleCue`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StyledSpan {
    /// Text slice belonging to this span.
    pub text: String,
    /// Bold emphasis flag (`<b>`, `\b1`).
    pub bold: bool,
    /// Italic emphasis flag (`<i>`, `\i1`).
    pub italic: bool,
    /// Underline decoration flag (`<u>`, `\u1`).
    pub underline: bool,
    /// Optional override foreground color (`[r, g, b, a]`).
    pub color: Option<[u8; 4]>,
}

impl StyledSpan {
    /// Creates a plain unstyled span with the given text.
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
}

impl From<&syncverse_common::subtitles::SubtitleTextSpan> for StyledSpan {
    fn from(span: &syncverse_common::subtitles::SubtitleTextSpan) -> Self {
        Self {
            text: span.text.clone(),
            bold: span.bold,
            italic: span.italic,
            underline: span.underline,
            color: span.color_rgba,
        }
    }
}

/// A timed subtitle cue representation for display timing and lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleCue {
    /// Start presentation timestamp in milliseconds.
    pub start_ms: i64,
    /// End presentation timestamp in milliseconds.
    pub end_ms: i64,
    /// Multiline or single-line subtitle text content.
    pub text: String,
    /// Optional inline style spans (bold, italic, underline, foreground color).
    pub style_spans: Vec<StyledSpan>,
    /// Optional ASS numpad alignment (`1..=9`, where `2` is bottom-center and `8` is top-center).
    pub alignment: Option<u8>,
}

impl SubtitleCue {
    /// Creates a new `SubtitleCue` with start and end timestamps in milliseconds.
    pub fn new(start_ms: i64, end_ms: i64, text: impl Into<String>) -> Self {
        Self {
            start_ms,
            end_ms,
            text: text.into(),
            style_spans: Vec::new(),
            alignment: None,
        }
    }

    /// Attaches inline style spans to this cue.
    pub fn with_style_spans(mut self, style_spans: Vec<StyledSpan>) -> Self {
        self.style_spans = style_spans;
        self
    }

    /// Sets the ASS 9-point numpad alignment (`1..=9`).
    pub fn with_alignment(mut self, alignment: Option<u8>) -> Self {
        self.alignment = alignment;
        self
    }

    /// Returns `true` if the cue carries rich styling or non-default alignment.
    #[inline]
    pub fn is_styled(&self) -> bool {
        !self.style_spans.is_empty() || self.alignment.is_some()
    }

    /// Returns `true` if the cue is active at the specified presentation timestamp in milliseconds.
    #[inline]
    pub fn is_active_at(&self, pts_ms: i64) -> bool {
        self.start_ms <= pts_ms && pts_ms <= self.end_ms
    }

    /// Returns cue duration in milliseconds.
    #[inline]
    pub fn duration_ms(&self) -> i64 {
        (self.end_ms - self.start_ms).max(0)
    }
}

impl From<&syncverse_common::subtitles::SubtitleCue> for SubtitleCue {
    fn from(cue: &syncverse_common::subtitles::SubtitleCue) -> Self {
        Self {
            start_ms: cue.start.as_millis() as i64,
            end_ms: cue.end.as_millis() as i64,
            text: cue.text.clone(),
            style_spans: cue.style_spans.iter().map(StyledSpan::from).collect(),
            alignment: cue.alignment,
        }
    }
}

/// In-memory subtitle track representation for UI selection and rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrack {
    /// Unique track identifier or index.
    pub id: usize,
    /// Human-readable title or language name (e.g. "English (.srt)").
    pub title: String,
    /// Optional ISO 639 language code (e.g. "en", "ja").
    pub language: Option<String>,
    /// Chronologically ordered subtitle cues.
    pub cues: Vec<SubtitleCue>,
    /// Track format (e.g. "SRT", "VTT", "ASS", "SUB").
    pub format: String,
    /// Whether this track originated from an external file.
    pub is_external: bool,
}

impl SubtitleTrack {
    /// Constructs a new `SubtitleTrack`, ensuring cues are sorted in ascending order of `start_ms`.
    pub fn new(
        id: usize,
        title: impl Into<String>,
        language: Option<String>,
        mut cues: Vec<SubtitleCue>,
    ) -> Self {
        cues.sort_by_key(|c| c.start_ms);
        Self {
            id,
            title: title.into(),
            language,
            cues,
            format: "SRT".to_string(),
            is_external: false,
        }
    }

    /// Constructs a new `SubtitleTrack` with explicit format and origin.
    pub fn with_format_and_origin(
        id: usize,
        title: impl Into<String>,
        language: Option<String>,
        mut cues: Vec<SubtitleCue>,
        format: impl Into<String>,
        is_external: bool,
    ) -> Self {
        cues.sort_by_key(|c| c.start_ms);
        Self {
            id,
            title: title.into(),
            language,
            cues,
            format: format.into(),
            is_external,
        }
    }

    /// Adds a cue and maintains chronological ordering.
    pub fn add_cue(&mut self, cue: SubtitleCue) {
        let insert_idx = self.cues.partition_point(|c| c.start_ms <= cue.start_ms);
        self.cues.insert(insert_idx, cue);
    }

    /// Finds the first active cue at `effective_pts_ms`, if any.
    pub fn active_cue_at(&self, effective_pts_ms: i64) -> Option<&SubtitleCue> {
        find_active_cue(&self.cues, effective_pts_ms)
    }

    /// Finds the active cue text for a given PTS, concatenating overlapping cues if present.
    pub fn active_text_at(&self, effective_pts_ms: i64) -> Option<String> {
        find_active_cue_text(&self.cues, effective_pts_ms)
    }
}

/// Active subtitle track selection state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveSubtitleTrack {
    /// Subtitles disabled / Off.
    #[default]
    Off,
    /// Selected subtitle track by 0-based index.
    Track(usize),
}

/// Computes the effective subtitle presentation timestamp in milliseconds,
/// applying the user-configured subtitle delay offset:
///
/// `effective_pts_ms = (media_position_pts / 1_000_000) as i64 + subtitle_delay_ms`
#[inline]
pub fn compute_effective_pts(media_position_pts: u64, subtitle_delay_ms: i64) -> i64 {
    (media_position_pts / 1_000_000) as i64 + subtitle_delay_ms
}

/// Finds the active subtitle cue for a given presentation timestamp in milliseconds.
///
/// Uses binary search (`partition_point`) over cues sorted by `start_ms`
/// with $O(\log N)$ lookup performance.
pub fn find_active_cue(cues: &[SubtitleCue], pts_ms: i64) -> Option<&SubtitleCue> {
    if cues.is_empty() || pts_ms < 0 {
        return None;
    }

    let upper = cues.partition_point(|cue| cue.start_ms <= pts_ms);
    if upper == 0 {
        return None;
    }

    // Inspect backwards from candidate index
    for i in (0..upper).rev() {
        let cue = &cues[i];
        if cue.start_ms <= pts_ms && pts_ms <= cue.end_ms {
            return Some(cue);
        }
        // Early break: if cue start is far before pts_ms and end_ms is in the past,
        // no earlier cues with realistic durations can match.
        if pts_ms.saturating_sub(cue.start_ms) > 60_000 && cue.end_ms < pts_ms {
            break;
        }
    }

    None
}

/// Finds all active subtitle cues matching `pts_ms`, supporting overlapping cues.
pub fn find_active_cues(cues: &[SubtitleCue], pts_ms: i64) -> Vec<&SubtitleCue> {
    if cues.is_empty() || pts_ms < 0 {
        return Vec::new();
    }

    let upper = cues.partition_point(|cue| cue.start_ms <= pts_ms);
    if upper == 0 {
        return Vec::new();
    }

    let mut matches = Vec::new();
    for i in (0..upper).rev() {
        let cue = &cues[i];
        if cue.start_ms <= pts_ms && pts_ms <= cue.end_ms {
            matches.push(cue);
        }
        if pts_ms.saturating_sub(cue.start_ms) > 60_000 && cue.end_ms < pts_ms {
            break;
        }
    }

    matches.reverse();
    matches
}

/// Finds all active subtitle cues matching `pts_ms` and returns combined multiline text.
pub fn find_active_cue_text(cues: &[SubtitleCue], pts_ms: i64) -> Option<String> {
    let active = find_active_cues(cues, pts_ms);
    if active.is_empty() {
        None
    } else {
        Some(
            active
                .iter()
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }
}

/// One-click subtitle appearance presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubtitlePreset {
    /// Clean white text with a translucent dark pill and subtle shadow.
    #[default]
    Default,
    /// Classic broadcast yellow subtitles with crisp dark outline.
    ClassicYellow,
    /// High-contrast white text inside an opaque black box with subtle border.
    HighContrastBox,
    /// Soft cinema-style white subtitles with no background pill and strong drop shadow.
    CinemaShadow,
    /// Minimal transparent background with crisp outline only.
    MinimalOutline,
}

impl SubtitlePreset {
    /// Ordered list of all built-in subtitle presets.
    pub const ALL: [Self; 5] = [
        Self::Default,
        Self::ClassicYellow,
        Self::HighContrastBox,
        Self::CinemaShadow,
        Self::MinimalOutline,
    ];

    /// Human-readable preset display name.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::ClassicYellow => "Classic Yellow",
            Self::HighContrastBox => "High-Contrast Box",
            Self::CinemaShadow => "Cinema Shadow",
            Self::MinimalOutline => "Minimal Outline",
        }
    }

    /// Returns the [`SubtitleOverlayConfig`] corresponding to this preset.
    pub fn to_config(self) -> SubtitleOverlayConfig {
        SubtitleOverlayConfig::from_preset(self)
    }
}

impl SubtitleOverlayConfig {
    /// Constructs a [`SubtitleOverlayConfig`] from a built-in [`SubtitlePreset`].
    pub fn from_preset(preset: SubtitlePreset) -> Self {
        match preset {
            SubtitlePreset::Default => Self::default(),
            SubtitlePreset::ClassicYellow => Self {
                text_color: Color32::from_rgb(255, 224, 66),
                pill_background_color: Color32::TRANSPARENT,
                text_shadow_color: Color32::from_rgba_unmultiplied(0, 0, 0, 245),
                border_stroke: Stroke::NONE,
                enable_shadow: true,
                ..Self::default()
            },
            SubtitlePreset::HighContrastBox => Self {
                text_color: Color32::WHITE,
                pill_background_color: Color32::from_rgba_unmultiplied(0, 0, 0, 245),
                text_shadow_color: Color32::from_rgba_unmultiplied(0, 0, 0, 255),
                border_stroke: Stroke::new(1.0, Color32::from_rgb(82, 82, 91)),
                enable_shadow: true,
                ..Self::default()
            },
            SubtitlePreset::CinemaShadow => Self {
                text_color: Color32::from_rgb(248, 250, 252),
                pill_background_color: Color32::TRANSPARENT,
                text_shadow_color: Color32::from_rgba_unmultiplied(0, 0, 0, 235),
                border_stroke: Stroke::NONE,
                enable_shadow: true,
                font_scale_ratio: 0.038,
                ..Self::default()
            },
            SubtitlePreset::MinimalOutline => Self {
                text_color: Color32::from_rgb(244, 244, 245),
                pill_background_color: Color32::TRANSPARENT,
                text_shadow_color: Color32::from_rgba_unmultiplied(0, 0, 0, 210),
                border_stroke: Stroke::NONE,
                enable_shadow: true,
                font_scale_ratio: 0.032,
                ..Self::default()
            },
        }
    }
}

/// Configuration settings for subtitle overlay presentation.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleOverlayConfig {
    /// Bottom padding as a fraction of video height (default: 0.06 = 6%).
    pub bottom_padding_ratio: f32,
    /// Font size as a fraction of video height (default: 0.035 = 3.5%).
    pub font_scale_ratio: f32,
    /// Minimum font size in points (default: 14.0 pt).
    pub min_font_size: f32,
    /// Maximum font size in points (default: 36.0 pt).
    pub max_font_size: f32,
    /// Maximum width of subtitle block as a fraction of video width (default: 0.85 = 85%).
    pub max_width_ratio: f32,
    /// Horizontal and vertical padding inside the translucent pill.
    pub pill_padding: Vec2,
    /// Corner radius of the translucent pill.
    pub pill_corner_radius: u8,
    /// Background fill color for the translucent pill.
    pub pill_background_color: Color32,
    /// Primary high-contrast subtitle text color.
    pub text_color: Color32,
    /// Text drop shadow / outline color.
    pub text_shadow_color: Color32,
    /// Border stroke around the translucent pill.
    pub border_stroke: Stroke,
    /// Whether drop shadow rendering is enabled.
    pub enable_shadow: bool,
    /// Whether subtitles may render outside active video rect into letterbox margins.
    pub render_outside_video: bool,
}

impl Default for SubtitleOverlayConfig {
    fn default() -> Self {
        Self {
            bottom_padding_ratio: 0.065,
            font_scale_ratio: 0.035,
            min_font_size: 14.0,
            max_font_size: 36.0,
            max_width_ratio: 0.85,
            pill_padding: vec2(14.0, 6.0),
            pill_corner_radius: 6,
            pill_background_color: Color32::from_rgba_unmultiplied(0, 0, 0, 195),
            text_color: Color32::from_rgb(255, 255, 255),
            text_shadow_color: Color32::from_rgba_unmultiplied(0, 0, 0, 220),
            border_stroke: Stroke::NONE,
            enable_shadow: true,
            render_outside_video: false,
        }
    }
}

/// Borrowed RGBA8888 bitmap subtitle cue view for image-based subtitle formats (PGS, VobSub, DVB).
#[derive(Debug, Clone, Copy)]
pub struct SubtitleBitmapView<'a> {
    /// Tightly packed RGBA8888 pixel buffer (`width * height * 4` bytes).
    pub rgba: &'a [u8],
    /// Bitmap width in pixels.
    pub width: u32,
    /// Bitmap height in pixels.
    pub height: u32,
    /// Optional normalized top-left X coordinate in `[0.0, 1.0]` relative to `video_rect`.
    pub norm_x: Option<f32>,
    /// Optional normalized top-left Y coordinate in `[0.0, 1.0]` relative to `video_rect`.
    pub norm_y: Option<f32>,
    /// Optional reference video canvas width in pixels for proportional scaling.
    pub canvas_width: Option<u32>,
    /// Optional reference video canvas height in pixels for proportional scaling.
    pub canvas_height: Option<u32>,
    /// Cache key identifying the uploaded bitmap texture.
    pub cache_key: u64,
}

/// Owned RGBA8888 bitmap subtitle cue (PGS, VobSub, DVB) anchored relative to a video canvas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitmapSubtitleOverlay {
    /// Tightly packed RGBA8888 pixel buffer (`width * height * 4` bytes).
    pub rgba: std::sync::Arc<[u8]>,
    /// Bitmap width in pixels.
    pub width: u32,
    /// Bitmap height in pixels.
    pub height: u32,
    /// Horizontal offset in pixels inside the reference canvas.
    pub x: i32,
    /// Vertical offset in pixels inside the reference canvas.
    pub y: i32,
    /// Reference video canvas width in pixels.
    pub canvas_w: u32,
    /// Reference video canvas height in pixels.
    pub canvas_h: u32,
}

impl BitmapSubtitleOverlay {
    /// Borrows this owned overlay as a [`SubtitleBitmapView`] for [`SubtitleOverlay::render_bitmap`].
    pub fn as_view(&self, cache_key: u64) -> SubtitleBitmapView<'_> {
        let norm_x = if self.canvas_w > 0 {
            Some((self.x.max(0) as f32 / self.canvas_w as f32).clamp(0.0, 1.0))
        } else {
            None
        };
        let norm_y = if self.canvas_h > 0 {
            Some((self.y.max(0) as f32 / self.canvas_h as f32).clamp(0.0, 1.0))
        } else {
            None
        };
        SubtitleBitmapView {
            rgba: &self.rgba,
            width: self.width,
            height: self.height,
            norm_x,
            norm_y,
            canvas_width: (self.canvas_w > 0).then_some(self.canvas_w),
            canvas_height: (self.canvas_h > 0).then_some(self.canvas_h),
            cache_key,
        }
    }
}

/// Subtitle overlay rendering engine anchored strictly within the active video frame.
#[derive(Default)]
pub struct SubtitleOverlay {
    config: SubtitleOverlayConfig,
    bitmap_cache: std::cell::RefCell<Option<(u64, u32, u32, egui::TextureHandle)>>,
}

impl Clone for SubtitleOverlay {
    fn clone(&self) -> Self {
        Self {
            config: self.config.clone(),
            bitmap_cache: std::cell::RefCell::new(None),
        }
    }
}

impl std::fmt::Debug for SubtitleOverlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubtitleOverlay")
            .field("config", &self.config)
            .field("has_bitmap_cache", &self.bitmap_cache.borrow().is_some())
            .finish()
    }
}

impl SubtitleOverlay {
    /// Constructs a new `SubtitleOverlay` with default styling parameters.
    pub fn new() -> Self {
        Self {
            config: SubtitleOverlayConfig::default(),
            bitmap_cache: std::cell::RefCell::new(None),
        }
    }

    /// Constructs a new `SubtitleOverlay` with custom configuration.
    pub fn with_config(config: SubtitleOverlayConfig) -> Self {
        Self {
            config,
            bitmap_cache: std::cell::RefCell::new(None),
        }
    }

    /// Returns a shared reference to the current configuration.
    pub fn config(&self) -> &SubtitleOverlayConfig {
        &self.config
    }

    /// Returns a mutable reference to the configuration for customization.
    pub fn config_mut(&mut self) -> &mut SubtitleOverlayConfig {
        &mut self.config
    }

    /// Computes the proportional font size in points for a given video frame height.
    #[inline]
    pub fn compute_font_size(&self, video_height: f32) -> f32 {
        (video_height * self.config.font_scale_ratio)
            .clamp(self.config.min_font_size, self.config.max_font_size)
    }

    /// Renders subtitle text anchored inside `video_rect` using an `egui::Ui`.
    pub fn render(&self, ui: &mut Ui, video_rect: Rect, text: &str) -> Option<Rect> {
        if self.config.render_outside_video {
            self.render_with_painter(ui.painter(), video_rect, text)
        } else {
            if video_rect.width() <= 0.0 || video_rect.height() <= 0.0 {
                return None;
            }
            let clipped = ui.painter_at(video_rect);
            self.render_with_painter(&clipped, video_rect, text)
        }
    }

    /// Renders an RGBA8888 bitmap subtitle cue (PGS, VobSub, DVB) proportionally inside `video_rect`.
    ///
    /// Caches the uploaded GPU texture internally by `(cache_key, width, height)` so repeated frames
    /// reuse the existing `egui::TextureHandle` without redundant texture uploads.
    pub fn render_bitmap(
        &self,
        ui: &mut Ui,
        video_rect: Rect,
        bitmap: SubtitleBitmapView<'_>,
    ) -> Option<Rect> {
        if bitmap.width == 0
            || bitmap.height == 0
            || video_rect.width() <= 0.0
            || video_rect.height() <= 0.0
        {
            return None;
        }

        let expected_len = (bitmap.width as usize)
            .checked_mul(bitmap.height as usize)
            .and_then(|n| n.checked_mul(4))?;
        if bitmap.rgba.len() < expected_len {
            return None;
        }

        let tex_id = {
            let mut cache = self.bitmap_cache.borrow_mut();
            let hit = cache.as_ref().is_some_and(|(k, w, h, _)| {
                *k == bitmap.cache_key && *w == bitmap.width && *h == bitmap.height
            });
            if hit {
                cache.as_ref().map(|(_, _, _, handle)| handle.id())
            } else {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [bitmap.width as usize, bitmap.height as usize],
                    &bitmap.rgba[..expected_len],
                );
                let handle = ui.ctx().load_texture(
                    "syncverse_subtitle_bitmap",
                    image,
                    egui::TextureOptions::LINEAR,
                );
                let id = handle.id();
                *cache = Some((bitmap.cache_key, bitmap.width, bitmap.height, handle));
                Some(id)
            }
        }?;

        let (mut draw_w, mut draw_h) = match (bitmap.canvas_width, bitmap.canvas_height) {
            (Some(cw), Some(ch)) if cw > 0 && ch > 0 => {
                let scale = (video_rect.width() / cw as f32).min(video_rect.height() / ch as f32);
                (bitmap.width as f32 * scale, bitmap.height as f32 * scale)
            }
            _ => (bitmap.width as f32, bitmap.height as f32),
        };

        if draw_w > video_rect.width() || draw_h > video_rect.height() {
            let fit_scale = (video_rect.width() / draw_w).min(video_rect.height() / draw_h);
            draw_w *= fit_scale;
            draw_h *= fit_scale;
        }

        if draw_w <= 0.0 || draw_h <= 0.0 {
            return None;
        }

        let desired_x = match bitmap.norm_x {
            Some(nx) => video_rect.left() + nx.clamp(0.0, 1.0) * video_rect.width(),
            None => video_rect.center().x - draw_w * 0.5,
        };
        let desired_y = match bitmap.norm_y {
            Some(ny) => video_rect.top() + ny.clamp(0.0, 1.0) * video_rect.height(),
            None => {
                let bottom_pad = (video_rect.height() * self.config.bottom_padding_ratio).max(4.0);
                video_rect.bottom() - bottom_pad - draw_h
            }
        };

        let max_x = (video_rect.right() - draw_w).max(video_rect.left());
        let max_y = (video_rect.bottom() - draw_h).max(video_rect.top());
        let clamped_x = desired_x.clamp(video_rect.left(), max_x);
        let clamped_y = desired_y.clamp(video_rect.top(), max_y);

        let dest_rect = Rect::from_min_size(pos2(clamped_x, clamped_y), vec2(draw_w, draw_h))
            .intersect(video_rect);
        if dest_rect.width() <= 0.0 || dest_rect.height() <= 0.0 {
            return None;
        }

        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        ui.painter_at(video_rect)
            .image(tex_id, dest_rect, uv, Color32::WHITE);

        Some(dest_rect)
    }

    /// Renders subtitle text anchored strictly inside `video_rect` using an `egui::Painter`.
    ///
    /// Invariants enforced:
    /// - Anchored strictly inside active `video_rect` placed near bottom with `bottom_padding_ratio`.
    /// - Pill bounding box is strictly clamped within `video_rect` (never spills into letterbox/pillarbox margins).
    /// - GPU scissor clip rect is applied to prevent any raster leakage.
    /// - Proportional font size clamped between `min_font_size` (14pt) and `max_font_size` (36pt).
    /// - High-contrast text on dark translucent pill background with crisp multi-tap outline and drop shadow.
    pub fn render_with_painter(
        &self,
        painter: &Painter,
        video_rect: Rect,
        text: &str,
    ) -> Option<Rect> {
        let trimmed = text.trim();
        if trimmed.is_empty() || video_rect.width() <= 0.0 || video_rect.height() <= 0.0 {
            return None;
        }

        // 1. Calculate proportional font size clamped to [min_font_size, max_font_size]
        let font_size = self.compute_font_size(video_rect.height());
        let font_id = FontId::proportional(font_size);

        // 2. Maximum text wrap width inside video_rect (accounting for pill padding)
        let max_wrap_width = (video_rect.width() * self.config.max_width_ratio
            - self.config.pill_padding.x * 2.0)
            .max(40.0);

        // 3. Lay out text into galley to determine exact multiline dimensions
        let galley = painter.layout(
            trimmed.to_string(),
            font_id,
            self.config.text_color,
            max_wrap_width,
        );

        let text_size = galley.size();
        let pill_size = text_size + self.config.pill_padding * 2.0;

        // 4. Calculate bottom-anchored positioning
        let bottom_pad = (video_rect.height() * self.config.bottom_padding_ratio).max(4.0);
        let pill_center_x = video_rect.center().x;
        let pill_bottom_y = video_rect.bottom() - bottom_pad;

        let desired_min_x = pill_center_x - pill_size.x / 2.0;
        let desired_max_x = pill_center_x + pill_size.x / 2.0;
        let desired_min_y = pill_bottom_y - pill_size.y;
        let desired_max_y = pill_bottom_y;

        // 5. Strictly clamp pill bounds inside video_rect (top-edge & height clamped)
        let (pill_rect, clipped_painter) = if self.config.render_outside_video {
            let r = Rect::from_min_max(
                pos2(desired_min_x.round(), desired_min_y.round()),
                pos2(desired_max_x.round(), desired_max_y.round()),
            );
            if r.width() <= 0.0 || r.height() <= 0.0 {
                return None;
            }
            (r, painter.clone())
        } else {
            let r_min_x = desired_min_x.round().max(video_rect.left());
            let r_max_x = desired_max_x.round().min(video_rect.right());
            let r_min_y = desired_min_y.round().max(video_rect.top());
            let r_max_y = desired_max_y.round().min(video_rect.bottom());
            if r_min_x >= r_max_x || r_min_y >= r_max_y {
                return None;
            }
            let r = Rect::from_min_max(pos2(r_min_x, r_min_y), pos2(r_max_x, r_max_y))
                .intersect(video_rect);
            if r.width() <= 0.0 || r.height() <= 0.0 {
                return None;
            }
            (r, painter.with_clip_rect(video_rect))
        };

        // 7. Draw dark translucent background pill
        let corner_radius = CornerRadius::same(self.config.pill_corner_radius);
        clipped_painter.rect_filled(
            pill_rect,
            corner_radius,
            self.config.pill_background_color,
        );

        if self.config.border_stroke != Stroke::NONE {
            clipped_painter.rect_stroke(
                pill_rect,
                corner_radius,
                self.config.border_stroke,
                StrokeKind::Inside,
            );
        }

        // 8. Text position centered inside pill_rect with integer pixel snapping and top-edge guard
        let text_pos = pos2(
            (pill_rect.center().x - text_size.x / 2.0)
                .max(pill_rect.left())
                .round(),
            (pill_rect.center().y - text_size.y / 2.0)
                .max(pill_rect.top())
                .round(),
        );

        // 9. Render crisp VLC multi-tap outline + drop shadow for bright scenes / 0% background opacity
        if self.config.enable_shadow {
            const OUTLINE_OFFSETS: [Vec2; 5] = [
                vec2(-1.0, 0.0),
                vec2(1.0, 0.0),
                vec2(0.0, -1.0),
                vec2(0.0, 1.0),
                vec2(1.5, 1.5),
            ];
            for offset in OUTLINE_OFFSETS {
                clipped_painter.galley(
                    text_pos + offset,
                    galley.clone(),
                    self.config.text_shadow_color,
                );
            }
        }

        // 10. Render high-contrast main subtitle text
        clipped_painter.galley(text_pos, galley, self.config.text_color);

        Some(pill_rect)
    }

    /// Renders a [`SubtitleCue`] anchored inside `video_rect`, supporting inline
    /// [`StyledSpan`] formatting (bold/italic/underline/color) via [`egui::text::LayoutJob`]
    /// and 9-point ASS numpad alignment (`\an1..9`). Falls back cleanly to plain-text
    /// [`Self::render`] when the cue carries no style spans or explicit alignment.
    pub fn render_cue(&self, ui: &mut Ui, video_rect: Rect, cue: &SubtitleCue) -> Option<Rect> {
        if self.config.render_outside_video {
            self.render_cue_with_painter(ui.painter(), video_rect, cue)
        } else {
            if video_rect.width() <= 0.0 || video_rect.height() <= 0.0 {
                return None;
            }
            let clipped = ui.painter_at(video_rect);
            self.render_cue_with_painter(&clipped, video_rect, cue)
        }
    }

    /// Renders a [`SubtitleCue`] using an `egui::Painter`, applying inline styling and
    /// 9-point ASS numpad positioning (`\an1..9`) clamped strictly inside `video_rect`.
    pub fn render_cue_with_painter(
        &self,
        painter: &Painter,
        video_rect: Rect,
        cue: &SubtitleCue,
    ) -> Option<Rect> {
        if !cue.is_styled() {
            return self.render_with_painter(painter, video_rect, &cue.text);
        }
        if video_rect.width() <= 0.0 || video_rect.height() <= 0.0 {
            return None;
        }

        let font_size = self.compute_font_size(video_rect.height());
        let max_wrap_width = (video_rect.width() * self.config.max_width_ratio
            - self.config.pill_padding.x * 2.0)
            .max(40.0);

        let mut job = egui::text::LayoutJob::default();
        job.wrap.max_width = max_wrap_width;

        let mut has_visible_text = false;
        if cue.style_spans.is_empty() {
            let trimmed = cue.text.trim();
            if !trimmed.is_empty() {
                has_visible_text = true;
                job.append(
                    trimmed,
                    0.0,
                    egui::TextFormat {
                        font_id: FontId::proportional(font_size),
                        color: self.config.text_color,
                        ..Default::default()
                    },
                );
            }
        } else {
            for span in &cue.style_spans {
                if span.text.is_empty() {
                    continue;
                }
                if !span.text.trim().is_empty() {
                    has_visible_text = true;
                }
                let span_color = match span.color {
                    Some([r, g, b, a]) => Color32::from_rgba_unmultiplied(r, g, b, a),
                    None => self.config.text_color,
                };
                let span_font_size = if span.bold {
                    (font_size * 1.04).min(self.config.max_font_size + 2.0)
                } else {
                    font_size
                };
                job.append(
                    &span.text,
                    0.0,
                    egui::TextFormat {
                        font_id: FontId::proportional(span_font_size),
                        color: span_color,
                        italics: span.italic,
                        underline: if span.underline {
                            Stroke::new(1.0, span_color)
                        } else {
                            Stroke::NONE
                        },
                        ..Default::default()
                    },
                );
            }
        }

        if !has_visible_text {
            return None;
        }

        let galley = painter.layout_job(job.clone());
        let text_size = galley.size();
        let pill_size = text_size + self.config.pill_padding * 2.0;

        let pad_y = (video_rect.height() * self.config.bottom_padding_ratio).max(4.0);
        let pad_x = (video_rect.width() * 0.04).max(4.0);

        // ASS numpad grid:
        //   7 (top-left)    8 (top-center)    9 (top-right)
        //   4 (mid-left)    5 (mid-center)    6 (mid-right)
        //   1 (bot-left)    2 (bot-center)    3 (bot-right)
        let alignment = cue.alignment.unwrap_or(2);
        let (desired_min_x, desired_min_y) = match alignment {
            1 => (video_rect.left() + pad_x, video_rect.bottom() - pad_y - pill_size.y),
            3 => (video_rect.right() - pad_x - pill_size.x, video_rect.bottom() - pad_y - pill_size.y),
            4 => (video_rect.left() + pad_x, video_rect.center().y - pill_size.y * 0.5),
            5 => (video_rect.center().x - pill_size.x * 0.5, video_rect.center().y - pill_size.y * 0.5),
            6 => (video_rect.right() - pad_x - pill_size.x, video_rect.center().y - pill_size.y * 0.5),
            7 => (video_rect.left() + pad_x, video_rect.top() + pad_y),
            8 => (video_rect.center().x - pill_size.x * 0.5, video_rect.top() + pad_y),
            9 => (video_rect.right() - pad_x - pill_size.x, video_rect.top() + pad_y),
            _ => (video_rect.center().x - pill_size.x * 0.5, video_rect.bottom() - pad_y - pill_size.y),
        };
        let desired_max_x = desired_min_x + pill_size.x;
        let desired_max_y = desired_min_y + pill_size.y;

        let (pill_rect, clipped_painter) = if self.config.render_outside_video {
            let r = Rect::from_min_max(
                pos2(desired_min_x.round(), desired_min_y.round()),
                pos2(desired_max_x.round(), desired_max_y.round()),
            );
            if r.width() <= 0.0 || r.height() <= 0.0 {
                return None;
            }
            (r, painter.clone())
        } else {
            let r_min_x = desired_min_x.round().max(video_rect.left());
            let r_max_x = desired_max_x.round().min(video_rect.right());
            let r_min_y = desired_min_y.round().max(video_rect.top());
            let r_max_y = desired_max_y.round().min(video_rect.bottom());
            if r_min_x >= r_max_x || r_min_y >= r_max_y {
                return None;
            }
            let r = Rect::from_min_max(pos2(r_min_x, r_min_y), pos2(r_max_x, r_max_y))
                .intersect(video_rect);
            if r.width() <= 0.0 || r.height() <= 0.0 {
                return None;
            }
            (r, painter.with_clip_rect(video_rect))
        };

        let corner_radius = CornerRadius::same(self.config.pill_corner_radius);
        clipped_painter.rect_filled(
            pill_rect,
            corner_radius,
            self.config.pill_background_color,
        );
        if self.config.border_stroke != Stroke::NONE {
            clipped_painter.rect_stroke(
                pill_rect,
                corner_radius,
                self.config.border_stroke,
                StrokeKind::Inside,
            );
        }

        let text_pos = pos2(
            (pill_rect.center().x - text_size.x / 2.0)
                .max(pill_rect.left())
                .round(),
            (pill_rect.center().y - text_size.y / 2.0)
                .max(pill_rect.top())
                .round(),
        );

        if self.config.enable_shadow {
            let mut shadow_job = job;
            for section in &mut shadow_job.sections {
                section.format.color = self.config.text_shadow_color;
                section.format.underline = Stroke::NONE;
            }
            let shadow_galley = clipped_painter.layout_job(shadow_job);
            const OUTLINE_OFFSETS: [Vec2; 5] = [
                vec2(-1.0, 0.0),
                vec2(1.0, 0.0),
                vec2(0.0, -1.0),
                vec2(0.0, 1.0),
                vec2(1.5, 1.5),
            ];
            for offset in OUTLINE_OFFSETS {
                clipped_painter.galley(
                    text_pos + offset,
                    shadow_galley.clone(),
                    self.config.text_shadow_color,
                );
            }
        }

        clipped_painter.galley(text_pos, galley, self.config.text_color);

        Some(pill_rect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subtitle_cue_basic_timing() {
        let cue = SubtitleCue::new(1000, 3000, "Hello world");
        assert_eq!(cue.start_ms, 1000);
        assert_eq!(cue.end_ms, 3000);
        assert_eq!(cue.text, "Hello world");
        assert_eq!(cue.duration_ms(), 2000);

        // Before start
        assert!(!cue.is_active_at(999));
        // At start
        assert!(cue.is_active_at(1000));
        // Inside interval
        assert!(cue.is_active_at(2000));
        // At end
        assert!(cue.is_active_at(3000));
        // After end
        assert!(!cue.is_active_at(3001));
    }

    #[test]
    fn test_compute_effective_pts() {
        // media_position_pts in nanoseconds
        let pts_ns = 2_500_000_000u64; // 2,500 ms
        let delay_ms = 0i64;
        assert_eq!(compute_effective_pts(pts_ns, delay_ms), 2500);

        // Positive delay offset (+250ms)
        assert_eq!(compute_effective_pts(pts_ns, 250), 2750);

        // Negative delay offset (-500ms)
        assert_eq!(compute_effective_pts(pts_ns, -500), 2000);

        // Zero timestamp with negative delay
        assert_eq!(compute_effective_pts(0, -100), -100);
    }

    #[test]
    fn test_binary_search_empty_cues() {
        let cues: Vec<SubtitleCue> = Vec::new();
        assert_eq!(find_active_cue(&cues, 1000), None);
        assert_eq!(find_active_cues(&cues, 1000), Vec::<&SubtitleCue>::new());
        assert_eq!(find_active_cue_text(&cues, 1000), None);
    }

    #[test]
    fn test_binary_search_sequential_cues() {
        let cues = vec![
            SubtitleCue::new(1000, 2000, "First cue"),
            SubtitleCue::new(2500, 4000, "Second cue"),
            SubtitleCue::new(5000, 7000, "Third cue"),
            SubtitleCue::new(8000, 9500, "Fourth cue"),
        ];

        // Before first cue
        assert_eq!(find_active_cue(&cues, 500), None);

        // First cue boundary
        assert_eq!(
            find_active_cue(&cues, 1000).map(|c| c.text.as_str()),
            Some("First cue")
        );
        assert_eq!(
            find_active_cue(&cues, 1500).map(|c| c.text.as_str()),
            Some("First cue")
        );
        assert_eq!(
            find_active_cue(&cues, 2000).map(|c| c.text.as_str()),
            Some("First cue")
        );

        // Gap between first and second cue
        assert_eq!(find_active_cue(&cues, 2001), None);
        assert_eq!(find_active_cue(&cues, 2499), None);

        // Second cue
        assert_eq!(
            find_active_cue(&cues, 3000).map(|c| c.text.as_str()),
            Some("Second cue")
        );

        // Third cue
        assert_eq!(
            find_active_cue(&cues, 6000).map(|c| c.text.as_str()),
            Some("Third cue")
        );

        // Fourth cue boundary
        assert_eq!(
            find_active_cue(&cues, 9500).map(|c| c.text.as_str()),
            Some("Fourth cue")
        );

        // After all cues
        assert_eq!(find_active_cue(&cues, 9501), None);
        assert_eq!(find_active_cue(&cues, 15000), None);
    }

    #[test]
    fn test_binary_search_large_cue_list_efficiency() {
        // Create 2,000 cues simulating a feature-length film (2 hours)
        let mut cues = Vec::with_capacity(2000);
        for i in 0..2000 {
            let start = i * 3500;
            let end = start + 2500;
            cues.push(SubtitleCue::new(start, end, format!("Cue #{}", i)));
        }

        // Test random access points
        for i in (0..2000).step_by(137) {
            let mid_pts = i * 3500 + 1250;
            let found = find_active_cue(&cues, mid_pts);
            assert!(found.is_some());
            assert_eq!(found.unwrap().text, format!("Cue #{}", i));
        }

        // Test in-between gaps
        for i in (0..1999).step_by(143) {
            let gap_pts = i * 3500 + 3000;
            let found = find_active_cue(&cues, gap_pts);
            assert!(found.is_none());
        }
    }

    #[test]
    fn test_overlapping_cues_detection_and_text_join() {
        let cues = vec![
            SubtitleCue::new(1000, 5000, "Speaker 1: Hi"),
            SubtitleCue::new(2000, 4000, "Speaker 2: Hello!"),
            SubtitleCue::new(6000, 8000, "Speaker 1: Bye"),
        ];

        // At 1500: only speaker 1
        assert_eq!(
            find_active_cue_text(&cues, 1500),
            Some("Speaker 1: Hi".to_string())
        );

        // At 3000: both speakers
        assert_eq!(
            find_active_cue_text(&cues, 3000),
            Some("Speaker 1: Hi\nSpeaker 2: Hello!".to_string())
        );

        // At 4500: only speaker 1
        assert_eq!(
            find_active_cue_text(&cues, 4500),
            Some("Speaker 1: Hi".to_string())
        );

        // At 5500: none
        assert_eq!(find_active_cue_text(&cues, 5500), None);

        // At 7000: only speaker 1 Bye
        assert_eq!(
            find_active_cue_text(&cues, 7000),
            Some("Speaker 1: Bye".to_string())
        );
    }

    #[test]
    fn test_subtitle_track_management() {
        let mut track = SubtitleTrack::new(
            1,
            "English (.srt)",
            Some("en".to_string()),
            vec![
                SubtitleCue::new(2000, 3000, "Later cue"),
                SubtitleCue::new(1000, 1500, "Earlier cue"),
            ],
        );

        // Verify sorted ordering
        assert_eq!(track.cues[0].start_ms, 1000);
        assert_eq!(track.cues[1].start_ms, 2000);

        // Add middle cue
        track.add_cue(SubtitleCue::new(1600, 1900, "Middle cue"));
        assert_eq!(track.cues.len(), 3);
        assert_eq!(track.cues[1].text, "Middle cue");

        // Active text lookup
        assert_eq!(track.active_text_at(1200), Some("Earlier cue".to_string()));
        assert_eq!(track.active_text_at(1700), Some("Middle cue".to_string()));
        assert_eq!(track.active_text_at(2500), Some("Later cue".to_string()));
        assert_eq!(track.active_text_at(3500), None);
    }

    #[test]
    fn test_font_size_scaling_and_clamping() {
        let overlay = SubtitleOverlay::new();

        // 360p video: 360 * 0.035 = 12.6 -> clamped to min 14.0
        assert_eq!(overlay.compute_font_size(360.0), 14.0);

        // 480p video: 480 * 0.035 = 16.8
        let fs_480 = overlay.compute_font_size(480.0);
        assert!((fs_480 - 16.8).abs() < 1e-4);

        // 720p video: 720 * 0.035 = 25.2
        let fs_720 = overlay.compute_font_size(720.0);
        assert!((fs_720 - 25.2).abs() < 1e-4);

        // 1080p video: 1080 * 0.035 = 37.8 -> clamped to max 36.0
        assert_eq!(overlay.compute_font_size(1080.0), 36.0);

        // 4K video (2160p): 2160 * 0.035 = 75.6 -> clamped to max 36.0
        assert_eq!(overlay.compute_font_size(2160.0), 36.0);
    }

    #[test]
    fn test_delay_offset_calculation() {
        let base_pts = 10_000_000_000u64; // 10,000 ms

        // Advance subtitles by 200ms (subtitle appears earlier)
        let effective_advanced = compute_effective_pts(base_pts, 200);
        assert_eq!(effective_advanced, 10200);

        // Delay subtitles by 200ms (subtitle appears later)
        let effective_delayed = compute_effective_pts(base_pts, -200);
        assert_eq!(effective_delayed, 9800);
    }

    #[test]
    fn test_subtitle_overlay_rendering_inside_video_rect() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let overlay = SubtitleOverlay::new();

            // 1. Normal 16:9 video rect positioned inside letterboxed screen
            let video_rect = Rect::from_min_size(pos2(100.0, 50.0), vec2(1280.0, 720.0));
            let pill = overlay.render(ui, video_rect, "Synchronized Desktop Player Subtitle");
            assert!(pill.is_some());
            let pill_rect = pill.unwrap();

            // Verification 1: Subtitle must NEVER render outside video_rect
            assert!(video_rect.contains_rect(pill_rect));

            // Verification 2: Anchored near the bottom with 5-8% padding
            let bottom_distance = video_rect.bottom() - pill_rect.bottom();
            let pad_ratio = bottom_distance / video_rect.height();
            assert!((0.05..=0.08).contains(&pad_ratio), "pad_ratio was {}", pad_ratio);

            // Verification 3: Centered horizontally inside video_rect
            assert!((pill_rect.center().x - video_rect.center().x).abs() < 1.0);

            // Verification 4: Empty string returns None (clearing display)
            assert_eq!(overlay.render(ui, video_rect, ""), None);
            assert_eq!(overlay.render(ui, video_rect, "   "), None);

            // Verification 5: Degenerate video_rect returns None
            let zero_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(0.0, 0.0));
            assert_eq!(overlay.render(ui, zero_rect, "Hello"), None);

            // Verification 6: Multiline text rendering
            let multiline = "Line 1: First speaker speech\nLine 2: Second speaker answer";
            let ml_pill = overlay.render(ui, video_rect, multiline);
            assert!(ml_pill.is_some());
            assert!(video_rect.contains_rect(ml_pill.unwrap()));

            // Verification 7: Ultra-wide subtitle is clamped to max width and stays inside video_rect
            let long_text = "This is a very long subtitle line that is guaranteed to test the text wrapping boundaries of the video overlay component and ensure it does not overflow horizontally outside the bounds of the video viewport rect.";
            let long_pill = overlay.render(ui, video_rect, long_text);
            assert!(long_pill.is_some());
            let long_rect = long_pill.unwrap();
            assert!(video_rect.contains_rect(long_rect));
            assert!(long_rect.width() <= video_rect.width() * overlay.config.max_width_ratio + 1.0);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn test_subtitle_overlay_various_aspect_ratios() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let overlay = SubtitleOverlay::new();

            // Test 4:3 aspect ratio
            let rect_4_3 = Rect::from_min_size(pos2(200.0, 50.0), vec2(960.0, 720.0));
            let pill_4_3 = overlay.render(ui, rect_4_3, "4:3 Classic Aspect").unwrap();
            assert!(rect_4_3.contains_rect(pill_4_3));

            // Test 21:9 ultrawide aspect ratio
            let rect_21_9 = Rect::from_min_size(pos2(50.0, 100.0), vec2(1680.0, 720.0));
            let pill_21_9 = overlay.render(ui, rect_21_9, "21:9 Ultrawide Aspect").unwrap();
            assert!(rect_21_9.contains_rect(pill_21_9));

            // Test 1:1 square aspect ratio
            let rect_1_1 = Rect::from_min_size(pos2(300.0, 50.0), vec2(600.0, 600.0));
            let pill_1_1 = overlay.render(ui, rect_1_1, "1:1 Square Aspect").unwrap();
            assert!(rect_1_1.contains_rect(pill_1_1));

            // Test 9:16 vertical portrait mobile aspect ratio
            let rect_portrait = Rect::from_min_size(pos2(400.0, 50.0), vec2(405.0, 720.0));
            let pill_portrait = overlay.render(ui, rect_portrait, "Vertical Video").unwrap();
            assert!(rect_portrait.contains_rect(pill_portrait));
        });
        output.textures_delta.clear();
    }

    #[test]
    fn test_subtitle_overlay_top_edge_clamping_on_tiny_viewports() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let cfg = SubtitleOverlayConfig {
                font_scale_ratio: 0.035 * 2.0,
                min_font_size: 28.0,
                max_font_size: 72.0,
                pill_background_color: Color32::TRANSPARENT,
                ..Default::default()
            };
            let overlay = SubtitleOverlay::with_config(cfg);

            let tiny_rect = Rect::from_min_size(pos2(12.3, 15.7), vec2(180.0, 64.0));
            let multiline = "Line 1: Huge 2.0x text\nLine 2: Must stay clamped\nLine 3: Inside tiny viewport";
            let pill = overlay.render(ui, tiny_rect, multiline).unwrap();
            assert!(
                tiny_rect.contains_rect(pill),
                "Pill {:?} escaped tiny viewport {:?}",
                pill,
                tiny_rect
            );
            assert!(pill.top() >= tiny_rect.top());
            assert!(pill.height() <= tiny_rect.height());
        });
        output.textures_delta.clear();
    }

    #[test]
    fn test_subtitle_overlay_bitmap_rendering_and_texture_cache_reuse() {
        let ctx = egui::Context::default();
        let overlay = SubtitleOverlay::new();
        let video_rect = Rect::from_min_size(pos2(40.0, 20.0), vec2(640.0, 360.0));
        let rgba = vec![255u8; 200 * 50 * 4];

        // Frame 1: Initial bitmap upload (cache_key = 1)
        let mut out1 = ctx.run_ui(Default::default(), |ui| {
            let view = SubtitleBitmapView {
                rgba: &rgba,
                width: 200,
                height: 50,
                norm_x: None,
                norm_y: None,
                canvas_width: Some(1920),
                canvas_height: Some(1080),
                cache_key: 1,
            };
            let rect = overlay.render_bitmap(ui, video_rect, view).unwrap();
            assert!(video_rect.contains_rect(rect));
            // 1920x1080 -> 640x360 = 1/3 scale => 200/3 x 50/3
            assert!((rect.width() / rect.height() - 4.0).abs() < 0.05);
        });
        let uploads_frame1 = out1
            .textures_delta
            .set
            .iter()
            .filter(|(id, _)| matches!(id, egui::TextureId::Managed(n) if *n > 0))
            .count();
        assert_eq!(uploads_frame1, 1, "First render must upload bitmap texture");
        out1.textures_delta.clear();

        // Frame 2: Same cache_key -> reuses cached TextureHandle (0 new uploads)
        let mut out2 = ctx.run_ui(Default::default(), |ui| {
            let view = SubtitleBitmapView {
                rgba: &rgba,
                width: 200,
                height: 50,
                norm_x: Some(0.95),
                norm_y: Some(0.95),
                canvas_width: None,
                canvas_height: None,
                cache_key: 1,
            };
            let rect = overlay.render_bitmap(ui, video_rect, view).unwrap();
            assert!(video_rect.contains_rect(rect));
        });
        let uploads_frame2 = out2
            .textures_delta
            .set
            .iter()
            .filter(|(id, _)| matches!(id, egui::TextureId::Managed(n) if *n > 0))
            .count();
        assert_eq!(uploads_frame2, 0, "Repeated render with same cache_key must reuse texture");
        out2.textures_delta.clear();

        // Frame 3: New cache_key -> uploads new texture
        let mut out3 = ctx.run_ui(Default::default(), |ui| {
            let view = SubtitleBitmapView {
                rgba: &rgba,
                width: 200,
                height: 50,
                norm_x: None,
                norm_y: None,
                canvas_width: Some(1920),
                canvas_height: Some(1080),
                cache_key: 2,
            };
            let rect = overlay.render_bitmap(ui, video_rect, view).unwrap();
            assert!(video_rect.contains_rect(rect));
        });
        let uploads_frame3 = out3
            .textures_delta
            .set
            .iter()
            .filter(|(id, _)| matches!(id, egui::TextureId::Managed(n) if *n > 0))
            .count();
        assert_eq!(uploads_frame3, 1, "New cache_key must upload updated bitmap texture");
        out3.textures_delta.clear();

        // Invalid / degenerate buffer returns None
        let mut out4 = ctx.run_ui(Default::default(), |ui| {
            let bad = SubtitleBitmapView {
                rgba: &[0u8; 4],
                width: 100,
                height: 100,
                norm_x: None,
                norm_y: None,
                canvas_width: None,
                canvas_height: None,
                cache_key: 3,
            };
            assert_eq!(overlay.render_bitmap(ui, video_rect, bad), None);
        });
        out4.textures_delta.clear();
    }
}
