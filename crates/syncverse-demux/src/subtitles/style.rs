//! Inline subtitle style-span and alignment parser for ASS/SSA, SRT, and WebVTT cues.
//!
//! Extracts structured inline formatting (`bold`, `italic`, `underline`, RGBA foreground color)
//! and ASS numpad alignment (`\an1`..`\an9`) without modifying existing plain-text subtitle
//! parsing APIs.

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

/// A contiguous run of subtitle text sharing uniform inline formatting attributes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SubtitleStyleSpan {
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

/// Base style attributes inherited from an ASS `[V4+ Styles]` definition before inline overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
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
}

/// Parsed subtitle text with screen alignment, ordered inline style spans, and optional ASS positioning/fade.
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
    /// with populated `style_spans` and `alignment`, returning `None` if no visible text remains.
    pub fn into_cue(
        self,
        start: syncverse_common::time::MediaTime,
        end: syncverse_common::time::MediaTime,
    ) -> Option<syncverse_common::subtitles::SubtitleCue> {
        let text = self.plain_text();
        if text.is_empty() {
            return None;
        }
        let alignment = Some(self.alignment.to_ass_an());
        let style_spans: Vec<syncverse_common::subtitles::SubtitleTextSpan> = self
            .spans
            .into_iter()
            .map(|s| syncverse_common::subtitles::SubtitleTextSpan {
                text: s.text,
                bold: s.bold,
                italic: s.italic,
                underline: s.underline,
                color_rgba: s.color_rgba,
            })
            .collect();
        Some(syncverse_common::subtitles::SubtitleCue::new_styled(
            start,
            end,
            text,
            style_spans,
            alignment,
        ))
    }
}

/// Internal active inline style state tracked while scanning subtitle tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct ActiveStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    color_rgba: Option<[u8; 4]>,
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
            && last.color_rgba == style.color_rgba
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
        color_rgba: style.color_rgba,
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

/// Parses a two-argument parenthesized tag body like `(192.5, 200)` into `(f32, f32)`.
fn parse_paren_f32_pair(rest: &str) -> Option<(f32, f32)> {
    let args = rest.trim_start().strip_prefix('(')?;
    let inner = args.split(')').next()?;
    let mut parts = inner.split(',');
    let x = parts.next()?.trim().parse::<f32>().ok()?;
    let y = parts.next()?.trim().parse::<f32>().ok()?;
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
    let parse_ms = |s: &str| -> Option<u32> {
        let t = s.trim();
        t.parse::<u32>().ok().or_else(|| {
            t.parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && *v >= 0.0 && *v <= u32::MAX as f32)
                .map(|v| v.round() as u32)
        })
    };
    let a = parse_ms(parts.next()?)?;
    let b = parse_ms(parts.next()?)?;
    Some((a, b))
}

