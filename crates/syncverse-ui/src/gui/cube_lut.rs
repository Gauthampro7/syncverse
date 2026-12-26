//! Pure-Rust Adobe / DaVinci `.cube` 3D LUT parser, trilinear evaluator, built-in
//! cinematic presets, and `wgpu`-ready 2D horizontal strip atlas packer.

use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Maximum permitted `LUT_3D_SIZE` dimension (`65^3 = 274,625` entries max) to guard
/// against denial-of-service / out-of-memory allocations from malicious `.cube` files.
pub const MAX_LUT_3D_SIZE: usize = 65;

/// Maximum permitted `.cube` file size in bytes (16 MiB) enforced before reading.
pub const MAX_CUBE_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Lattice dimension used for built-in procedural [`CubeLutPreset`] LUTs (`17^3 = 4,913`).
const PRESET_LUT_SIZE: usize = 17;

/// Maximum total entry count allowed for a 3D LUT (`MAX_LUT_3D_SIZE^3`).
const MAX_LUT_3D_ENTRIES: usize = MAX_LUT_3D_SIZE * MAX_LUT_3D_SIZE * MAX_LUT_3D_SIZE;

/// Errors produced when reading, parsing, or validating an Adobe / DaVinci `.cube` 3D LUT.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum CubeLutError {
    /// An I/O error occurred while inspecting, reading, or decoding a `.cube` file.
    #[error("I/O error reading .cube LUT: {0}")]
    Io(String),

    /// The `.cube` input did not contain a `LUT_3D_SIZE` header.
    #[error("missing LUT_3D_SIZE header in .cube file")]
    MissingSize,

    /// The declared `LUT_3D_SIZE` was outside the supported range `2..=MAX_LUT_3D_SIZE`.
    #[error("invalid LUT_3D_SIZE {size}: expected integer in 2..={MAX_LUT_3D_SIZE}")]
    InvalidSize {
        /// Parsed dimension value (or `usize::MAX` if the integer overflowed).
        size: usize,
    },

    /// A `DOMAIN_MIN` or `DOMAIN_MAX` header was malformed, non-finite, or inverted.
    #[error("invalid domain specification: {0}")]
    InvalidDomain(String),

    /// A header or RGB entry line was malformed or contained non-finite floats.
    #[error("malformed line {line}: {reason}")]
    MalformedLine {
        /// 1-based line number in the `.cube` text.
        line: usize,
        /// Description of why the line failed to parse.
        reason: String,
    },

    /// The number of parsed RGB entries did not match `size^3`.
    #[error("LUT entry count mismatch: expected {expected}, found {found}")]
    EntryCountMismatch {
        /// Expected number of entries (`size * size * size`).
        expected: usize,
        /// Actual number of RGB entries parsed.
        found: usize,
    },

    /// The `.cube` file exceeded [`MAX_CUBE_FILE_BYTES`].
    #[error(".cube file size {bytes} bytes exceeds maximum allowed {max_bytes} bytes")]
    FileTooLarge {
        /// Reported or read byte count.
        bytes: u64,
        /// Maximum allowed byte count.
        max_bytes: u64,
    },
}

/// Parsed 3D RGB lookup table in Adobe `.cube` R-fastest layout.
///
/// Entry indexing follows `index = r + size * (g + size * b)` where `r, g, b in 0..size`.
#[derive(Debug, Clone, PartialEq)]
pub struct CubeLut3D {
    /// Human-readable title declared via `TITLE` (empty if absent).
    pub title: String,
    /// Lattice dimension along each RGB axis (`2..=MAX_LUT_3D_SIZE`).
    pub size: usize,
    /// Input domain minimum `[r, g, b]` (defaults to `[0.0, 0.0, 0.0]`).
    pub domain_min: [f32; 3],
    /// Input domain maximum `[r, g, b]` (defaults to `[1.0, 1.0, 1.0]`).
    pub domain_max: [f32; 3],
    /// Flattened RGB lattice entries (`size^3` elements, R-fastest).
    pub data: Vec<[f32; 3]>,
}

