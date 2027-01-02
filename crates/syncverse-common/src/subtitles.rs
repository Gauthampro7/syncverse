//! Subtitle data models, cue definitions, and track representations for synchronized media playback.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::time::MediaTime;

/// Minimum allowed relative font size scale factor for inline `\fs` overrides.
pub const MIN_FONT_SIZE_SCALE: f32 = 0.25;

/// Maximum allowed relative font size scale factor for inline `\fs` overrides.
pub const MAX_FONT_SIZE_SCALE: f32 = 4.0;

/// Returns canonical IEEE-754 bit patterns for `f32` so structs containing normalized
/// floating-point coordinates satisfy `Eq` and `Hash` invariants (`-0.0 == +0.0`, NaN canonical).
#[inline]
fn canonical_f32_bits(v: f32) -> u32 {
    if v.is_nan() {
        f32::NAN.to_bits()
    } else if v == 0.0 {
        0.0f32.to_bits()
    } else {
        v.to_bits()
    }
}

/// Origin source of a subtitle track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SubtitleSource {
    /// Subtitle stream embedded within a multimedia container (e.g., Matroska, MP4).
    #[default]
    Embedded,
    /// Subtitle track loaded from an external file (e.g., .srt, .vtt, .ass).
    External,
}

impl std::fmt::Display for SubtitleSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Embedded => write!(f, "Embedded"),
            Self::External => write!(f, "External"),
        }
    }
}

/// Decoded rasterized RGBA subtitle bitmap (e.g., DVD VobSub, PGS, or DVB bitmap subtitle).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SubtitleBitmap {
    /// Horizontal offset on the video canvas in pixels.
    pub x: u32,
    /// Vertical offset on the video canvas in pixels.
    pub y: u32,
    /// Width of the bitmap rectangle in pixels.
    pub width: u32,
    /// Height of the bitmap rectangle in pixels.
    pub height: u32,
    /// Reference video canvas width in pixels (`0` if unspecified).
    pub canvas_width: u32,
    /// Reference video canvas height in pixels (`0` if unspecified).
    pub canvas_height: u32,
    /// Packed 32-bit RGBA pixel data (`width * height * 4` bytes).
    pub rgba: Arc<[u8]>,
}

/// A contiguous run of subtitle text sharing uniform inline formatting attributes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct SubtitleTextSpan {
    /// Display text payload for this styled run.
    pub text: String,
    /// Whether bold emphasis is active (`{\b1}` or `<b>`).
    pub bold: bool,
    /// Whether italic emphasis is active (`{\i1}` or `<i>`).
    pub italic: bool,
    /// Whether underline decoration is active (`{\u1}` or `<u>`).
    pub underline: bool,
    /// Optional foreground RGBA color (`[r, g, b, a]`), where `a = 255` is fully opaque.
    pub color_rgba: Option<[u8; 4]>,
}

/// Linear screen-space motion animation (`\move(x1,y1,x2,y2[,t1,t2])`) in normalized
/// `[0.0, 1.0]` PlayRes coordinates.
#[derive(Debug, Clone, Copy)]
pub struct SubtitleMove {
    /// Starting normalized horizontal coordinate (`0.0` = left, `1.0` = right).
    pub x1: f32,
    /// Starting normalized vertical coordinate (`0.0` = top, `1.0` = bottom).
    pub y1: f32,
    /// Ending normalized horizontal coordinate (`0.0` = left, `1.0` = right).
    pub x2: f32,
    /// Ending normalized vertical coordinate (`0.0` = top, `1.0` = bottom).
    pub y2: f32,
    /// Optional animation start offset relative to cue start, in milliseconds (defaults to `0`).
    pub t1_ms: Option<u32>,
    /// Optional animation end offset relative to cue start, in milliseconds (defaults to cue duration).
    pub t2_ms: Option<u32>,
}

impl SubtitleMove {
    /// Evaluates the interpolated `(x, y)` coordinate at `elapsed_ms` within a cue of total
    /// `duration_ms`.
    ///
    /// Clamps smoothly before `t1` and after `t2`, defaulting `t1 = 0` and `t2 = duration_ms`
    /// when omitted. Zero-length or inverted time windows (`t2 <= t1`) and non-finite inputs
    /// are handled safely without `NaN` or division by zero.
    pub fn position_at(&self, elapsed_ms: u64, duration_ms: u64) -> (f32, f32) {
        let x1 = if self.x1.is_finite() { self.x1 } else { 0.0 };
        let y1 = if self.y1.is_finite() { self.y1 } else { 0.0 };
        let x2 = if self.x2.is_finite() { self.x2 } else { 0.0 };
        let y2 = if self.y2.is_finite() { self.y2 } else { 0.0 };

        let t1 = u64::from(self.t1_ms.unwrap_or(0));
        let t2 = self.t2_ms.map(u64::from).unwrap_or(duration_ms);

        if elapsed_ms <= t1 {
            return (x1, y1);
        }
        if t2 <= t1 || elapsed_ms >= t2 {
            return (x2, y2);
        }

        let frac = ((elapsed_ms - t1) as f64 / (t2 - t1) as f64).clamp(0.0, 1.0) as f32;
        (x1 + (x2 - x1) * frac, y1 + (y2 - y1) * frac)
    }
}

