//! Zero-allocation watch-party synchronization telemetry ring buffer and compact
//! dual-sparkline `egui` diagnostics widget.
//!
//! Stores fixed-size inline arrays of RTT, signed drift, and PI-PLL playback rate
//! samples ([`SYNC_HISTORY_LEN`]) with zero heap allocations per push or summary
//! calculation. Renders a responsive status row, centered drift sparkline with a
//! shaded `±15 ms` deadband, and an auto-scaled RTT sparkline tailored for narrow
//! watch-party sidebars.

#![deny(unsafe_code)]

use egui::{
    Align2, Color32, CornerRadius, FontId, Frame, Margin, Pos2, Rect, RichText, Sense, Shape,
    Stroke, StrokeKind, Vec2,
};

/// Fixed inline ring-buffer capacity for watch-party synchronization telemetry.
pub const SYNC_HISTORY_LEN: usize = 60;

/// Deadband threshold in milliseconds where drift requires zero speed steering.
const DEADBAND_MS: f32 = 15.0;

/// Maximum magnitude allowed for sanitized drift values in milliseconds.
const DRIFT_HARD_LIMIT_MS: f32 = 5000.0;

/// Nominal half-range of the centered drift sparkline (`±50 ms`).
const DRIFT_GRAPH_HALF_RANGE_MS: f32 = 50.0;

/// Minimum vertical upper bound for the auto-scaled RTT sparkline in milliseconds.
const RTT_MIN_SCALE_MS: f32 = 40.0;

/// Safe finite upper bound for sanitized RTT values in milliseconds.
const MAX_RTT_MS: f32 = 60_000.0;

/// Lower clamp bound for sanitized PI-PLL playback rate multipliers.
const MIN_PLL_RATE: f64 = 0.5;

/// Upper clamp bound for sanitized PI-PLL playback rate multipliers.
const MAX_PLL_RATE: f64 = 2.0;

/// A single watch-party NTP/PLL synchronization telemetry observation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyncTelemetrySample {
    /// Measured round-trip time to the reference peer or server in milliseconds.
    pub rtt_ms: f32,
    /// Signed phase drift relative to the reference timeline in milliseconds
    /// (positive = local ahead of reference, negative = local behind).
    pub drift_ms: f32,
    /// Active discrete PI-PLL playback rate multiplier (nominal `1.0`).
    pub pll_rate: f64,
    /// Effective NTP filter dispersion uncertainty in milliseconds.
    pub dispersion_ms: f32,
}

impl Default for SyncTelemetrySample {
    fn default() -> Self {
        Self {
            rtt_ms: 0.0,
            drift_ms: 0.0,
            pll_rate: 1.0,
            dispersion_ms: 0.0,
        }
    }
}

/// Aggregated statistics computed without heap allocation from [`SyncTelemetryHistory`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyncTelemetrySummary {
    /// Number of valid samples currently stored (`0..=SYNC_HISTORY_LEN`).
    pub sample_count: usize,
    /// Arithmetic mean RTT across stored samples in milliseconds.
    pub avg_rtt_ms: f32,
    /// 95th-percentile RTT computed via in-place stack sorting in milliseconds.
    pub p95_rtt_ms: f32,
    /// Mean absolute consecutive RTT delta across chronological samples in milliseconds.
    pub jitter_ms: f32,
    /// Maximum absolute phase drift observed in the window in milliseconds.
    pub max_abs_drift_ms: f32,
    /// Most recently pushed signed phase drift in milliseconds.
    pub last_drift_ms: f32,
    /// Most recently pushed PI-PLL playback rate multiplier.
    pub last_pll_rate: f64,
    /// Composite synchronization stability score (`0..=100`).
    ///
    /// Returns `100` when drift remains cleanly inside the `±15 ms` deadband
    /// with low jitter (`<= 5 ms`).
    pub stability_score_pct: u8,
}

impl Default for SyncTelemetrySummary {
    fn default() -> Self {
        Self {
            sample_count: 0,
            avg_rtt_ms: 0.0,
            p95_rtt_ms: 0.0,
            jitter_ms: 0.0,
            max_abs_drift_ms: 0.0,
            last_drift_ms: 0.0,
            last_pll_rate: 1.0,
            stability_score_pct: 0,
        }
    }
}

