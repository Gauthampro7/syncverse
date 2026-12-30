//! Zero-allocation 64-bin real-time video luma and RGB histogram analyzer and compact
//! `egui` vector overlay renderer.
//!
//! All histogram bins and summary statistics are stored inline inside [`VideoHistogram`]
//! with zero heap allocations during frame sampling. High-resolution frames (including
//! 4K UHD) are deterministically stride-subsampled to at most [`MAX_SAMPLED_PIXELS`]
//! evenly spaced pixels so per-frame analysis completes in sub-millisecond time.

#![deny(unsafe_code)]

use egui::epaint::Mesh;
use egui::{
    Align2, Color32, CornerRadius, FontId, Frame, Margin, Pos2, Rect, RichText, Sense, Shape,
    Stroke, StrokeKind, Vec2,
};
use syncverse_codecs::{
    yuv_to_rgb_bt601, yuv_to_rgb_bt709, PlanarPixelFormat, VideoColorRange, VideoColorSpace,
    VideoFramePlanar,
};

/// Number of uniformly spaced intensity bins per histogram channel.
pub const HISTOGRAM_BINS: usize = 64;

/// Maximum number of pixels sampled per frame to bound CPU time on high-resolution video.
const MAX_SAMPLED_PIXELS: usize = 8_192;

/// Luminance threshold at or above which a pixel counts as a clipped highlight (`250/255`).
const CLIPPED_HIGHLIGHT_THRESHOLD: u8 = 250;

/// Luminance threshold at or below which a pixel counts as a crushed black (`5/255`).
const CRUSHED_BLACK_THRESHOLD: u8 = 5;

/// Nominal width of the histogram plot canvas in logical points.
const PLOT_TARGET_WIDTH: f32 = 240.0;

/// Nominal height of the histogram plot canvas in logical points.
const PLOT_HEIGHT: f32 = 96.0;

/// Crushed-black percentage above which the footer readout highlights in amber.
const CRUSHED_WARN_PCT: f32 = 15.0;

/// Clipped-highlight percentage above which the footer readout highlights in red.
const CLIPPED_WARN_PCT: f32 = 5.0;

/// Display mode for [`render_video_histogram`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HistogramMode {
    /// Combined luminance curve with glowing white/cyan fill.
    #[default]
    Luma,
    /// Overlaid translucent Red, Green, and Blue channel curves.
    RgbParade,
}

impl HistogramMode {
    /// Toggles between [`HistogramMode::Luma`] and [`HistogramMode::RgbParade`].
    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Luma => Self::RgbParade,
            Self::RgbParade => Self::Luma,
        }
    }

    /// Returns a compact human-readable label for the active display mode.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Luma => "Luma",
            Self::RgbParade => "RGB",
        }
    }
}

/// Inline, zero-allocation 64-bin video luma and RGB histogram snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoHistogram {
    /// Normalized 64-bin luminance distribution (`0.0..=1.0`).
    pub luma: [f32; HISTOGRAM_BINS],
    /// Normalized 64-bin red channel distribution (`0.0..=1.0`).
    pub red: [f32; HISTOGRAM_BINS],
    /// Normalized 64-bin green channel distribution (`0.0..=1.0`).
    pub green: [f32; HISTOGRAM_BINS],
    /// Normalized 64-bin blue channel distribution (`0.0..=1.0`).
    pub blue: [f32; HISTOGRAM_BINS],
    /// Mean sampled luminance normalized to `0.0..=1.0`.
    pub mean_luma: f32,
    /// Percentage of sampled pixels with luma `>= 250` (`0.0..=100.0`).
    pub clipped_highlights_pct: f32,
    /// Percentage of sampled pixels with luma `<= 5` (`0.0..=100.0`).
    pub crushed_blacks_pct: f32,
    /// Total number of pixels sampled in the most recent analysis pass.
    pub sampled_pixels: u32,
    /// Whether `red`, `green`, and `blue` bins contain valid data.
    pub has_rgb: bool,
}