impl PartialEq for SubtitleMove {
    fn eq(&self, other: &Self) -> bool {
        canonical_f32_bits(self.x1) == canonical_f32_bits(other.x1)
            && canonical_f32_bits(self.y1) == canonical_f32_bits(other.y1)
            && canonical_f32_bits(self.x2) == canonical_f32_bits(other.x2)
            && canonical_f32_bits(self.y2) == canonical_f32_bits(other.y2)
            && self.t1_ms == other.t1_ms
            && self.t2_ms == other.t2_ms
    }
}

impl Eq for SubtitleMove {}

impl Hash for SubtitleMove {
    fn hash<H: Hasher>(&self, state: &mut H) {
        canonical_f32_bits(self.x1).hash(state);
        canonical_f32_bits(self.y1).hash(state);
        canonical_f32_bits(self.x2).hash(state);
        canonical_f32_bits(self.y2).hash(state);
        self.t1_ms.hash(state);
        self.t2_ms.hash(state);
    }
}

/// A contiguous run of subtitle text sharing uniform inline formatting, typography,
/// transparency, outline/shadow styling, and karaoke timing attributes.
#[derive(Debug, Clone, Default)]
pub struct SubtitleStyleSpan {
    /// Display text payload for this styled run.
    pub text: String,
    /// Whether bold emphasis is active (`{\b1}` or `<b>`).
    pub bold: bool,
    /// Whether italic emphasis is active (`{\i1}` or `<i>`).
    pub italic: bool,
    /// Whether underline decoration is active (`{\u1}` or `<u>`).
    pub underline: bool,
    /// Whether strikeout decoration is active (`{\s1}` or `<s>`).
    pub strikeout: bool,
    /// Optional foreground RGBA color (`[r, g, b, a]`), where `a = 255` is fully opaque.
    pub color_rgba: Option<[u8; 4]>,
    /// Optional outline RGBA color (`[r, g, b, a]`) from ASS `\3c&HBBGGRR&`.
    pub outline_color_rgba: Option<[u8; 4]>,
    /// Optional outline border width in points/pixels from ASS `\bord<N>`.
    pub border_width: Option<f32>,
    /// Optional drop-shadow depth in points/pixels from ASS `\shad<N>`.
    pub shadow_depth: Option<f32>,
    /// Optional relative font size multiplier vs the style base font size (clamped to `[0.25, 4.0]`).
    pub font_size_scale: Option<f32>,
    /// Optional per-span primary opacity (`0` = fully transparent, `255` = fully opaque).
    pub alpha: Option<u8>,
    /// Optional cumulative karaoke syllable start offset from cue start, in milliseconds.
    pub karaoke_start_ms: Option<u32>,
    /// Optional karaoke syllable sweep duration, in milliseconds.
    pub karaoke_duration_ms: Option<u32>,
    /// Whether karaoke progression uses smooth fill (`true` for `\kf`/`\K`) or step highlight
    /// (`false` for `\k`/`\ko`).
    pub karaoke_fill: bool,
}

impl SubtitleStyleSpan {
    /// Evaluates karaoke highlight progress in `0.0..=1.0` at `elapsed_ms` after the cue's
    /// start timestamp.
    ///
    /// Returns `None` if this span does not carry karaoke timing (`karaoke_start_ms` or
    /// `karaoke_duration_ms` is `None`). For step karaoke (`\k` / `\ko`, `karaoke_fill == false`),
    /// returns `Some(0.0)` before `karaoke_start_ms` and `Some(1.0)` at or after `karaoke_start_ms`.
    /// For smooth fill karaoke (`\kf` / `\K`, `karaoke_fill == true`), linearly interpolates from
    /// `0.0` to `1.0` over `[start, start + duration]` with zero-duration protection.
    pub fn karaoke_progress_at(&self, elapsed_ms: u64) -> Option<f32> {
        let start_ms = u64::from(self.karaoke_start_ms?);
        let duration_ms = u64::from(self.karaoke_duration_ms?);

        if elapsed_ms < start_ms {
            return Some(0.0);
        }
        if !self.karaoke_fill || duration_ms == 0 {
            return Some(1.0);
        }
        let end_ms = start_ms.saturating_add(duration_ms);
        if elapsed_ms >= end_ms {
            return Some(1.0);
        }
        Some(((elapsed_ms - start_ms) as f64 / duration_ms as f64).clamp(0.0, 1.0) as f32)
    }