/// Fixed-size zero-allocation ring buffer storing watch-party sync telemetry samples.
#[derive(Debug, Clone)]
pub struct SyncTelemetryHistory {
    rtt_ms: [f32; SYNC_HISTORY_LEN],
    drift_ms: [f32; SYNC_HISTORY_LEN],
    pll_rate: [f32; SYNC_HISTORY_LEN],
    cursor: usize,
    count: usize,
}

impl Default for SyncTelemetryHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncTelemetryHistory {
    /// Creates an empty telemetry history buffer with no heap allocations.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            rtt_ms: [0.0; SYNC_HISTORY_LEN],
            drift_ms: [0.0; SYNC_HISTORY_LEN],
            pll_rate: [1.0; SYNC_HISTORY_LEN],
            cursor: 0,
            count: 0,
        }
    }

    /// Appends a sample to the ring buffer after sanitizing NaN/Inf values and
    /// clamping fields to safe bounds. Performs zero heap allocations.
    pub fn push(&mut self, sample: SyncTelemetrySample) {
        let rtt = sanitize_rtt(sample.rtt_ms);
        let drift = sanitize_drift(sample.drift_ms);
        let rate = sanitize_pll_rate(sample.pll_rate) as f32;

        self.rtt_ms[self.cursor] = rtt;
        self.drift_ms[self.cursor] = drift;
        self.pll_rate[self.cursor] = rate;

        self.cursor = (self.cursor + 1) % SYNC_HISTORY_LEN;
        if self.count < SYNC_HISTORY_LEN {
            self.count += 1;
        }
    }

    /// Clears all stored samples and resets the ring cursor.
    pub fn clear(&mut self) {
        self.rtt_ms = [0.0; SYNC_HISTORY_LEN];
        self.drift_ms = [0.0; SYNC_HISTORY_LEN];
        self.pll_rate = [1.0; SYNC_HISTORY_LEN];
        self.cursor = 0;
        self.count = 0;
    }

    /// Returns the number of samples currently stored (`0..=SYNC_HISTORY_LEN`).
    #[must_use]
    pub fn len(&self) -> usize {
        self.count
    }

    /// Returns `true` when no samples have been recorded yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Computes summary metrics across the active window using only stack storage.
    #[must_use]
    pub fn summary(&self) -> SyncTelemetrySummary {
        let n = self.count;
        if n == 0 {
            return SyncTelemetrySummary::default();
        }

        let start = self.oldest_index();
        let mut sorted_rtt = [0.0f32; SYNC_HISTORY_LEN];
        let mut rtt_sum = 0.0f32;
        let mut jitter_sum = 0.0f32;
        let mut prev_rtt = 0.0f32;
        let mut max_abs_drift = 0.0f32;
        let mut excess_drift_sum = 0.0f32;

        for (i, slot) in sorted_rtt.iter_mut().enumerate().take(n) {
            let idx = (start + i) % SYNC_HISTORY_LEN;
            let rtt = self.rtt_ms[idx];
            let drift = self.drift_ms[idx];
            let abs_drift = drift.abs();

            *slot = rtt;
            rtt_sum += rtt;
            if i > 0 {
                jitter_sum += (rtt - prev_rtt).abs();
            }
            prev_rtt = rtt;

            if abs_drift > max_abs_drift {
                max_abs_drift = abs_drift;
            }
            if abs_drift > DEADBAND_MS {
                excess_drift_sum += abs_drift - DEADBAND_MS;
            }
        }

        sorted_rtt[..n].sort_unstable_by(f32::total_cmp);
        let p95_idx = (((n - 1) as f32) * 0.95).round() as usize;
        let p95_rtt_ms = sorted_rtt[p95_idx.min(n - 1)];
        let avg_rtt_ms = rtt_sum / (n as f32);
        let jitter_ms = if n > 1 {
            jitter_sum / ((n - 1) as f32)
        } else {
            0.0
        };

        let last_idx = self.latest_index();
        let last_drift_ms = self.drift_ms[last_idx];
        let last_pll_rate = self.pll_rate[last_idx] as f64;

        let mean_excess_drift = excess_drift_sum / (n as f32);
        let drift_penalty = (mean_excess_drift * 1.1).min(60.0)
            + ((max_abs_drift - DEADBAND_MS).max(0.0) * 0.25).min(20.0);
        let jitter_penalty = ((jitter_ms - 5.0).max(0.0) * 0.8).min(20.0);
        let stability_score_pct = (100.0 - drift_penalty - jitter_penalty)
            .round()
            .clamp(0.0, 100.0) as u8;

        SyncTelemetrySummary {
            sample_count: n,
            avg_rtt_ms,
            p95_rtt_ms,
            jitter_ms,
            max_abs_drift_ms: max_abs_drift,
            last_drift_ms,
            last_pll_rate,
            stability_score_pct,
        }
    }

    #[inline]
    fn oldest_index(&self) -> usize {
        if self.count < SYNC_HISTORY_LEN {
            0
        } else {
            self.cursor
        }
    }

    #[inline]
    fn latest_index(&self) -> usize {
        (self.cursor + SYNC_HISTORY_LEN - 1) % SYNC_HISTORY_LEN
    }

    #[inline]
    fn rtt_at_ordered(&self, i: usize) -> f32 {
        let idx = (self.oldest_index() + i) % SYNC_HISTORY_LEN;
        self.rtt_ms[idx]
    }

    #[inline]
    fn drift_at_ordered(&self, i: usize) -> f32 {
        let idx = (self.oldest_index() + i) % SYNC_HISTORY_LEN;
        self.drift_ms[idx]
    }
}

