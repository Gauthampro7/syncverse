//! Comprehensive unit and headless `egui` rendering tests for the v1.6.0
//! Zero-Allocation Watch-Party Sync Telemetry & Network Health Graph.

#![deny(warnings)]

use egui::{Context, Pos2, RawInput, Rect, Vec2};
use syncverse_ui::{
    render_sync_telemetry_graph, SyncTelemetryHistory, SyncTelemetrySample, SYNC_HISTORY_LEN,
};

fn assert_no_nan_shapes(shapes: &[egui::epaint::ClippedShape], label: &str) {
    for clipped in shapes {
        let r = clipped.clip_rect;
        assert!(
            r.min.x.is_finite()
                && r.min.y.is_finite()
                && r.max.x.is_finite()
                && r.max.y.is_finite(),
            "NaN/infinite clip_rect {:?} in {}",
            r,
            label
        );
        check_shape_finite(&clipped.shape, label);
    }
}

fn check_shape_finite(shape: &egui::epaint::Shape, label: &str) {
    match shape {
        egui::epaint::Shape::Mesh(mesh) => {
            for v in &mesh.vertices {
                assert!(
                    v.pos.x.is_finite() && v.pos.y.is_finite(),
                    "NaN/infinite mesh vertex {:?} in {}",
                    v.pos,
                    label
                );
            }
        }
        egui::epaint::Shape::Path(path) => {
            for p in &path.points {
                assert!(
                    p.x.is_finite() && p.y.is_finite(),
                    "NaN/infinite path point {:?} in {}",
                    p,
                    label
                );
            }
        }
        egui::epaint::Shape::LineSegment { points, .. } => {
            for p in points {
                assert!(
                    p.x.is_finite() && p.y.is_finite(),
                    "NaN/infinite line segment point {:?} in {}",
                    p,
                    label
                );
            }
        }
        egui::epaint::Shape::Vec(v) => {
            for s in v {
                check_shape_finite(s, label);
            }
        }
        _ => {}
    }
}

fn collect_rendered_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    let mut texts = Vec::new();
    fn visit(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(t) => out.push(t.galley.job.text.clone()),
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    visit(s, out);
                }
            }
            _ => {}
        }
    }
    for clipped in shapes {
        visit(&clipped.shape, &mut texts);
    }
    texts
}

fn count_polylines(shapes: &[egui::epaint::ClippedShape]) -> usize {
    fn visit(shape: &egui::epaint::Shape) -> usize {
        match shape {
            egui::epaint::Shape::Path(p) if p.points.len() >= 2 => 1,
            egui::epaint::Shape::Vec(v) => v.iter().map(visit).sum(),
            _ => 0,
        }
    }
    shapes.iter().map(|c| visit(&c.shape)).sum()
}

fn render_in_panel(
    history: &SyncTelemetryHistory,
    width: f32,
    transport: &str,
    zone: &str,
) -> Vec<egui::epaint::ClippedShape> {
    let ctx = Context::default();
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width + 40.0, 480.0))),
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        egui::Panel::right("watch_party_sidebar")
            .exact_size(width)
            .show(ui, |ui| {
                render_sync_telemetry_graph(ui, history, transport, zone);
            });
    });
    output.textures_delta.clear();
    output.shapes
}

#[test]
fn empty_history_and_clear_semantics() {
    let mut history = SyncTelemetryHistory::new();
    assert!(history.is_empty());
    assert_eq!(history.len(), 0);

    let s = history.summary();
    assert_eq!(s.sample_count, 0);
    assert_eq!(s.avg_rtt_ms, 0.0);
    assert_eq!(s.p95_rtt_ms, 0.0);
    assert_eq!(s.jitter_ms, 0.0);
    assert_eq!(s.max_abs_drift_ms, 0.0);
    assert_eq!(s.last_drift_ms, 0.0);
    assert!((s.last_pll_rate - 1.0).abs() < 1e-6);

    history.push(SyncTelemetrySample {
        rtt_ms: 42.0,
        drift_ms: 8.5,
        pll_rate: 1.01,
        dispersion_ms: 5.0,
    });
    assert!(!history.is_empty());
    assert_eq!(history.len(), 1);

    history.clear();
    assert!(history.is_empty());
    assert_eq!(history.len(), 0);
    let cleared = history.summary();
    assert_eq!(cleared.sample_count, 0);
    assert_eq!(cleared.max_abs_drift_ms, 0.0);
    assert!((cleared.last_pll_rate - 1.0).abs() < 1e-6);
}