impl CubeLut3D {
    /// Parses an Adobe / DaVinci `.cube` 3D LUT from UTF-8 text.
    ///
    /// Ignores blank lines and `#` comment lines. Supports `TITLE`, `DOMAIN_MIN`,
    /// `DOMAIN_MAX`, and `LUT_3D_SIZE`. Rejects non-finite floating-point values,
    /// inverted or degenerate domains, sizes outside `2..=65`, and entry counts
    /// that do not equal `size^3`.
    pub fn parse(text: &str) -> Result<Self, CubeLutError> {
        let content = text.strip_prefix('\u{feff}').unwrap_or(text);

        let mut title = String::new();
        let mut size: Option<usize> = None;
        let mut domain_min = [0.0_f32, 0.0, 0.0];
        let mut domain_max = [1.0_f32, 1.0, 1.0];
        let mut data: Vec<[f32; 3]> = Vec::new();
        let mut extra_entries: usize = 0;

        for (line_idx, raw_line) in content.lines().enumerate() {
            let line_no = line_idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }

            if let Some(rest) = strip_keyword(trimmed, "TITLE") {
                title = parse_title(rest);
                continue;
            }

            if let Some(rest) = strip_keyword(trimmed, "LUT_3D_SIZE") {
                if size.is_some() {
                    return Err(CubeLutError::MalformedLine {
                        line: line_no,
                        reason: "duplicate LUT_3D_SIZE header".to_string(),
                    });
                }
                let parsed = parse_lut_size(rest, line_no)?;
                size = Some(parsed);
                let expected = parsed * parsed * parsed;
                let estimated_lines = content.len() / 6;
                data.reserve(estimated_lines.min(expected));
                continue;
            }

            if let Some(rest) = strip_keyword(trimmed, "DOMAIN_MIN") {
                domain_min = parse_domain_triplet(rest, "DOMAIN_MIN")?;
                continue;
            }

            if let Some(rest) = strip_keyword(trimmed, "DOMAIN_MAX") {
                domain_max = parse_domain_triplet(rest, "DOMAIN_MAX")?;
                continue;
            }

            // Reject non-numeric header keywords cleanly rather than misinterpreting them.
            let first_char = trimmed.chars().next().unwrap_or('\0');
            if first_char.is_ascii_alphabetic() {
                return Err(CubeLutError::MalformedLine {
                    line: line_no,
                    reason: format!("unsupported header keyword in '{trimmed}'"),
                });
            }

            let rgb = parse_rgb_triplet(trimmed, line_no)?;
            if data.len() < MAX_LUT_3D_ENTRIES {
                data.push(rgb);
            } else {
                extra_entries = extra_entries.saturating_add(1);
                if extra_entries > 1 {
                    let expected = size.map_or(0, |n| n * n * n);
                    return Err(CubeLutError::EntryCountMismatch {
                        expected,
                        found: data.len().saturating_add(extra_entries),
                    });
                }
            }
        }

        let size = size.ok_or(CubeLutError::MissingSize)?;
        validate_domain(domain_min, domain_max)?;

        let expected = size * size * size;
        let found = data.len().saturating_add(extra_entries);
        if found != expected {
            return Err(CubeLutError::EntryCountMismatch { expected, found });
        }