    /// Converts this extended style span into a backwards-compatible [`SubtitleTextSpan`].
    pub fn to_text_span(&self) -> SubtitleTextSpan {
        let color_rgba = match (self.color_rgba, self.alpha) {
            (Some([r, g, b, _]), Some(a)) => Some([r, g, b, a]),
            (color, _) => color,
        };
        SubtitleTextSpan {
            text: self.text.clone(),
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            color_rgba,
        }
    }
}

impl From<&SubtitleStyleSpan> for SubtitleTextSpan {
    fn from(span: &SubtitleStyleSpan) -> Self {
        span.to_text_span()
    }
}

impl PartialEq for SubtitleStyleSpan {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
            && self.bold == other.bold
            && self.italic == other.italic
            && self.underline == other.underline
            && self.strikeout == other.strikeout
            && self.color_rgba == other.color_rgba
            && self.outline_color_rgba == other.outline_color_rgba
            && self.border_width.map(canonical_f32_bits)
                == other.border_width.map(canonical_f32_bits)
            && self.shadow_depth.map(canonical_f32_bits)
                == other.shadow_depth.map(canonical_f32_bits)
            && self.font_size_scale.map(canonical_f32_bits)
                == other.font_size_scale.map(canonical_f32_bits)
            && self.alpha == other.alpha
            && self.karaoke_start_ms == other.karaoke_start_ms
            && self.karaoke_duration_ms == other.karaoke_duration_ms
            && self.karaoke_fill == other.karaoke_fill
    }
}

impl Eq for SubtitleStyleSpan {}

impl Hash for SubtitleStyleSpan {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text.hash(state);
        self.bold.hash(state);
        self.italic.hash(state);
        self.underline.hash(state);
        self.strikeout.hash(state);
        self.color_rgba.hash(state);
        self.outline_color_rgba.hash(state);
        self.border_width.map(canonical_f32_bits).hash(state);
        self.shadow_depth.map(canonical_f32_bits).hash(state);
        self.font_size_scale.map(canonical_f32_bits).hash(state);
        self.alpha.hash(state);
        self.karaoke_start_ms.hash(state);
        self.karaoke_duration_ms.hash(state);
        self.karaoke_fill.hash(state);
    }
}

/// A timed subtitle cue with presentation start/end bounds and text or bitmap content.
#[derive(Debug, Clone, Default)]
pub struct SubtitleCue {
    /// Media presentation timestamp at which this cue becomes active.
    pub start: MediaTime,
    /// Media presentation timestamp at which this cue expires.
    pub end: MediaTime,
    /// Display text for this cue (formatting tags stripped or normalized).
    pub text: String,
    /// Optional rasterized RGBA bitmap payload for image-based subtitles (PGS, VobSub, DVB).
    pub bitmap: Option<SubtitleBitmap>,
    /// Ordered inline styled text runs (bold, italic, underline, RGBA color), empty if unstyled.
    pub style_spans: Vec<SubtitleTextSpan>,
    /// Optional ASS numpad screen alignment (`1..=9` for `\an1`..`\an9`).
    pub alignment: Option<u8>,
    /// Optional explicit normalized `[0.0, 1.0]` screen position (`\pos(x, y)`).
    pub position: Option<(f32, f32)>,
    /// Optional linear motion animation (`\move(x1,y1,x2,y2[,t1,t2])`) in normalized
    /// `[0.0, 1.0]` PlayRes coordinates.
    pub move_anim: Option<SubtitleMove>,
    /// Optional rectangular clipping region `[x1, y1, x2, y2]` (`\clip(x1,y1,x2,y2)`)
    /// in normalized `[0.0, 1.0]` PlayRes coordinates.
    pub clip_rect: Option<[f32; 4]>,
    /// Optional ASS `\fad(fade_in_ms, fade_out_ms)` fade timings in milliseconds.
    pub fade_ms: Option<(u32, u32)>,
    /// Extended inline style spans carrying v1.3.0 ASS typesetting attributes (`font_size_scale`,
    /// `alpha`, and karaoke sweep timings).
    pub rich_spans: Vec<SubtitleStyleSpan>,
}

impl PartialEq for SubtitleCue {
    fn eq(&self, other: &Self) -> bool {
        self.start == other.start
            && self.end == other.end
            && self.text == other.text
            && self.bitmap == other.bitmap
            && self.style_spans == other.style_spans
            && self.alignment == other.alignment
            && self.position.map(|(x, y)| (canonical_f32_bits(x), canonical_f32_bits(y)))
                == other
                    .position
                    .map(|(x, y)| (canonical_f32_bits(x), canonical_f32_bits(y)))
            && self.move_anim == other.move_anim
            && self.clip_rect.map(|r| r.map(canonical_f32_bits))
                == other.clip_rect.map(|r| r.map(canonical_f32_bits))
            && self.fade_ms == other.fade_ms
            && self.rich_spans == other.rich_spans
    }
}

impl Eq for SubtitleCue {}

