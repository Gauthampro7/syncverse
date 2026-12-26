//! Pure-Rust video contact sheet / storyboard PNG exporter.
//!
//! Decodes evenly-spaced video keyframes via [`syncverse_codecs::ThumbnailDecoder`],
//! composites them into a dark-themed grid with a self-contained 5×7 bitmap glyph
//! renderer (zero external font dependencies), and saves a lossless PNG image via
//! the `image` crate.

#![deny(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

use syncverse_codecs::ThumbnailDecoder;
use syncverse_demux::{TrackType, UniversalDemuxer};

/// Minimum allowed grid dimension (columns or rows).
pub const MIN_GRID_DIM: u32 = 1;
/// Maximum allowed grid dimension (columns or rows).
pub const MAX_GRID_DIM: u32 = 8;
/// Minimum allowed tile width in pixels.
pub const MIN_TILE_WIDTH: u32 = 64;
/// Maximum allowed tile width in pixels.
pub const MAX_TILE_WIDTH: u32 = 640;
/// Minimum allowed tile height in pixels.
pub const MIN_TILE_HEIGHT: u32 = 36;
/// Maximum allowed tile height in pixels.
pub const MAX_TILE_HEIGHT: u32 = 360;

/// Canvas background color (`#0E1117`).
const BG_COLOR: [u8; 3] = [0x0E, 0x11, 0x17];
/// Header background color (`#14171F`).
const HEADER_BG_COLOR: [u8; 3] = [0x14, 0x17, 0x1F];
/// Header bottom border / divider color (`#262B38`).
const HEADER_DIVIDER_COLOR: [u8; 3] = [0x26, 0x2B, 0x38];
/// Tile cell background for letterbox/pillarbox margins (`#090B0F`).
const TILE_BG_COLOR: [u8; 3] = [0x09, 0x0B, 0x0F];
/// Subtle 1px tile border color (`#2C3344`).
const TILE_BORDER_COLOR: [u8; 3] = [0x2C, 0x33, 0x44];
/// Primary header text color (`#E6EDF3`).
const TEXT_PRIMARY_COLOR: [u8; 3] = [0xE6, 0xED, 0xF3];
/// Secondary header metadata text color (`#9DA7B3`).
const TEXT_MUTED_COLOR: [u8; 3] = [0x9D, 0xA7, 0xB3];
/// Timestamp pill background color (`#0A0D12`).
const PILL_BG_COLOR: [u8; 3] = [0x0A, 0x0D, 0x12];
/// Timestamp pill opacity (`~78%`).
const PILL_BG_ALPHA: u8 = 200;

/// Glyph bitmap dimensions (5 columns × 7 rows).
const GLYPH_W: u32 = 5;
const GLYPH_H: u32 = 7;
/// Horizontal spacing between consecutive glyphs in unscaled pixels.
const GLYPH_ADVANCE: u32 = 6;

/// Configuration parameters controlling contact sheet layout and tile dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContactSheetConfig {
    /// Number of columns in the grid (clamped to `1..=8`, default `4`).
    pub columns: u32,
    /// Number of rows in the grid (clamped to `1..=8`, default `4`).
    pub rows: u32,
    /// Width of each thumbnail tile in pixels (clamped to `64..=640`, default `320`).
    pub tile_width: u32,
    /// Height of each thumbnail tile in pixels (clamped to `36..=360`, default `180`).
    pub tile_height: u32,
    /// Padding between tiles and outer canvas margins in pixels (default `10`).
    pub padding: u32,
    /// Height of the dark metadata header bar in pixels (default `56`).
    pub header_height: u32,
}

impl Default for ContactSheetConfig {
    fn default() -> Self {
        Self {
            columns: 4,
            rows: 4,
            tile_width: 320,
            tile_height: 180,
            padding: 10,
            header_height: 56,
        }
    }
}

impl ContactSheetConfig {
    /// Returns a copy of this configuration with grid and tile dimensions clamped
    /// to supported bounds.
    pub fn sanitized(&self) -> Self {
        Self {
            columns: self.columns.clamp(MIN_GRID_DIM, MAX_GRID_DIM),
            rows: self.rows.clamp(MIN_GRID_DIM, MAX_GRID_DIM),
            tile_width: self.tile_width.clamp(MIN_TILE_WIDTH, MAX_TILE_WIDTH),
            tile_height: self.tile_height.clamp(MIN_TILE_HEIGHT, MAX_TILE_HEIGHT),
            padding: self.padding,
            header_height: self.header_height,
        }
    }