        Ok(Self {
            title,
            size,
            domain_min,
            domain_max,
            data,
        })
    }

    /// Loads and parses an Adobe / DaVinci `.cube` 3D LUT from disk.
    ///
    /// Inspects file metadata before reading and enforces [`MAX_CUBE_FILE_BYTES`]
    /// both on metadata and during bounded streaming reads to prevent OOM.
    pub fn from_file(path: &Path) -> Result<Self, CubeLutError> {
        let metadata = std::fs::metadata(path).map_err(|err| CubeLutError::Io(err.to_string()))?;
        let reported_len = metadata.len();
        if reported_len > MAX_CUBE_FILE_BYTES {
            return Err(CubeLutError::FileTooLarge {
                bytes: reported_len,
                max_bytes: MAX_CUBE_FILE_BYTES,
            });
        }

        let file = File::open(path).map_err(|err| CubeLutError::Io(err.to_string()))?;
        let mut bytes = Vec::with_capacity((reported_len as usize).min(MAX_CUBE_FILE_BYTES as usize));
        file.take(MAX_CUBE_FILE_BYTES.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| CubeLutError::Io(err.to_string()))?;

        if bytes.len() as u64 > MAX_CUBE_FILE_BYTES {
            return Err(CubeLutError::FileTooLarge {
                bytes: bytes.len() as u64,
                max_bytes: MAX_CUBE_FILE_BYTES,
            });
        }

        let text = String::from_utf8(bytes).map_err(|err| CubeLutError::Io(err.to_string()))?;
        Self::parse(&text)
    }

    /// Evaluates the 3D LUT at `rgb` using exact 8-corner trilinear interpolation.
    ///
    /// Input channels are normalized against `domain_min..domain_max` using `f64`
    /// precision and clamped to `[0.0, 1.0]`. Non-finite inputs and degenerate domains
    /// are handled safely with zero `NaN` propagation and zero out-of-bounds panics.
    #[inline]
    pub fn sample_trilinear(&self, rgb: [f32; 3]) -> [f32; 3] {
        let n = self.size;
        let Some(expected) = n.checked_mul(n).and_then(|sq| sq.checked_mul(n)) else {
            return sanitize_rgb(rgb);
        };
        if n < 2 || self.data.len() < expected {
            return sanitize_rgb(rgb);
        }

        let max_idx = n - 1;
        let scale = max_idx as f32;

        let u0 = normalize_channel(rgb[0], self.domain_min[0], self.domain_max[0]);
        let u1 = normalize_channel(rgb[1], self.domain_min[1], self.domain_max[1]);
        let u2 = normalize_channel(rgb[2], self.domain_min[2], self.domain_max[2]);

        let fr = u0 * scale;
        let fg = u1 * scale;
        let fb = u2 * scale;

        let r0 = (fr.floor() as usize).min(max_idx);
        let g0 = (fg.floor() as usize).min(max_idx);
        let b0 = (fb.floor() as usize).min(max_idx);

        let r1 = (r0 + 1).min(max_idx);
        let g1 = (g0 + 1).min(max_idx);
        let b1 = (b0 + 1).min(max_idx);

        let tr = (fr - r0 as f32).clamp(0.0, 1.0);
        let tg = (fg - g0 as f32).clamp(0.0, 1.0);
        let tb = (fb - b0 as f32).clamp(0.0, 1.0);

        let stride_g = n;
        let stride_b = n * n;

        let c000 = self.data[r0 + g0 * stride_g + b0 * stride_b];
        let c100 = self.data[r1 + g0 * stride_g + b0 * stride_b];
        let c010 = self.data[r0 + g1 * stride_g + b0 * stride_b];
        let c110 = self.data[r1 + g1 * stride_g + b0 * stride_b];
        let c001 = self.data[r0 + g0 * stride_g + b1 * stride_b];
        let c101 = self.data[r1 + g0 * stride_g + b1 * stride_b];
        let c011 = self.data[r0 + g1 * stride_g + b1 * stride_b];
        let c111 = self.data[r1 + g1 * stride_g + b1 * stride_b];

        let c00 = lerp_rgb(c000, c100, tr);
        let c10 = lerp_rgb(c010, c110, tr);
        let c01 = lerp_rgb(c001, c101, tr);
        let c11 = lerp_rgb(c011, c111, tr);

        let c0 = lerp_rgb(c00, c10, tg);
        let c1 = lerp_rgb(c01, c11, tg);

        sanitize_rgb(lerp_rgb(c0, c1, tb))
    }

    /// Applies the LUT in-place to a packed `RGBA8` pixel buffer.
    ///
    /// Blends each pixel's original RGB with the LUT-graded RGB according to
    /// `intensity.clamp(0.0, 1.0)` while leaving the alpha channel untouched.
    /// Performs zero heap allocations and returns immediately when `intensity <= 0.0`.
    pub fn apply_to_rgba_in_place(&self, rgba: &mut [u8], intensity: f32) {
        let mix = if intensity.is_finite() {
            intensity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if mix <= 0.0 {
            return;
        }

        let n = self.size;
        let Some(expected) = n.checked_mul(n).and_then(|sq| sq.checked_mul(n)) else {
            return;
        };
        if n < 2 || self.data.len() < expected {
            return;
        }

        let inv_255 = 1.0_f32 / 255.0_f32;
        let inv_mix = 1.0_f32 - mix;

        if mix >= 1.0 {
            for px in rgba.as_chunks_mut::<4>().0 {
                let src = [
                    f32::from(px[0]) * inv_255,
                    f32::from(px[1]) * inv_255,
                    f32::from(px[2]) * inv_255,
                ];
                let graded = self.sample_trilinear(src);
                px[0] = unit_to_u8(graded[0]);
                px[1] = unit_to_u8(graded[1]);
                px[2] = unit_to_u8(graded[2]);
            }
        } else {
            for px in rgba.as_chunks_mut::<4>().0 {
                let src = [
                    f32::from(px[0]) * inv_255,
                    f32::from(px[1]) * inv_255,
                    f32::from(px[2]) * inv_255,
                ];
                let graded = self.sample_trilinear(src);
                px[0] = unit_to_u8(src[0] * inv_mix + graded[0] * mix);
                px[1] = unit_to_u8(src[1] * inv_mix + graded[1] * mix);
                px[2] = unit_to_u8(src[2] * inv_mix + graded[2] * mix);
            }
        }
    }

    /// Packs the 3D LUT into a 2D horizontal strip `Rgba8Unorm` texture atlas.
    ///
    /// Returns `(width, height, rgba_bytes)` where `width = size * size` and
    /// `height = size`. Blue slice `b` occupies `x in [b*N .. (b+1)*N]`, `y in [0..N]`,
    /// so lattice entry `(r, g, b)` is stored at texel coordinate `(b * N + r, g)` with
    /// alpha set to `255`. Returns `(0, 0, Vec::new())` if the LUT dimensions are invalid.
    pub fn pack_rgba8_atlas(&self) -> (u32, u32, Vec<u8>) {
        let n = self.size;
        if !(2..=MAX_LUT_3D_SIZE).contains(&n) {
            return (0, 0, Vec::new());
        }
        let expected = n * n * n;
        if self.data.len() < expected {
            return (0, 0, Vec::new());
        }

        let width = n * n;
        let height = n;
        let mut pixels = vec![0_u8; width * height * 4];

        for b in 0..n {
            let b_lut_offset = b * width;
            let x_slice_offset = b * n;
            for g in 0..n {
                let row_lut_offset = b_lut_offset + g * n;
                let row_tex_offset = g * width + x_slice_offset;
                for r in 0..n {
                    let rgb = self.data[row_lut_offset + r];
                    let dst = (row_tex_offset + r) * 4;
                    pixels[dst] = unit_to_u8(rgb[0]);
                    pixels[dst + 1] = unit_to_u8(rgb[1]);
                    pixels[dst + 2] = unit_to_u8(rgb[2]);
                    pixels[dst + 3] = 255;
                }
            }
        }

        (width as u32, height as u32, pixels)
    }
}

