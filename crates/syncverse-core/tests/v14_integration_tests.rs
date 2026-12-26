//! Deterministic v1.4.0 Wave 2 cross-crate integration tests.
//!
//! Strictly adheres to `AGENTS.md` §4.7 (2-vCPU CI anti-flake invariants):
//! - Explicit anchored `Instant` timestamps for deterministic UI/HUD frame deltas.
//! - Zero D-Bus / COM / Win32 hotkey / hardware audio / network side effects.
//! - Portable binary discovery via `env!("CARGO_BIN_EXE_syncverse")`.

use std::process::Command;
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::{
    probe_hwdec_capabilities, HwBackendStatus, HwTransferStats, HwdecDiagnostics,
    UniversalVideoDecoder, VideoFrameRGBA,
};
use syncverse_ui::egui::{
    self, epaint::ClippedShape, vec2, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect,
    Shape,
};
use syncverse_ui::gui::effects_dialog::{EffectsAction, EffectsDialog, EffectsTab};
use syncverse_ui::{
    PlayerCommand, PlayerUiSnapshot, SyncverseApp, TripleBufferSnapshotExchange, UiEvent,
    VideoScalingFilter, WindowsMediaController, WindowsMediaMetadata, PLAYBACK_STATE_PLAYING,
};

fn collect_texts_from_shape(shape: &Shape, out: &mut Vec<(String, Rect)>) {
    match shape {
        Shape::Text(t) => {
            let text = t.galley.text().to_string();
            let rect = Rect::from_min_size(t.pos, t.galley.size());
            out.push((text, rect));
        }
        Shape::Vec(children) => {
            for child in children {
                collect_texts_from_shape(child, out);
            }
        }
        _ => {}
    }
}

fn collect_rendered_texts(shapes: &[ClippedShape]) -> Vec<(String, Rect)> {
    let mut out = Vec::new();
    for clipped in shapes {
        collect_texts_from_shape(&clipped.shape, &mut out);
    }
    out
}

fn key_press_event(key: Key, modifiers: Modifiers) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

fn make_headless_app() -> (
    SyncverseApp,
    Arc<TripleBufferSnapshotExchange>,
    std::sync::mpsc::Sender<UiEvent>,
    std::sync::mpsc::Receiver<PlayerCommand>,
) {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 32>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (ev_tx, ev_rx) = channel::<UiEvent>();
    let app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        video_ring,
        clock,
        cmd_tx,
        ev_rx,
    );
    (app, exchange, ev_tx, cmd_rx)
}