#[inline]
fn sanitize_rtt(rtt_ms: f32) -> f32 {
    if rtt_ms.is_nan() {
        0.0
    } else if rtt_ms.is_infinite() {
        if rtt_ms.is_sign_positive() {
            MAX_RTT_MS
        } else {
            0.0
        }
    } else {
        rtt_ms.clamp(0.0, MAX_RTT_MS)
    }
}

#[inline]
fn sanitize_drift(drift_ms: f32) -> f32 {
    if drift_ms.is_nan() {
        0.0
    } else {
        drift_ms.clamp(-DRIFT_HARD_LIMIT_MS, DRIFT_HARD_LIMIT_MS)
    }
}

#[inline]
fn sanitize_pll_rate(pll_rate: f64) -> f64 {
    if pll_rate.is_nan() {
        1.0
    } else {
        pll_rate.clamp(MIN_PLL_RATE, MAX_PLL_RATE)
    }
}

#[inline]
fn color_for_drift(abs_drift_ms: f32) -> Color32 {
    if abs_drift_ms < DEADBAND_MS {
        Color32::from_rgb(74, 222, 128) // emerald green
    } else if abs_drift_ms < 50.0 {
        Color32::from_rgb(251, 191, 36) // amber
    } else {
        Color32::from_rgb(248, 113, 113) // coral red
    }
}

#[inline]
fn color_for_stability(score: u8) -> Color32 {
    if score >= 85 {
        Color32::from_rgb(74, 222, 128)
    } else if score >= 50 {
        Color32::from_rgb(251, 191, 36)
    } else {
        Color32::from_rgb(248, 113, 113)
    }
}

#[inline]
fn color_for_zone(label: &str) -> Color32 {
    let lower = label.to_ascii_lowercase();
    if lower.contains("hard") || lower.contains("seek") {
        Color32::from_rgb(248, 113, 113)
    } else if lower.contains("micro") || lower.contains("speed") || lower.contains("steer") {
        Color32::from_rgb(251, 191, 36)
    } else {
        Color32::from_rgb(74, 222, 128)
    }
}

fn draw_pill(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32, border: Color32) {
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(5, 2))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .font(FontId::monospace(9.5))
                    .color(fg),
            );
        });
}