/// Built-in deterministic cinematic color-grading presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CubeLutPreset {
    /// Identity / disabled (zero CPU and GPU cost).
    #[default]
    None,
    /// Kodak 2383 inspired warm highlights and rich deep shadows.
    WarmCinema2383,
    /// Classic cinematic cool teal shadows and warm skin-tone highlights.
    TealAndOrange,
    /// Crisp micro-contrast and highlight-safe vibrant saturation.
    AnimeVivid,
    /// High-contrast Rec.709 filmic monochrome S-curve.
    MonochromeNoir,
}

impl CubeLutPreset {
    /// All built-in presets in UI display order.
    pub const ALL: [Self; 5] = [
        Self::None,
        Self::WarmCinema2383,
        Self::TealAndOrange,
        Self::AnimeVivid,
        Self::MonochromeNoir,
    ];

    /// Human-readable display label for menus and color-grading selectors.
    #[inline]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::None => "None (Identity)",
            Self::WarmCinema2383 => "Warm Cinema 2383",
            Self::TealAndOrange => "Teal & Orange",
            Self::AnimeVivid => "Anime Vivid",
            Self::MonochromeNoir => "Monochrome Noir",
        }
    }

    /// Generates the preset's deterministic `17×17×17` 3D LUT, or `None` for
    /// [`CubeLutPreset::None`].
    pub fn generate_lut(&self) -> Option<CubeLut3D> {
        match self {
            Self::None => None,
            Self::WarmCinema2383 => Some(build_preset_lut(self.label(), grade_warm_cinema_2383)),
            Self::TealAndOrange => Some(build_preset_lut(self.label(), grade_teal_and_orange)),
            Self::AnimeVivid => Some(build_preset_lut(self.label(), grade_anime_vivid)),
            Self::MonochromeNoir => Some(build_preset_lut(self.label(), grade_monochrome_noir)),
        }
    }
}