    /// Computes total output canvas dimensions `(width, height)` for the sanitized config.
    pub fn canvas_dimensions(&self) -> (u32, u32) {
        let cfg = self.sanitized();
        let width = cfg
            .padding
            .saturating_add(cfg.columns.saturating_mul(cfg.tile_width.saturating_add(cfg.padding)));
        let height = cfg
            .header_height
            .saturating_add(cfg.padding)
            .saturating_add(cfg.rows.saturating_mul(cfg.tile_height.saturating_add(cfg.padding)));
        (width, height)
    }
}

/// Strongly typed errors returned by contact sheet export operations.
#[derive(thiserror::Error, Debug)]
pub enum ContactSheetError {
    /// Failed to open the input media container or initialize its video decoder.
    #[error("failed to open media for contact sheet: {0}")]
    OpenFailed(String),
    /// Media container has zero or missing duration metadata.
    #[error("media container has invalid or missing duration")]
    InvalidDuration,
    /// No video keyframes could be decoded from the input media.
    #[error("no video frames could be decoded for contact sheet")]
    NoFramesDecoded,
    /// Export was cancelled via the caller-provided cancellation flag.
    #[error("contact sheet export cancelled")]
    Cancelled,
    /// Failed to encode or save the output PNG image.
    #[error("failed to encode contact sheet PNG: {0}")]
    ImageEncode(String),
    /// Underlying filesystem I/O error.
    #[error("contact sheet I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Summary metadata describing a successfully exported contact sheet PNG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactSheetResult {
    /// Destination path where the PNG file was written.
    pub output_path: PathBuf,
    /// Output image width in pixels.
    pub width: u32,
    /// Output image height in pixels.
    pub height: u32,
    /// Number of decoded video frames composited into the grid.
    pub frames_captured: usize,
    /// Size of the written PNG file on disk in bytes.
    pub file_size_bytes: u64,
}

/// Computes `count` evenly-spaced presentation timestamps in milliseconds across the
/// interior `[duration * 0.05 .. duration * 0.95]` interval to avoid black opening
/// and closing frames.
///
/// The returned vector is always non-decreasing (monotonic), has length `count`, and
/// stays within `0..=duration_ms`.
pub fn compute_sample_timestamps_ms(duration_ms: u64, count: usize) -> Vec<u64> {
    if count == 0 {
        return Vec::new();
    }
    if duration_ms == 0 {
        return vec![0; count];
    }
    if count == 1 {
        return vec![duration_ms / 2];
    }

    let start = ((duration_ms as f64) * 0.05).round() as u64;
    let end = (((duration_ms as f64) * 0.95).round() as u64).min(duration_ms);

    let (range_start, range_end) = if end > start {
        (start, end)
    } else {
        (0, duration_ms)
    };

    let span = range_end.saturating_sub(range_start);
    let denom = (count - 1) as f64;
    let mut out = Vec::with_capacity(count);
    let mut prev = 0u64;

    for i in 0..count {
        let offset = ((span as f64) * (i as f64) / denom).round() as u64;
        let ts = range_start.saturating_add(offset).min(duration_ms).max(prev);
        out.push(ts);
        prev = ts;
    }

    out
}

/// Formats a millisecond timestamp as `HH:MM:SS`.
fn format_timestamp_hms(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let hours = total_secs / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let seconds = total_secs % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// Returns the 5×7 monochrome bitmap for an ASCII character.
///
/// Each byte encodes one row from top to bottom, with the lower 5 bits representing
/// pixels from left (bit 4) to right (bit 0).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        'A' | 'a' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' | 'b' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' | 'c' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' | 'd' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' | 'e' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' | 'f' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' | 'g' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01111],
        'H' | 'h' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' | 'i' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' | 'j' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' | 'k' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' | 'l' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' | 'm' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' | 'n' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' | 'o' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' | 'p' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' | 'q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' | 'r' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' | 's' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' | 't' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' | 'u' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' | 'v' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' | 'w' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'x' => [0b00000, 0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001],
        'Y' | 'y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' | 'z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        ':' => [0b00000, 0b00100, 0b00100, 0b00000, 0b00100, 0b00100, 0b00000],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00110],
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '_' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111],
        '/' => [0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000],
        '(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        ')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        '[' => [0b01110, 0b01000, 0b01000, 0b01000, 0b01000, 0b01000, 0b01110],
        ']' => [0b01110, 0b00010, 0b00010, 0b00010, 0b00010, 0b00010, 0b01110],
        '|' => [0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        ' ' => [0; 7],
        _ => [0; 7],
    }
}

