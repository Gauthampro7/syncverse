//! Pure-Rust Advanced SubStation Alpha (.ass / .ssa) subtitle parser.

use std::collections::HashMap;

use syncverse_common::subtitles::{SubtitleCue, SubtitleMove};
use syncverse_common::time::MediaTime;

use crate::subtitles::style::{
    parse_ass_color, parse_ass_styled_text, parse_ass_styled_text_with_defaults, AssStyleDefaults,
    SubtitleAlignment,
};
use crate::subtitles::SubtitleParseError;

/// Canonical bit pattern helper for `f32` equality on `AssStyle::font_size`.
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

/// Script-level resolution metadata parsed from the `[Script Info]` section of an ASS/SSA file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AssScriptInfo {
    /// Virtual script canvas width (`PlayResX`), if declared and positive.
    pub play_res_x: Option<u32>,
    /// Virtual script canvas height (`PlayResY`), if declared and positive.
    pub play_res_y: Option<u32>,
}

impl AssScriptInfo {
    /// Returns the effective `(PlayResX, PlayResY)` resolution, applying standard SSA/ASS
    /// defaults (`384×288`, or 4:3 derivation when only one axis is specified).
    pub fn effective_play_res(&self) -> (u32, u32) {
        match (
            self.play_res_x.filter(|&w| w > 0),
            self.play_res_y.filter(|&h| h > 0),
        ) {
            (Some(w), Some(h)) => (w, h),
            (Some(w), None) => (w, ((u64::from(w) * 3) / 4).max(1) as u32),
            (None, Some(h)) => (((u64::from(h) * 4) / 3).max(1) as u32, h),
            (None, None) => (384, 288),
        }
    }

    /// Normalizes a `\pos(x, y)` coordinate pair from script resolution space into `[0.0, 1.0]`
    /// viewport coordinates when both `play_res_x` and `play_res_y` are positive.
    pub fn normalize_position(&self, x: f32, y: f32) -> Option<(f32, f32)> {
        let rx = self.play_res_x.filter(|&w| w > 0)? as f32;
        let ry = self.play_res_y.filter(|&h| h > 0)? as f32;
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        Some(((x / rx).clamp(0.0, 1.0), (y / ry).clamp(0.0, 1.0)))
    }

    /// Normalizes a `\move(x1, y1, x2, y2[, t1, t2])` animation from script resolution space
    /// into `[0.0, 1.0]` viewport coordinates when both `play_res_x` and `play_res_y` are positive.
    pub fn normalize_move(&self, mv: SubtitleMove) -> Option<SubtitleMove> {
        let (x1, y1) = self.normalize_position(mv.x1, mv.y1)?;
        let (x2, y2) = self.normalize_position(mv.x2, mv.y2)?;
        Some(SubtitleMove {
            x1,
            y1,
            x2,
            y2,
            t1_ms: mv.t1_ms,
            t2_ms: mv.t2_ms,
        })
    }

    /// Normalizes a rectangular `\clip(x1, y1, x2, y2)` region from script resolution space
    /// into ordered `[x1, y1, x2, y2]` coordinates in `[0.0, 1.0]` when both `play_res_x` and
    /// `play_res_y` are positive.
    pub fn normalize_clip(&self, rect: [f32; 4]) -> Option<[f32; 4]> {
        let (x1, y1) = self.normalize_position(rect[0], rect[1])?;
        let (x2, y2) = self.normalize_position(rect[2], rect[3])?;
        Some([x1.min(x2), y1.min(y2), x1.max(x2), y1.max(y2)])
    }
}

/// Named style definition parsed from an ASS `[V4+ Styles]` (or legacy `[V4 Styles]`) section.
#[derive(Debug, Clone)]
pub struct AssStyle {
    /// Style identifier matched against the `[Events]` `Style` column.
    pub name: String,
    /// Base font size (`Fontsize`), if specified and positive.
    pub font_size: Option<f32>,
    /// Primary foreground RGBA color (`PrimaryColour`), if specified.
    pub primary_color: Option<[u8; 4]>,
    /// Whether bold is enabled by default (`-1` or non-zero in ASS).
    pub bold: bool,
    /// Whether italic is enabled by default (`-1` or non-zero in ASS).
    pub italic: bool,
    /// Whether underline is enabled by default (`-1` or non-zero in ASS).
    pub underline: bool,
    /// Default screen alignment for this style (ASS numpad `1..=9`).
    pub alignment: SubtitleAlignment,
}

