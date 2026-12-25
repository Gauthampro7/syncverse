//! Comprehensive unit and headless `egui` rendering tests for the v1.4.0
//! Zero-Alloc "Stats for Nerds" Telemetry HUD (`Shift+I`).

#![deny(warnings)]

use egui::{Context, Pos2, RawInput, Rect, Vec2};
use syncverse_ui::stats_overlay::{FRAME_HISTORY_LEN, MAX_FRAME_TIME_MS};
use syncverse_ui::{
    AudioStatsInfo, StatsOverlay, StatsOverlaySnapshot, SyncStatsInfo, VideoStatsInfo,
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

fn has_polyline_shape(shapes: &[egui::epaint::ClippedShape]) -> bool {
    fn visit(shape: &egui::epaint::Shape) -> bool {
        match shape {
            egui::epaint::Shape::Path(p) => p.points.len() >= 2,
            egui::epaint::Shape::Vec(v) => v.iter().any(visit),
            _ => false,
        }
    }
    shapes.iter().any(|c| visit(&c.shape))
}

fn sample_party_snapshot() -> StatsOverlaySnapshot {
    StatsOverlaySnapshot {
        media_title: "Big.Buck.Bunny.2008.2160p.HDR10.AV1.Opus.mkv".to_string(),
        video: VideoStatsInfo {
            codec: "AV1".to_string(),
            width: 3840,
            height: 2160,
            pixel_format: "p010le".to_string(),
            hwdec_backend: "VAAPI".to_string(),
            hdr_transfer: "HDR10 (PQ)".to_string(),
            scaling_filter: "Lanczos3".to_string(),
            target_fps: 59.94,
            dropped_frames: 2,
            hw_transfer_avg_us: 145,
        },
        audio: AudioStatsInfo {
            codec: "Opus".to_string(),
            sample_rate: 48_000,
            channels: 2,
            output_mode: "Stereo".to_string(),
            momentary_lufs: -14.2,
            sample_peak_dbfs: -1.1,
            av_sync_offset_ms: 0.45,
        },
        sync: SyncStatsInfo {
            active: true,
            role: "Host".to_string(),
            peer_count: 4,
            rtt_ms: 42.3,
            dispersion_ms: 5.0,
            drift_ms: -2.4,
            pll_rate: 1.0012,
            transport_path: "Direct P2P".to_string(),
        },
    }
}

fn sample_solo_snapshot() -> StatsOverlaySnapshot {
    let mut snap = sample_party_snapshot();
    snap.sync = SyncStatsInfo {
        active: false,
        transport_path: "Solo".to_string(),
        ..Default::default()
    };
    snap
}

#[test]
fn test_default_state_and_visibility_toggles() {
    let mut overlay = StatsOverlay::new();
    assert!(!overlay.is_visible(), "StatsOverlay must default to hidden");
    assert_eq!(overlay.sample_count(), 0);
    assert_eq!(overlay.average_frame_time_ms(), 0.0);
    assert_eq!(overlay.p95_frame_time_ms(), 0.0);
    assert_eq!(overlay.measured_fps(), 0.0);
    assert_eq!(overlay.frame_jitter_ms(), 0.0);

    assert!(overlay.toggle());
    assert!(overlay.is_visible());
    assert!(!overlay.toggle());
    assert!(!overlay.is_visible());

    overlay.set_visible(true);
    assert!(overlay.is_visible());
    overlay.set_visible(false);
    assert!(!overlay.is_visible());
}

#[test]
fn test_ring_buffer_wraparound_over_200_frames() {
    let mut overlay = StatsOverlay::new();

    // Feed 150 slow frames (50.0 ms each), then 64 fast frames (10.0 ms each) => 214 total.
    for _ in 0..150 {
        overlay.record_frame_time_ms(50.0);
    }
    assert_eq!(overlay.sample_count(), FRAME_HISTORY_LEN);
    assert!((overlay.average_frame_time_ms() - 50.0).abs() < 1e-4);

    for _ in 0..FRAME_HISTORY_LEN {
        overlay.record_frame_time_ms(10.0);
    }
    assert_eq!(overlay.sample_count(), FRAME_HISTORY_LEN);
    assert!(
        (overlay.average_frame_time_ms() - 10.0).abs() < 1e-4,
        "Wraparound must completely evict older 50ms samples"
    );
    assert!((overlay.p95_frame_time_ms() - 10.0).abs() < 1e-4);
    assert!((overlay.measured_fps() - 100.0).abs() < 1e-2);
    assert!(overlay.frame_jitter_ms().abs() < 1e-4);
}

#[test]
fn test_exact_average_p95_fps_and_jitter_math() {
    // 1. Constant 60fps stream
    let mut overlay = StatsOverlay::new();
    let frame_60 = 1000.0_f32 / 60.0_f32;
    for _ in 0..64 {
        overlay.record_frame_time_ms(frame_60);
    }
    assert!((overlay.average_frame_time_ms() - frame_60).abs() < 1e-3);
    assert!((overlay.p95_frame_time_ms() - frame_60).abs() < 1e-3);
    assert!((overlay.measured_fps() - 60.0).abs() < 1e-2);
    assert!(overlay.frame_jitter_ms() < 1e-4);

    // 2. Alternating 10.0 and 20.0 ms => mean = 15.0, pop std-dev = 5.0, FPS = 66.6667
    overlay.reset_history();
    for i in 0..64 {
        overlay.record_frame_time_ms(if i % 2 == 0 { 10.0 } else { 20.0 });
    }
    assert!((overlay.average_frame_time_ms() - 15.0).abs() < 1e-4);
    assert!((overlay.frame_jitter_ms() - 5.0).abs() < 1e-4);
    assert!((overlay.p95_frame_time_ms() - 20.0).abs() < 1e-4);
    assert!((overlay.measured_fps() - (1000.0 / 15.0)).abs() < 1e-2);

    // 3. Exact p95 on 1.0..=64.0 ms => nearest-rank ceil(64 * 0.95) = 61 => 61.0 ms
    overlay.reset_history();
    for i in 1..=64 {
        overlay.record_frame_time_ms(i as f32);
    }
    assert!((overlay.average_frame_time_ms() - 32.5).abs() < 1e-4);
    assert!((overlay.p95_frame_time_ms() - 61.0).abs() < 1e-4);
}

#[test]
fn test_nan_inf_negative_clamping_and_reset_history() {
    let mut overlay = StatsOverlay::new();

    overlay.record_frame_time_ms(f32::NAN);
    overlay.record_frame_time_ms(f32::NEG_INFINITY);
    overlay.record_frame_time_ms(-42.5);
    overlay.record_frame_time_ms(0.0);

    assert_eq!(overlay.sample_count(), 4);
    assert_eq!(overlay.average_frame_time_ms(), 0.0);
    assert_eq!(overlay.p95_frame_time_ms(), 0.0);
    assert_eq!(overlay.measured_fps(), 0.0);
    assert_eq!(overlay.frame_jitter_ms(), 0.0);

    overlay.reset_history();
    assert_eq!(overlay.sample_count(), 0);

    overlay.record_frame_time_ms(f32::INFINITY);
    overlay.record_frame_time_ms(99_999.0);
    assert_eq!(overlay.sample_count(), 2);
    assert!((overlay.average_frame_time_ms() - MAX_FRAME_TIME_MS).abs() < 1e-4);
    assert!((overlay.p95_frame_time_ms() - MAX_FRAME_TIME_MS).abs() < 1e-4);
    assert!((overlay.measured_fps() - 1.0).abs() < 1e-4);
    assert!(overlay.frame_jitter_ms().is_finite());

    overlay.reset_history();
    assert_eq!(overlay.sample_count(), 0);
    assert_eq!(overlay.average_frame_time_ms(), 0.0);
    assert_eq!(overlay.p95_frame_time_ms(), 0.0);
    assert_eq!(overlay.measured_fps(), 0.0);
    assert_eq!(overlay.frame_jitter_ms(), 0.0);
}

#[test]
fn test_headless_render_hidden_zero_work_and_degenerate_viewport() {
    let mut overlay = StatsOverlay::new();
    for i in 0..32 {
        overlay.record_frame_time_ms(16.0 + (i % 4) as f32);
    }
    let snap = sample_party_snapshot();

    // Hidden: must emit zero shapes
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0));
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            overlay.render(ui.ctx(), screen, &snap);
        },
    );
    out.textures_delta.clear();
    assert!(
        out.shapes.is_empty(),
        "Hidden StatsOverlay must incur zero rendering work"
    );

    // Visible on 0x0 viewport: must return cleanly with zero shapes and zero panics
    overlay.set_visible(true);
    let zero_rect = Rect::from_min_size(Pos2::ZERO, Vec2::ZERO);
    let mut out_zero = ctx.run_ui(
        RawInput {
            screen_rect: Some(zero_rect),
            ..Default::default()
        },
        |ui| {
            overlay.render(ui.ctx(), zero_rect, &snap);
        },
    );
    out_zero.textures_delta.clear();
    assert!(
        out_zero.shapes.is_empty(),
        "0x0 degenerate viewport must emit zero shapes"
    );
}