impl Hash for SubtitleCue {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.start.hash(state);
        self.end.hash(state);
        self.text.hash(state);
        self.bitmap.hash(state);
        self.style_spans.hash(state);
        self.alignment.hash(state);
        self.position
            .map(|(x, y)| (canonical_f32_bits(x), canonical_f32_bits(y)))
            .hash(state);
        self.move_anim.hash(state);
        self.clip_rect
            .map(|r| r.map(canonical_f32_bits))
            .hash(state);
        self.fade_ms.hash(state);
        self.rich_spans.hash(state);
    }
}

impl SubtitleCue {
    /// Constructs a new text subtitle cue with specified start time, end time, and text.
    pub fn new(start: MediaTime, end: MediaTime, text: impl Into<String>) -> Self {
        Self {
            start,
            end,
            text: text.into(),
            bitmap: None,
            style_spans: Vec::new(),
            alignment: None,
            position: None,
            move_anim: None,
            clip_rect: None,
            fade_ms: None,
            rich_spans: Vec::new(),
        }
    }

    /// Constructs a new styled text subtitle cue with inline spans and optional `\an1..9` alignment.
    pub fn new_styled(
        start: MediaTime,
        end: MediaTime,
        text: impl Into<String>,
        style_spans: Vec<SubtitleTextSpan>,
        alignment: Option<u8>,
    ) -> Self {
        Self {
            start,
            end,
            text: text.into(),
            bitmap: None,
            style_spans,
            alignment,
            position: None,
            move_anim: None,
            clip_rect: None,
            fade_ms: None,
            rich_spans: Vec::new(),
        }
    }

    /// Constructs a new bitmap subtitle cue with specified start time, end time, and RGBA bitmap.
    pub fn new_bitmap(start: MediaTime, end: MediaTime, bitmap: SubtitleBitmap) -> Self {
        Self {
            start,
            end,
            text: String::new(),
            bitmap: Some(bitmap),
            style_spans: Vec::new(),
            alignment: None,
            position: None,
            move_anim: None,
            clip_rect: None,
            fade_ms: None,
            rich_spans: Vec::new(),
        }
    }

    /// Builder method attaching inline [`SubtitleTextSpan`]s to this cue.
    pub fn with_style_spans(mut self, style_spans: Vec<SubtitleTextSpan>) -> Self {
        self.style_spans = style_spans;
        self
    }

    /// Builder method attaching an optional ASS numpad alignment (`1..=9`) to this cue.
    pub fn with_alignment(mut self, alignment: Option<u8>) -> Self {
        self.alignment = alignment;
        self
    }

    /// Builder method attaching an optional normalized `[0.0, 1.0]` screen position (`\pos`).
    pub fn with_position(mut self, position: Option<(f32, f32)>) -> Self {
        self.position = position;
        self
    }

    /// Builder method attaching an optional linear motion animation (`\move`).
    pub fn with_move_anim(mut self, move_anim: Option<SubtitleMove>) -> Self {
        self.move_anim = move_anim;
        self
    }

    /// Builder method attaching an optional normalized rectangular clip region (`\clip`).
    pub fn with_clip_rect(mut self, clip_rect: Option<[f32; 4]>) -> Self {
        self.clip_rect = clip_rect;
        self
    }

    /// Builder method attaching optional ASS `\fad(fade_in_ms, fade_out_ms)` fade timings.
    pub fn with_fade_ms(mut self, fade_ms: Option<(u32, u32)>) -> Self {
        self.fade_ms = fade_ms;
        self
    }

    /// Builder method attaching extended [`SubtitleStyleSpan`]s to this cue.
    pub fn with_rich_spans(mut self, rich_spans: Vec<SubtitleStyleSpan>) -> Self {
        self.rich_spans = rich_spans;
        self
    }

    /// Evaluates the normalized opacity multiplier (`0.0..=1.0`) for `\fad(fade_in_ms, fade_out_ms)`
    /// at `elapsed_ms` after this cue's start timestamp.
    pub fn fade_alpha_at(&self, elapsed_ms: u64) -> f32 {
        let Some((fade_in, fade_out)) = self.fade_ms else {
            return 1.0;
        };
        let duration_ms = self.duration_ms();
        let mut alpha = 1.0f32;
        if fade_in > 0 && elapsed_ms < u64::from(fade_in) {
            alpha = alpha.min(elapsed_ms as f32 / fade_in as f32);
        }
        if fade_out > 0 && duration_ms > 0 {
            let remaining = duration_ms.saturating_sub(elapsed_ms);
            if remaining < u64::from(fade_out) {
                alpha = alpha.min(remaining as f32 / fade_out as f32);
            }
        }
        alpha.clamp(0.0, 1.0)
    }

    /// Evaluates the effective normalized `[0.0, 1.0]` screen position at `elapsed_ms` after
    /// this cue's start timestamp.
    ///
    /// If `move_anim` is present, smoothly interpolates `(x1, y1) -> (x2, y2)` over `[t1, t2]`
    /// (defaulting `t1 = 0`, `t2 = self.duration_ms()` when omitted, clamping cleanly with zero
    /// `NaN` or division-by-zero). Otherwise returns `self.position`.
    pub fn effective_position_at(&self, elapsed_ms: u64) -> Option<(f32, f32)> {
        if let Some(move_anim) = self.move_anim {
            Some(move_anim.position_at(elapsed_ms, self.duration_ms()))
        } else {
            self.position
        }
    }

