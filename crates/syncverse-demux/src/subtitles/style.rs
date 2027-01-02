//! Inline subtitle style-span and alignment parser for ASS/SSA, SRT, and WebVTT cues.
//!
//! Extracts structured inline formatting (`bold`, `italic`, `underline`, RGBA foreground color,
//! relative font size scaling, per-span alpha transparency, karaoke syllable sweeps), screen
//! alignment (`\an1`..`\an9`), positioning (`\pos`), motion (`\move`), rectangular clipping
//! (`\clip`), and fade timings (`\fad`) without modifying existing plain-text subtitle
//! parsing APIs.

pub use syncverse_common::subtitles::{SubtitleMove, SubtitleStyleSpan};
use syncverse_common::subtitles::{MAX_FONT_SIZE_SCALE, MIN_FONT_SIZE_SCALE};

/// Fallback ASS base font size used to compute relative `\fs` scaling when no `[V4+ Styles]`
/// `Fontsize` header is available.
pub const DEFAULT_ASS_BASE_FONT_SIZE: f32 = 20.0;

/// Canonical bit representation for `f32` comparison in `Eq` / span coalescing.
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

/// Screen alignment position following the ASS numpad layout (`\an1`..`\an9`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SubtitleAlignment {
    /// Bottom-left (`\an1`).
    BottomLeft,
    /// Bottom-center (`\an2`, standard default subtitle alignment).
    #[default]
    BottomCenter,
    /// Bottom-right (`\an3`).
    BottomRight,
    /// Middle-left (`\an4`).
    MiddleLeft,
    /// Middle-center (`\an5`).
    MiddleCenter,
    /// Middle-right (`\an6`).
    MiddleRight,
    /// Top-left (`\an7`).
    TopLeft,
    /// Top-center (`\an8`).
    TopCenter,
    /// Top-right (`\an9`).
    TopRight,
}

impl SubtitleAlignment {
    /// Converts an ASS `\an<1..=9>` numpad alignment digit into a [`SubtitleAlignment`].
    pub fn from_ass_an(num: u8) -> Option<Self> {
        match num {
            1 => Some(Self::BottomLeft),
            2 => Some(Self::BottomCenter),
            3 => Some(Self::BottomRight),
            4 => Some(Self::MiddleLeft),
            5 => Some(Self::MiddleCenter),
            6 => Some(Self::MiddleRight),
            7 => Some(Self::TopLeft),
            8 => Some(Self::TopCenter),
            9 => Some(Self::TopRight),
            _ => None,
        }
    }

    /// Converts this alignment back to its ASS `\an` numpad digit (`1..=9`).
    pub const fn to_ass_an(self) -> u8 {
        match self {
            Self::BottomLeft => 1,
            Self::BottomCenter => 2,
            Self::BottomRight => 3,
            Self::MiddleLeft => 4,
            Self::MiddleCenter => 5,
            Self::MiddleRight => 6,
            Self::TopLeft => 7,
            Self::TopCenter => 8,
            Self::TopRight => 9,
        }
    }

    /// Converts a legacy SSA `\a` alignment value into a [`SubtitleAlignment`].
    pub fn from_ssa_a(num: u8) -> Option<Self> {
        match num {
            1 => Some(Self::BottomLeft),
            2 => Some(Self::BottomCenter),
            3 => Some(Self::BottomRight),
            5 => Some(Self::TopLeft),
            6 => Some(Self::TopCenter),
            7 => Some(Self::TopRight),
            9 => Some(Self::MiddleLeft),
            10 => Some(Self::MiddleCenter),
            11 => Some(Self::MiddleRight),
            _ => None,
        }
    }
}

/// Base style attributes inherited from an ASS `[V4+ Styles]` definition before inline overrides.
#[derive(Debug, Clone, Copy, Default)]
pub struct AssStyleDefaults {
    /// Default bold state from the style definition.
    pub bold: bool,
    /// Default italic state from the style definition.
    pub italic: bool,
    /// Default underline state from the style definition.
    pub underline: bool,
    /// Default primary RGBA foreground color (`[r, g, b, a]`) from the style definition.
    pub primary_color: Option<[u8; 4]>,
    /// Default screen alignment from the style definition.
    pub alignment: SubtitleAlignment,
    /// Default base font size from the `[V4+ Styles]` `Fontsize` column, if positive and finite.
    pub font_size: Option<f32>,
}

impl PartialEq for AssStyleDefaults {
    fn eq(&self, other: &Self) -> bool {
        self.bold == other.bold
            && self.italic == other.italic
            && self.underline == other.underline
            && self.primary_color == other.primary_color
            && self.alignment == other.alignment
            && self.font_size.map(canonical_f32_bits) == other.font_size.map(canonical_f32_bits)
    }
}

impl Eq for AssStyleDefaults {}

/// Parsed subtitle text with screen alignment, ordered inline style spans, and optional ASS
/// positioning, motion animation, rectangular clipping, and fade timings.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StyledSubtitleText {
    /// Resolved subtitle alignment (defaults to [`SubtitleAlignment::BottomCenter`]).
    pub alignment: SubtitleAlignment,
    /// Ordered non-empty styled text spans.
    pub spans: Vec<SubtitleStyleSpan>,
    /// Explicit `\pos(x, y)` coordinates in ASS script resolution space, if present.
    pub position: Option<(f32, f32)>,
    /// Explicit `\fad(fade_in_ms, fade_out_ms)` fade timings in milliseconds, if present.
    pub fade_ms: Option<(u32, u32)>,
    /// Explicit `\move(x1, y1, x2, y2[, t1, t2])` motion animation in ASS script resolution space.
    pub move_anim: Option<SubtitleMove>,
    /// Explicit rectangular `\clip(x1, y1, x2, y2)` region in ASS script resolution space.
    pub clip_rect: Option<[f32; 4]>,
}

/// Normalizes an `(x, y)` coordinate pair against positive `(play_res_x, play_res_y)` into
/// `[0.0, 1.0]` viewport coordinates.
#[inline]
fn normalize_xy(x: f32, y: f32, play_res_x: u32, play_res_y: u32) -> Option<(f32, f32)> {
    if play_res_x == 0 || play_res_y == 0 || !x.is_finite() || !y.is_finite() {
        return None;
    }
    Some((
        (x / play_res_x as f32).clamp(0.0, 1.0),
        (y / play_res_y as f32).clamp(0.0, 1.0),
    ))
}