#[test]
fn test_headless_render_1280x720_party_and_solo() {
    let mut overlay = StatsOverlay::new();
    overlay.set_visible(true);
    for i in 0..80 {
        overlay.record_frame_time_ms(16.2 + ((i % 7) as f32) * 0.4);
    }

    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0));

    // Active watch-party snapshot
    let party_snap = sample_party_snapshot();
    let ctx_party = Context::default();
    let mut party_shapes = Vec::new();
    for _ in 0..2 {
        let mut out = ctx_party.run_ui(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                overlay.render(ui.ctx(), screen, &party_snap);
            },
        );
        out.textures_delta.clear();
        assert_no_nan_shapes(&out.shapes, "1280x720 party");
        party_shapes = out.shapes;
    }

    assert!(!party_shapes.is_empty());
    assert!(
        has_polyline_shape(&party_shapes),
        "Visible HUD must draw sparkline polyline from ring buffer"
    );
    let party_text = collect_rendered_texts(&party_shapes).join("\n");
    assert!(party_text.contains("Syncverse Pipeline Stats (Shift+I to hide)"));
    assert!(party_text.contains("AV1"));
    assert!(party_text.contains("3840×2160"));
    assert!(party_text.contains("VAAPI"));
    assert!(party_text.contains("Opus"));
    assert!(party_text.contains("PARTY"));
    assert!(party_text.contains("Direct P2P"));
    assert!(party_text.contains("1.0012×"));

    // Solo snapshot (sync.active == false)
    let solo_snap = sample_solo_snapshot();
    let ctx_solo = Context::default();
    let mut solo_shapes = Vec::new();
    for _ in 0..2 {
        let mut out_solo = ctx_solo.run_ui(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                overlay.render(ui.ctx(), screen, &solo_snap);
            },
        );
        out_solo.textures_delta.clear();
        assert_no_nan_shapes(&out_solo.shapes, "1280x720 solo");
        solo_shapes = out_solo.shapes;
    }
    let solo_text = collect_rendered_texts(&solo_shapes).join("\n");
    assert!(solo_text.contains("VIDEO"));
    assert!(solo_text.contains("AUDIO"));
    assert!(
        !solo_text.contains("PARTY"),
        "Solo playback must omit the watch-party row"
    );
}