#[test]
fn test_shift_i_toggles_stats_overlay_and_renders_cleanly_at_1280x720_and_480x360() {
    let (mut app, _exchange, ev_tx, _cmd_rx) = make_headless_app();
    let ctx = egui::Context::default();
    let mut now = Instant::now();
    let screen_hd = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
    let screen_compact = Rect::from_min_size(Pos2::ZERO, vec2(480.0, 360.0));

    assert!(
        !app.stats_overlay().is_visible(),
        "StatsOverlay must start hidden"
    );

    // Frame 1: hidden — zero Pipeline Stats HUD rendered, frame delta recorded.
    let mut out_hidden = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen_hd),
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_hidden.textures_delta.clear();
    assert!(!app.stats_overlay().is_visible());
    assert_eq!(app.stats_overlay().sample_count(), 1);
    let hidden_texts = collect_rendered_texts(&out_hidden.shapes);
    assert!(
        !hidden_texts
            .iter()
            .any(|(t, _)| t.contains("Syncverse Pipeline Stats")),
        "Hidden StatsOverlay must render zero HUD content"
    );

    // Deliver live HW decode & audio telemetry events before toggling HUD on.
    ev_tx
        .send(UiEvent::VideoTelemetryUpdated {
            hwdec_backend: "VA-API".to_string(),
            hw_transfer_avg_us: 420,
        })
        .expect("send VideoTelemetryUpdated");
    ev_tx
        .send(UiEvent::AudioTelemetryUpdated {
            momentary_lufs: -14.2,
            sample_peak_dbfs: -1.5,
            sample_rate: 48_000,
            channels: 2,
            agc_gain_db: 0.0,
        })
        .expect("send AudioTelemetryUpdated");

    // Frame 2: Shift+I toggles StatsOverlay visible at 1280x720 (egui Area sizes on first visible frame).
    now += Duration::from_millis(16);
    let mut out_toggle = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen_hd),
            events: vec![
                Event::ModifiersChanged(Modifiers::SHIFT),
                key_press_event(Key::I, Modifiers::SHIFT),
            ],
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_toggle.textures_delta.clear();
    assert!(
        app.stats_overlay().is_visible(),
        "Shift+I must toggle StatsOverlay on"
    );
    assert_eq!(app.stats_overlay().sample_count(), 2);

    // Frame 2b: Steady-state paint pass for the newly shown egui::Area at 1280x720.
    now += Duration::from_millis(16);
    let mut out_hd = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen_hd),
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_hd.textures_delta.clear();
    assert_eq!(app.stats_overlay().sample_count(), 3);

    let hd_texts = collect_rendered_texts(&out_hd.shapes);
    assert!(
        hd_texts
            .iter()
            .any(|(t, _)| t.contains("Syncverse Pipeline Stats")),
        "StatsOverlay header must render at 1280x720"
    );
    assert!(
        hd_texts.iter().any(|(t, _)| t.contains("VA-API")),
        "StatsOverlay must display propagated HWDec backend"
    );
    assert!(
        hd_texts.iter().any(|(t, _)| t.contains("420 µs")),
        "StatsOverlay must display propagated HW transfer latency"
    );

    // Frame 3: Compact 480x360 viewport renders cleanly without overflow or panic.
    now += Duration::from_millis(17);
    let mut out_compact = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen_compact),
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_compact.textures_delta.clear();
    assert!(app.stats_overlay().is_visible());
    let compact_texts = collect_rendered_texts(&out_compact.shapes);
    assert!(
        compact_texts
            .iter()
            .any(|(t, _)| t.contains("Syncverse Pipeline Stats")),
        "StatsOverlay must render cleanly at 480x360"
    );
    for clipped in &out_compact.shapes {
        assert!(
            clipped.clip_rect.min.x.is_finite()
                && clipped.clip_rect.min.y.is_finite()
                && clipped.clip_rect.max.x.is_finite()
                && clipped.clip_rect.max.y.is_finite(),
            "All painted clip rects at 480x360 must stay finite"
        );
    }

    // Frame 4: While a modal dialog is open, Shift+I is suppressed (does not toggle HUD off).
    app.effects_dialog_mut().open(EffectsTab::Video);
    now += Duration::from_millis(16);
    let mut out_modal = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen_hd),
            events: vec![
                Event::ModifiersChanged(Modifiers::SHIFT),
                key_press_event(Key::I, Modifiers::SHIFT),
            ],
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_modal.textures_delta.clear();
    assert!(
        app.stats_overlay().is_visible(),
        "Shift+I must be suppressed while a modal dialog is open"
    );
    app.effects_dialog_mut().close();

    // Frame 5: Shift+I toggles StatsOverlay back off cleanly.
    now += Duration::from_millis(16);
    let mut out_off = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen_hd),
            events: vec![
                Event::ModifiersChanged(Modifiers::SHIFT),
                key_press_event(Key::I, Modifiers::SHIFT),
            ],
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_off.textures_delta.clear();
    assert!(
        !app.stats_overlay().is_visible(),
        "Second Shift+I must toggle StatsOverlay off"
    );
    let off_texts = collect_rendered_texts(&out_off.shapes);
    assert!(
        !off_texts
            .iter()
            .any(|(t, _)| t.contains("Syncverse Pipeline Stats")),
        "StatsOverlay must disappear once toggled off"
    );
}