impl StyledSubtitleText {
    /// Concatenates all spans into plain unstyled text.
    pub fn plain_text(&self) -> String {
        let cap: usize = self.spans.iter().map(|s| s.text.len()).sum();
        let mut out = String::with_capacity(cap);
        for span in &self.spans {
            out.push_str(&span.text);
        }
        out
    }

    /// Returns `true` if there are no visible styled text spans.
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Evaluates the normalized opacity multiplier (`0.0..=1.0`) for `\fad(fade_in_ms, fade_out_ms)`
    /// at `elapsed_ms` within a cue of total `duration_ms`.
    ///
    /// Returns `1.0` when `fade_ms` is `None`.
    pub fn fade_alpha_at(&self, elapsed_ms: u64, duration_ms: u64) -> f32 {
        let Some((fade_in, fade_out)) = self.fade_ms else {
            return 1.0;
        };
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

    /// Converts this parsed styled subtitle into a [`syncverse_common::subtitles::SubtitleCue`]
    /// normalizing script-space `\pos`, `\move`, and `\clip` coordinates against
    /// `(play_res_x, play_res_y)`, returning `None` if no visible text remains.
    pub fn into_cue_with_play_res(
        self,
        start: syncverse_common::time::MediaTime,
        end: syncverse_common::time::MediaTime,
        play_res_x: u32,
        play_res_y: u32,
    ) -> Option<syncverse_common::subtitles::SubtitleCue> {
        let text = self.plain_text();
        if text.is_empty() {
            return None;
        }
        let alignment = Some(self.alignment.to_ass_an());
        let style_spans: Vec<syncverse_common::subtitles::SubtitleTextSpan> = self
            .spans
            .iter()
            .map(SubtitleStyleSpan::to_text_span)
            .collect();

        let position = self
            .position
            .and_then(|(x, y)| normalize_xy(x, y, play_res_x, play_res_y));

        let move_anim = self.move_anim.and_then(|mv| {
            let (x1, y1) = normalize_xy(mv.x1, mv.y1, play_res_x, play_res_y)?;
            let (x2, y2) = normalize_xy(mv.x2, mv.y2, play_res_x, play_res_y)?;
            Some(SubtitleMove {
                x1,
                y1,
                x2,
                y2,
                t1_ms: mv.t1_ms,
                t2_ms: mv.t2_ms,
            })
        });

        let clip_rect = self.clip_rect.and_then(|[x1, y1, x2, y2]| {
            let (nx1, ny1) = normalize_xy(x1, y1, play_res_x, play_res_y)?;
            let (nx2, ny2) = normalize_xy(x2, y2, play_res_x, play_res_y)?;
            Some([nx1.min(nx2), ny1.min(ny2), nx1.max(nx2), ny1.max(ny2)])
        });

        Some(
            syncverse_common::subtitles::SubtitleCue::new_styled(
                start,
                end,
                text,
                style_spans,
                alignment,
            )
            .with_position(position)
            .with_move_anim(move_anim)
            .with_clip_rect(clip_rect)
            .with_fade_ms(self.fade_ms)
            .with_rich_spans(self.spans),
        )
    }

    /// Converts this parsed styled subtitle into a [`syncverse_common::subtitles::SubtitleCue`]
    /// with populated `style_spans`, `rich_spans`, `alignment`, and SSA-default (`384×288`)
    /// normalized positioning/motion/clipping, returning `None` if no visible text remains.
    pub fn into_cue(
        self,
        start: syncverse_common::time::MediaTime,
        end: syncverse_common::time::MediaTime,
    ) -> Option<syncverse_common::subtitles::SubtitleCue> {
        self.into_cue_with_play_res(start, end, 384, 288)
    }
}

/// Internal active inline style state tracked while scanning subtitle tags.
#[derive(Debug, Clone, Copy, Default)]
struct ActiveStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
    color_rgba: Option<[u8; 4]>,
    outline_color_rgba: Option<[u8; 4]>,
    border_width: Option<f32>,
    shadow_depth: Option<f32>,
    font_size_scale: Option<f32>,
    alpha: Option<u8>,
    karaoke_start_ms: Option<u32>,
    karaoke_duration_ms: Option<u32>,
    karaoke_fill: bool,
}

/// Appends text to `spans`, coalescing consecutive runs that share identical style attributes.
fn push_span_text(spans: &mut Vec<SubtitleStyleSpan>, style: ActiveStyle, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if last.bold == style.bold
            && last.italic == style.italic
            && last.underline == style.underline
            && last.strikeout == style.strikeout
            && last.color_rgba == style.color_rgba
            && last.outline_color_rgba == style.outline_color_rgba
            && last.border_width.map(canonical_f32_bits)
                == style.border_width.map(canonical_f32_bits)
            && last.shadow_depth.map(canonical_f32_bits)
                == style.shadow_depth.map(canonical_f32_bits)
            && last.font_size_scale.map(canonical_f32_bits)
                == style.font_size_scale.map(canonical_f32_bits)
            && last.alpha == style.alpha
            && last.karaoke_start_ms == style.karaoke_start_ms
            && last.karaoke_duration_ms == style.karaoke_duration_ms
            && last.karaoke_fill == style.karaoke_fill
        {
            last.text.push_str(text);
            return;
        }
    }
    spans.push(SubtitleStyleSpan {
        text: text.to_string(),
        bold: style.bold,
        italic: style.italic,
        underline: style.underline,
        strikeout: style.strikeout,
        color_rgba: style.color_rgba,
        outline_color_rgba: style.outline_color_rgba,
        border_width: style.border_width,
        shadow_depth: style.shadow_depth,
        font_size_scale: style.font_size_scale,
        alpha: style.alpha,
        karaoke_start_ms: style.karaoke_start_ms,
        karaoke_duration_ms: style.karaoke_duration_ms,
        karaoke_fill: style.karaoke_fill,
    });
}

/// Trims leading and trailing whitespace across span boundaries and drops any spans that become empty.
fn trim_spans(spans: &mut Vec<SubtitleStyleSpan>) {
    // Trim leading whitespace from the first non-empty span(s)
    while let Some(first) = spans.first_mut() {
        let trimmed = first.text.trim_start();
        if trimmed.is_empty() {
            spans.remove(0);
        } else {
            if trimmed.len() != first.text.len() {
                first.text = trimmed.to_string();
            }
            break;
        }
    }

    // Trim trailing whitespace from the last non-empty span(s)
    while let Some(last) = spans.last_mut() {
        let trimmed = last.text.trim_end();
        if trimmed.is_empty() {
            spans.pop();
        } else {
            if trimmed.len() != last.text.len() {
                last.text = trimmed.to_string();
            }
            break;
        }
    }
}

