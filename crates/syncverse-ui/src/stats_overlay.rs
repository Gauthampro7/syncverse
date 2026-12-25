//! Zero-allocation mpv-style "Stats for Nerds" telemetry HUD (`Shift+I`).
//!
//! Provides a fixed-size inline ring buffer ([`FRAME_HISTORY_LEN`] samples) for
//! frame-time tracking with zero heap allocations per frame, deterministic
//! statistical accessors (average, p95, measured FPS, and jitter), and a crisp,
//! viewport-clamped `egui` monospace HUD overlay with a live frame-time
//! sparkline.

#![deny(unsafe_code)]

use egui::{
    Align2, Color32, Context, CornerRadius, FontId, Frame, Id, Margin, Order, Pos2, Rect,
    RichText, Sense, Shape, Stroke, StrokeKind, Vec2,
};

/// Fixed inline ring-buffer capacity for frame-time telemetry history.
pub const FRAME_HISTORY_LEN: usize = 64;

/// Maximum sanitized frame delta accepted into the ring buffer (1000 ms = 1 FPS).
pub const MAX_FRAME_TIME_MS: f32 = 1000.0;

/// 60 FPS frame budget reference line in milliseconds (`1000.0 / 60.0`).
const FRAME_BUDGET_60FPS_MS: f32 = 16.666_666;

/// Video pipeline telemetry snapshot displayed in the Stats for Nerds HUD.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoStatsInfo {
    /// Active video codec name (e.g., `"H.264"`, `"HEVC"`, `"AV1"`).
    pub codec: String,
    /// Decoded video frame width in pixels.
    pub width: u32,
    /// Decoded video frame height in pixels.
    pub height: u32,
    /// Decoded pixel format label (e.g., `"yuv420p"`, `"p010le"`).
    pub pixel_format: String,
    /// Active hardware decode backend (e.g., `"VAAPI"`, `"NVDEC"`, `"D3D11VA"`, `"Software"`).
    pub hwdec_backend: String,
    /// HDR transfer / colorimetry label (e.g., `"SDR (BT.709)"`, `"HDR10 (PQ)"`).
    pub hdr_transfer: String,
    /// Active GPU/CPU scaling filter label (e.g., `"Bilinear"`, `"Lanczos3"`).
    pub scaling_filter: String,
    /// Container or stream nominal frame rate in frames per second.
    pub target_fps: f32,
    /// Cumulative count of dropped video frames.
    pub dropped_frames: u64,
    /// Moving average hardware-to-surface transfer time in microseconds.
    pub hw_transfer_avg_us: u32,
}

/// Audio pipeline telemetry snapshot displayed in the Stats for Nerds HUD.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioStatsInfo {
    /// Active audio codec name (e.g., `"Opus"`, `"AAC"`, `"FLAC"`).
    pub codec: String,
    /// Output audio sample rate in Hz (e.g., `48000`).
    pub sample_rate: u32,
    /// Number of active audio channels (e.g., `2`, `6`).
    pub channels: u16,
    /// Active audio output / downmix mode (e.g., `"Stereo"`, `"5.1 Surround"`).
    pub output_mode: String,
    /// Momentary integrated loudness in LUFS.
    pub momentary_lufs: f32,
    /// Current sample peak level in dBFS.
    pub sample_peak_dbfs: f32,
    /// Audio-to-video synchronization offset in milliseconds.
    pub av_sync_offset_ms: f32,
}

/// Watch-party synchronization telemetry snapshot displayed when connected.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncStatsInfo {
    /// Whether a watch-party session is currently active.
    pub active: bool,
    /// Local peer role in the room (e.g., `"Host"`, `"Guest"`).
    pub role: String,
    /// Total number of connected peers in the room.
    pub peer_count: usize,
    /// Smoothed round-trip time to the reference clock in milliseconds.
    pub rtt_ms: f32,
    /// NTP filter dispersion uncertainty in milliseconds.
    pub dispersion_ms: f32,
    /// Current phase drift relative to the reference timeline in milliseconds.
    pub drift_ms: f32,
    /// Active PI-PLL playback rate multiplier (nominal `1.0`).
    pub pll_rate: f64,
    /// Active network transport path (e.g., `"Direct P2P"`, `"Relay (SVREL1)"`, `"Solo"`).
    pub transport_path: String,
}