impl PartialEq for AssStyle {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.font_size.map(canonical_f32_bits) == other.font_size.map(canonical_f32_bits)
            && self.primary_color == other.primary_color
            && self.bold == other.bold
            && self.italic == other.italic
            && self.underline == other.underline
            && self.alignment == other.alignment
    }
}

impl Eq for AssStyle {}

impl AssStyle {
    /// Converts this named style into [`AssStyleDefaults`] for inline dialogue parsing.
    pub fn to_defaults(&self) -> AssStyleDefaults {
        AssStyleDefaults {
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            primary_color: self.primary_color,
            alignment: self.alignment,
            font_size: self.font_size,
        }
    }
}

/// Complete parsed ASS/SSA document including `[Script Info]`, `[V4+ Styles]`, and timed cues.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AssDocument {
    /// Parsed `[Script Info]` canvas metadata (`PlayResX` / `PlayResY`).
    pub script_info: AssScriptInfo,
    /// Named styles parsed from `[V4+ Styles]` / `[V4 Styles]`, keyed by exact style name.
    pub styles: HashMap<String, AssStyle>,
    /// Chronologically sorted subtitle cues with style defaults merged with inline overrides.
    pub cues: Vec<SubtitleCue>,
}

impl AssDocument {
    /// Looks up a style by name (trying exact match, optional leading `*` stripped, and
    /// ASCII case-insensitive fallback).
    pub fn find_style(&self, name: &str) -> Option<&AssStyle> {
        let trimmed = name.trim();
        let stripped = trimmed.strip_prefix('*').unwrap_or(trimmed);
        self.styles
            .get(trimmed)
            .or_else(|| self.styles.get(stripped))
            .or_else(|| {
                self.styles
                    .values()
                    .find(|s| s.name.eq_ignore_ascii_case(stripped))
            })
    }
}