impl Default for VideoHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoHistogram {
    /// Creates an empty, zeroed histogram with no heap allocations.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            luma: [0.0; HISTOGRAM_BINS],
            red: [0.0; HISTOGRAM_BINS],
            green: [0.0; HISTOGRAM_BINS],
            blue: [0.0; HISTOGRAM_BINS],
            mean_luma: 0.0,
            clipped_highlights_pct: 0.0,
            crushed_blacks_pct: 0.0,
            sampled_pixels: 0,
            has_rgb: false,
        }
    }

    /// Resets all histogram bins and summary statistics to zero.
    pub fn clear(&mut self) {
        self.luma = [0.0; HISTOGRAM_BINS];
        self.red = [0.0; HISTOGRAM_BINS];
        self.green = [0.0; HISTOGRAM_BINS];
        self.blue = [0.0; HISTOGRAM_BINS];
        self.mean_luma = 0.0;
        self.clipped_highlights_pct = 0.0;
        self.crushed_blacks_pct = 0.0;
        self.sampled_pixels = 0;
        self.has_rgb = false;
    }

    /// Analyzes a planar or bi-planar video frame (`Yuv420p8`, `Nv12`, or `P010Le`)
    /// into both exact luma bins and approximate BT.709 RGB bins with zero heap allocations.
    ///
    /// Stride-subsamples at most [`MAX_SAMPLED_PIXELS`] evenly spaced pixels so even 4K
    /// frames finish well under 0.1 ms. Safely handles `0x0` dimensions and truncated planes.
    pub fn analyze_planar(&mut self, frame: &VideoFramePlanar) {
        self.clear();

        let width = frame.width as usize;
        let height = frame.height as usize;
        if width == 0 || height == 0 || frame.stride_y == 0 {
            return;
        }

        let y_buf = frame.y_plane.as_slice();
        let uv_buf = frame.uv_plane.as_slice();
        let v_buf = frame.v_plane.as_ref().map(|b| b.as_slice());
        if y_buf.is_empty() {
            return;
        }

        let (step_x, step_y) = compute_sample_steps(width, height);
        let full_range = frame.colorimetry.color_range == VideoColorRange::Full;
        let color_space = frame.colorimetry.effective_color_space(frame.height);

        let mut acc = HistogramAccumulator::new();
        let mut y = 0usize;
        while y < height {
            let Some(y_row_off) = y.checked_mul(frame.stride_y) else {
                break;
            };
            if y_row_off >= y_buf.len() {
                break;
            }
            let cy = y / 2;
            let uv_row_off = cy.checked_mul(frame.stride_uv);
            let v_row_off = cy.checked_mul(frame.stride_v);

            let mut x = 0usize;
            while x < width {
                let cx = x / 2;
                let sample = match frame.format {
                    PlanarPixelFormat::Yuv420p8 => {
                        let Some(&luma) = y_buf.get(y_row_off + x) else {
                            break;
                        };
                        let u = uv_row_off
                            .and_then(|base| base.checked_add(cx))
                            .and_then(|idx| uv_buf.get(idx).copied())
                            .unwrap_or(128);
                        let v = v_buf
                            .and_then(|vb| {
                                v_row_off
                                    .and_then(|base| base.checked_add(cx))
                                    .and_then(|idx| vb.get(idx).copied())
                            })
                            .unwrap_or(128);
                        Some((luma, u, v))
                    }
                    PlanarPixelFormat::Nv12 => {
                        let Some(&luma) = y_buf.get(y_row_off + x) else {
                            break;
                        };
                        let uv_pair = uv_row_off
                            .and_then(|base| base.checked_add(cx.saturating_mul(2)))
                            .and_then(|idx| {
                                let u = *uv_buf.get(idx)?;
                                let v = *uv_buf.get(idx + 1)?;
                                Some((u, v))
                            })
                            .unwrap_or((128, 128));
                        Some((luma, uv_pair.0, uv_pair.1))
                    }
                    PlanarPixelFormat::P010Le => {
                        // P010LE stores 10-bit samples MSB-aligned in 16-bit LE words;
                        // the high byte directly yields the 8 most significant bits.
                        let Some(y_hi_idx) = y_row_off
                            .checked_add(x.saturating_mul(2))
                            .and_then(|i| i.checked_add(1))
                        else {
                            break;
                        };
                        let Some(&luma) = y_buf.get(y_hi_idx) else {
                            break;
                        };
                        let uv_pair = uv_row_off
                            .and_then(|base| base.checked_add(cx.saturating_mul(4)))
                            .and_then(|idx| {
                                let u = *uv_buf.get(idx + 1)?;
                                let v = *uv_buf.get(idx + 3)?;
                                Some((u, v))
                            })
                            .unwrap_or((128, 128));
                        Some((luma, uv_pair.0, uv_pair.1))
                    }
                };

                if let Some((luma, u, v)) = sample {
                    let expanded_luma = if full_range {
                        luma
                    } else {
                        (((luma as i32 - 16) * 255 + 109) / 219).clamp(0, 255) as u8
                    };
                    let (r, g, b) = yuv_to_rgb_for_space(luma, u, v, color_space, full_range);
                    acc.record(expanded_luma, r, g, b);
                }

                x += step_x;
            }
            y += step_y;
        }

        acc.finish(self, true);
    }

    /// Analyzes a packed 8-bit RGBA image buffer into exact BT.709 luma bins
    /// (`0.2126*R + 0.7152*G + 0.0722*B`) and R/G/B 64-bin histograms with zero
    /// heap allocations.
    ///
    /// Safely handles `0x0` dimensions and truncated buffers without panicking.
    pub fn analyze_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) {
        self.clear();

        let w = width as usize;
        let h = height as usize;
        if w == 0 || h == 0 || rgba.len() < 4 {
            return;
        }
        let Some(row_bytes) = w.checked_mul(4) else {
            return;
        };

        let (step_x, step_y) = compute_sample_steps(w, h);
        let mut acc = HistogramAccumulator::new();

        let mut y = 0usize;
        while y < h {
            let Some(row_off) = y.checked_mul(row_bytes) else {
                break;
            };
            if row_off + 4 > rgba.len() {
                break;
            }

            let mut x = 0usize;
            while x < w {
                let Some(idx) = row_off.checked_add(x.saturating_mul(4)) else {
                    break;
                };
                if idx + 4 > rgba.len() {
                    break;
                }
                let r = rgba[idx];
                let g = rgba[idx + 1];
                let b = rgba[idx + 2];
                let luma = (0.2126_f32 * (r as f32)
                    + 0.7152_f32 * (g as f32)
                    + 0.0722_f32 * (b as f32))
                    .round()
                    .clamp(0.0, 255.0) as u8;
                acc.record(luma, r, g, b);

                x += step_x;
            }
            y += step_y;
        }

        acc.finish(self, true);
    }
}