#[test]
fn test_effects_dialog_video_tab_selects_bicubic_catmull_rom_and_emits_action() {
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
    let mut dialog = EffectsDialog::new();
    dialog.open(EffectsTab::Video);
    let mut now = Instant::now();

    assert_eq!(
        dialog.video_adjustments.scaling_filter,
        VideoScalingFilter::Bilinear
    );

    // Frame 1-2: Render Video tab (two frames so egui::Window completes sizing pass) and locate ComboBox.
    let mut texts1 = Vec::new();
    for _ in 0..2 {
        let mut out1 = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = dialog.show(ui.ctx());
            },
        );
        out1.textures_delta.clear();
        texts1 = collect_rendered_texts(&out1.shapes);
    }
    let combo_rect = texts1
        .iter()
        .find(|(t, _)| t == VideoScalingFilter::Bilinear.label())
        .map(|(_, r)| *r)
        .expect("Video tab must display Upscaling Filter ComboBox with Bilinear selected");

    // Frame 2: Click the ComboBox to open the dropdown list.
    now += Duration::from_millis(16);
    let click_combo = combo_rect.center();
    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::PointerMoved(click_combo),
                Event::PointerButton {
                    pos: click_combo,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: click_combo,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            let _ = dialog.show(ui.ctx());
        },
    );
    out2.textures_delta.clear();

    // Frame 3: Popup is rendered (two frames for popup Area sizing pass); find "Catmull-Rom Bicubic (Sharp)".
    let mut texts3 = Vec::new();
    for _ in 0..2 {
        now += Duration::from_millis(16);
        let mut out3 = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let _ = dialog.show(ui.ctx());
            },
        );
        out3.textures_delta.clear();
        texts3 = collect_rendered_texts(&out3.shapes);
    }
    let bicubic_rect = texts3
        .iter()
        .find(|(t, _)| t == VideoScalingFilter::BicubicCatmullRom.label())
        .map(|(_, r)| *r)
        .expect("ComboBox dropdown must list Catmull-Rom Bicubic (Sharp)");

    // Frame 4: Click "Catmull-Rom Bicubic (Sharp)" and capture emitted EffectsAction.
    now += Duration::from_millis(16);
    let click_bicubic = bicubic_rect.center();
    let mut emitted_actions = Vec::new();
    let mut out4 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::PointerMoved(click_bicubic),
                Event::PointerButton {
                    pos: click_bicubic,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: click_bicubic,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            emitted_actions = dialog.show(ui.ctx());
        },
    );
    out4.textures_delta.clear();

    let selected_adj = emitted_actions
        .iter()
        .find_map(|a| match a {
            EffectsAction::VideoAdjustmentsChanged(adj) => Some(*adj),
            _ => None,
        })
        .expect("Selecting BicubicCatmullRom must emit EffectsAction::VideoAdjustmentsChanged");
    assert_eq!(
        selected_adj.scaling_filter,
        VideoScalingFilter::BicubicCatmullRom
    );
    assert!(
        selected_adj.enabled,
        "Selecting non-default scaling filter must auto-enable video adjustments"
    );

    // Verify selected filter flows cleanly into SyncverseApp StatsOverlay HUD (two frames for Area sizing).
    let (mut app, _exchange, _ev_tx, _cmd_rx) = make_headless_app();
    app.viewport_mut().set_video_adjustments(&ctx, selected_adj);
    app.stats_overlay_mut().set_visible(true);
    let mut hud_texts = Vec::new();
    for _ in 0..2 {
        now += Duration::from_millis(16);
        let mut out_hud = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.render_ui_at(ui, now),
        );
        out_hud.textures_delta.clear();
        hud_texts = collect_rendered_texts(&out_hud.shapes);
    }
    assert!(
        hud_texts
            .iter()
            .any(|(t, _)| t.contains(VideoScalingFilter::BicubicCatmullRom.label())),
        "StatsOverlay HUD must reflect active Catmull-Rom Bicubic upscaling filter"
    );

    // Frame 5: Click "↺ Reset to Defaults" and verify scaling_filter resets to Bilinear.
    now += Duration::from_millis(16);
    let mut out5 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            let _ = dialog.show(ui.ctx());
        },
    );
    out5.textures_delta.clear();
    let texts5 = collect_rendered_texts(&out5.shapes);
    let reset_rect = texts5
        .iter()
        .find(|(t, _)| t.contains("Reset to Defaults"))
        .map(|(_, r)| *r)
        .expect("Video tab must display Reset to Defaults button");

    now += Duration::from_millis(16);
    let click_reset = reset_rect.center();
    let mut reset_actions = Vec::new();
    let mut out6 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::PointerMoved(click_reset),
                Event::PointerButton {
                    pos: click_reset,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: click_reset,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            reset_actions = dialog.show(ui.ctx());
        },
    );
    out6.textures_delta.clear();

    let reset_adj = reset_actions
        .iter()
        .find_map(|a| match a {
            EffectsAction::VideoAdjustmentsChanged(adj) => Some(*adj),
            _ => None,
        })
        .expect("Reset to Defaults must emit EffectsAction::VideoAdjustmentsChanged");
    assert_eq!(reset_adj.scaling_filter, VideoScalingFilter::Bilinear);
    assert_eq!(
        dialog.video_adjustments.scaling_filter,
        VideoScalingFilter::Bilinear
    );
}