/// Renders the compact, responsive watch-party synchronization diagnostics card
/// with status pills, a centered drift sparkline (`±15 ms` deadband shaded), and
/// an auto-scaled RTT sparkline.
///
/// Safe to call inside narrow watch-party sidebars (down to ~200 px width) and
/// gracefully handles empty telemetry histories.
pub fn render_sync_telemetry_graph(
    ui: &mut egui::Ui,
    history: &SyncTelemetryHistory,
    transport_label: &str,
    pll_zone_label: &str,
) {
    let summary = history.summary();
    let card_bg = Color32::from_rgba_unmultiplied(15, 20, 30, 228);
    let card_border = Color32::from_rgba_unmultiplied(148, 163, 184, 48);
    let muted = Color32::from_rgb(148, 163, 184);

    Frame::new()
        .fill(card_bg)
        .stroke(Stroke::new(1.0, card_border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(7, 6))
        .show(ui, |ui| {
            // Top status row (wraps gracefully on narrow sidebars).
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(4.0, 3.0);

                if history.is_empty() {
                    draw_pill(
                        ui,
                        "--% Sync",
                        muted,
                        Color32::from_rgba_unmultiplied(51, 65, 85, 110),
                        Color32::from_rgba_unmultiplied(148, 163, 184, 50),
                    );
                } else {
                    let score_fg = color_for_stability(summary.stability_score_pct);
                    draw_pill(
                        ui,
                        &format!("{}% Sync", summary.stability_score_pct),
                        score_fg,
                        Color32::from_rgba_unmultiplied(score_fg.r(), score_fg.g(), score_fg.b(), 28),
                        Color32::from_rgba_unmultiplied(score_fg.r(), score_fg.g(), score_fg.b(), 90),
                    );
                }

                if !transport_label.is_empty() {
                    draw_pill(
                        ui,
                        transport_label,
                        Color32::from_rgb(125, 211, 252),
                        Color32::from_rgba_unmultiplied(56, 189, 248, 24),
                        Color32::from_rgba_unmultiplied(56, 189, 248, 76),
                    );
                }

                if !pll_zone_label.is_empty() {
                    let z_fg = color_for_zone(pll_zone_label);
                    draw_pill(
                        ui,
                        pll_zone_label,
                        z_fg,
                        Color32::from_rgba_unmultiplied(z_fg.r(), z_fg.g(), z_fg.b(), 24),
                        Color32::from_rgba_unmultiplied(z_fg.r(), z_fg.g(), z_fg.b(), 76),
                    );
                }
            });

            if history.is_empty() {
                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("Waiting for NTP samples...")
                            .font(FontId::proportional(10.5))
                            .color(muted),
                    );
                });
                ui.add_space(4.0);
                return;
            }

            ui.add_space(5.0);

            // Drift Sparkline header
            let drift_color = color_for_drift(summary.last_drift_ms.abs());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Drift")
                        .font(FontId::monospace(9.5))
                        .color(muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{:+.1} ms", summary.last_drift_ms))
                            .font(FontId::monospace(9.5))
                            .color(drift_color),
                    );
                });
            });

            let graph_width = ui.available_width().max(40.0);
            paint_drift_sparkline(ui, history, graph_width, 38.0, drift_color);

            ui.add_space(5.0);

            // RTT Sparkline header
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("RTT")
                        .font(FontId::monospace(9.5))
                        .color(muted),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{:.4}×", summary.last_pll_rate))
                            .font(FontId::monospace(9.5))
                            .color(Color32::from_rgb(203, 213, 225)),
                    );
                });
            });

            paint_rtt_sparkline(ui, history, &summary, graph_width, 34.0);

            ui.add_space(3.0);

            // Compact footer readout
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 2.0);
                let footer_font = FontId::monospace(9.0);
                ui.label(
                    RichText::new(format!("Avg {:.0}ms", summary.avg_rtt_ms))
                        .font(footer_font.clone())
                        .color(muted),
                );
                ui.label(
                    RichText::new(format!("P95 {:.0}ms", summary.p95_rtt_ms))
                        .font(footer_font.clone())
                        .color(muted),
                );
                ui.label(
                    RichText::new(format!("Jitter {:.1}ms", summary.jitter_ms))
                        .font(footer_font)
                        .color(muted),
                );
            });
        });
}