/// Parses an ASS BGR(A) color literal such as `&HBBGGRR&`, `&HAABBGGRR&`, or `HBBGGRR`.
///
/// ASS stores colors in BGR order (`BB` = blue, `GG` = green, `RR` = red) with an optional
/// leading alpha byte where `0x00` is fully opaque and `0xFF` is fully transparent.
pub fn parse_ass_color(raw: &str) -> Option<[u8; 4]> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("&H")
        .or_else(|| trimmed.strip_prefix("&h"))
        .or_else(|| trimmed.strip_prefix('H'))
        .or_else(|| trimmed.strip_prefix('h'))
        .unwrap_or(trimmed)
        .trim_end_matches('&')
        .trim();

    if hex.is_empty() || hex.len() > 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    let val = u32::from_str_radix(hex, 16).ok()?;
    let r = (val & 0xFF) as u8;
    let g = ((val >> 8) & 0xFF) as u8;
    let b = ((val >> 16) & 0xFF) as u8;
    let a = if hex.len() > 6 {
        let ass_alpha = ((val >> 24) & 0xFF) as u8;
        255u8.saturating_sub(ass_alpha)
    } else {
        255
    };
    Some([r, g, b, a])
}

/// Parses an HTML / CSS color value (`#RGB`, `#RGBA`, `#RRGGBB`, `#RRGGBBAA`, or standard named color).
pub fn parse_html_color(raw: &str) -> Option<[u8; 4]> {
    let s = raw.trim().trim_matches(|c| c == '"' || c == '\'').trim();
    if s.is_empty() {
        return None;
    }

    if let Some(hex) = s.strip_prefix('#') {
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return match hex.len() {
            3 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                Some([r, g, b, 255])
            }
            4 => {
                let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
                let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
                let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
                let a = u8::from_str_radix(&hex[3..4], 16).ok()? * 17;
                Some([r, g, b, a])
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some([r, g, b, 255])
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
                Some([r, g, b, a])
            }
            _ => None,
        };
    }

    match s.to_ascii_lowercase().as_str() {
        "white" => Some([255, 255, 255, 255]),
        "black" => Some([0, 0, 0, 255]),
        "red" => Some([255, 0, 0, 255]),
        "green" => Some([0, 128, 0, 255]),
        "lime" => Some([0, 255, 0, 255]),
        "blue" => Some([0, 0, 255, 255]),
        "yellow" => Some([255, 255, 0, 255]),
        "cyan" | "aqua" => Some([0, 255, 255, 255]),
        "magenta" | "fuchsia" => Some([255, 0, 255, 255]),
        "orange" => Some([255, 165, 0, 255]),
        "purple" => Some([128, 0, 128, 255]),
        "pink" => Some([255, 192, 203, 255]),
        "gray" | "grey" => Some([128, 128, 128, 255]),
        "silver" => Some([192, 192, 192, 255]),
        "gold" => Some([255, 215, 0, 255]),
        "navy" => Some([0, 0, 128, 255]),
        "teal" => Some([0, 128, 128, 255]),
        "maroon" => Some([128, 0, 0, 255]),
        "olive" => Some([128, 128, 0, 255]),
        _ => None,
    }
}

/// Parses an ASS inverted hexadecimal alpha literal such as `&HAA&`, `&HAA`, or `AA`.
///
/// ASS alpha is inverted relative to RGBA opacity:
/// - `&H00&` -> `255` (fully opaque)
/// - `&HFF&` -> `0` (fully transparent)
pub fn parse_ass_alpha(raw: &str) -> Option<u8> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("&H")
        .or_else(|| trimmed.strip_prefix("&h"))
        .or_else(|| trimmed.strip_prefix('H'))
        .or_else(|| trimmed.strip_prefix('h'))
        .unwrap_or(trimmed)
        .trim_end_matches('&')
        .trim();

    if hex.is_empty() || hex.len() > 2 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }

    let ass_alpha = u8::from_str_radix(hex, 16).ok()?;
    Some(255u8.saturating_sub(ass_alpha))
}

/// Parses a non-negative millisecond argument (integer or rounded float) into `u32`.
fn parse_ms_arg(s: &str) -> Option<u32> {
    let t = s.trim();
    t.parse::<u32>().ok().or_else(|| {
        t.parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0 && *v <= u32::MAX as f32)
            .map(|v| v.round() as u32)
    })
}

/// Parses a two-argument parenthesized tag body like `(192.5, 200)` into `(f32, f32)`.
fn parse_paren_f32_pair(rest: &str) -> Option<(f32, f32)> {
    let args = rest.trim_start().strip_prefix('(')?;
    let inner = args.split(')').next()?;
    let mut parts = inner.split(',');
    let x = parts.next()?.trim().parse::<f32>().ok()?;
    let y = parts.next()?.trim().parse::<f32>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    if x.is_finite() && y.is_finite() {
        Some((x, y))
    } else {
        None
    }
}

/// Parses a two-argument parenthesized millisecond pair like `(200, 300)` into `(u32, u32)`.
fn parse_paren_u32_pair(rest: &str) -> Option<(u32, u32)> {
    let args = rest.trim_start().strip_prefix('(')?;
    let inner = args.split(')').next()?;
    let mut parts = inner.split(',');
    let a = parse_ms_arg(parts.next()?)?;
    let b = parse_ms_arg(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((a, b))
}

/// Parses `\move(x1,y1,x2,y2)` or `\move(x1,y1,x2,y2,t1,t2)` in raw script resolution space.
fn parse_ass_move(rest: &str) -> Option<SubtitleMove> {
    let args = rest.trim_start().strip_prefix('(')?;
    let inner = args.split(')').next()?;
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    if parts.len() != 4 && parts.len() != 6 {
        return None;
    }
    let x1 = parts[0].parse::<f32>().ok()?;
    let y1 = parts[1].parse::<f32>().ok()?;
    let x2 = parts[2].parse::<f32>().ok()?;
    let y2 = parts[3].parse::<f32>().ok()?;
    if !x1.is_finite() || !y1.is_finite() || !x2.is_finite() || !y2.is_finite() {
        return None;
    }
    let (t1_ms, t2_ms) = if parts.len() == 6 {
        (Some(parse_ms_arg(parts[4])?), Some(parse_ms_arg(parts[5])?))
    } else {
        (None, None)
    };
    Some(SubtitleMove {
        x1,
        y1,
        x2,
        y2,
        t1_ms,
        t2_ms,
    })
}

/// Parses a rectangular `\clip(x1,y1,x2,y2)` box in raw script resolution space.
///
/// Vector drawings such as `\clip(m 0 0 l 100 0 100 100)` or `\clip(2, m ...)` return `None`
/// and are silently skipped without emitting raw tag text.
fn parse_ass_clip_rect(rest: &str) -> Option<[f32; 4]> {
    let args = rest.trim_start().strip_prefix('(')?;
    let inner = args.split(')').next()?;
    let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        return None;
    }
    let x1 = parts[0].parse::<f32>().ok()?;
    let y1 = parts[1].parse::<f32>().ok()?;
    let x2 = parts[2].parse::<f32>().ok()?;
    let y2 = parts[3].parse::<f32>().ok()?;
    if x1.is_finite() && y1.is_finite() && x2.is_finite() && y2.is_finite() {
        Some([x1, y1, x2, y2])
    } else {
        None
    }
}