/// Measures the rendered pixel width of `text` at the given integer `scale`.
#[inline]
fn measure_text_width(text: &str, scale: u32) -> u32 {
    let chars = text.chars().count() as u32;
    if chars == 0 || scale == 0 {
        return 0;
    }
    chars
        .saturating_mul(GLYPH_ADVANCE)
        .saturating_sub(1)
        .saturating_mul(scale)
}

/// Blends an opaque RGB color with `alpha` (`0..=255`) onto a single RGBA pixel.
#[inline]
fn blend_pixel(buf: &mut [u8], canvas_w: u32, x: u32, y: u32, color: [u8; 3], alpha: u8) {
    let idx = ((y as usize) * (canvas_w as usize) + (x as usize)) * 4;
    if idx + 3 >= buf.len() {
        return;
    }
    if alpha == 255 {
        buf[idx] = color[0];
        buf[idx + 1] = color[1];
        buf[idx + 2] = color[2];
        buf[idx + 3] = 255;
        return;
    }
    let a = alpha as u32;
    let inv = 255 - a;
    buf[idx] = ((color[0] as u32 * a + buf[idx] as u32 * inv) / 255) as u8;
    buf[idx + 1] = ((color[1] as u32 * a + buf[idx + 1] as u32 * inv) / 255) as u8;
    buf[idx + 2] = ((color[2] as u32 * a + buf[idx + 2] as u32 * inv) / 255) as u8;
    buf[idx + 3] = 255;
}

/// Fills an axis-aligned rectangle with a solid RGB color and opacity.
#[allow(clippy::too_many_arguments)]
fn fill_rect(
    buf: &mut [u8],
    canvas_w: u32,
    canvas_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    color: [u8; 3],
    alpha: u8,
) {
    let x_end = x.saturating_add(w).min(canvas_w);
    let y_end = y.saturating_add(h).min(canvas_h);
    for py in y..y_end {
        for px in x..x_end {
            blend_pixel(buf, canvas_w, px, py, color, alpha);
        }
    }
}

/// Draws a 1-pixel border rectangle around `(x, y, w, h)`.
#[allow(clippy::too_many_arguments)]
fn stroke_rect(
    buf: &mut [u8],
    canvas_w: u32,
    canvas_h: u32,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    color: [u8; 3],
) {
    if w == 0 || h == 0 {
        return;
    }
    fill_rect(buf, canvas_w, canvas_h, x, y, w, 1, color, 255);
    fill_rect(buf, canvas_w, canvas_h, x, y.saturating_add(h - 1), w, 1, color, 255);
    fill_rect(buf, canvas_w, canvas_h, x, y, 1, h, color, 255);
    fill_rect(buf, canvas_w, canvas_h, x.saturating_add(w - 1), y, 1, h, color, 255);
}

/// Renders an ASCII string using the embedded 5×7 bitmap font.
#[allow(clippy::too_many_arguments)]
fn draw_text(
    buf: &mut [u8],
    canvas_w: u32,
    canvas_h: u32,
    start_x: u32,
    start_y: u32,
    text: &str,
    scale: u32,
    color: [u8; 3],
) {
    if scale == 0 {
        return;
    }
    let mut cursor_x = start_x;
    for ch in text.chars() {
        let rows = glyph_5x7(ch);
        for (ry, &bits) in rows.iter().enumerate() {
            for rx in 0..GLYPH_W {
                if (bits >> (GLYPH_W - 1 - rx)) & 1 != 0 {
                    let px = cursor_x.saturating_add(rx * scale);
                    let py = start_y.saturating_add((ry as u32) * scale);
                    fill_rect(buf, canvas_w, canvas_h, px, py, scale, scale, color, 255);
                }
            }
        }
        cursor_x = cursor_x.saturating_add(GLYPH_ADVANCE * scale);
        if cursor_x >= canvas_w {
            break;
        }
    }
}