fn build_preset_lut(title: &str, transform: fn([f32; 3]) -> [f32; 3]) -> CubeLut3D {
    let n = PRESET_LUT_SIZE;
    let inv = 1.0_f32 / (n - 1) as f32;
    let mut data = Vec::with_capacity(n * n * n);

    for b in 0..n {
        let fb = b as f32 * inv;
        for g in 0..n {
            let fg = g as f32 * inv;
            for r in 0..n {
                let fr = r as f32 * inv;
                let out = transform([fr, fg, fb]);
                data.push([
                    out[0].clamp(0.0, 1.0),
                    out[1].clamp(0.0, 1.0),
                    out[2].clamp(0.0, 1.0),
                ]);
            }
        }
    }

    CubeLut3D {
        title: title.to_string(),
        size: n,
        domain_min: [0.0, 0.0, 0.0],
        domain_max: [1.0, 1.0, 1.0],
        data,
    }
}

#[inline]
fn s_curve(x: f32, amount: f32) -> f32 {
    let xc = x.clamp(0.0, 1.0);
    let smooth = xc * xc * (3.0 - 2.0 * xc);
    (xc + (smooth - xc) * amount).clamp(0.0, 1.0)
}

#[inline]
fn luma_rec709(rgb: [f32; 3]) -> f32 {
    0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]
}

#[inline]
fn apply_saturation(rgb: [f32; 3], sat: f32) -> [f32; 3] {
    let y = luma_rec709(rgb);
    [
        (y + (rgb[0] - y) * sat).clamp(0.0, 1.0),
        (y + (rgb[1] - y) * sat).clamp(0.0, 1.0),
        (y + (rgb[2] - y) * sat).clamp(0.0, 1.0),
    ]
}

/// Kodak 2383 inspired film print look: rich deep shadows and gentle warm highlights.
fn grade_warm_cinema_2383(rgb: [f32; 3]) -> [f32; 3] {
    let contrasted = [
        s_curve(rgb[0], 0.24),
        s_curve(rgb[1], 0.24),
        s_curve(rgb[2], 0.24),
    ];
    let y = luma_rec709(contrasted);
    let hi = y * y;
    let sh = (1.0 - y) * (1.0 - y);

    let shifted = [
        (contrasted[0] + 0.045 * hi - 0.020 * sh).clamp(0.0, 1.0),
        (contrasted[1] + 0.015 * hi - 0.005 * sh).clamp(0.0, 1.0),
        (contrasted[2] - 0.050 * hi + 0.018 * sh).clamp(0.0, 1.0),
    ];
    // Slight warm print richness without oversaturating skin tones.
    apply_saturation(shifted, 1.08)
}