/// Parses a leading non-negative ASCII floating-point number (used for `\bord<N>` and `\shad<N>`).
fn parse_leading_non_negative_f32(s: &str) -> Option<f32> {
    let s = s.trim_start();
    let s = s.strip_prefix('+').unwrap_or(s);
    let mut seen_dot = false;
    let mut end = 0;
    for (idx, b) in s.bytes().enumerate() {
        if b.is_ascii_digit() {
            end = idx + 1;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
            end = idx + 1;
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    let val = s[..end].parse::<f32>().ok()?;
    if val.is_finite() && val >= 0.0 {
        Some(val)
    } else {
        None
    }
}

/// Parses a leading positive ASCII floating-point number (used for `\fs<num>`).
fn parse_leading_positive_f32(s: &str) -> Option<f32> {
    parse_leading_non_negative_f32(s).filter(|&v| v > 0.0)
}

/// Parses a leading unsigned ASCII integer (used for karaoke centisecond tags).
fn parse_leading_u32(s: &str) -> Option<u32> {
    let end = s.bytes().take_while(u8::is_ascii_digit).count();
    if end == 0 {
        return None;
    }
    s[..end].parse::<u32>().ok()
}

/// Mutable parser state updated while processing an ASS `{...}` override block.
struct AssOverrideState<'a> {
    base_style: ActiveStyle,
    base_font_size: f32,
    style: &'a mut ActiveStyle,
    alignment: &'a mut SubtitleAlignment,
    position: &'a mut Option<(f32, f32)>,
    move_anim: &'a mut Option<SubtitleMove>,
    clip_rect: &'a mut Option<[f32; 4]>,
    fade_ms: &'a mut Option<(u32, u32)>,
    karaoke_cursor_ms: &'a mut u32,
    in_drawing_mode: &'a mut bool,
}

/// Applies all ASS override tags within a `{...}` block to `state`.
fn apply_ass_override_block(block: &str, state: &mut AssOverrideState<'_>) {
    for raw_tag in block.split('\\').skip(1) {
        let tag = raw_tag.trim();
        if tag.is_empty() {
            continue;
        }

        // Explicit screen position: \pos(x,y)
        // ASS semantics: \pos and \move are mutually exclusive; the first one in the line wins.
        if let Some(rest) = tag.strip_prefix("pos") {
            if state.position.is_none() && state.move_anim.is_none() {
                if let Some(pos) = parse_paren_f32_pair(rest) {
                    *state.position = Some(pos);
                }
            }
            continue;
        }

        // Motion animation: \move(x1,y1,x2,y2[,t1,t2])
        // ASS semantics: \pos and \move are mutually exclusive; the first one in the line wins.
        if let Some(rest) = tag.strip_prefix("move") {
            if state.position.is_none() && state.move_anim.is_none() {
                if let Some(mv) = parse_ass_move(rest) {
                    *state.move_anim = Some(mv);
                }
            }
            continue;
        }

        // Rectangular clip region: \clip(x1,y1,x2,y2) (vector \clip(m ...) ignored gracefully)
        if let Some(rest) = tag.strip_prefix("clip") {
            if rest.trim_start().starts_with('(') {
                if let Some(rect) = parse_ass_clip_rect(rest) {
                    *state.clip_rect = Some(rect);
                }
                continue;
            }
        }

        // Inverted clip: \iclip(...) — ignore gracefully without triggering \i
        if let Some(rest) = tag.strip_prefix("iclip") {
            if rest.trim_start().starts_with('(') {
                continue;
            }
        }

        // Fade timings: \fad(in_ms,out_ms) (must not match \fade(...))
        if let Some(rest) = tag.strip_prefix("fad") {
            if rest.trim_start().starts_with('(') {
                if let Some(fad) = parse_paren_u32_pair(rest) {
                    *state.fade_ms = Some(fad);
                }
                continue;
            }
        }

        // Global alpha override: \alpha&HAA& (inverted ASS alpha; check before \a)
        if let Some(rest) = tag.strip_prefix("alpha") {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                state.style.alpha = state.base_style.alpha;
            } else if let Some(a) = parse_ass_alpha(trimmed) {
                state.style.alpha = Some(a);
            }
            continue;
        }

        // Primary alpha override: \1a&HAA& (inverted ASS alpha)
        if let Some(rest) = tag.strip_prefix("1a") {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                state.style.alpha = state.base_style.alpha;
            } else if let Some(a) = parse_ass_alpha(trimmed) {
                state.style.alpha = Some(a);
            }
            continue;
        }

        // Alignment: \an1..\an9 (check before \a)
        if let Some(rest) = tag.strip_prefix("an") {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(num) = digits.parse::<u8>() {
                if let Some(a) = SubtitleAlignment::from_ass_an(num) {
                    *state.alignment = a;
                }
            }
            continue;
        }

        // Legacy SSA alignment: \a1..\a11 (must start with digit, not \alpha)
        if let Some(rest) = tag.strip_prefix('a') {
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(num) = digits.parse::<u8>() {
                    if let Some(a) = SubtitleAlignment::from_ssa_a(num) {
                        *state.alignment = a;
                    }
                }
                continue;
            }
        }

        // Font size override: \fs<num> (must not match \fsp, \fscx, \fscy)
        if let Some(rest) = tag.strip_prefix("fs") {
            if rest.is_empty() {
                state.style.font_size_scale = state.base_style.font_size_scale;
                continue;
            }
            if rest
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_digit() || *b == b'.' || *b == b'+')
            {
                if let Some(fs) = parse_leading_positive_f32(rest) {
                    let scale = (fs / state.base_font_size)
                        .clamp(MIN_FONT_SIZE_SCALE, MAX_FONT_SIZE_SCALE);
                    state.style.font_size_scale = Some(scale);
                }
                continue;
            }
        }

        // Karaoke smooth fill: \kf<cs> (check before \k)
        if let Some(rest) = tag.strip_prefix("kf") {
            if let Some(cs) = parse_leading_u32(rest) {
                let dur_ms = cs.saturating_mul(10);
                state.style.karaoke_start_ms = Some(*state.karaoke_cursor_ms);
                state.style.karaoke_duration_ms = Some(dur_ms);
                state.style.karaoke_fill = true;
                *state.karaoke_cursor_ms = state.karaoke_cursor_ms.saturating_add(dur_ms);
                continue;
            }
        }

        // Karaoke outline step highlight: \ko<cs> (check before \k)
        if let Some(rest) = tag.strip_prefix("ko") {
            if let Some(cs) = parse_leading_u32(rest) {
                let dur_ms = cs.saturating_mul(10);
                state.style.karaoke_start_ms = Some(*state.karaoke_cursor_ms);
                state.style.karaoke_duration_ms = Some(dur_ms);
                state.style.karaoke_fill = false;
                *state.karaoke_cursor_ms = state.karaoke_cursor_ms.saturating_add(dur_ms);
                continue;
            }
        }

        // Karaoke smooth fill alias: \K<cs>
        if let Some(rest) = tag.strip_prefix('K') {
            if let Some(cs) = parse_leading_u32(rest) {
                let dur_ms = cs.saturating_mul(10);
                state.style.karaoke_start_ms = Some(*state.karaoke_cursor_ms);
                state.style.karaoke_duration_ms = Some(dur_ms);
                state.style.karaoke_fill = true;
                *state.karaoke_cursor_ms = state.karaoke_cursor_ms.saturating_add(dur_ms);
                continue;
            }
        }

        // Karaoke step highlight: \k<cs> (must start with digit, not \kt)
        if let Some(rest) = tag.strip_prefix('k') {
            if let Some(cs) = parse_leading_u32(rest) {
                let dur_ms = cs.saturating_mul(10);
                state.style.karaoke_start_ms = Some(*state.karaoke_cursor_ms);
                state.style.karaoke_duration_ms = Some(dur_ms);
                state.style.karaoke_fill = false;
                *state.karaoke_cursor_ms = state.karaoke_cursor_ms.saturating_add(dur_ms);
                continue;
            }
        }

        // Outline color: \3c&HBBGGRR&
        if let Some(rest) = tag.strip_prefix("3c") {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                state.style.outline_color_rgba = state.base_style.outline_color_rgba;
            } else if let Some(rgba) = parse_ass_color(trimmed) {
                state.style.outline_color_rgba = Some(rgba);
            }
            continue;
        }

        // Outline border width: \bord<N> (check before \b)
        if let Some(rest) = tag.strip_prefix("bord") {
            if rest.is_empty() {
                state.style.border_width = state.base_style.border_width;
                continue;
            }
            if rest
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_digit() || *b == b'.' || *b == b'+')
            {
                if let Some(val) = parse_leading_non_negative_f32(rest) {
                    state.style.border_width = Some(val.clamp(0.0, 16.0));
                }
                continue;
            }
        }

        // Shadow depth: \shad<N> (check before \s)
        if let Some(rest) = tag.strip_prefix("shad") {
            if rest.is_empty() {
                state.style.shadow_depth = state.base_style.shadow_depth;
                continue;
            }
            if rest
                .as_bytes()
                .first()
                .is_some_and(|b| b.is_ascii_digit() || *b == b'.' || *b == b'+')
            {
                if let Some(val) = parse_leading_non_negative_f32(rest) {
                    state.style.shadow_depth = Some(val.clamp(0.0, 16.0));
                }
                continue;
            }
        }

        // Strikeout: \s0, \s1 (must not match \shad, \sax, etc.)
        if let Some(rest) = tag.strip_prefix('s') {
            if rest.is_empty() {
                state.style.strikeout = state.base_style.strikeout;
                continue;
            }
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(val) = digits.parse::<u32>() {
                    state.style.strikeout = val != 0;
                }
                continue;
            }
        }

        // Primary color: \1c... or \c... (must not match \clip)
        if let Some(rest) = tag.strip_prefix("1c") {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                state.style.color_rgba = state.base_style.color_rgba;
            } else if let Some(rgba) = parse_ass_color(trimmed) {
                state.style.color_rgba = Some(rgba);
            }
            continue;
        }
        if let Some(rest) = tag.strip_prefix('c') {
            if rest.is_empty()
                || rest.starts_with('&')
                || rest.starts_with('H')
                || rest.starts_with('h')
            {
                let trimmed = rest.trim();
                if trimmed.is_empty() {
                    state.style.color_rgba = state.base_style.color_rgba;
                } else if let Some(rgba) = parse_ass_color(trimmed) {
                    state.style.color_rgba = Some(rgba);
                }
                continue;
            }
        }

        // Bold: \b0, \b1, \b700 (must not match \bord, \blur, \be)
        if let Some(rest) = tag.strip_prefix('b') {
            if rest.is_empty() {
                state.style.bold = state.base_style.bold;
                continue;
            }
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(val) = digits.parse::<u32>() {
                    state.style.bold = val == 1 || val >= 600;
                }
                continue;
            }
        }

        // Italic: \i0, \i1 (must not match \iclip)
        if let Some(rest) = tag.strip_prefix('i') {
            if rest.is_empty() {
                state.style.italic = state.base_style.italic;
                continue;
            }
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(val) = digits.parse::<u32>() {
                    state.style.italic = val != 0;
                }
                continue;
            }
        }

        // Underline: \u0, \u1
        if let Some(rest) = tag.strip_prefix('u') {
            if rest.is_empty() {
                state.style.underline = state.base_style.underline;
                continue;
            }
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(val) = digits.parse::<u32>() {
                    state.style.underline = val != 0;
                }
                continue;
            }
        }

        // Drawing mode: \p1..\pN / \p0 (must not match \pos, \pbo)
        if let Some(rest) = tag.strip_prefix('p') {
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(scale) = digits.parse::<u32>() {
                    *state.in_drawing_mode = scale > 0;
                }
                continue;
            }
        }

        // Reset style: \r or \r<StyleName>
        if tag == "r" || tag.starts_with('r') {
            *state.style = state.base_style;
            *state.in_drawing_mode = false;
        }
    }
}