/// Truncates `text` to fit within `max_px` width at the given glyph `scale`.
fn truncate_text_to_width(text: &str, max_px: u32, scale: u32) -> String {
    if scale == 0 || max_px == 0 {
        return String::new();
    }
    let max_chars = ((max_px / scale).saturating_add(1) / GLYPH_ADVANCE) as usize;
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let mut truncated: String = text.chars().take(max_chars - 3).collect();
    truncated.push_str("...");
    truncated
}

/// Aspect-fits and blits a source RGBA frame inside the destination cell `(cell_x, cell_y, cell_w, cell_h)`.
#[allow(clippy::too_many_arguments)]
fn blit_tile_aspect_fit(
    dst: &mut [u8],
    canvas_w: u32,
    canvas_h: u32,
    cell_x: u32,
    cell_y: u32,
    cell_w: u32,
    cell_h: u32,
    src_w: u32,
    src_h: u32,
    src_rgba: &[u8],
) {
    let expected = (src_w as usize)
        .saturating_mul(src_h as usize)
        .saturating_mul(4);
    if src_w == 0 || src_h == 0 || cell_w == 0 || cell_h == 0 || src_rgba.len() < expected {
        return;
    }

    let scale = (cell_w as f64 / src_w as f64).min(cell_h as f64 / src_h as f64);
    let draw_w = ((src_w as f64 * scale).round() as u32).clamp(1, cell_w);
    let draw_h = ((src_h as f64 * scale).round() as u32).clamp(1, cell_h);
    let off_x = cell_x.saturating_add((cell_w - draw_w) / 2);
    let off_y = cell_y.saturating_add((cell_h - draw_h) / 2);

    for dy in 0..draw_h {
        let py = off_y.saturating_add(dy);
        if py >= canvas_h {
            break;
        }
        let sy = ((dy as u64) * (src_h as u64) / (draw_h as u64)).min((src_h - 1) as u64) as usize;
        for dx in 0..draw_w {
            let px = off_x.saturating_add(dx);
            if px >= canvas_w {
                break;
            }
            let sx = ((dx as u64) * (src_w as u64) / (draw_w as u64)).min((src_w - 1) as u64) as usize;
            let src_idx = (sy * (src_w as usize) + sx) * 4;
            let dst_idx = ((py as usize) * (canvas_w as usize) + (px as usize)) * 4;
            if dst_idx + 3 < dst.len() && src_idx + 3 < src_rgba.len() {
                dst[dst_idx] = src_rgba[src_idx];
                dst[dst_idx + 1] = src_rgba[src_idx + 1];
                dst[dst_idx + 2] = src_rgba[src_idx + 2];
                dst[dst_idx + 3] = 255;
            }
        }
    }
}