    /// Returns `true` if the cue is active at the given media presentation time.
    ///
    /// A cue is active when `start <= time <= end`.
    #[inline]
    pub fn is_active_at(&self, time: MediaTime) -> bool {
        time >= self.start && time <= self.end
    }

    /// Duration of the cue in milliseconds.
    #[inline]
    pub fn duration_ms(&self) -> u64 {
        if self.end >= self.start {
            self.end.as_millis().saturating_sub(self.start.as_millis())
        } else {
            0
        }
    }
}

/// Inserts a cue chronologically by `start` into a sorted `Vec<SubtitleCue>`, skipping exact duplicates.
///
/// Two cues are considered duplicates if `(start, end, text, bitmap.is_some())` all match.
/// Returns `true` if the cue was inserted, or `false` if a duplicate already existed.
pub fn insert_cue_dedup(cues: &mut Vec<SubtitleCue>, cue: SubtitleCue) -> bool {
    let lower = cues.partition_point(|c| c.start < cue.start);
    let upper = cues.partition_point(|c| c.start <= cue.start);

    for existing in &cues[lower..upper] {
        if existing.start == cue.start
            && existing.end == cue.end
            && existing.text == cue.text
            && existing.bitmap.is_some() == cue.bitmap.is_some()
        {
            return false;
        }
    }

    cues.insert(upper, cue);
    true
}

/// Truncates any currently active cues at `clear_time` by clamping `c.end = clear_time`.
///
/// Handles explicit subtitle clear packets (such as MP4 `mov_text` `[0x00, 0x00]` or PGS/DVD
/// zero-rect clear frames) for cues satisfying `c.start < clear_time && c.end > clear_time`.
pub fn truncate_active_cues_at(cues: &mut [SubtitleCue], clear_time: MediaTime) {
    for cue in cues.iter_mut() {
        if cue.start < clear_time && cue.end > clear_time {
            cue.end = clear_time;
        }
    }
}

/// A subtitle track containing track metadata and a sorted collection of timed cues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrack {
    /// Unique numeric identifier assigned to this track within the playback session.
    pub id: usize,
    /// Track origin source (embedded within media container vs. external file).
    pub source: SubtitleSource,
    /// Format descriptor string (e.g., "srt", "vtt", "ass", "subrip").
    pub format: String,
    /// Optional ISO 639-1 / ISO 639-2 language code (e.g., "en", "fra", "jpn").
    pub language: Option<String>,
    /// Human-readable title or description (e.g., "English (SDH)", "Director's Commentary").
    pub title: String,
    /// Chronologically sorted vector of subtitle cues.
    pub cues: Vec<SubtitleCue>,
}

impl SubtitleTrack {
    /// Constructs a new subtitle track with the given parameters and cues.
    pub fn new(
        id: usize,
        source: SubtitleSource,
        format: impl Into<String>,
        language: Option<String>,
        title: impl Into<String>,
        cues: Vec<SubtitleCue>,
    ) -> Self {
        Self {
            id,
            source,
            format: format.into(),
            language,
            title: title.into(),
            cues,
        }
    }

    /// Inserts a cue chronologically by `start`, skipping exact duplicates.
    ///
    /// Two cues are duplicates when `(start, end, text, bitmap.is_some())` match, preventing
    /// backward seeks from stacking duplicate lines.
    pub fn insert_cue_dedup(&mut self, cue: SubtitleCue) -> bool {
        insert_cue_dedup(&mut self.cues, cue)
    }

    /// Truncates any currently active cues at `clear_time` by clamping `c.end = clear_time`.
    pub fn truncate_active_cues_at(&mut self, clear_time: MediaTime) {
        truncate_active_cues_at(&mut self.cues, clear_time);
    }

    /// Finds the active subtitle cue at the specified media timestamp, if any.
    ///
    /// Performs an efficient binary search over sorted cue start times. If multiple
    /// cues overlap at `time`, the most relevant active cue is returned.
    pub fn active_cue_at(&self, time: MediaTime) -> Option<&SubtitleCue> {
        if self.cues.is_empty() {
            return None;
        }

        // Binary search to find the highest index where cue.start <= time
        let upper = self.cues.partition_point(|c| c.start <= time);
        if upper == 0 {
            return None;
        }
        let pos = upper - 1;

        // Check backwards from pos for any cue that is active at `time`
        // (handles overlapping cues or cues with long durations)
        for i in (0..=pos).rev() {
            let cue = &self.cues[i];
            if cue.is_active_at(time) {
                return Some(cue);
            }
            // Stop scanning back if we're well past standard cue duration windows
            if pos.saturating_sub(i) > 32 {
                break;
            }
        }

        None
    }