#[test]
fn test_headless_render_compact_480x360_clamped_and_nan_snapshot_safe() {
    let mut overlay = StatsOverlay::new();
    overlay.set_visible(true);
    for i in 0..64 {
        overlay.record_frame_time_ms(14.0 + (i % 10) as f32);
    }

    let mut snap = sample_party_snapshot();
    snap.media_title = "A_Very_Long_Media_Filename_That_Should_Be_Truncated_Cleanly_On_Small_Windows_2160p.mkv".to_string();
    snap.video.target_fps = f32::NAN;
    snap.audio.momentary_lufs = f32::NEG_INFINITY;
    snap.audio.sample_peak_dbfs = f32::NAN;
    snap.audio.av_sync_offset_ms = f32::INFINITY;
    snap.sync.rtt_ms = f32::NAN;
    snap.sync.dispersion_ms = -5.0;
    snap.sync.drift_ms = f32::NAN;
    snap.sync.pll_rate = f64::NAN;
    snap.sync.transport_path = "Relay (SVREL1)".to_string();

    let compact_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(480.0, 360.0));
    let ctx = Context::default();
    let mut last_shapes = Vec::new();
    for _ in 0..2 {
        let mut out = ctx.run_ui(
            RawInput {
                screen_rect: Some(compact_rect),
                ..Default::default()
            },
            |ui| {
                overlay.render(ui.ctx(), compact_rect, &snap);
            },
        );
        out.textures_delta.clear();
        assert_no_nan_shapes(&out.shapes, "480x360 compact");
        last_shapes = out.shapes;
    }

    assert!(!last_shapes.is_empty());
    let text = collect_rendered_texts(&last_shapes).join("\n");
    assert!(!text.contains("NaN"), "HUD must never render 'NaN': {text}");
    assert!(!text.contains("inf"), "HUD must never render 'inf': {text}");
    assert!(text.contains("Relay (SVREL1)"));

    for clipped in &last_shapes {
        assert!(
            clipped.clip_rect.min.x >= compact_rect.min.x - 1.0
                && clipped.clip_rect.min.y >= compact_rect.min.y - 1.0
                && clipped.clip_rect.max.x <= compact_rect.max.x + 1.0
                && clipped.clip_rect.max.y <= compact_rect.max.y + 1.0,
            "HUD clip_rect {:?} overflowed compact 480x360 viewport {:?}",
            clipped.clip_rect,
            compact_rect
        );
    }
}