/// Stack-only integer accumulator used to build normalized histogram snapshots without heap traffic.
struct HistogramAccumulator {
    luma: [u32; HISTOGRAM_BINS],
    red: [u32; HISTOGRAM_BINS],
    green: [u32; HISTOGRAM_BINS],
    blue: [u32; HISTOGRAM_BINS],
    luma_sum: u64,
    clipped: u32,
    crushed: u32,
    count: u32,
}

impl HistogramAccumulator {
    #[inline]
    const fn new() -> Self {
        Self {
            luma: [0; HISTOGRAM_BINS],
            red: [0; HISTOGRAM_BINS],
            green: [0; HISTOGRAM_BINS],
            blue: [0; HISTOGRAM_BINS],
            luma_sum: 0,
            clipped: 0,
            crushed: 0,
            count: 0,
        }
    }

    #[inline(always)]
    fn record(&mut self, luma: u8, r: u8, g: u8, b: u8) {
        self.luma[(luma >> 2) as usize] += 1;
        self.red[(r >> 2) as usize] += 1;
        self.green[(g >> 2) as usize] += 1;
        self.blue[(b >> 2) as usize] += 1;
        self.luma_sum += luma as u64;
        if luma >= CLIPPED_HIGHLIGHT_THRESHOLD {
            self.clipped += 1;
        }
        if luma <= CRUSHED_BLACK_THRESHOLD {
            self.crushed += 1;
        }
        self.count += 1;
    }

    fn finish(self, dst: &mut VideoHistogram, has_rgb: bool) {
        if self.count == 0 {
            return;
        }

        normalize_bins(&self.luma, &mut dst.luma);
        if has_rgb {
            normalize_bins(&self.red, &mut dst.red);
            normalize_bins(&self.green, &mut dst.green);
            normalize_bins(&self.blue, &mut dst.blue);
        }

        let inv_n = 1.0_f32 / (self.count as f32);
        dst.mean_luma = ((self.luma_sum as f32) * inv_n / 255.0).clamp(0.0, 1.0);
        dst.clipped_highlights_pct = ((self.clipped as f32) * inv_n * 100.0).clamp(0.0, 100.0);
        dst.crushed_blacks_pct = ((self.crushed as f32) * inv_n * 100.0).clamp(0.0, 100.0);
        dst.sampled_pixels = self.count;
        dst.has_rgb = has_rgb;
    }
}