fn paint_drift_sparkline(
    ui: &mut egui::Ui,
    history: &SyncTelemetryHistory,
    width: f32,
    height: f32,
    trace_color: Color32,
) {
    let (rect, _resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();

    painter.rect_filled(
        rect,
        CornerRadius::same(3),
        Color32::from_rgba_unmultiplied(9, 13, 20, 220),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(100, 116, 139, 55)),
        StrokeKind::Inside,
    );

    let inner = rect.shrink2(Vec2::new(2.0, 2.0));
    let center_y = inner.center().y;
    let half_h = (inner.height() * 0.5).max(1.0);

    // Shaded ±15 ms deadband region.
    let db_px = (DEADBAND_MS / DRIFT_GRAPH_HALF_RANGE_MS) * half_h;
    let db_rect = Rect::from_min_max(
        Pos2::new(inner.left(), (center_y - db_px).max(inner.top())),
        Pos2::new(inner.right(), (center_y + db_px).min(inner.bottom())),
    );
    painter.rect_filled(
        db_rect,
        CornerRadius::ZERO,
        Color32::from_rgba_unmultiplied(34, 197, 94, 28),
    );

    // Centered zero-drift line.
    painter.line_segment(
        [
            Pos2::new(inner.left(), center_y),
            Pos2::new(inner.right(), center_y),
        ],
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(74, 222, 128, 80)),
    );

    let n = history.len();
    if n == 0 {
        return;
    }

    let mut points = Vec::with_capacity(n);
    let step_x = if n > 1 {
        inner.width() / ((n - 1) as f32)
    } else {
        0.0
    };
    for i in 0..n {
        let d = history.drift_at_ordered(i);
        let norm = (d / DRIFT_GRAPH_HALF_RANGE_MS).clamp(-1.0, 1.0);
        let x = inner.left() + step_x * (i as f32);
        let y = (center_y - norm * half_h).clamp(inner.top(), inner.bottom());
        points.push(Pos2::new(x, y));
    }

    if points.len() >= 2 {
        painter.add(Shape::line(points.clone(), Stroke::new(1.5, trace_color)));
    }
    if let Some(&last) = points.last() {
        painter.circle_filled(last, 2.2, trace_color);
    }

    painter.text(
        Pos2::new(inner.left() + 2.0, inner.top() + 1.0),
        Align2::LEFT_TOP,
        "+50",
        FontId::monospace(7.5),
        Color32::from_rgba_unmultiplied(148, 163, 184, 120),
    );
    painter.text(
        Pos2::new(inner.left() + 2.0, inner.bottom() - 1.0),
        Align2::LEFT_BOTTOM,
        "-50",
        FontId::monospace(7.5),
        Color32::from_rgba_unmultiplied(148, 163, 184, 120),
    );
}

fn paint_rtt_sparkline(
    ui: &mut egui::Ui,
    history: &SyncTelemetryHistory,
    summary: &SyncTelemetrySummary,
    width: f32,
    height: f32,
) {
    let (rect, _resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter();

    painter.rect_filled(
        rect,
        CornerRadius::same(3),
        Color32::from_rgba_unmultiplied(9, 13, 20, 220),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same(3),
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(100, 116, 139, 55)),
        StrokeKind::Inside,
    );

    let inner = rect.shrink2(Vec2::new(2.0, 2.0));
    let n = history.len();
    if n == 0 {
        return;
    }

    let mut max_rtt = RTT_MIN_SCALE_MS;
    for i in 0..n {
        let r = history.rtt_at_ordered(i);
        if r > max_rtt {
            max_rtt = r;
        }
    }
    let scale_max = (max_rtt * 1.15).max(RTT_MIN_SCALE_MS);

    // Subtle 50% scale horizontal guide.
    let mid_y = inner.center().y;
    painter.line_segment(
        [
            Pos2::new(inner.left(), mid_y),
            Pos2::new(inner.right(), mid_y),
        ],
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(100, 116, 139, 45)),
    );

    let rtt_color = Color32::from_rgb(56, 189, 248);
    let mut points = Vec::with_capacity(n);
    let step_x = if n > 1 {
        inner.width() / ((n - 1) as f32)
    } else {
        0.0
    };
    for i in 0..n {
        let r = history.rtt_at_ordered(i);
        let norm = (r / scale_max).clamp(0.0, 1.0);
        let x = inner.left() + step_x * (i as f32);
        let y = (inner.bottom() - norm * inner.height()).clamp(inner.top(), inner.bottom());
        points.push(Pos2::new(x, y));
    }

    if points.len() >= 2 {
        painter.add(Shape::line(points.clone(), Stroke::new(1.5, rtt_color)));
    }
    if let Some(&last) = points.last() {
        painter.circle_filled(last, 2.2, rtt_color);
    }

    let _ = summary;
    painter.text(
        Pos2::new(inner.left() + 2.0, inner.top() + 1.0),
        Align2::LEFT_TOP,
        format!("{:.0}ms", scale_max),
        FontId::monospace(7.5),
        Color32::from_rgba_unmultiplied(148, 163, 184, 120),
    );
}