/// Classic theatrical teal-and-orange split toning.
fn grade_teal_and_orange(rgb: [f32; 3]) -> [f32; 3] {
    let contrasted = [
        s_curve(rgb[0], 0.28),
        s_curve(rgb[1], 0.28),
        s_curve(rgb[2], 0.28),
    ];
    let y = luma_rec709(contrasted);
    let sh = (1.0 - y) * (1.0 - y);
    let hi = y * (2.0 - y) * y;

    let toned = [
        (contrasted[0] - 0.085 * sh + 0.095 * hi).clamp(0.0, 1.0),
        (contrasted[1] + 0.018 * sh + 0.020 * hi).clamp(0.0, 1.0),
        (contrasted[2] + 0.095 * sh - 0.090 * hi).clamp(0.0, 1.0),
    ];
    apply_saturation(toned, 1.14)
}

/// Crisp micro-contrast and highlight-safe vibrance boost suited for animation.
fn grade_anime_vivid(rgb: [f32; 3]) -> [f32; 3] {
    let contrasted = [
        s_curve(rgb[0], 0.18),
        s_curve(rgb[1], 0.18),
        s_curve(rgb[2], 0.18),
    ];
    let y = luma_rec709(contrasted);
    let max_c = contrasted[0].max(contrasted[1]).max(contrasted[2]);
    let min_c = contrasted[0].min(contrasted[1]).min(contrasted[2]);
    let chroma = max_c - min_c;
    // Boost moderately saturated midtones while protecting highlights and already-pure hues.
    let protect_white = 1.0 - y * y * 0.85;
    let sat = 1.0 + 0.34 * (1.0 - chroma * 0.45) * protect_white;
    apply_saturation(contrasted, sat)
}

/// High-contrast Rec.709 filmic black-and-white S-curve (`R == G == B`).
fn grade_monochrome_noir(rgb: [f32; 3]) -> [f32; 3] {
    let y = luma_rec709(rgb).clamp(0.0, 1.0);
    let curve = s_curve(y, 0.58);
    // Slight shadow crush for classic noir density while keeping white anchored at 1.0.
    let out = curve.powf(1.10).clamp(0.0, 1.0);
    [out, out, out]
}

fn strip_keyword<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(keyword)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

fn parse_title(rest: &str) -> String {
    if rest.len() >= 2 && rest.starts_with('"') && rest.ends_with('"') {
        rest[1..rest.len() - 1].to_string()
    } else {
        rest.to_string()
    }
}

fn parse_lut_size(rest: &str, line_no: usize) -> Result<usize, CubeLutError> {
    let mut parts = rest.split_whitespace();
    let Some(token) = parts.next() else {
        return Err(CubeLutError::InvalidSize { size: 0 });
    };
    if parts.next().is_some() {
        return Err(CubeLutError::MalformedLine {
            line: line_no,
            reason: "unexpected extra tokens in LUT_3D_SIZE".to_string(),
        });
    }
    let parsed = match token.parse::<usize>() {
        Ok(val) => val,
        Err(_) => {
            if token.starts_with('-') || token.chars().all(|c| c.is_ascii_digit()) {
                let overflow_size = if token.starts_with('-') { 0 } else { usize::MAX };
                return Err(CubeLutError::InvalidSize { size: overflow_size });
            }
            return Err(CubeLutError::MalformedLine {
                line: line_no,
                reason: format!("non-integer LUT_3D_SIZE '{token}'"),
            });
        }
    };
    if !(2..=MAX_LUT_3D_SIZE).contains(&parsed) {
        return Err(CubeLutError::InvalidSize { size: parsed });
    }
    Ok(parsed)
}