/// Strips ASS style override tags (`{\...}`), suppresses vector drawing payloads (`\p1`..`\p0`/`\r`),
/// and replaces ASS escape sequences (`\N`, `\n`, `\h`).
pub fn clean_ass_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    let mut in_drawing_mode = false;

    while i < chars.len() {
        let ch = chars[i];
        if ch == '{' {
            // Find matching '}' or consume to end if unclosed
            let block_start = i + 1;
            let mut block_end = block_start;
            while block_end < chars.len() && chars[block_end] != '}' {
                block_end += 1;
            }
            let block: String = chars[block_start..block_end].iter().collect();
            for raw_tag in block.split('\\').skip(1) {
                let tag = raw_tag.trim();
                if let Some(after_p) = tag.strip_prefix('p') {
                    let digit_len = after_p
                        .bytes()
                        .take_while(|b| b.is_ascii_digit())
                        .count();
                    if digit_len > 0 {
                        if let Ok(scale) = after_p[..digit_len].parse::<u32>() {
                            in_drawing_mode = scale > 0;
                        }
                    }
                } else if tag == "r" || tag.starts_with('r') {
                    in_drawing_mode = false;
                }
            }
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

        // Handle escape sequences: \N, \n, \h
        if ch == '\\' && i + 1 < chars.len() {
            match chars[i + 1] {
                'N' | 'n' => {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                'h' => {
                    out.push(' ');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        out.push(ch);
        i += 1;
    }

    out.trim().to_string()
}

/// Parses a Matroska ASS/SSA packet (`ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`)
/// or a full `Dialogue:` event line into cleaned subtitle text.
///
/// Validates integer `ReadOrder` and `Layer` on 8-comma Matroska packets with no prefix length
/// cap (supporting arbitrarily long `Style` / `Name` fields), and returns `None` if the input is
/// not a valid ASS packet or if its cleaned text is empty (e.g., vector drawing-only events).
pub fn parse_matroska_ass_packet(raw: &str) -> Option<String> {
    let trimmed = raw.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    if trimmed.is_empty() {
        return None;
    }

    if let Some(after_prefix) = trimmed.strip_prefix("Dialogue:") {
        let parts: Vec<&str> = after_prefix.trim_start().splitn(10, ',').collect();
        if parts.len() == 10 {
            let cleaned = clean_ass_text(parts[9]);
            if cleaned.is_empty() {
                return None;
            }
            return Some(cleaned);
        }
        return None;
    }

    let parts: Vec<&str> = trimmed.splitn(9, ',').collect();
    if parts.len() == 9
        && parts[0].trim().parse::<i64>().is_ok()
        && parts[1].trim().parse::<i64>().is_ok()
    {
        let cleaned = clean_ass_text(parts[8]);
        if cleaned.is_empty() {
            return None;
        }
        return Some(cleaned);
    }

    None
}

/// Parses an ASS/SSA timestamp in `H:MM:SS.cs` or `HH:MM:SS.cs` format into a `MediaTime`.
///
/// Centiseconds (.cs) represent hundredths of a second (10 milliseconds each).
pub fn parse_ass_timestamp(s: &str) -> Option<MediaTime> {
    let s = s.trim();
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 2 {
        return None;
    }

    let frac_str = parts[1].trim();
    let frac: u64 = frac_str.parse().ok()?;
    let ms = match frac_str.len() {
        1 => frac * 100,
        2 => frac * 10,
        3 => frac,
        _ => frac / 10u64.pow(frac_str.len() as u32 - 3),
    };

    let hms: Vec<&str> = parts[0].trim().split(':').collect();
    let (hours, mins, secs) = match hms.len() {
        3 => {
            let h = hms[0].trim().parse::<u64>().ok()?;
            let m = hms[1].trim().parse::<u64>().ok()?;
            let s = hms[2].trim().parse::<u64>().ok()?;
            (h, m, s)
        }
        2 => {
            let m = hms[0].trim().parse::<u64>().ok()?;
            let s = hms[1].trim().parse::<u64>().ok()?;
            (0, m, s)
        }
        _ => return None,
    };

    let total_ms = hours
        .checked_mul(3_600_000)?
        .checked_add(mins.checked_mul(60_000)?)?
        .checked_add(secs.checked_mul(1_000)?)?
        .checked_add(ms)?;

    Some(MediaTime::from_millis(total_ms))
}

/// Parses an individual `Dialogue:` line from an ASS file.
pub fn parse_ass_dialogue_line(
    line: &str,
    start_col: usize,
    end_col: usize,
    text_col: usize,
    num_cols: usize,
) -> Option<SubtitleCue> {
    let trimmed = line.trim();
    let stripped = trimmed.strip_prefix("Dialogue:")?;
    let after_prefix = stripped.trim();

    // Split up to `num_cols - 1` times so the `Text` column retains any embedded commas
    let fields = split_n_commas(after_prefix, num_cols);
    if fields.len() <= text_col || fields.len() <= start_col || fields.len() <= end_col {
        return None;
    }

    let start = parse_ass_timestamp(fields[start_col])?;
    let end = parse_ass_timestamp(fields[end_col])?;

    if end < start {
        return None;
    }

    let styled = parse_ass_styled_text(fields[text_col]);
    styled.into_cue(start, end)
}

/// Splits a string by comma up to `n - 1` times, returning at most `n` slices.
fn split_n_commas(s: &str, n: usize) -> Vec<&str> {
    if n <= 1 {
        return vec![s];
    }

    let mut result = Vec::with_capacity(n);
    let mut remainder = s;

    for _ in 0..n - 1 {
        if let Some(pos) = remainder.find(',') {
            result.push(&remainder[..pos]);
            remainder = &remainder[pos + 1..];
        } else {
            break;
        }
    }
    result.push(remainder);
    result
}

/// Column indices extracted from a `[V4+ Styles]` / `[V4 Styles]` `Format:` line.
#[derive(Debug, Clone, Copy)]
struct StyleFormatCols {
    name: usize,
    font_size: Option<usize>,
    primary_colour: Option<usize>,
    bold: Option<usize>,
    italic: Option<usize>,
    underline: Option<usize>,
    alignment: Option<usize>,
}

impl StyleFormatCols {
    /// Default ASS v4.00+ `[V4+ Styles]` column layout.
    fn default_v4_plus() -> Self {
        Self {
            name: 0,
            font_size: Some(2),
            primary_colour: Some(3),
            bold: Some(7),
            italic: Some(8),
            underline: Some(9),
            alignment: Some(18),
        }
    }

    fn from_format_line(format_str: &str) -> Self {
        let mut cols = Self {
            name: 0,
            font_size: None,
            primary_colour: None,
            bold: None,
            italic: None,
            underline: None,
            alignment: None,
        };
        for (idx, raw_col) in format_str.split(',').enumerate() {
            let col = raw_col.trim();
            if col.eq_ignore_ascii_case("Name") {
                cols.name = idx;
            } else if col.eq_ignore_ascii_case("Fontsize") {
                cols.font_size = Some(idx);
            } else if col.eq_ignore_ascii_case("PrimaryColour")
                || col.eq_ignore_ascii_case("PrimaryColor")
            {
                cols.primary_colour = Some(idx);
            } else if col.eq_ignore_ascii_case("Bold") {
                cols.bold = Some(idx);
            } else if col.eq_ignore_ascii_case("Italic") {
                cols.italic = Some(idx);
            } else if col.eq_ignore_ascii_case("Underline") {
                cols.underline = Some(idx);
            } else if col.eq_ignore_ascii_case("Alignment") {
                cols.alignment = Some(idx);
            }
        }
        cols
    }
}

/// Parses an ASS style boolean field (`-1` or non-zero = `true`, `0` = `false`).
fn parse_ass_style_bool(s: &str) -> bool {
    s.trim().parse::<i32>().is_ok_and(|n| n != 0)
}

/// Parses a single `Style:` line from `[V4+ Styles]` or `[V4 Styles]`.
fn parse_ass_style_line(line: &str, cols: StyleFormatCols, is_v4_plus: bool) -> Option<AssStyle> {
    let stripped = line.trim().strip_prefix("Style:")?;
    let fields: Vec<&str> = stripped.trim().split(',').collect();
    let name = fields.get(cols.name)?.trim();
    if name.is_empty() {
        return None;
    }

    let font_size = cols
        .font_size
        .and_then(|i| fields.get(i))
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0);
    let primary_color = cols
        .primary_colour
        .and_then(|i| fields.get(i))
        .and_then(|s| parse_ass_color(s));
    let bold = cols
        .bold
        .and_then(|i| fields.get(i))
        .is_some_and(|s| parse_ass_style_bool(s));
    let italic = cols
        .italic
        .and_then(|i| fields.get(i))
        .is_some_and(|s| parse_ass_style_bool(s));
    let underline = cols
        .underline
        .and_then(|i| fields.get(i))
        .is_some_and(|s| parse_ass_style_bool(s));
    let alignment = cols
        .alignment
        .and_then(|i| fields.get(i))
        .and_then(|s| s.trim().parse::<u8>().ok())
        .and_then(|n| {
            if is_v4_plus {
                SubtitleAlignment::from_ass_an(n)
            } else {
                SubtitleAlignment::from_ssa_a(n)
            }
        })
        .unwrap_or(SubtitleAlignment::BottomCenter);

    Some(AssStyle {
        name: name.to_string(),
        font_size,
        primary_color,
        bold,
        italic,
        underline,
        alignment,
    })
}

/// Parses a `Dialogue:` line applying matching `[V4+ Styles]` defaults and `[Script Info]`
/// PlayRes normalization when `style_col` is present.
#[allow(clippy::too_many_arguments)]
fn parse_ass_dialogue_line_with_styles(
    line: &str,
    start_col: usize,
    end_col: usize,
    style_col: Option<usize>,
    text_col: usize,
    num_cols: usize,
    styles: &HashMap<String, AssStyle>,
    script_info: AssScriptInfo,
) -> Option<SubtitleCue> {
    let trimmed = line.trim();
    let stripped = trimmed.strip_prefix("Dialogue:")?;
    let after_prefix = stripped.trim();

    let fields = split_n_commas(after_prefix, num_cols);
    if fields.len() <= text_col || fields.len() <= start_col || fields.len() <= end_col {
        return None;
    }

    let start = parse_ass_timestamp(fields[start_col])?;
    let end = parse_ass_timestamp(fields[end_col])?;

    if end < start {
        return None;
    }

    let defaults = style_col
        .and_then(|idx| fields.get(idx))
        .and_then(|raw_name| {
            let trimmed_name = raw_name.trim();
            let stripped_name = trimmed_name.strip_prefix('*').unwrap_or(trimmed_name);
            styles
                .get(trimmed_name)
                .or_else(|| styles.get(stripped_name))
                .or_else(|| {
                    styles
                        .values()
                        .find(|s| s.name.eq_ignore_ascii_case(stripped_name))
                })
        })
        .map(AssStyle::to_defaults)
        .unwrap_or_default();

    let styled = parse_ass_styled_text_with_defaults(fields[text_col], defaults);
    let (rx, ry) = script_info.effective_play_res();
    styled.into_cue_with_play_res(start, end, rx, ry)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssSection {
    None,
    ScriptInfo,
    V4PlusStyles,
    V4Styles,
    Events,
}

/// Parses a complete Advanced SubStation Alpha (`.ass` / `.ssa`) document, extracting
/// `[Script Info]` (`PlayResX`/`PlayResY`), `[V4+ Styles]` (`Name`, `PrimaryColour`, `Bold`,
/// `Italic`, `Underline`, `Alignment`), and chronologically sorted `[Events]` cues.
pub fn parse_ass_document(content: &str) -> Result<AssDocument, SubtitleParseError> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut script_info = AssScriptInfo::default();
    let mut styles: HashMap<String, AssStyle> = HashMap::new();
    let mut cues = Vec::new();

    let mut section = AssSection::None;
    let mut style_cols = StyleFormatCols::default_v4_plus();

    let mut start_col = 1;
    let mut end_col = 2;
    let mut style_col: Option<usize> = Some(3);
    let mut text_col = 9;
    let mut num_cols = 10;

    for line in content.lines() {
        let line = line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with(';') {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            section = if line.eq_ignore_ascii_case("[Script Info]") {
                AssSection::ScriptInfo
            } else if line.eq_ignore_ascii_case("[V4+ Styles]") {
                style_cols = StyleFormatCols::default_v4_plus();
                AssSection::V4PlusStyles
            } else if line.eq_ignore_ascii_case("[V4 Styles]") {
                style_cols = StyleFormatCols::default_v4_plus();
                AssSection::V4Styles
            } else if line.eq_ignore_ascii_case("[Events]") {
                AssSection::Events
            } else {
                AssSection::None
            };
            continue;
        }

        match section {
            AssSection::ScriptInfo => {
                if let Some((key, val)) = line.split_once(':') {
                    let k = key.trim();
                    let v = val.trim();
                    if k.eq_ignore_ascii_case("PlayResX") {
                        if let Ok(n) = v.parse::<u32>() {
                            if n > 0 {
                                script_info.play_res_x = Some(n);
                            }
                        }
                    } else if k.eq_ignore_ascii_case("PlayResY") {
                        if let Ok(n) = v.parse::<u32>() {
                            if n > 0 {
                                script_info.play_res_y = Some(n);
                            }
                        }
                    }
                }
            }
            AssSection::V4PlusStyles | AssSection::V4Styles => {
                if let Some(format_str) = line.strip_prefix("Format:") {
                    style_cols = StyleFormatCols::from_format_line(format_str);
                } else if line.starts_with("Style:") {
                    let is_v4_plus = section == AssSection::V4PlusStyles;
                    if let Some(style) = parse_ass_style_line(line, style_cols, is_v4_plus) {
                        styles.insert(style.name.clone(), style);
                    }
                }
            }
            AssSection::Events => {
                if let Some(format_str) = line.strip_prefix("Format:") {
                    let cols: Vec<&str> = format_str.split(',').map(|c| c.trim()).collect();
                    num_cols = cols.len();
                    style_col = None;
                    for (idx, col) in cols.iter().enumerate() {
                        if col.eq_ignore_ascii_case("Start") {
                            start_col = idx;
                        } else if col.eq_ignore_ascii_case("End") {
                            end_col = idx;
                        } else if col.eq_ignore_ascii_case("Style") {
                            style_col = Some(idx);
                        } else if col.eq_ignore_ascii_case("Text") {
                            text_col = idx;
                        }
                    }
                    continue;
                }

                if line.starts_with("Dialogue:") {
                    if let Some(cue) = parse_ass_dialogue_line_with_styles(
                        line,
                        start_col,
                        end_col,
                        style_col,
                        text_col,
                        num_cols,
                        &styles,
                        script_info,
                    ) {
                        cues.push(cue);
                    }
                }
            }
            AssSection::None => {}
        }
    }

    cues.sort_by_key(|c| c.start);

    Ok(AssDocument {
        script_info,
        styles,
        cues,
    })
}

/// Parses full Advanced SubStation Alpha (.ass / .ssa) text into a sequence of `SubtitleCue`s.
///
/// Features:
/// - UTF-8 BOM stripping
/// - `[Script Info]` (`PlayResX`/`PlayResY`) and `[V4+ Styles]` inheritance
/// - Dynamic `Format:` column extraction in `[Events]` section
/// - Parses ASS override blocks (`{\b1\pos(192,200)\fad(200,200)}`)
/// - Replaces `\N` with newlines
/// - Tolerant to comments and extra script headers
pub fn parse_ass(content: &str) -> Result<Vec<SubtitleCue>, SubtitleParseError> {
    parse_ass_document(content).map(|doc| doc.cues)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ass_standard() {
        let ass = r#"[Script Info]
Title: Sample ASS
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:01:20.50,0:01:23.75,Default,,0,0,0,,{\pos(192,200)\b1}Hello, world!\NThis is line two.
Comment: 0,0:01:24.00,0:01:25.00,Default,,0,0,0,,Ignored comment
Dialogue: 0,0:01:26.10,0:01:28.00,Default,,0,0,0,,Second dialogue with, embedded commas, intact!
"#;
        let cues = parse_ass(ass).unwrap();
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].start, MediaTime::from_millis(80500));
        assert_eq!(cues[0].end, MediaTime::from_millis(83750));
        assert_eq!(cues[0].text, "Hello, world!\nThis is line two.");
        assert_eq!(cues[0].style_spans.len(), 1);
        assert!(cues[0].style_spans[0].bold);
        assert_eq!(cues[0].alignment, Some(2));

        assert_eq!(cues[1].start, MediaTime::from_millis(86100));
        assert_eq!(cues[1].end, MediaTime::from_millis(88000));
        assert_eq!(
            cues[1].text,
            "Second dialogue with, embedded commas, intact!"
        );
    }

    #[test]
    fn test_clean_ass_text() {
        let raw = r#"{\fad(200,200)\c&H0000FF&}Colored Text\NSecond Line\hWith Non-Breaking Space"#;
        let clean = clean_ass_text(raw);
        assert_eq!(clean, "Colored Text\nSecond Line With Non-Breaking Space");
    }

    #[test]
    fn test_clean_ass_text_drawing_mode_suppression() {
        // \p1 enters drawing mode, \p0 exits
        let drawing_only = r#"{\an7\pos(100,200)\p1}m 0 0 l 100 0 100 100 0 100{\p0}"#;
        assert_eq!(clean_ass_text(drawing_only), "");

        // Mixed text and \p2 ... \r reset
        let mixed = r#"Before{\p2\bord0}m 0 0 b 10 20 30 40 50 60{\r}After"#;
        assert_eq!(clean_ass_text(mixed), "BeforeAfter");

        // \pos and \pbo must NOT trigger drawing mode
        let pos_only = r#"{\pos(120,340)\pbo-5}Visible Dialogue\nNext Line"#;
        assert_eq!(clean_ass_text(pos_only), "Visible Dialogue\nNext Line");
    }

    #[test]
    fn test_parse_matroska_ass_packet_long_style_and_dialogue() {
        // Long style and speaker name (> 30 chars before 8th comma)
        let pkt = r#"42,0,VeryLongCustomAnimeDialogueStyleName,VeryLongSpeakerCharacterName,0010,0010,0020,,{\i1}Long style works!\NLine 2"#;
        assert_eq!(
            parse_matroska_ass_packet(pkt).as_deref(),
            Some("Long style works!\nLine 2")
        );

        // Drawing-only Matroska ASS packet returns None
        let drawing_pkt = r#"10,0,SignStyle,SignLayer,0,0,0,,{\p1}m 0 0 l 50 0 50 50 0 50{\p0}"#;
        assert_eq!(parse_matroska_ass_packet(drawing_pkt), None);

        // Full Dialogue: line
        let dialogue = r#"Dialogue: 0,0:01:00.00,0:01:02.50,Default,,0,0,0,,{\b1}Hello, world!"#;
        assert_eq!(
            parse_matroska_ass_packet(dialogue).as_deref(),
            Some("Hello, world!")
        );

        // Invalid ReadOrder (non-integer) returns None
        let invalid = "not_an_int,0,Default,,0,0,0,,Hello";
        assert_eq!(parse_matroska_ass_packet(invalid), None);
    }

    #[test]
    fn test_parse_ass_script_info_playres_and_v4_plus_styles() {
        let ass = r#"[Script Info]
Title: Anime Typesetting Sample
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Noto Sans,54,&H00FFFFFF,&H000000FF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,20,20,30,1
Style: TopSign,Noto Sans,64,&H0000FFFF,&H000000FF,&H00000000,&H00000000,-1,-1,-1,0,100,100,0,0,1,2,0,8,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:04.00,TopSign,,0,0,0,,{\pos(960,270)\fad(200,300)}Episode Title
Dialogue: 0,0:00:05.00,0:00:07.00,*TopSign,,0,0,0,,{\b0\c&H0000FF&}Override{\r} Restored
"#;
        let doc = parse_ass_document(ass).expect("parse ass document");
        assert_eq!(doc.script_info.play_res_x, Some(1920));
        assert_eq!(doc.script_info.play_res_y, Some(1080));
        let norm = doc.script_info.normalize_position(960.0, 270.0).unwrap();
        assert!((norm.0 - 0.5).abs() < 1e-5);
        assert!((norm.1 - 0.25).abs() < 1e-5);

        let top = doc.find_style("TopSign").expect("TopSign style");
        assert!(top.bold);
        assert!(top.italic);
        assert!(top.underline);
        assert_eq!(top.primary_color, Some([255, 255, 0, 255]));
        assert_eq!(top.alignment, SubtitleAlignment::TopCenter);
        assert_eq!(doc.find_style("*topsign"), Some(top));

        assert_eq!(doc.cues.len(), 2);
        // Cue 0 inherits TopSign style (yellow, bold, italic, underline, top-center)
        assert_eq!(doc.cues[0].text, "Episode Title");
        assert_eq!(doc.cues[0].alignment, Some(8));
        assert_eq!(doc.cues[0].style_spans.len(), 1);
        assert!(doc.cues[0].style_spans[0].bold);
        assert!(doc.cues[0].style_spans[0].italic);
        assert!(doc.cues[0].style_spans[0].underline);
        assert_eq!(doc.cues[0].style_spans[0].color_rgba, Some([255, 255, 0, 255]));

        // Cue 1 overrides bold & color, then \r restores TopSign base style
        assert_eq!(doc.cues[1].alignment, Some(8));
        assert_eq!(doc.cues[1].style_spans.len(), 2);
        assert!(!doc.cues[1].style_spans[0].bold);
        assert_eq!(doc.cues[1].style_spans[0].color_rgba, Some([255, 0, 0, 255]));
        assert!(doc.cues[1].style_spans[1].bold);
        assert_eq!(doc.cues[1].style_spans[1].color_rgba, Some([255, 255, 0, 255]));
    }
}