#[test]
fn test_windows_media_controller_noop_integrates_safely_in_headless_app() {
    // Direct noop controller state-diffing check.
    let mut direct = WindowsMediaController::noop();
    let meta = WindowsMediaMetadata {
        title: "sample.mkv".to_string(),
        artist: String::new(),
        is_playing: true,
        duration_ms: 90_000,
        position_ms: 15_000,
    };
    direct.update_metadata(meta.clone());
    assert_eq!(direct.last_metadata(), &meta);

    // Headless SyncverseApp integration check.
    let (mut app, exchange, _ev_tx, _cmd_rx) = make_headless_app();
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
    let mut now = Instant::now();

    exchange.publish(PlayerUiSnapshot {
        monotonic_timestamp: 1,
        media_position_pts: 12_000 * 1_000_000,
        media_duration_pts: 60_000 * 1_000_000,
        playback_state: PLAYBACK_STATE_PLAYING,
        network_rtt_nanos: 0,
        clock_offset_nanos: 0,
        phase_error_nanos: 0,
        pll_speed_ratio_q16: 65536,
        peer_count: 1,
        peers_ready: 1,
        room_sequence: 1,
    });

    let mut out1 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out1.textures_delta.clear();

    let recorded = app.windows_media_controller().last_metadata().clone();
    assert!(recorded.is_playing);
    assert_eq!(recorded.position_ms, 12_000);
    assert_eq!(recorded.duration_ms, 60_000);
    assert_eq!(recorded.title, "Syncverse");

    // Second frame with identical snapshot remains stable and zero-churn.
    now += Duration::from_millis(16);
    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out2.textures_delta.clear();
    assert_eq!(app.windows_media_controller().last_metadata(), &recorded);
}

#[test]
fn test_cli_diagnose_exits_zero_and_outputs_hwdec_capabilities() {
    let bin = env!("CARGO_BIN_EXE_syncverse");

    let output = Command::new(bin)
        .arg("--diagnose")
        .output()
        .expect("failed to execute syncverse --diagnose");
    assert!(
        output.status.success(),
        "syncverse --diagnose exited with {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("## Hardware Decode Backends"),
        "missing Markdown HW decode heading:\n{stdout}"
    );
    assert!(
        stdout.contains("Hardware Decode Diagnostics"),
        "missing HwdecDiagnostics::format_report() header:\n{stdout}"
    );
    assert!(
        stdout.contains("Platform:") && stdout.contains("Recommended Backend:"),
        "missing platform / recommended backend fields:\n{stdout}"
    );
    assert!(
        stdout.contains("Backends:") && stdout.contains("software"),
        "missing backend inventory / software fallback:\n{stdout}"
    );
}

#[test]
fn test_codecs_hwdec_reexports_and_decoder_transfer_stats_accessor() {
    let diag: HwdecDiagnostics = probe_hwdec_capabilities();
    assert!(
        diag.backends
            .iter()
            .any(|b: &HwBackendStatus| b.available && !b.backend.is_hardware()),
        "Software backend must always be available in HwdecDiagnostics"
    );
    let report = diag.format_report();
    assert!(report.contains("Hardware Decode Diagnostics"));
    assert!(report.contains("software"));

    let mut stats = HwTransferStats::new();
    stats.record_download(250, 1920 * 1080 * 3 / 2);
    assert_eq!(stats.average_transfer_us(), 250);

    let decoder = UniversalVideoDecoder::from_codec_name("h264", Some(320), Some(240), None)
        .expect("construct software H.264 decoder");
    assert_eq!(decoder.hw_transfer_stats().frames_transferred, 0);
    assert_eq!(decoder.hw_transfer_stats().average_transfer_us(), 0);
}