/// Parses ASS/SSA dialogue text with inline override tags (`{\b1}`, `{\i1}`, `{\u1}`,
/// `{\c&HBBGGRR&}`, `{\1c&HBBGGRR&}`, `{\fs<num>}`, `{\alpha&HAA&}`, `{\1a&HAA&}`,
/// `{\k<cs>}`, `{\kf<cs>}`, `{\K<cs>}`, `{\ko<cs>}`, `{\an8}`, `{\pos(x,y)}`,
/// `{\move(x1,y1,x2,y2[,t1,t2])}`, `{\clip(x1,y1,x2,y2)}`, `{\fad(in,out)}`, `{\r}`)
/// into styled spans, alignment, position, motion, clipping, and fade timings, starting from `defaults`.
pub fn parse_ass_styled_text_with_defaults(
    raw: &str,
    defaults: AssStyleDefaults,
) -> StyledSubtitleText {
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    let base_font_size = defaults
        .font_size
        .filter(|&v| v.is_finite() && v > 0.0)
        .unwrap_or(DEFAULT_ASS_BASE_FONT_SIZE);
    let base_style = ActiveStyle {
        bold: defaults.bold,
        italic: defaults.italic,
        underline: defaults.underline,
        strikeout: false,
        color_rgba: defaults.primary_color,
        outline_color_rgba: None,
        border_width: None,
        shadow_depth: None,
        font_size_scale: None,
        alpha: None,
        karaoke_start_ms: None,
        karaoke_duration_ms: None,
        karaoke_fill: false,
    };
    let mut style = base_style;
    let mut alignment = defaults.alignment;
    let mut position: Option<(f32, f32)> = None;
    let mut move_anim: Option<SubtitleMove> = None;
    let mut clip_rect: Option<[f32; 4]> = None;
    let mut fade_ms: Option<(u32, u32)> = None;
    let mut karaoke_cursor_ms: u32 = 0;
    let mut in_drawing_mode = false;
    let mut spans: Vec<SubtitleStyleSpan> = Vec::new();
    let mut current_run = String::new();

    while i < chars.len() {
        let ch = chars[i];
        if ch == '{' {
            if !current_run.is_empty() {
                push_span_text(&mut spans, style, &current_run);
                current_run.clear();
            }
            let block_start = i + 1;
            let mut block_end = block_start;
            while block_end < chars.len() && chars[block_end] != '}' {
                block_end += 1;
            }
            let block: String = chars[block_start..block_end].iter().collect();
            let mut state = AssOverrideState {
                base_style,
                base_font_size,
                style: &mut style,
                alignment: &mut alignment,
                position: &mut position,
                move_anim: &mut move_anim,
                clip_rect: &mut clip_rect,
                fade_ms: &mut fade_ms,
                karaoke_cursor_ms: &mut karaoke_cursor_ms,
                in_drawing_mode: &mut in_drawing_mode,
            };
            apply_ass_override_block(&block, &mut state);
            i = if block_end < chars.len() {
                block_end + 1
            } else {
                block_end
            };
            continue;
        }

        if in_drawing_mode {
            i += 1;
            continue;
        }

        if ch == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                'N' | 'n' => {
                    current_run.push('\n');
                    i += 2;
                    continue;
                }
                'h' => {
                    current_run.push(' ');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        current_run.push(ch);
        i += 1;
    }

    if !current_run.is_empty() {
        push_span_text(&mut spans, style, &current_run);
    }

    trim_spans(&mut spans);
    StyledSubtitleText {
        alignment,
        spans,
        position,
        fade_ms,
        move_anim,
        clip_rect,
    }
}

/// Parses ASS/SSA dialogue text with inline override tags (`{\b1}`, `{\i1}`, `{\u1}`,
/// `{\c&HBBGGRR&}`, `{\1c&HBBGGRR&}`, `{\an8}`, `{\pos(x,y)}`, `{\fad(in,out)}`, `{\r}`)
/// into styled spans, alignment, position, and fade timings.
///
/// Suppresses vector drawing payloads (`\p1`..`\p0`) and converts `\N`/`\n` to newlines and
/// `\h` to spaces, preserving plain-text parity with [`crate::subtitles::clean_ass_text`].
pub fn parse_ass_styled_text(raw: &str) -> StyledSubtitleText {
    parse_ass_styled_text_with_defaults(raw, AssStyleDefaults::default())
}

/// Unescapes standard HTML entities in a subtitle text segment (`&amp;` decoded last).
fn unescape_html_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

/// Extracts the `color` attribute value from an HTML `<font ...>` opening tag body.
fn extract_font_color_attr(tag_body: &str) -> Option<[u8; 4]> {
    let lower = tag_body.to_ascii_lowercase();
    let idx = lower.find("color")?;
    let after_key = &tag_body[idx + "color".len()..];
    let after_eq = after_key.trim_start().strip_prefix('=')?.trim_start();

    let raw_val = if let Some(rest) = after_eq.strip_prefix('"') {
        rest.split('"').next()?
    } else if let Some(rest) = after_eq.strip_prefix('\'') {
        rest.split('\'').next()?
    } else {
        after_eq
            .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
            .next()?
    };

    parse_html_color(raw_val)
}

/// Parses SRT or WebVTT inline formatting markup (`<b>`, `<i>`, `<u>`, `<font color="...">`,
/// WebVTT `<c.color>`, SRT `{b}`/`{i}`/`{u}`, and embedded ASS `{\an8}` alignment tags) into
/// styled text spans and alignment.
pub fn parse_markup_styled_text(raw: &str) -> StyledSubtitleText {
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;

    let mut bold_depth: usize = 0;
    let mut italic_depth: usize = 0;
    let mut underline_depth: usize = 0;
    let mut color_stack: Vec<Option<[u8; 4]>> = Vec::new();
    let mut alignment = SubtitleAlignment::BottomCenter;
    let mut position: Option<(f32, f32)> = None;
    let mut move_anim: Option<SubtitleMove> = None;
    let mut clip_rect: Option<[f32; 4]> = None;
    let mut fade_ms: Option<(u32, u32)> = None;
    let mut karaoke_cursor_ms: u32 = 0;

    let mut spans: Vec<SubtitleStyleSpan> = Vec::new();
    let mut current_run = String::new();

    let active_style = |b: usize, it: usize, u: usize, cs: &[Option<[u8; 4]>]| ActiveStyle {
        bold: b > 0,
        italic: it > 0,
        underline: u > 0,
        strikeout: false,
        color_rgba: cs.iter().rev().copied().flatten().next(),
        outline_color_rgba: None,
        border_width: None,
        shadow_depth: None,
        font_size_scale: None,
        alpha: None,
        karaoke_start_ms: None,
        karaoke_duration_ms: None,
        karaoke_fill: false,
    };

    while i < chars.len() {
        match chars[i] {
            '<' => {
                if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '>') {
                    let end = i + 1 + rel_end;
                    if !chars[i + 1..end].contains(&'\n') {
                        let flushed = unescape_html_entities(&current_run);
                        push_span_text(
                            &mut spans,
                            active_style(bold_depth, italic_depth, underline_depth, &color_stack),
                            &flushed,
                        );
                        current_run.clear();

                        let tag_inner: String = chars[i + 1..end].iter().collect();
                        let tag_trimmed = tag_inner.trim();
                        let tag_lower = tag_trimmed.to_ascii_lowercase();

                        if tag_lower == "b" || tag_lower == "strong" {
                            bold_depth += 1;
                        } else if tag_lower == "/b" || tag_lower == "/strong" {
                            bold_depth = bold_depth.saturating_sub(1);
                        } else if tag_lower == "i" || tag_lower == "em" {
                            italic_depth += 1;
                        } else if tag_lower == "/i" || tag_lower == "/em" {
                            italic_depth = italic_depth.saturating_sub(1);
                        } else if tag_lower == "u" {
                            underline_depth += 1;
                        } else if tag_lower == "/u" {
                            underline_depth = underline_depth.saturating_sub(1);
                        } else if tag_lower == "font" || tag_lower.starts_with("font ") {
                            let parsed = extract_font_color_attr(tag_trimmed);
                            color_stack.push(parsed);
                        } else if tag_lower == "/font" {
                            color_stack.pop();
                        } else if let Some(classes) = tag_lower.strip_prefix("c.") {
                            // WebVTT class tag e.g. <c.yellow> or <c.red.bold>
                            let color = classes
                                .split('.')
                                .find_map(parse_html_color);
                            color_stack.push(color);
                        } else if tag_lower == "/c" {
                            color_stack.pop();
                        } else if tag_lower == "br" || tag_lower == "br/" || tag_lower == "br /" {
                            current_run.push('\n');
                        }

                        i = end + 1;
                        continue;
                    }
                }
                current_run.push('<');
                i += 1;
            }
            '{' => {
                if let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == '}') {
                    let end = i + 1 + rel_end;
                    if !chars[i + 1..end].contains(&'\n') {
                        let flushed = unescape_html_entities(&current_run);
                        push_span_text(
                            &mut spans,
                            active_style(bold_depth, italic_depth, underline_depth, &color_stack),
                            &flushed,
                        );
                        current_run.clear();

                        let brace_inner: String = chars[i + 1..end].iter().collect();
                        let trimmed = brace_inner.trim();
                        let lower = trimmed.to_ascii_lowercase();

                        if lower == "b" {
                            bold_depth += 1;
                        } else if lower == "/b" {
                            bold_depth = bold_depth.saturating_sub(1);
                        } else if lower == "i" {
                            italic_depth += 1;
                        } else if lower == "/i" {
                            italic_depth = italic_depth.saturating_sub(1);
                        } else if lower == "u" {
                            underline_depth += 1;
                        } else if lower == "/u" {
                            underline_depth = underline_depth.saturating_sub(1);
                        } else if trimmed.starts_with('\\') {
                            // Embedded ASS override block inside SRT (e.g., {\an8}, {\b1}, {\c&H...&})
                            let mut style = active_style(
                                bold_depth,
                                italic_depth,
                                underline_depth,
                                &color_stack,
                            );
                            let mut drawing = false;
                            let prev_color = style.color_rgba;
                            let mut state = AssOverrideState {
                                base_style: ActiveStyle::default(),
                                base_font_size: DEFAULT_ASS_BASE_FONT_SIZE,
                                style: &mut style,
                                alignment: &mut alignment,
                                position: &mut position,
                                move_anim: &mut move_anim,
                                clip_rect: &mut clip_rect,
                                fade_ms: &mut fade_ms,
                                karaoke_cursor_ms: &mut karaoke_cursor_ms,
                                in_drawing_mode: &mut drawing,
                            };
                            apply_ass_override_block(trimmed, &mut state);
                            bold_depth = usize::from(style.bold);
                            italic_depth = usize::from(style.italic);
                            underline_depth = usize::from(style.underline);
                            if style.color_rgba != prev_color {
                                if let Some(c) = style.color_rgba {
                                    color_stack.push(Some(c));
                                } else {
                                    color_stack.clear();
                                }
                            }
                        }

                        i = end + 1;
                        continue;
                    }
                }
                current_run.push('{');
                i += 1;
            }
            ch => {
                current_run.push(ch);
                i += 1;
            }
        }
    }

    if !current_run.is_empty() {
        let flushed = unescape_html_entities(&current_run);
        push_span_text(
            &mut spans,
            active_style(bold_depth, italic_depth, underline_depth, &color_stack),
            &flushed,
        );
    }

    trim_spans(&mut spans);
    StyledSubtitleText {
        alignment,
        spans,
        position,
        fade_ms,
        move_anim,
        clip_rect,
    }
}