/// Composes a deterministic dark-themed contact sheet image in memory as tightly packed
/// 32-bit RGBA bytes (`width * height * 4`).
///
/// Each element of `tiles` is `(timestamp_ms, tile_src_width, tile_src_height, tile_rgba)`.
pub fn render_contact_sheet_rgba(
    title: &str,
    duration_ms: u64,
    video_dims: (u32, u32),
    tiles: &[(u64, u32, u32, &[u8])],
    config: &ContactSheetConfig,
) -> (u32, u32, Vec<u8>) {
    let cfg = config.sanitized();
    let (canvas_w, canvas_h) = cfg.canvas_dimensions();
    let total_bytes = (canvas_w as usize)
        .saturating_mul(canvas_h as usize)
        .saturating_mul(4);
    let mut canvas = vec![0u8; total_bytes];

    // Fill canvas background.
    fill_rect(&mut canvas, canvas_w, canvas_h, 0, 0, canvas_w, canvas_h, BG_COLOR, 255);

    // Draw dark slate header bar with subtle divider.
    if cfg.header_height > 0 {
        fill_rect(
            &mut canvas,
            canvas_w,
            canvas_h,
            0,
            0,
            canvas_w,
            cfg.header_height,
            HEADER_BG_COLOR,
            255,
        );
        fill_rect(
            &mut canvas,
            canvas_w,
            canvas_h,
            0,
            cfg.header_height.saturating_sub(1),
            canvas_w,
            1,
            HEADER_DIVIDER_COLOR,
            255,
        );

        let side_margin = cfg.padding.max(12);
        let max_text_w = canvas_w.saturating_sub(side_margin.saturating_mul(2));
        let title_scale = if cfg.header_height >= 48 { 2 } else { 1 };
        let meta_scale = 1u32;

        let display_title = truncate_text_to_width(title, max_text_w, title_scale);
        let title_y = if cfg.header_height >= 48 {
            12
        } else {
            (cfg.header_height.saturating_sub(GLYPH_H * title_scale)) / 2
        };
        draw_text(
            &mut canvas,
            canvas_w,
            canvas_h,
            side_margin,
            title_y,
            &display_title,
            title_scale,
            TEXT_PRIMARY_COLOR,
        );

        if cfg.header_height >= 40 {
            let meta = format!(
                "Duration: {}   Resolution: {}x{}   Grid: {}x{}",
                format_timestamp_hms(duration_ms),
                video_dims.0,
                video_dims.1,
                cfg.columns,
                cfg.rows
            );
            let display_meta = truncate_text_to_width(&meta, max_text_w, meta_scale);
            let meta_y = title_y
                .saturating_add(GLYPH_H * title_scale)
                .saturating_add(8)
                .min(cfg.header_height.saturating_sub(GLYPH_H + 4));
            draw_text(
                &mut canvas,
                canvas_w,
                canvas_h,
                side_margin,
                meta_y,
                &display_meta,
                meta_scale,
                TEXT_MUTED_COLOR,
            );
        }
    }

    // Draw tile grid.
    let max_cells = (cfg.columns as usize).saturating_mul(cfg.rows as usize);
    for (idx, &(ts_ms, src_w, src_h, src_rgba)) in tiles.iter().take(max_cells).enumerate() {
        let col = (idx as u32) % cfg.columns;
        let row = (idx as u32) / cfg.columns;
        let cell_x = cfg
            .padding
            .saturating_add(col.saturating_mul(cfg.tile_width.saturating_add(cfg.padding)));
        let cell_y = cfg
            .header_height
            .saturating_add(cfg.padding)
            .saturating_add(row.saturating_mul(cfg.tile_height.saturating_add(cfg.padding)));

        // Cell background (for letterbox/pillarbox).
        fill_rect(
            &mut canvas,
            canvas_w,
            canvas_h,
            cell_x,
            cell_y,
            cfg.tile_width,
            cfg.tile_height,
            TILE_BG_COLOR,
            255,
        );

        // Aspect-fitted decoded thumbnail.
        blit_tile_aspect_fit(
            &mut canvas,
            canvas_w,
            canvas_h,
            cell_x,
            cell_y,
            cfg.tile_width,
            cfg.tile_height,
            src_w,
            src_h,
            src_rgba,
        );

        // Subtle 1px border around each tile.
        stroke_rect(
            &mut canvas,
            canvas_w,
            canvas_h,
            cell_x,
            cell_y,
            cfg.tile_width,
            cfg.tile_height,
            TILE_BORDER_COLOR,
        );

        // Translucent dark timestamp pill in bottom-right corner.
        let label = format_timestamp_hms(ts_ms);
        let text_w = measure_text_width(&label, 1);
        let pad_x = 4u32;
        let pad_y = 3u32;
        let pill_w = text_w.saturating_add(pad_x * 2);
        let pill_h = GLYPH_H.saturating_add(pad_y * 2);
        let inset = 4u32;
        if cfg.tile_width > pill_w + inset && cfg.tile_height > pill_h + inset {
            let pill_x = cell_x.saturating_add(cfg.tile_width - pill_w - inset);
            let pill_y = cell_y.saturating_add(cfg.tile_height - pill_h - inset);
            fill_rect(
                &mut canvas,
                canvas_w,
                canvas_h,
                pill_x,
                pill_y,
                pill_w,
                pill_h,
                PILL_BG_COLOR,
                PILL_BG_ALPHA,
            );
            draw_text(
                &mut canvas,
                canvas_w,
                canvas_h,
                pill_x + pad_x,
                pill_y + pad_y,
                &label,
                1,
                TEXT_PRIMARY_COLOR,
            );
        }
    }

    (canvas_w, canvas_h, canvas)
}

#[inline]
fn is_cancelled(cancel_flag: Option<&Arc<AtomicBool>>) -> bool {
    cancel_flag.is_some_and(|flag| flag.load(Ordering::Acquire))
}