#[test]
fn exact_summary_metrics_avg_p95_jitter_and_drift() {
    let mut history = SyncTelemetryHistory::new();
    // 20 samples: RTT alternates 10, 20, 30, ..., 200 -> sum = 2100, avg = 105.0
    // consecutive |diff| = 10.0 everywhere -> jitter = 10.0
    // sorted[round(19 * 0.95) = 18] = 190.0
    for i in 1..=20 {
        history.push(SyncTelemetrySample {
            rtt_ms: (i * 10) as f32,
            drift_ms: if i == 12 { -34.5 } else { 4.0 },
            pll_rate: if i == 20 { 0.985 } else { 1.0 },
            dispersion_ms: 5.0,
        });
    }

    let s = history.summary();
    assert_eq!(s.sample_count, 20);
    assert!((s.avg_rtt_ms - 105.0).abs() < 1e-3, "got {}", s.avg_rtt_ms);
    assert!((s.p95_rtt_ms - 190.0).abs() < 1e-3, "got {}", s.p95_rtt_ms);
    assert!((s.jitter_ms - 10.0).abs() < 1e-3, "got {}", s.jitter_ms);
    assert!((s.max_abs_drift_ms - 34.5).abs() < 1e-3);
    assert!((s.last_drift_ms - 4.0).abs() < 1e-3);
    assert!((s.last_pll_rate - 0.985).abs() < 1e-5);
}

#[test]
fn ring_buffer_wraparound_over_200_samples() {
    let mut history = SyncTelemetryHistory::new();
    // Push 180 noisy/high-drift samples first, then 60 clean samples that must completely evict them.
    for i in 0..180 {
        history.push(SyncTelemetrySample {
            rtt_ms: 900.0 + (i % 5) as f32 * 25.0,
            drift_ms: 450.0,
            pll_rate: 1.04,
            dispersion_ms: 40.0,
        });
    }
    assert_eq!(history.len(), SYNC_HISTORY_LEN);

    for i in 0..SYNC_HISTORY_LEN {
        history.push(SyncTelemetrySample {
            rtt_ms: 30.0 + (i % 2) as f32 * 2.0, // avg = 31.0, jitter = 2.0
            drift_ms: if i % 2 == 0 { 5.0 } else { -7.0 },
            pll_rate: 1.0,
            dispersion_ms: 5.0,
        });
    }
    assert_eq!(history.len(), SYNC_HISTORY_LEN);

    let s = history.summary();
    assert_eq!(s.sample_count, SYNC_HISTORY_LEN);
    assert!((s.avg_rtt_ms - 31.0).abs() < 1e-3);
    assert!((s.p95_rtt_ms - 32.0).abs() < 1e-3);
    assert!((s.jitter_ms - 2.0).abs() < 1e-3);
    assert!((s.max_abs_drift_ms - 7.0).abs() < 1e-3);
    assert_eq!(s.stability_score_pct, 100);
}

#[test]
fn stability_score_reflects_deadband_vs_heavy_drift_and_jitter() {
    let mut clean = SyncTelemetryHistory::new();
    let mut degraded = SyncTelemetryHistory::new();

    for i in 0..30 {
        clean.push(SyncTelemetrySample {
            rtt_ms: 35.0 + (i % 3) as f32,
            drift_ms: ((i % 7) as f32 - 3.0) * 3.0, // within ±9 ms
            pll_rate: 1.0,
            dispersion_ms: 5.0,
        });
        degraded.push(SyncTelemetrySample {
            rtt_ms: if i % 2 == 0 { 40.0 } else { 240.0 }, // 200 ms jitter
            drift_ms: if i % 2 == 0 { 120.0 } else { -95.0 },
            pll_rate: 0.96,
            dispersion_ms: 60.0,
        });
    }

    let clean_s = clean.summary();
    let degraded_s = degraded.summary();
    assert_eq!(clean_s.stability_score_pct, 100);
    assert!(
        degraded_s.stability_score_pct < 50,
        "expected degraded score < 50, got {}",
        degraded_s.stability_score_pct
    );
    assert!(clean_s.stability_score_pct > degraded_s.stability_score_pct);
}