    /// Returns all subtitle cues active at the specified media timestamp.
    pub fn active_cues_at(&self, time: MediaTime) -> Vec<&SubtitleCue> {
        if self.cues.is_empty() {
            return Vec::new();
        }

        let upper = self.cues.partition_point(|c| c.start <= time);
        if upper == 0 {
            return Vec::new();
        }
        let pos = upper - 1;

        let mut active = Vec::new();
        for i in (0..=pos).rev() {
            let cue = &self.cues[i];
            if cue.is_active_at(time) {
                active.push(cue);
            }
            if pos.saturating_sub(i) > 32 {
                break;
            }
        }
        active.reverse();
        active
    }

    /// Returns combined active subtitle text at the specified media timestamp, if any non-empty
    /// text cues are active.
    pub fn active_text_at(&self, time: MediaTime) -> Option<String> {
        let active: Vec<&str> = self
            .active_cues_at(time)
            .into_iter()
            .filter(|c| !c.text.is_empty())
            .map(|c| c.text.as_str())
            .collect();
        if active.is_empty() {
            None
        } else {
            Some(active.join("\n"))
        }
    }

    /// Generates a human-friendly display label for UI menus and HUD notifications.
    pub fn display_label(&self) -> String {
        let title_clean = self.title.trim();
        if !title_clean.is_empty() {
            if let Some(ref lang) = self.language {
                if !title_clean.to_lowercase().contains(&lang.to_lowercase()) {
                    return format!("{title_clean} [{lang}]");
                }
            }
            return title_clean.to_string();
        }

        if let Some(ref lang) = self.language {
            return format!("Subtitle ({lang})");
        }

        format!("Track {}", self.id)
    }
}

/// Candidate subtitle track metadata used for VLC-style initial track auto-selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrackCandidate {
    /// Index of this track in the playback session's subtitle track list.
    pub index: usize,
    /// Whether this track originates from an external sidecar file.
    pub is_external: bool,
    /// Whether the track is flagged as forced subtitles.
    pub is_forced: bool,
    /// Whether the track is flagged as default by the container/stream.
    pub is_default: bool,
    /// Optional ISO 639-1 / ISO 639-2 language code (e.g., `"en"`, `"eng"`, `"ja"`).
    pub language: Option<String>,
    /// Whether an external sidecar filename stem exactly matches the media filename stem.
    pub exact_stem_match: bool,
}