#[inline]
fn set_progress(progress_pct: Option<&Arc<AtomicU8>>, pct: u8) {
    if let Some(p) = progress_pct {
        p.store(pct.min(100), Ordering::Release);
    }
}

/// Decodes evenly-spaced video keyframes from `media_path`, composes a contact sheet,
/// and saves a lossless PNG to `output_path`.
///
/// Honors `cancel_flag` between decode steps and before writing the output file,
/// updates `progress_pct` monotonically in `0..=100`, and removes any partial output
/// file on cancellation or encoding failure.
pub fn export_contact_sheet_png(
    media_path: &Path,
    output_path: &Path,
    config: &ContactSheetConfig,
    cancel_flag: Option<&Arc<AtomicBool>>,
    progress_pct: Option<&Arc<AtomicU8>>,
) -> Result<ContactSheetResult, ContactSheetError> {
    if is_cancelled(cancel_flag) {
        return Err(ContactSheetError::Cancelled);
    }
    set_progress(progress_pct, 0);

    let cfg = config.sanitized();

    // Open media metadata via UniversalDemuxer to read container duration and video dimensions.
    let demuxer = UniversalDemuxer::open_file(media_path)
        .map_err(|e| ContactSheetError::OpenFailed(e.to_string()))?;
    let info = demuxer.container_info().ok_or(ContactSheetError::InvalidDuration)?;
    let duration_ms = info.duration_ms.unwrap_or(0);
    if duration_ms == 0 {
        return Err(ContactSheetError::InvalidDuration);
    }
    let video_dims = info
        .tracks
        .iter()
        .find(|t| t.track_type == TrackType::Video)
        .map(|t| (t.width.unwrap_or(0), t.height.unwrap_or(0)))
        .unwrap_or((0, 0));
    drop(demuxer);

    if is_cancelled(cancel_flag) {
        return Err(ContactSheetError::Cancelled);
    }

    // Open dedicated keyframe-only decoder at tile resolution.
    let mut decoder = ThumbnailDecoder::open(media_path, cfg.tile_width, cfg.tile_height)
        .map_err(|e| ContactSheetError::OpenFailed(e.to_string()))?;

    let total_tiles = (cfg.columns as usize).saturating_mul(cfg.rows as usize);
    let timestamps = compute_sample_timestamps_ms(duration_ms, total_tiles);
    let mut decoded_frames = Vec::with_capacity(timestamps.len());

    for (idx, &ts_ms) in timestamps.iter().enumerate() {
        if is_cancelled(cancel_flag) {
            return Err(ContactSheetError::Cancelled);
        }
        if let Ok(frame) = decoder.decode_at(ts_ms) {
            decoded_frames.push(frame);
        }
        let pct = (((idx + 1) * 90) / timestamps.len().max(1)).min(90) as u8;
        set_progress(progress_pct, pct);
    }

    if decoded_frames.is_empty() {
        return Err(ContactSheetError::NoFramesDecoded);
    }
    if is_cancelled(cancel_flag) {
        return Err(ContactSheetError::Cancelled);
    }

    let title = media_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "video".to_string());

    let tile_refs: Vec<(u64, u32, u32, &[u8])> = decoded_frames
        .iter()
        .map(|f| (f.pts_ms, f.width, f.height, f.rgba.as_slice()))
        .collect();

    let (width, height, rgba) =
        render_contact_sheet_rgba(&title, duration_ms, video_dims, &tile_refs, &cfg);
    set_progress(progress_pct, 95);

    if is_cancelled(cancel_flag) {
        return Err(ContactSheetError::Cancelled);
    }

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    if let Err(err) = image::save_buffer_with_format(
        output_path,
        &rgba,
        width,
        height,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    ) {
        let _ = std::fs::remove_file(output_path);
        return Err(ContactSheetError::ImageEncode(err.to_string()));
    }

    if is_cancelled(cancel_flag) {
        let _ = std::fs::remove_file(output_path);
        return Err(ContactSheetError::Cancelled);
    }

    let file_size_bytes = std::fs::metadata(output_path)?.len();
    set_progress(progress_pct, 100);

    Ok(ContactSheetResult {
        output_path: output_path.to_path_buf(),
        width,
        height,
        frames_captured: decoded_frames.len(),
        file_size_bytes,
    })
}