/// Applies all ASS override tags within a `{...}` block to `style`, `alignment`, `position`,
/// `fade_ms`, and `in_drawing_mode`.
fn apply_ass_override_block(
    block: &str,
    base_style: ActiveStyle,
    style: &mut ActiveStyle,
    alignment: &mut SubtitleAlignment,
    position: &mut Option<(f32, f32)>,
    fade_ms: &mut Option<(u32, u32)>,
    in_drawing_mode: &mut bool,
) {
    for raw_tag in block.split('\\').skip(1) {
        let tag = raw_tag.trim();
        if tag.is_empty() {
            continue;
        }

        // Explicit screen position: \pos(x,y)
        if let Some(rest) = tag.strip_prefix("pos") {
            if let Some(pos) = parse_paren_f32_pair(rest) {
                *position = Some(pos);
            }
            continue;
        }

        // Fade timings: \fad(in_ms,out_ms) (must not match \fade(...))
        if let Some(rest) = tag.strip_prefix("fad") {
            if rest.trim_start().starts_with('(') {
                if let Some(fad) = parse_paren_u32_pair(rest) {
                    *fade_ms = Some(fad);
                }
                continue;
            }
        }

        // Alignment: \an1..\an9 (check before \a)
        if let Some(rest) = tag.strip_prefix("an") {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(num) = digits.parse::<u8>() {
                if let Some(a) = SubtitleAlignment::from_ass_an(num) {
                    *alignment = a;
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
                        *alignment = a;
                    }
                }
                continue;
            }
        }

        // Primary color: \1c... or \c... (must not match \clip)
        if let Some(rest) = tag.strip_prefix("1c") {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                style.color_rgba = base_style.color_rgba;
            } else if let Some(rgba) = parse_ass_color(trimmed) {
                style.color_rgba = Some(rgba);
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
                    style.color_rgba = base_style.color_rgba;
                } else if let Some(rgba) = parse_ass_color(trimmed) {
                    style.color_rgba = Some(rgba);
                }
                continue;
            }
        }

        // Bold: \b0, \b1, \b700 (must not match \bord, \blur, \be)
        if let Some(rest) = tag.strip_prefix('b') {
            if rest.is_empty() {
                style.bold = base_style.bold;
                continue;
            }
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(val) = digits.parse::<u32>() {
                    style.bold = val == 1 || val >= 600;
                }
                continue;
            }
        }

        // Italic: \i0, \i1 (must not match \iclip)
        if let Some(rest) = tag.strip_prefix('i') {
            if rest.is_empty() {
                style.italic = base_style.italic;
                continue;
            }
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(val) = digits.parse::<u32>() {
                    style.italic = val != 0;
                }
                continue;
            }
        }

        // Underline: \u0, \u1
        if let Some(rest) = tag.strip_prefix('u') {
            if rest.is_empty() {
                style.underline = base_style.underline;
                continue;
            }
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(val) = digits.parse::<u32>() {
                    style.underline = val != 0;
                }
                continue;
            }
        }

        // Drawing mode: \p1..\pN / \p0 (must not match \pos, \pbo)
        if let Some(rest) = tag.strip_prefix('p') {
            if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(scale) = digits.parse::<u32>() {
                    *in_drawing_mode = scale > 0;
                }
                continue;
            }
        }

        // Reset style: \r or \r<StyleName>
        if tag == "r" || tag.starts_with('r') {
            *style = base_style;
            *in_drawing_mode = false;
        }
    }
}

/// Parses ASS/SSA dialogue text with inline override tags (`{\b1}`, `{\i1}`, `{\u1}`,
/// `{\c&HBBGGRR&}`, `{\1c&HBBGGRR&}`, `{\an8}`, `{\pos(x,y)}`, `{\fad(in,out)}`, `{\r}`)
/// into styled spans, alignment, position, and fade timings, starting from `defaults`.
pub fn parse_ass_styled_text_with_defaults(
    raw: &str,
    defaults: AssStyleDefaults,
) -> StyledSubtitleText {
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    let base_style = ActiveStyle {
        bold: defaults.bold,
        italic: defaults.italic,
        underline: defaults.underline,
        color_rgba: defaults.primary_color,
    };
    let mut style = base_style;
    let mut alignment = defaults.alignment;
    let mut position: Option<(f32, f32)> = None;
    let mut fade_ms: Option<(u32, u32)> = None;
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
            apply_ass_override_block(
                &block,
                base_style,
                &mut style,
                &mut alignment,
                &mut position,
                &mut fade_ms,
                &mut in_drawing_mode,
            );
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
    let mut fade_ms: Option<(u32, u32)> = None;

    let mut spans: Vec<SubtitleStyleSpan> = Vec::new();
    let mut current_run = String::new();

    let active_style = |b: usize, it: usize, u: usize, cs: &[Option<[u8; 4]>]| ActiveStyle {
        bold: b > 0,
        italic: it > 0,
        underline: u > 0,
        color_rgba: cs.iter().rev().copied().flatten().next(),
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
                            apply_ass_override_block(
                                trimmed,
                                ActiveStyle::default(),
                                &mut style,
                                &mut alignment,
                                &mut position,
                                &mut fade_ms,
                                &mut drawing,
                            );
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