/// Normalizes common ISO 639-1 / ISO 639-2 language codes to a canonical 2-letter tag.
pub fn normalize_lang_tag(lang: &str) -> String {
    let base = lang
        .trim()
        .split(['-', '_'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match base.as_str() {
        "en" | "eng" | "english" => "en".to_string(),
        "es" | "spa" | "spanish" => "es".to_string(),
        "fr" | "fra" | "fre" | "french" => "fr".to_string(),
        "de" | "deu" | "ger" | "german" => "de".to_string(),
        "it" | "ita" | "italian" => "it".to_string(),
        "pt" | "por" | "portuguese" => "pt".to_string(),
        "ja" | "jpn" | "japanese" => "ja".to_string(),
        "ko" | "kor" | "korean" => "ko".to_string(),
        "zh" | "zho" | "chi" | "chinese" => "zh".to_string(),
        "ru" | "rus" | "russian" => "ru".to_string(),
        "ar" | "ara" | "arabic" => "ar".to_string(),
        "hi" | "hin" | "hindi" => "hi".to_string(),
        "nl" | "nld" | "dut" | "dutch" => "nl".to_string(),
        "pl" | "pol" | "polish" => "pl".to_string(),
        "sv" | "swe" | "swedish" => "sv".to_string(),
        "da" | "dan" | "danish" => "da".to_string(),
        "fi" | "fin" | "finnish" => "fi".to_string(),
        "no" | "nor" | "norwegian" => "no".to_string(),
        "tr" | "tur" | "turkish" => "tr".to_string(),
        "el" | "ell" | "gre" | "greek" => "el".to_string(),
        "cs" | "ces" | "cze" | "czech" => "cs".to_string(),
        "hu" | "hun" | "hungarian" => "hu".to_string(),
        "uk" | "ukr" | "ukrainian" => "uk".to_string(),
        "vi" | "vie" | "vietnamese" => "vi".to_string(),
        "id" | "ind" | "indonesian" => "id".to_string(),
        "th" | "tha" | "thai" => "th".to_string(),
        "he" | "heb" | "hebrew" => "he".to_string(),
        "ro" | "ron" | "rum" | "romanian" => "ro".to_string(),
        "fa" | "fas" | "per" | "persian" => "fa".to_string(),
        _ => base,
    }
}

fn candidate_matches_lang(candidate: &SubtitleTrackCandidate, preferred_lang: &str) -> bool {
    let Some(ref lang) = candidate.language else {
        return false;
    };
    let pref_norm = normalize_lang_tag(preferred_lang);
    let cand_norm = normalize_lang_tag(lang);
    !pref_norm.is_empty() && pref_norm == cand_norm
}

/// Selects the initial subtitle track index using VLC-style priority ranking.
///
/// Priority order:
/// 1. External exact stem match (preferred language first)
/// 2. Any external sidecar (preferred language first)
/// 3. Embedded `is_forced` track (preferred language first)
/// 4. Embedded `is_default` track (preferred language first)
///
/// Returns `None` if no candidate satisfies any of the four priority tiers.
pub fn select_initial_subtitle_track(
    candidates: &[SubtitleTrackCandidate],
    preferred_lang: Option<&str>,
) -> Option<usize> {
    let pick_from_tier = |predicate: &dyn Fn(&SubtitleTrackCandidate) -> bool| -> Option<usize> {
        if let Some(pref) = preferred_lang {
            if let Some(found) = candidates
                .iter()
                .find(|c| predicate(c) && candidate_matches_lang(c, pref))
            {
                return Some(found.index);
            }
        }
        candidates.iter().find(|c| predicate(c)).map(|c| c.index)
    };

    pick_from_tier(&|c| c.is_external && c.exact_stem_match)
        .or_else(|| pick_from_tier(&|c| c.is_external))
        .or_else(|| pick_from_tier(&|c| !c.is_external && c.is_forced))
        .or_else(|| pick_from_tier(&|c| !c.is_external && c.is_default))
}

/// Selects the initial subtitle track index using an ordered list of preferred ISO 639-1 /
/// ISO 639-2 language codes (e.g., `["jpn", "ja", "eng", "en"]`).
///
/// Priority order:
/// 1. External exact stem match (highest-priority preferred language first, else first exact match)
/// 2. Any external sidecar (highest-priority preferred language first, else first external)
/// 3. Embedded `is_forced` track (highest-priority preferred language first, else first forced)
/// 4. Embedded track matching `preferred_langs` in priority order (preferring `is_default` on ties)
/// 5. Embedded `is_default` track (fallback when no preferred language matches)
///
/// Returns `None` if no candidate satisfies any of the priority tiers.
pub fn select_initial_subtitle_track_by_langs(
    candidates: &[SubtitleTrackCandidate],
    preferred_langs: &[String],
) -> Option<usize> {
    let pick_from_tier = |predicate: &dyn Fn(&SubtitleTrackCandidate) -> bool| -> Option<usize> {
        for pref in preferred_langs {
            if let Some(found) = candidates
                .iter()
                .find(|c| predicate(c) && candidate_matches_lang(c, pref))
            {
                return Some(found.index);
            }
        }
        candidates.iter().find(|c| predicate(c)).map(|c| c.index)
    };

    let pick_embedded_by_pref = || -> Option<usize> {
        for pref in preferred_langs {
            if let Some(found) = candidates
                .iter()
                .find(|c| !c.is_external && c.is_default && candidate_matches_lang(c, pref))
            {
                return Some(found.index);
            }
            if let Some(found) = candidates
                .iter()
                .find(|c| !c.is_external && candidate_matches_lang(c, pref))
            {
                return Some(found.index);
            }
        }
        None
    };

    pick_from_tier(&|c| c.is_external && c.exact_stem_match)
        .or_else(|| pick_from_tier(&|c| c.is_external))
        .or_else(|| pick_from_tier(&|c| !c.is_external && c.is_forced))
        .or_else(pick_embedded_by_pref)
        .or_else(|| {
            candidates
                .iter()
                .find(|c| !c.is_external && c.is_default)
                .map(|c| c.index)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_subtitle_cue_active_and_duration() {
        let cue = SubtitleCue::new(
            MediaTime::from_millis(1000),
            MediaTime::from_millis(3500),
            "Hello world",
        );
        assert_eq!(cue.duration_ms(), 2500);
        assert!(cue.bitmap.is_none());
        assert!(!cue.is_active_at(MediaTime::from_millis(999)));
        assert!(cue.is_active_at(MediaTime::from_millis(1000)));
        assert!(cue.is_active_at(MediaTime::from_millis(2000)));
        assert!(cue.is_active_at(MediaTime::from_millis(3500)));
        assert!(!cue.is_active_at(MediaTime::from_millis(3501)));
    }

    #[test]
    fn test_subtitle_track_search_and_labels() {
        let cues = vec![
            SubtitleCue::new(MediaTime::from_millis(1000), MediaTime::from_millis(2000), "First"),
            SubtitleCue::new(MediaTime::from_millis(3000), MediaTime::from_millis(5000), "Second"),
            SubtitleCue::new(MediaTime::from_millis(6000), MediaTime::from_millis(8000), "Third"),
        ];

        let track = SubtitleTrack::new(
            1,
            SubtitleSource::External,
            "srt",
            Some("en".to_string()),
            "English",
            cues,
        );

        assert_eq!(track.display_label(), "English");
        assert_eq!(track.active_cue_at(MediaTime::from_millis(500)), None);
        assert_eq!(
            track.active_cue_at(MediaTime::from_millis(1500)).map(|c| c.text.as_str()),
            Some("First")
        );
        assert_eq!(
            track.active_text_at(MediaTime::from_millis(1500)).as_deref(),
            Some("First")
        );
        assert_eq!(track.active_cue_at(MediaTime::from_millis(2500)), None);
        assert_eq!(
            track.active_cue_at(MediaTime::from_millis(4000)).map(|c| c.text.as_str()),
            Some("Second")
        );
    }

    #[test]
    fn test_cue_dedup_and_clear_truncation() {
        let mut track = SubtitleTrack::new(
            0,
            SubtitleSource::Embedded,
            "mov_text",
            Some("en".to_string()),
            "English",
            Vec::new(),
        );

        let c1 = SubtitleCue::new(
            MediaTime::from_millis(1000),
            MediaTime::from_millis(5000),
            "Line A",
        );
        let c2 = SubtitleCue::new(
            MediaTime::from_millis(2000),
            MediaTime::from_millis(6000),
            "Line B",
        );
        let bmp = SubtitleBitmap {
            x: 10,
            y: 20,
            width: 2,
            height: 2,
            canvas_width: 1920,
            canvas_height: 1080,
            rgba: Arc::from([255u8; 16]),
        };
        let c_bmp = SubtitleCue::new_bitmap(
            MediaTime::from_millis(1000),
            MediaTime::from_millis(5000),
            bmp.clone(),
        );

        // Insert out-of-order and repeat (simulating backward seek)
        assert!(track.insert_cue_dedup(c2.clone()));
        assert!(track.insert_cue_dedup(c1.clone()));
        assert!(!track.insert_cue_dedup(c1.clone()));
        assert!(!track.insert_cue_dedup(c2));
        // Bitmap cue at same start/end is distinct because bitmap.is_some() != text cue
        assert!(track.insert_cue_dedup(c_bmp.clone()));
        assert!(!track.insert_cue_dedup(c_bmp));

        assert_eq!(track.cues.len(), 3);
        assert_eq!(track.cues[0].start, MediaTime::from_millis(1000));
        assert_eq!(track.cues[2].start, MediaTime::from_millis(2000));

        // Clear packet at 2500ms should clamp all cues spanning across 2500ms
        track.truncate_active_cues_at(MediaTime::from_millis(2500));
        for cue in &track.cues {
            assert_eq!(cue.end, MediaTime::from_millis(2500));
        }

        // Clear packet before cue start should not touch cue
        track.truncate_active_cues_at(MediaTime::from_millis(500));
        assert_eq!(track.cues[0].end, MediaTime::from_millis(2500));
    }

    #[test]
    fn test_select_initial_subtitle_track_priority() {
        let candidates = vec![
            SubtitleTrackCandidate {
                index: 0,
                is_external: false,
                is_forced: false,
                is_default: true,
                language: Some("en".to_string()),
                exact_stem_match: false,
            },
            SubtitleTrackCandidate {
                index: 1,
                is_external: false,
                is_forced: true,
                is_default: false,
                language: Some("en".to_string()),
                exact_stem_match: false,
            },
            SubtitleTrackCandidate {
                index: 2,
                is_external: true,
                is_forced: false,
                is_default: false,
                language: Some("fr".to_string()),
                exact_stem_match: false,
            },
            SubtitleTrackCandidate {
                index: 3,
                is_external: true,
                is_forced: false,
                is_default: false,
                language: Some("eng".to_string()),
                exact_stem_match: true,
            },
        ];

        // Tier 1: external exact stem match wins
        assert_eq!(select_initial_subtitle_track(&candidates, Some("en")), Some(3));

        // Without exact stem match: Tier 2 (any external), preferred language first
        let mut ext_candidates = candidates[..3].to_vec();
        ext_candidates.push(SubtitleTrackCandidate {
            index: 4,
            is_external: true,
            is_forced: false,
            is_default: false,
            language: Some("en-US".to_string()),
            exact_stem_match: false,
        });
        assert_eq!(select_initial_subtitle_track(&ext_candidates, Some("en")), Some(4));
        assert_eq!(select_initial_subtitle_track(&ext_candidates, None), Some(2));

        // Embedded only: Tier 3 (is_forced) beats Tier 4 (is_default)
        assert_eq!(select_initial_subtitle_track(&candidates[..2], Some("en")), Some(1));

        // Embedded default only: Tier 4
        assert_eq!(select_initial_subtitle_track(&candidates[..1], Some("ja")), Some(0));

        // Non-forced, non-default embedded tracks only: None
        let plain_embedded = vec![SubtitleTrackCandidate {
            index: 0,
            is_external: false,
            is_forced: false,
            is_default: false,
            language: Some("en".to_string()),
            exact_stem_match: false,
        }];
        assert_eq!(select_initial_subtitle_track(&plain_embedded, Some("en")), None);
    }
}