#[inline]
fn normalize_bins(src: &[u32; HISTOGRAM_BINS], dst: &mut [f32; HISTOGRAM_BINS]) {
    let max_count = src.iter().copied().max().unwrap_or(0);
    if max_count == 0 {
        return;
    }
    let inv_max = 1.0_f32 / (max_count as f32);
    for (out, &count) in dst.iter_mut().zip(src.iter()) {
        *out = ((count as f32) * inv_max).clamp(0.0, 1.0);
    }
}

/// Computes uniform `(step_x, step_y)` strides capping sampled pixels to [`MAX_SAMPLED_PIXELS`].
#[inline]
fn compute_sample_steps(width: usize, height: usize) -> (usize, usize) {
    let total = width.saturating_mul(height);
    if total <= MAX_SAMPLED_PIXELS || width == 0 || height == 0 {
        return (1, 1);
    }
    let mut step = ((total as f64) / (MAX_SAMPLED_PIXELS as f64))
        .sqrt()
        .ceil()
        .max(1.0) as usize;
    while width.div_ceil(step).saturating_mul(height.div_ceil(step)) > MAX_SAMPLED_PIXELS {
        step += 1;
    }
    (step, step)
}

/// Dispatches YCbCr-to-RGB conversion across BT.601, BT.709, and BT.2020 color spaces
/// for both limited (`16..=235`) and full (`0..=255`) quantization ranges with zero heap allocations.
#[inline(always)]
fn yuv_to_rgb_for_space(
    y: u8,
    u: u8,
    v: u8,
    space: VideoColorSpace,
    full_range: bool,
) -> (u8, u8, u8) {
    match (space, full_range) {
        (VideoColorSpace::Bt601, false) => yuv_to_rgb_bt601(y, u, v),
        (VideoColorSpace::Bt601, true) => yuv_to_rgb_bt601_full(y, u, v),
        (VideoColorSpace::Bt2020Ncl | VideoColorSpace::Bt2020Cl, false) => {
            yuv_to_rgb_bt2020_limited(y, u, v)
        }
        (VideoColorSpace::Bt2020Ncl | VideoColorSpace::Bt2020Cl, true) => {
            yuv_to_rgb_bt2020_full(y, u, v)
        }
        (VideoColorSpace::Bt709 | VideoColorSpace::Unspecified, false) => {
            yuv_to_rgb_bt709(y, u, v)
        }
        (VideoColorSpace::Bt709 | VideoColorSpace::Unspecified, true) => {
            yuv_to_rgb_bt709_full(y, u, v)
        }
    }
}

/// Fast full-range ITU-R BT.601 Q8 fixed-point YCbCr-to-RGB conversion.
#[inline(always)]
fn yuv_to_rgb_bt601_full(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let yi = y as i32;
    let d = (u as i32) - 128;
    let e = (v as i32) - 128;
    let r = (yi + ((359 * e + 128) >> 8)).clamp(0, 255) as u8;
    let g = (yi + ((-88 * d - 183 * e + 128) >> 8)).clamp(0, 255) as u8;
    let b = (yi + ((454 * d + 128) >> 8)).clamp(0, 255) as u8;
    (r, g, b)
}

/// Fast full-range ITU-R BT.709 Q8 fixed-point YCbCr-to-RGB conversion.
#[inline(always)]
fn yuv_to_rgb_bt709_full(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let yi = y as i32;
    let d = (u as i32) - 128;
    let e = (v as i32) - 128;
    let r = (yi + ((403 * e + 128) >> 8)).clamp(0, 255) as u8;
    let g = (yi + ((-48 * d - 120 * e + 128) >> 8)).clamp(0, 255) as u8;
    let b = (yi + ((475 * d + 128) >> 8)).clamp(0, 255) as u8;
    (r, g, b)
}

/// Fast limited-range ITU-R BT.2020 NCL Q8 fixed-point YCbCr-to-RGB conversion.
#[inline(always)]
fn yuv_to_rgb_bt2020_limited(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let c = (y as i32) - 16;
    let d = (u as i32) - 128;
    let e = (v as i32) - 128;
    let r = ((298 * c + 430 * e + 128) >> 8).clamp(0, 255) as u8;
    let g = ((298 * c - 48 * d - 167 * e + 128) >> 8).clamp(0, 255) as u8;
    let b = ((298 * c + 548 * d + 128) >> 8).clamp(0, 255) as u8;
    (r, g, b)
}