/// Convenience alias for parsing SubRip (`.srt`) inline styled text.
pub fn parse_srt_styled_text(raw: &str) -> StyledSubtitleText {
    parse_markup_styled_text(raw)
}

/// Convenience alias for parsing WebVTT (`.vtt`) inline styled text.
pub fn parse_vtt_styled_text(raw: &str) -> StyledSubtitleText {
    parse_markup_styled_text(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitles::{clean_ass_text, clean_srt_text, clean_vtt_text};

    #[test]
    fn test_ass_alignment_roundtrip_and_color_parsing() {
        for n in 1..=9 {
            let align = SubtitleAlignment::from_ass_an(n).expect("valid numpad alignment");
            assert_eq!(align.to_ass_an(), n);
        }
        assert_eq!(SubtitleAlignment::from_ass_an(0), None);
        assert_eq!(SubtitleAlignment::from_ass_an(10), None);
        assert_eq!(SubtitleAlignment::from_ass_an(8), Some(SubtitleAlignment::TopCenter));

        // ASS BGR color: &H0000FF& = Red (R=255, G=0, B=0, A=255)
        assert_eq!(parse_ass_color("&H0000FF&"), Some([255, 0, 0, 255]));
        // ASS BGR color: &HFF0000& = Blue (R=0, G=0, B=255, A=255)
        assert_eq!(parse_ass_color("&HFF0000&"), Some([0, 0, 255, 255]));
        // ASS ABGR color: &H8000FF00& = semi-transparent Green (alpha = 255 - 128 = 127)
        assert_eq!(parse_ass_color("&H8000FF00&"), Some([0, 255, 0, 127]));
    }

    #[test]
    fn test_parse_ass_styled_text_tags_and_plain_parity() {
        let raw = r#"{\an8\b1\i1\c&H00FFFF&}Top Yellow Bold Italic{\b0\u1\c&HFF0000&} Blue Underlined{\r}\NPlain Line"#;
        let styled = parse_ass_styled_text(raw);

        assert_eq!(styled.alignment, SubtitleAlignment::TopCenter);
        assert_eq!(styled.spans.len(), 3);

        assert_eq!(styled.spans[0].text, "Top Yellow Bold Italic");
        assert!(styled.spans[0].bold);
        assert!(styled.spans[0].italic);
        assert!(!styled.spans[0].underline);
        assert_eq!(styled.spans[0].color_rgba, Some([255, 255, 0, 255]));

        assert_eq!(styled.spans[1].text, " Blue Underlined");
        assert!(!styled.spans[1].bold);
        assert!(styled.spans[1].italic);
        assert!(styled.spans[1].underline);
        assert_eq!(styled.spans[1].color_rgba, Some([0, 0, 255, 255]));

        assert_eq!(styled.spans[2].text, "\nPlain Line");
        assert!(!styled.spans[2].bold);
        assert!(!styled.spans[2].italic);
        assert!(!styled.spans[2].underline);
        assert_eq!(styled.spans[2].color_rgba, None);

        // Plain text must match existing clean_ass_text 100%
        assert_eq!(styled.plain_text(), clean_ass_text(raw));
    }

    #[test]
    fn test_parse_ass_styled_text_suppresses_vector_drawings() {
        let raw = r#"{\an7\p1}m 0 0 l 100 0 100 100{\p0}{\b1}Visible"#;
        let styled = parse_ass_styled_text(raw);
        assert_eq!(styled.alignment, SubtitleAlignment::TopLeft);
        assert_eq!(styled.spans.len(), 1);
        assert_eq!(styled.spans[0].text, "Visible");
        assert!(styled.spans[0].bold);
        assert_eq!(styled.plain_text(), clean_ass_text(raw));
    }

    #[test]
    fn test_parse_srt_and_vtt_styled_markup() {
        let srt_raw = r##"{\an8}<b>Bold</b> <i><u>Italic Under</u></i> <font color="#ff8000">Orange &amp; Bright</font>"##;
        let styled = parse_srt_styled_text(srt_raw);
        assert_eq!(styled.alignment, SubtitleAlignment::TopCenter);
        assert_eq!(styled.plain_text(), clean_srt_text(srt_raw));

        assert_eq!(styled.spans[0].text, "Bold");
        assert!(styled.spans[0].bold);
        assert!(!styled.spans[0].italic);

        assert_eq!(styled.spans[1].text, " ");
        assert!(!styled.spans[1].bold);

        assert_eq!(styled.spans[2].text, "Italic Under");
        assert!(styled.spans[2].italic);
        assert!(styled.spans[2].underline);

        assert_eq!(styled.spans[3].text, " ");
        assert_eq!(styled.spans[3].color_rgba, None);

        assert_eq!(styled.spans[4].text, "Orange & Bright");
        assert_eq!(styled.spans[4].color_rgba, Some([255, 128, 0, 255]));

        // WebVTT class color & voice tag handling
        let vtt_raw = "<v Alice><c.yellow><b>Alert</b></c> <00:01.000>normal</v>";
        let vtt_styled = parse_vtt_styled_text(vtt_raw);
        assert_eq!(vtt_styled.alignment, SubtitleAlignment::BottomCenter);
        assert_eq!(vtt_styled.plain_text(), clean_vtt_text(vtt_raw));
        assert_eq!(vtt_styled.spans.len(), 2);
        assert_eq!(vtt_styled.spans[0].text, "Alert");
        assert!(vtt_styled.spans[0].bold);
        assert_eq!(vtt_styled.spans[0].color_rgba, Some([255, 255, 0, 255]));
        assert_eq!(vtt_styled.spans[1].text, " normal");
        assert!(!vtt_styled.spans[1].bold);
        assert_eq!(vtt_styled.spans[1].color_rgba, None);
    }

    #[test]
    fn test_nested_font_color_stack() {
        let raw = r##"<font color="red">Outer <font color="#00ff00">Inner</font> Outer2</font>"##;
        let styled = parse_srt_styled_text(raw);
        assert_eq!(styled.spans.len(), 3);
        assert_eq!(styled.spans[0].color_rgba, Some([255, 0, 0, 255]));
        assert_eq!(styled.spans[1].color_rgba, Some([0, 255, 0, 255]));
        assert_eq!(styled.spans[2].color_rgba, Some([255, 0, 0, 255]));
        assert_eq!(styled.plain_text(), "Outer Inner Outer2");
    }

    #[test]
    fn test_parse_ass_pos_and_fad_tags_and_fade_alpha() {
        let raw = r#"{\an7\pos(640.5, 120)\fad(250, 500)\b1}Opening Sign"#;
        let styled = parse_ass_styled_text(raw);
        assert_eq!(styled.alignment, SubtitleAlignment::TopLeft);
        assert_eq!(styled.position, Some((640.5, 120.0)));
        assert_eq!(styled.fade_ms, Some((250, 500)));
        assert_eq!(styled.plain_text(), "Opening Sign");
        assert!(styled.spans[0].bold);

        // Fade alpha evaluation over a 2000ms cue
        assert!((styled.fade_alpha_at(0, 2000) - 0.0).abs() < 1e-5);
        assert!((styled.fade_alpha_at(125, 2000) - 0.5).abs() < 1e-5);
        assert!((styled.fade_alpha_at(1000, 2000) - 1.0).abs() < 1e-5);
        assert!((styled.fade_alpha_at(1750, 2000) - 0.5).abs() < 1e-5);
        assert!((styled.fade_alpha_at(2000, 2000) - 0.0).abs() < 1e-5);

        // Complex \fade(...) must NOT be misparsed as \fad(in,out)
        let complex_fade = r#"{\fade(255,0,255,0,500,1500,2000)}Complex Fade"#;
        let parsed_complex = parse_ass_styled_text(complex_fade);
        assert_eq!(parsed_complex.fade_ms, None);
        assert_eq!(parsed_complex.fade_alpha_at(0, 2000), 1.0);
        assert_eq!(parsed_complex.plain_text(), "Complex Fade");

        // Plain dialogue without \pos/\fad leaves both as None
        let plain = parse_ass_styled_text("Plain text");
        assert_eq!(plain.position, None);
        assert_eq!(plain.fade_ms, None);
    }
}