#[test]
fn nan_and_infinite_inputs_are_sanitized_and_clamped() {
    let mut history = SyncTelemetryHistory::new();
    history.push(SyncTelemetrySample {
        rtt_ms: f32::NAN,
        drift_ms: f32::NAN,
        pll_rate: f64::NAN,
        dispersion_ms: f32::NAN,
    });
    history.push(SyncTelemetrySample {
        rtt_ms: -25.0,
        drift_ms: -99_999.0,
        pll_rate: 0.1,
        dispersion_ms: -5.0,
    });
    history.push(SyncTelemetrySample {
        rtt_ms: f32::INFINITY,
        drift_ms: f32::INFINITY,
        pll_rate: 9.0,
        dispersion_ms: f32::INFINITY,
    });

    let s = history.summary();
    assert_eq!(s.sample_count, 3);
    assert!(s.avg_rtt_ms.is_finite() && s.avg_rtt_ms >= 0.0);
    assert!(s.p95_rtt_ms.is_finite() && s.p95_rtt_ms >= 0.0);
    assert!(s.jitter_ms.is_finite() && s.jitter_ms >= 0.0);
    assert!((s.max_abs_drift_ms - 5000.0).abs() < 1e-3);
    assert!((s.last_drift_ms - 5000.0).abs() < 1e-3);
    assert!((s.last_pll_rate - 2.0).abs() < 1e-6);

    let shapes = render_in_panel(&history, 220.0, "Relay SVREL1", "Hard Seek");
    assert_no_nan_shapes(&shapes, "nan_sanitized_render");
}

#[test]
fn headless_render_empty_partial_and_full_at_wide_and_narrow_widths() {
    // 1. Empty state
    let empty = SyncTelemetryHistory::new();
    for width in [200.0, 320.0] {
        let shapes = render_in_panel(&empty, width, "Direct P2P", "Deadband");
        assert_no_nan_shapes(&shapes, &format!("empty_{width}"));
        let texts = collect_rendered_texts(&shapes).join(" ");
        assert!(
            texts.contains("Waiting for NTP samples..."),
            "missing empty placeholder at width {width}: {texts}"
        );
    }

    // 2. Partial state (12 samples)
    let mut partial = SyncTelemetryHistory::new();
    for i in 0..12 {
        partial.push(SyncTelemetrySample {
            rtt_ms: 48.0 + (i as f32) * 2.5,
            drift_ms: (i as f32 - 6.0) * 4.0,
            pll_rate: 1.0025,
            dispersion_ms: 6.0,
        });
    }
    for width in [200.0, 320.0] {
        let shapes = render_in_panel(&partial, width, "IPv6", "Micro-Speed");
        assert_no_nan_shapes(&shapes, &format!("partial_{width}"));
        assert!(
            count_polylines(&shapes) >= 2,
            "expected drift and RTT polylines at width {width}"
        );
        let texts = collect_rendered_texts(&shapes).join(" ");
        assert!(texts.contains("Drift"), "missing Drift label: {texts}");
        assert!(texts.contains("RTT"), "missing RTT label: {texts}");
        assert!(texts.contains("1.0025×"), "missing PLL rate: {texts}");
    }

    // 3. Full wrapped state (90 samples)
    let mut full = SyncTelemetryHistory::new();
    for i in 0..90 {
        let wave = ((i as f32) * 0.35).sin();
        full.push(SyncTelemetrySample {
            rtt_ms: 65.0 + wave * 12.0,
            drift_ms: wave * 18.0,
            pll_rate: 0.9985,
            dispersion_ms: 5.5,
        });
    }
    for width in [200.0, 320.0] {
        let shapes = render_in_panel(&full, width, "Relay SVREL1", "Micro-Speed");
        assert_no_nan_shapes(&shapes, &format!("full_{width}"));
        assert!(
            count_polylines(&shapes) >= 2,
            "expected drift and RTT polylines at width {width}"
        );
        let texts = collect_rendered_texts(&shapes).join(" ");
        assert!(texts.contains("% Sync"), "missing stability pill: {texts}");
        assert!(texts.contains("Avg "), "missing Avg readout: {texts}");
        assert!(texts.contains("P95 "), "missing P95 readout: {texts}");
        assert!(texts.contains("Jitter "), "missing Jitter readout: {texts}");
    }
}