/// Fast full-range ITU-R BT.2020 NCL Q8 fixed-point YCbCr-to-RGB conversion.
#[inline(always)]
fn yuv_to_rgb_bt2020_full(y: u8, u: u8, v: u8) -> (u8, u8, u8) {
    let yi = y as i32;
    let d = (u as i32) - 128;
    let e = (v as i32) - 128;
    let r = (yi + ((377 * e + 128) >> 8)).clamp(0, 255) as u8;
    let g = (yi + ((-42 * d - 146 * e + 128) >> 8)).clamp(0, 255) as u8;
    let b = (yi + ((482 * d + 128) >> 8)).clamp(0, 255) as u8;
    (r, g, b)
}

#[inline]
fn sanitize_bin(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Builds a closed bottom-anchored area mesh plus top polyline vertices for a 64-bin curve.
fn paint_histogram_curve(
    painter: &egui::Painter,
    inner: Rect,
    bins: &[f32; HISTOGRAM_BINS],
    fill: Color32,
    stroke: Stroke,
) {
    let n = bins.len();
    if n < 2 || inner.width() <= 0.0 || inner.height() <= 0.0 {
        return;
    }

    let step_x = inner.width() / ((n - 1) as f32);
    let bottom = inner.bottom();
    let height = inner.height();

    let mut mesh = Mesh::default();
    mesh.vertices.reserve(n * 2);
    mesh.indices.reserve((n - 1) * 6);

    let mut line_pts = Vec::with_capacity(n);

    for (i, &raw) in bins.iter().enumerate() {
        let norm = sanitize_bin(raw);
        let x = (inner.left() + step_x * (i as f32)).clamp(inner.left(), inner.right());
        let y = (bottom - norm * height).clamp(inner.top(), bottom);
        let top_pt = Pos2::new(x, y);
        let bot_pt = Pos2::new(x, bottom);

        mesh.colored_vertex(bot_pt, fill);
        mesh.colored_vertex(top_pt, fill);
        line_pts.push(top_pt);

        if i > 0 {
            let base = ((i - 1) * 2) as u32;
            mesh.add_triangle(base, base + 1, base + 3);
            mesh.add_triangle(base, base + 3, base + 2);
        }
    }

    painter.add(Shape::mesh(mesh));
    painter.add(Shape::line(line_pts, stroke));
}

/// Renders the compact, dark translucent 64-bin video histogram HUD overlay.
///
/// The plot canvas targets `240×96` logical points and clamps gracefully to
/// `ui.available_width()` so it fits cleanly inside narrow viewports and sidebars.
pub fn render_video_histogram(ui: &mut egui::Ui, hist: &VideoHistogram, mode: HistogramMode) {
    let frame_bg = Color32::from_rgba_unmultiplied(12, 16, 24, 224);
    let frame_border = Color32::from_rgba_unmultiplied(148, 163, 184, 52);
    let muted = Color32::from_rgb(148, 163, 184);

    let horiz_pad = 7_i8;
    let frame_overhead = (horiz_pad as f32) * 2.0 + 2.0;
    let available = (ui.available_width() - frame_overhead).max(40.0);
    let plot_width = PLOT_TARGET_WIDTH.min(available);

    Frame::new()
        .fill(frame_bg)
        .stroke(Stroke::new(1.0, frame_border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(horiz_pad, 6))
        .show(ui, |ui| {
            ui.set_max_width(plot_width);

            // Header bar.
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("{} Histogram", mode.label()))
                        .font(FontId::monospace(9.5))
                        .color(Color32::from_rgb(226, 232, 240)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{} px", hist.sampled_pixels))
                            .font(FontId::monospace(8.5))
                            .color(muted),
                    );
                });
            });

            ui.add_space(3.0);

            // Vector histogram plot area.
            let (rect, _resp) =
                ui.allocate_exact_size(Vec2::new(plot_width, PLOT_HEIGHT), Sense::hover());
            let painter = ui.painter();

            painter.rect_filled(
                rect,
                CornerRadius::same(3),
                Color32::from_rgba_unmultiplied(7, 10, 16, 232),
            );
            painter.rect_stroke(
                rect,
                CornerRadius::same(3),
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(100, 116, 139, 55)),
                StrokeKind::Inside,
            );

            let inner = rect.shrink2(Vec2::new(2.0, 2.0));

            // IRE 25% / 50% / 75% vertical reference guide lines.
            let guide_stroke = Stroke::new(1.0, Color32::from_rgba_unmultiplied(148, 163, 184, 34));
            for frac in [0.25_f32, 0.50_f32, 0.75_f32] {
                let gx = inner.left() + inner.width() * frac;
                painter.line_segment(
                    [Pos2::new(gx, inner.top()), Pos2::new(gx, inner.bottom())],
                    guide_stroke,
                );
            }

            // Subtle horizontal 50% line.
            let mid_y = inner.center().y;
            painter.line_segment(
                [
                    Pos2::new(inner.left(), mid_y),
                    Pos2::new(inner.right(), mid_y),
                ],
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(148, 163, 184, 24)),
            );

            if hist.sampled_pixels == 0 {
                painter.text(
                    inner.center(),
                    Align2::CENTER_CENTER,
                    "No frame data",
                    FontId::monospace(9.5),
                    muted,
                );
            } else {
                match mode {
                    HistogramMode::Luma => {
                        paint_histogram_curve(
                            painter,
                            inner,
                            &hist.luma,
                            Color32::from_rgba_unmultiplied(56, 189, 248, 68),
                            Stroke::new(1.5, Color32::from_rgb(224, 242, 254)),
                        );
                    }
                    HistogramMode::RgbParade => {
                        if hist.has_rgb {
                            paint_histogram_curve(
                                painter,
                                inner,
                                &hist.red,
                                Color32::from_rgba_unmultiplied(248, 113, 113, 46),
                                Stroke::new(1.25, Color32::from_rgba_unmultiplied(248, 113, 113, 225)),
                            );
                            paint_histogram_curve(
                                painter,
                                inner,
                                &hist.green,
                                Color32::from_rgba_unmultiplied(74, 222, 128, 46),
                                Stroke::new(1.25, Color32::from_rgba_unmultiplied(74, 222, 128, 225)),
                            );
                            paint_histogram_curve(
                                painter,
                                inner,
                                &hist.blue,
                                Color32::from_rgba_unmultiplied(96, 165, 250, 46),
                                Stroke::new(1.25, Color32::from_rgba_unmultiplied(96, 165, 250, 225)),
                            );
                        } else {
                            painter.text(
                                inner.center(),
                                Align2::CENTER_CENTER,
                                "No RGB data",
                                FontId::monospace(9.5),
                                muted,
                            );
                        }
                    }
                }
            }

            // Tiny IRE ticks inside top corners.
            let tick_color = Color32::from_rgba_unmultiplied(148, 163, 184, 105);
            let tick_font = FontId::monospace(7.5);
            painter.text(
                Pos2::new(inner.left() + inner.width() * 0.25 + 2.0, inner.top() + 1.0),
                Align2::LEFT_TOP,
                "25",
                tick_font.clone(),
                tick_color,
            );
            painter.text(
                Pos2::new(inner.left() + inner.width() * 0.50 + 2.0, inner.top() + 1.0),
                Align2::LEFT_TOP,
                "50",
                tick_font.clone(),
                tick_color,
            );
            painter.text(
                Pos2::new(inner.left() + inner.width() * 0.75 + 2.0, inner.top() + 1.0),
                Align2::LEFT_TOP,
                "75",
                tick_font,
                tick_color,
            );

            ui.add_space(4.0);

            // Compact footer readout with warning highlights.
            let mean_pct = (sanitize_bin(hist.mean_luma) * 100.0).round() as u32;
            let black_pct = if hist.crushed_blacks_pct.is_finite() {
                hist.crushed_blacks_pct.clamp(0.0, 100.0)
            } else {
                0.0
            };
            let clip_pct = if hist.clipped_highlights_pct.is_finite() {
                hist.clipped_highlights_pct.clamp(0.0, 100.0)
            } else {
                0.0
            };

            let black_color = if black_pct > CRUSHED_WARN_PCT {
                Color32::from_rgb(251, 191, 36) // amber
            } else {
                muted
            };
            let clip_color = if clip_pct > CLIPPED_WARN_PCT {
                Color32::from_rgb(248, 113, 113) // red
            } else {
                muted
            };

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(7.0, 2.0);
                let footer_font = FontId::monospace(9.0);
                ui.label(
                    RichText::new(format!("Mean {}%", mean_pct))
                        .font(footer_font.clone())
                        .color(Color32::from_rgb(203, 213, 225)),
                );
                ui.label(
                    RichText::new(format!("Black {:.0}%", black_pct))
                        .font(footer_font.clone())
                        .color(black_color),
                );
                ui.label(
                    RichText::new(format!("Clip {:.0}%", clip_pct))
                        .font(footer_font)
                        .color(clip_color),
                );
            });
        });
}