/// Complete telemetry snapshot rendered by [`StatsOverlay`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StatsOverlaySnapshot {
    /// Human-readable title or filename of the currently loaded media.
    pub media_title: String,
    /// Video decode and presentation statistics.
    pub video: VideoStatsInfo,
    /// Audio decode, loudness, and A/V sync statistics.
    pub audio: AudioStatsInfo,
    /// Watch-party network and PLL synchronization statistics.
    pub sync: SyncStatsInfo,
}

/// Zero-allocation "Stats for Nerds" telemetry HUD state and ring buffer.
///
/// Defaults to hidden (`visible == false`), incurring zero rendering work until
/// toggled via [`StatsOverlay::toggle`] or [`StatsOverlay::set_visible`].
#[derive(Debug, Clone)]
pub struct StatsOverlay {
    visible: bool,
    frame_times_ms: [f32; FRAME_HISTORY_LEN],
    frame_cursor: usize,
    frame_count: usize,
}

impl Default for StatsOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl StatsOverlay {
    /// Creates a new hidden [`StatsOverlay`] with an empty inline frame-time ring buffer.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            visible: false,
            frame_times_ms: [0.0; FRAME_HISTORY_LEN],
            frame_cursor: 0,
            frame_count: 0,
        }
    }

    /// Toggles overlay visibility and returns the new visibility state.
    pub fn toggle(&mut self) -> bool {
        self.visible = !self.visible;
        self.visible
    }

    /// Returns `true` if the telemetry HUD is currently visible.
    #[must_use]
    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    /// Explicitly sets overlay visibility.
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    /// Clears all recorded frame-time samples and resets the ring cursor.
    pub fn reset_history(&mut self) {
        self.frame_times_ms = [0.0; FRAME_HISTORY_LEN];
        self.frame_cursor = 0;
        self.frame_count = 0;
    }

    /// Returns the number of recorded samples currently stored (`0..=FRAME_HISTORY_LEN`).
    #[must_use]
    pub const fn sample_count(&self) -> usize {
        self.frame_count
    }

    /// Records a single frame duration in milliseconds into the inline ring buffer.
    ///
    /// Performs **zero heap allocations**. Non-finite or negative values are
    /// clamped deterministically into `[0.0, MAX_FRAME_TIME_MS]` (`NaN` and
    /// negative values clamp to `0.0`; `+Inf` clamps to `MAX_FRAME_TIME_MS`).
    pub fn record_frame_time_ms(&mut self, dt_ms: f32) {
        let clamped = sanitize_frame_time(dt_ms);
        self.frame_times_ms[self.frame_cursor] = clamped;
        self.frame_cursor = (self.frame_cursor + 1) % FRAME_HISTORY_LEN;
        if self.frame_count < FRAME_HISTORY_LEN {
            self.frame_count += 1;
        }
    }

    /// Computes the arithmetic mean frame time in milliseconds across all stored samples.
    ///
    /// Returns `0.0` when no samples have been recorded.
    #[must_use]
    pub fn average_frame_time_ms(&self) -> f32 {
        if self.frame_count == 0 {
            return 0.0;
        }
        let mut sum = 0.0_f64;
        for &dt in &self.frame_times_ms[..self.frame_count] {
            sum += f64::from(dt);
        }
        let avg = (sum / self.frame_count as f64) as f32;
        if avg.is_finite() && avg >= 0.0 {
            avg
        } else {
            0.0
        }
    }

    /// Computes the 95th-percentile (nearest-rank) frame time in milliseconds.
    ///
    /// Uses a stack-allocated scratch buffer (zero heap allocations). Returns
    /// `0.0` when no samples have been recorded.
    #[must_use]
    pub fn p95_frame_time_ms(&self) -> f32 {
        if self.frame_count == 0 {
            return 0.0;
        }
        let mut scratch = [0.0_f32; FRAME_HISTORY_LEN];
        scratch[..self.frame_count].copy_from_slice(&self.frame_times_ms[..self.frame_count]);
        let valid = &mut scratch[..self.frame_count];
        valid.sort_by(f32::total_cmp);

        let rank = ((self.frame_count as f64) * 0.95).ceil() as usize;
        let idx = rank.saturating_sub(1).min(self.frame_count - 1);
        let value = valid[idx];
        if value.is_finite() && value >= 0.0 {
            value
        } else {
            0.0
        }
    }

    /// Computes the measured frames per second from [`Self::average_frame_time_ms`].
    ///
    /// Returns `0.0` when no samples exist or when the average frame time is zero.
    #[must_use]
    pub fn measured_fps(&self) -> f32 {
        let avg = self.average_frame_time_ms();
        if !avg.is_finite() || avg <= 1e-4 {
            return 0.0;
        }
        let fps = 1000.0 / avg;
        if fps.is_finite() && fps >= 0.0 {
            fps
        } else {
            0.0
        }
    }

    /// Computes frame-time jitter (population standard deviation in milliseconds).
    ///
    /// Returns `0.0` when fewer than two samples have been recorded.
    #[must_use]
    pub fn frame_jitter_ms(&self) -> f32 {
        if self.frame_count <= 1 {
            return 0.0;
        }
        let mean = f64::from(self.average_frame_time_ms());
        let mut sum_sq = 0.0_f64;
        for &dt in &self.frame_times_ms[..self.frame_count] {
            let diff = f64::from(dt) - mean;
            sum_sq += diff * diff;
        }
        let variance = (sum_sq / self.frame_count as f64).max(0.0);
        let std_dev = variance.sqrt() as f32;
        if std_dev.is_finite() && std_dev >= 0.0 {
            std_dev
        } else {
            0.0
        }
    }

    /// Copies the stored frame times into `out` in chronological order (oldest first)
    /// and returns the number of valid samples written.
    fn copy_chronological(&self, out: &mut [f32; FRAME_HISTORY_LEN]) -> usize {
        if self.frame_count == 0 {
            return 0;
        }
        if self.frame_count < FRAME_HISTORY_LEN {
            out[..self.frame_count].copy_from_slice(&self.frame_times_ms[..self.frame_count]);
            return self.frame_count;
        }
        let start = self.frame_cursor;
        let first_len = FRAME_HISTORY_LEN - start;
        out[..first_len].copy_from_slice(&self.frame_times_ms[start..]);
        out[first_len..].copy_from_slice(&self.frame_times_ms[..start]);
        FRAME_HISTORY_LEN
    }

    /// Renders the translucent top-left developer telemetry HUD onto `ui_ctx`.
    ///
    /// When [`Self::is_visible`] is `false`, returns immediately with zero work.
    /// The overlay is automatically clamped inside `viewport_rect` so it never
    /// overflows even on compact `480×360` windows, and safely skips degenerate
    /// (`0×0` or non-finite) viewports.
    pub fn render(
        &self,
        ui_ctx: &Context,
        viewport_rect: Rect,
        snapshot: &StatsOverlaySnapshot,
    ) {
        if !self.visible {
            return;
        }
        if !is_valid_viewport(viewport_rect) {
            return;
        }

        let compact = viewport_rect.width() < 560.0 || viewport_rect.height() < 400.0;
        let margin = if compact { 6.0 } else { 12.0 };
        let avail_w = (viewport_rect.width() - margin * 2.0).max(1.0);
        let avail_h = (viewport_rect.height() - margin * 2.0).max(1.0);
        let max_panel_w = avail_w.min(if compact { 360.0 } else { 440.0 });
        let font_size = if compact { 10.0 } else { 11.0 };
        let header_size = if compact { 11.0 } else { 12.0 };
        let pad_x: i8 = if compact { 8 } else { 10 };
        let pad_y: i8 = if compact { 6 } else { 8 };
        let inner_max_w = (max_panel_w - f32::from(pad_x) * 2.0).max(60.0);
        let inner_max_h = (avail_h - f32::from(pad_y) * 2.0).max(32.0);

        let origin = Pos2::new(viewport_rect.min.x + margin, viewport_rect.min.y + margin);

        let bg_fill = Color32::from_rgba_unmultiplied(12, 14, 20, 218);
        let border_color = Color32::from_rgba_unmultiplied(56, 189, 248, 110);
        let accent_sky = Color32::from_rgb(56, 189, 248);
        let accent_green = Color32::from_rgb(74, 222, 128);
        let accent_amber = Color32::from_rgb(245, 158, 11);
        let accent_red = Color32::from_rgb(239, 68, 68);
        let text_primary = Color32::from_rgb(244, 244, 245);
        let text_muted = Color32::from_rgb(161, 161, 170);

        let frame = Frame::new()
            .fill(bg_fill)
            .stroke(Stroke::new(1.0, border_color))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(pad_x, pad_y));

        let avg_ms = self.average_frame_time_ms();
        let p95_ms = self.p95_frame_time_ms();
        let fps = self.measured_fps();
        let jitter_ms = self.frame_jitter_ms();

        egui::Area::new(Id::unique("syncverse_stats_overlay_hud"))
            .order(Order::Foreground)
            .interactable(false)
            .fixed_pos(origin)
            .constrain_to(viewport_rect)
            .show(ui_ctx, |ui| {
                ui.set_clip_rect(viewport_rect);
                frame.show(ui, |ui| {
                    ui.set_max_width(inner_max_w);
                    ui.set_max_height(inner_max_h);
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, if compact { 2.0 } else { 3.0 });

                    // Header
                    ui.label(
                        RichText::new("⚡ Syncverse Pipeline Stats (Shift+I to hide)")
                            .font(FontId::monospace(header_size))
                            .strong()
                            .color(accent_sky),
                    );

                    if !snapshot.media_title.is_empty() {
                        let title = truncate_text(&snapshot.media_title, if compact { 44 } else { 58 });
                        ui.label(
                            RichText::new(title)
                                .font(FontId::monospace(font_size))
                                .color(text_muted),
                        );
                    }

                    // Video section
                    let v = &snapshot.video;
                    let v_codec = non_empty_or(&v.codec, "N/A");
                    let pix_fmt = non_empty_or(&v.pixel_format, "N/A");
                    let hwdec = non_empty_or(&v.hwdec_backend, "Software");
                    let hdr = non_empty_or(&v.hdr_transfer, "SDR");
                    let scaler = non_empty_or(&v.scaling_filter, "Default");
                    let target_fps = sanitize_non_neg_f32(v.target_fps);

                    let hw_is_accel = !hwdec.eq_ignore_ascii_case("software")
                        && !hwdec.eq_ignore_ascii_case("none")
                        && !hwdec.eq_ignore_ascii_case("cpu")
                        && !hwdec.eq_ignore_ascii_case("n/a");

                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("VIDEO")
                                .font(FontId::monospace(font_size))
                                .strong()
                                .color(accent_sky),
                        );
                        ui.label(
                            RichText::new(format!(
                                "{v_codec}  {}×{}  {pix_fmt}",
                                v.width, v.height
                            ))
                            .font(FontId::monospace(font_size))
                            .color(text_primary),
                        );
                        ui.label(
                            RichText::new(format!("[HWDec: {hwdec}]"))
                                .font(FontId::monospace(font_size))
                                .color(if hw_is_accel { accent_green } else { text_muted }),
                        );
                    });

                    ui.label(
                        RichText::new(format!(
                            "  HDR: {hdr}  •  Scale: {scaler}  •  HW Xfer: {} µs",
                            v.hw_transfer_avg_us
                        ))
                        .font(FontId::monospace(font_size))
                        .color(text_muted),
                    );

                    let drop_color = if v.dropped_frames == 0 {
                        text_primary
                    } else if v.dropped_frames < 10 {
                        accent_amber
                    } else {
                        accent_red
                    };

                    ui.horizontal_wrapped(|ui| {
                        let fps_str = if target_fps > 0.0 {
                            format!("  FPS: {fps:.1}/{target_fps:.2}")
                        } else {
                            format!("  FPS: {fps:.1}")
                        };
                        ui.label(
                            RichText::new(format!(
                                "{fps_str}  •  Avg: {avg_ms:.2}ms  •  P95: {p95_ms:.2}ms  •  ±{jitter_ms:.2}ms"
                            ))
                            .font(FontId::monospace(font_size))
                            .color(text_primary),
                        );
                        ui.label(
                            RichText::new(format!("•  Dropped: {}", v.dropped_frames))
                                .font(FontId::monospace(font_size))
                                .color(drop_color),
                        );
                    });

                    // Frame-time sparkline
                    self.render_sparkline(ui, inner_max_w, compact, avg_ms);

                    // Audio section
                    let a = &snapshot.audio;
                    let a_codec = non_empty_or(&a.codec, "N/A");
                    let a_mode = non_empty_or(&a.output_mode, "Stereo");
                    let khz = f64::from(a.sample_rate) / 1000.0;
                    let lufs = sanitize_finite_f32(a.momentary_lufs);
                    let peak = sanitize_finite_f32(a.sample_peak_dbfs);
                    let av_off = sanitize_finite_f32(a.av_sync_offset_ms);

                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("AUDIO")
                                .font(FontId::monospace(font_size))
                                .strong()
                                .color(accent_sky),
                        );
                        ui.label(
                            RichText::new(format!(
                                "{a_codec}  {khz:.1} kHz • {}ch  [{a_mode}]",
                                a.channels
                            ))
                            .font(FontId::monospace(font_size))
                            .color(text_primary),
                        );
                    });

                    ui.label(
                        RichText::new(format!(
                            "  Loudness: {lufs:.1} LUFS  •  Peak: {peak:.1} dBFS  •  A/V: {av_off:+.2} ms"
                        ))
                        .font(FontId::monospace(font_size))
                        .color(text_muted),
                    );

                    // Watch-Party section (only when active)
                    let s = &snapshot.sync;
                    if s.active {
                        let role = non_empty_or(&s.role, "Peer");
                        let transport = non_empty_or(&s.transport_path, "Direct P2P");
                        let rtt = sanitize_non_neg_f32(s.rtt_ms);
                        let disp = sanitize_non_neg_f32(s.dispersion_ms);
                        let drift = sanitize_finite_f32(s.drift_ms);
                        let pll = sanitize_pll_rate(s.pll_rate);

                        let drift_abs = drift.abs();
                        let drift_color = if drift_abs < 15.0 {
                            accent_green
                        } else if drift_abs < 80.0 {
                            accent_amber
                        } else {
                            accent_red
                        };

                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("PARTY")
                                    .font(FontId::monospace(font_size))
                                    .strong()
                                    .color(accent_sky),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "{role}  •  {} peers  •  {transport}",
                                    s.peer_count
                                ))
                                .font(FontId::monospace(font_size))
                                .color(text_primary),
                            );
                        });

                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!("  RTT: {rtt:.1}±{disp:.1} ms  • "))
                                    .font(FontId::monospace(font_size))
                                    .color(text_muted),
                            );
                            ui.label(
                                RichText::new(format!("Drift: {drift:+.1} ms"))
                                    .font(FontId::monospace(font_size))
                                    .color(drift_color),
                            );
                            ui.label(
                                RichText::new(format!("  •  PLL: {pll:.4}×"))
                                    .font(FontId::monospace(font_size))
                                    .color(text_primary),
                            );
                        });
                    }
                });
            });
    }

    /// Draws the 64-frame vector sparkline and 16.67ms (60fps) reference guide line.
    fn render_sparkline(&self, ui: &mut egui::Ui, max_width: f32, compact: bool, avg_ms: f32) {
        let spark_w = ui.available_width().min(max_width).max(60.0);
        let spark_h = if compact { 30.0 } else { 42.0 };
        let (rect, _resp) = ui.allocate_exact_size(Vec2::new(spark_w, spark_h), Sense::hover());

        if !rect.is_positive() {
            return;
        }

        let painter = ui.painter_at(rect);

        // Plot background & border
        painter.rect_filled(
            rect,
            CornerRadius::same(3),
            Color32::from_rgba_unmultiplied(18, 22, 32, 200),
        );
        painter.rect_stroke(
            rect,
            CornerRadius::same(3),
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(63, 63, 70, 140)),
            StrokeKind::Inside,
        );

        let mut samples = [0.0_f32; FRAME_HISTORY_LEN];
        let count = self.copy_chronological(&mut samples);

        let mut peak_ms = 33.33_f32;
        for &dt in &samples[..count] {
            if dt.is_finite() && dt > peak_ms {
                peak_ms = dt;
            }
        }
        let y_max = (peak_ms * 1.15).clamp(33.33, MAX_FRAME_TIME_MS);

        let pad = 3.0_f32;
        let plot = rect.shrink(pad);
        if !plot.is_positive() {
            return;
        }

        // Subtle dashed 16.67ms (60fps) reference guide line
        let ref_t = (FRAME_BUDGET_60FPS_MS / y_max).clamp(0.0, 1.0);
        let ref_y = plot.max.y - ref_t * plot.height();
        let guide_stroke = Stroke::new(1.0, Color32::from_rgba_unmultiplied(148, 163, 184, 110));
        let mut x = plot.min.x;
        let dash_len = 5.0_f32;
        let gap_len = 4.0_f32;
        while x < plot.max.x {
            let seg_end = (x + dash_len).min(plot.max.x);
            painter.line_segment([Pos2::new(x, ref_y), Pos2::new(seg_end, ref_y)], guide_stroke);
            x += dash_len + gap_len;
        }

        painter.text(
            Pos2::new(plot.max.x - 2.0, (ref_y - 1.0).clamp(plot.min.y, plot.max.y)),
            Align2::RIGHT_BOTTOM,
            "16.7ms",
            FontId::monospace(8.5),
            Color32::from_rgba_unmultiplied(148, 163, 184, 165),
        );

        // Plot frame-time polyline from inline ring buffer
        if count >= 2 {
            let denom = (FRAME_HISTORY_LEN - 1) as f32;
            let start_slot = FRAME_HISTORY_LEN - count;
            let mut points = Vec::with_capacity(count);
            for (i, &dt) in samples[..count].iter().enumerate() {
                let slot = (start_slot + i) as f32;
                let px = plot.min.x + (slot / denom) * plot.width();
                let norm_y = (dt / y_max).clamp(0.0, 1.0);
                let py = plot.max.y - norm_y * plot.height();
                if px.is_finite() && py.is_finite() {
                    points.push(Pos2::new(px, py));
                }
            }
            if points.len() >= 2 {
                let line_color = if avg_ms <= 18.0 {
                    Color32::from_rgb(74, 222, 128)
                } else if avg_ms <= 35.0 {
                    Color32::from_rgb(245, 158, 11)
                } else {
                    Color32::from_rgb(239, 68, 68)
                };
                painter.add(Shape::line(points, Stroke::new(1.5, line_color)));
            }
        } else if count == 1 {
            let norm_y = (samples[0] / y_max).clamp(0.0, 1.0);
            let py = plot.max.y - norm_y * plot.height();
            let px = plot.max.x;
            if px.is_finite() && py.is_finite() {
                painter.circle_filled(Pos2::new(px, py), 2.0, Color32::from_rgb(74, 222, 128));
            }
        }
    }
}