fn parse_domain_triplet(rest: &str, keyword: &str) -> Result<[f32; 3], CubeLutError> {
    let mut parts = rest.split_whitespace();
    let mut vals = [0.0_f32; 3];
    for slot in &mut vals {
        let Some(tok) = parts.next() else {
            return Err(CubeLutError::InvalidDomain(format!(
                "{keyword} requires 3 numeric values"
            )));
        };
        let v = tok
            .parse::<f32>()
            .map_err(|_| CubeLutError::InvalidDomain(format!("invalid float '{tok}' in {keyword}")))?;
        if !v.is_finite() {
            return Err(CubeLutError::InvalidDomain(format!(
                "non-finite value '{tok}' in {keyword}"
            )));
        }
        *slot = v;
    }
    if parts.next().is_some() {
        return Err(CubeLutError::InvalidDomain(format!(
            "{keyword} has extra trailing tokens"
        )));
    }
    Ok(vals)
}

fn validate_domain(domain_min: [f32; 3], domain_max: [f32; 3]) -> Result<(), CubeLutError> {
    const CHANNELS: [&str; 3] = ["R", "G", "B"];
    for (idx, name) in CHANNELS.iter().enumerate() {
        let lo = domain_min[idx];
        let hi = domain_max[idx];
        if !lo.is_finite() || !hi.is_finite() {
            return Err(CubeLutError::InvalidDomain(format!(
                "non-finite bounds for channel {name}"
            )));
        }
        let span = f64::from(hi) - f64::from(lo);
        if !span.is_finite() || span <= 0.0 {
            return Err(CubeLutError::InvalidDomain(format!(
                "domain_min ({lo}) must be strictly less than domain_max ({hi}) for channel {name}"
            )));
        }
    }
    Ok(())
}

fn parse_rgb_triplet(line: &str, line_no: usize) -> Result<[f32; 3], CubeLutError> {
    let mut parts = line.split_whitespace();
    let mut rgb = [0.0_f32; 3];
    for slot in &mut rgb {
        let Some(tok) = parts.next() else {
            return Err(CubeLutError::MalformedLine {
                line: line_no,
                reason: "expected 3 RGB floats per entry".to_string(),
            });
        };
        let v = tok.parse::<f32>().map_err(|_| CubeLutError::MalformedLine {
            line: line_no,
            reason: format!("invalid float '{tok}'"),
        })?;
        if !v.is_finite() {
            return Err(CubeLutError::MalformedLine {
                line: line_no,
                reason: format!("non-finite float '{tok}'"),
            });
        }
        *slot = v;
    }
    if parts.next().is_some() {
        return Err(CubeLutError::MalformedLine {
            line: line_no,
            reason: "unexpected extra token on RGB entry line".to_string(),
        });
    }
    Ok(rgb)
}

#[inline]
fn normalize_channel(val: f32, lo: f32, hi: f32) -> f32 {
    let span = f64::from(hi) - f64::from(lo);
    if !span.is_finite() || span <= 0.0 {
        return if val.is_nan() {
            0.0
        } else {
            val.clamp(0.0, 1.0)
        };
    }
    if val.is_nan() {
        return 0.0;
    }
    ((f64::from(val) - f64::from(lo)) / span).clamp(0.0, 1.0) as f32
}

#[inline]
fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

#[inline]
fn sanitize_rgb(rgb: [f32; 3]) -> [f32; 3] {
    [
        if rgb[0].is_finite() { rgb[0] } else { 0.0 },
        if rgb[1].is_finite() { rgb[1] } else { 0.0 },
        if rgb[2].is_finite() { rgb[2] } else { 0.0 },
    ]
}

#[inline]
fn unit_to_u8(val: f32) -> u8 {
    if !val.is_finite() {
        return 0;
    }
    (val.clamp(0.0, 1.0) * 255.0).round() as u8
}