/// Sanitizes an incoming frame duration into `[0.0, MAX_FRAME_TIME_MS]`.
#[inline]
fn sanitize_frame_time(dt_ms: f32) -> f32 {
    if dt_ms.is_nan() || dt_ms < 0.0 {
        0.0
    } else if dt_ms > MAX_FRAME_TIME_MS {
        MAX_FRAME_TIME_MS
    } else {
        dt_ms
    }
}

/// Sanitizes an arbitrary finite float, replacing `NaN`/`±Inf` with `0.0`.
#[inline]
fn sanitize_finite_f32(v: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        0.0
    }
}

/// Sanitizes a non-negative float, clamping negative and non-finite inputs to `0.0`.
#[inline]
fn sanitize_non_neg_f32(v: f32) -> f32 {
    if v.is_finite() && v >= 0.0 {
        v
    } else {
        0.0
    }
}

/// Sanitizes the PLL speed multiplier, falling back to `1.0` for non-finite or non-positive values.
#[inline]
fn sanitize_pll_rate(v: f64) -> f64 {
    if v.is_finite() && v > 0.0 {
        v
    } else {
        1.0
    }
}

/// Returns `true` when `rect` has finite coordinates and non-zero positive dimensions.
#[inline]
fn is_valid_viewport(rect: Rect) -> bool {
    rect.min.x.is_finite()
        && rect.min.y.is_finite()
        && rect.max.x.is_finite()
        && rect.max.y.is_finite()
        && rect.width() >= 1.0
        && rect.height() >= 1.0
}

/// Returns `s` when non-empty, otherwise `fallback`.
#[inline]
fn non_empty_or<'a>(s: &'a str, fallback: &'a str) -> &'a str {
    if s.trim().is_empty() {
        fallback
    } else {
        s
    }
}

/// Truncates a UTF-8 string to at most `max_chars` Unicode scalar values, appending `…` if clipped.
fn truncate_text(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}
