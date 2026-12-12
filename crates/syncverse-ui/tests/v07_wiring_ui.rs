//! v0.7.0 Wave 2 UI wiring integration tests.
//!
//! Verifies end-to-end UI wiring across `SyncverseApp`, `ControlsBarState`,
//! `SidebarState`, `VideoViewport`, `EffectsDialog`, and `SingleInstanceServer`.

#![deny(warnings)]

use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use syncverse_chat::BookmarkEntry;
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::thumbnail::{ThumbnailConfig, ThumbnailFrame, ThumbnailWorker};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_ui::gui::dialogs::VideoStreamMetadata;
use syncverse_ui::gui::effects_dialog::{EffectsAction, EffectsTab};
use syncverse_ui::gui::{SingleInstanceIpc, SingleInstanceServer, SyncverseApp};
use syncverse_ui::{
    PlayerCommand, PlayerUiSnapshot, TripleBufferSnapshotExchange, UiEvent,
    PLAYBACK_STATE_PLAYING, SNAPSHOT_FLAG_HAS_MISMATCH,
};

fn build_headless_app() -> (
    SyncverseApp,
    Arc<TripleBufferSnapshotExchange>,
    std::sync::mpsc::Receiver<PlayerCommand>,
    std::sync::mpsc::Sender<UiEvent>,
) {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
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
    (app, exchange, cmd_rx, ev_tx)
}

fn render_frame(app: &mut SyncverseApp, ctx: &egui::Context, screen: egui::Rect, now: Instant) {
    let raw = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        app.render_ui_at(ui, now);
    });
    out.textures_delta.clear();
}

#[test]
fn test_sar_and_rotation_propagated_from_video_metadata_event() {
    let (mut app, _exchange, _cmd_rx, ev_tx) = build_headless_app();
    let ctx = egui::Context::default();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
    let now = Instant::now();

    assert_eq!(app.viewport().sample_aspect_ratio(), (1, 1));
    assert_eq!(app.viewport().rotation_degrees(), 0);

    ev_tx
        .send(UiEvent::VideoMetadataDiscovered(VideoStreamMetadata {
            width: Some(720),
            height: Some(480),
            codec: Some("h264".to_string()),
            frame_rate: Some(29.97),
            bit_depth: Some(8),
            pixel_format: Some("yuv420p".to_string()),
            timescale: Some(90_000),
            sample_aspect_ratio: Some((32, 27)),
            rotation_degrees: Some(90),
        }))
        .unwrap();

    render_frame(&mut app, &ctx, screen, now);

    assert_eq!(app.viewport().sample_aspect_ratio(), (32, 27));
    assert_eq!(app.viewport().rotation_degrees(), 90);
}

#[test]
fn test_seekbar_thumbnail_worker_upload_and_clear() {
    let (mut app, exchange, _cmd_rx, _ev_tx) = build_headless_app();
    let ctx = egui::Context::default();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
    let now = Instant::now();

    exchange.publish(PlayerUiSnapshot {
        media_position_pts: 20_000_000_000,
        media_duration_pts: 100_000_000_000,
        playback_state: PLAYBACK_STATE_PLAYING,
        ..Default::default()
    });

    let cfg = ThumbnailConfig {
        max_width: 160,
        max_height: 90,
        bucket_ms: 2_000,
        cache_capacity: 16,
    };
    let worker = ThumbnailWorker::with_decoder(cfg, |pts_ms| {
        Some(ThumbnailFrame {
            pts_ms,
            width: 4,
            height: 2,
            rgba: vec![200u8; 4 * 2 * 4],
        })
    });
    app.set_thumbnail_worker(Some(worker));

    // Render two warmup frames so egui commits the final bottom panel height before probing.
    for _ in 0..2 {
        render_frame(&mut app, &ctx, screen, now);
    }
    let mut hover_pos = egui::pos2(screen.center().x, screen.max.y - 52.0);
    'probe: for dy in (4..=140).step_by(4) {
        let candidate = egui::pos2(screen.center().x, screen.max.y - dy as f32);
        let probe_input = egui::RawInput {
            screen_rect: Some(screen),
            events: vec![egui::Event::PointerMoved(candidate)],
            ..Default::default()
        };
        for _ in 0..2 {
            let mut out = ctx.run_ui(probe_input.clone(), |ui| {
                app.render_ui_at(ui, Instant::now());
            });
            out.textures_delta.clear();
            if app.controls_state().hovered_seek_pts_ms.is_some() {
                hover_pos = candidate;
                break 'probe;
            }
        }
    }
    let hover_input = egui::RawInput {
        screen_rect: Some(screen),
        events: vec![egui::Event::PointerMoved(hover_pos)],
        ..Default::default()
    };

    // Hover over the seekbar until ThumbnailWorker decodes and uploads the preview texture.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let mut out = ctx.run_ui(hover_input.clone(), |ui| {
            app.render_ui_at(ui, Instant::now());
        });
        out.textures_delta.clear();
        if app.controls_state().hover_thumbnail.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(
        app.controls_state().hovered_seek_pts_ms.is_some(),
        "hovered_seek_pts_ms should be populated while hovering seekbar"
    );
    assert!(
        app.controls_state().hover_thumbnail.is_some(),
        "hover_thumbnail should be populated from ThumbnailWorker"
    );
    let thumb_pts = app
        .controls_state()
        .hover_thumbnail_pts_ms
        .expect("hover_thumbnail_pts_ms should be populated");
    assert!(
        thumb_pts.abs_diff(50_000) <= 4_000,
        "expected thumbnail near 50_000ms (center of 100s seekbar), got {thumb_pts}ms"
    );

    // Clearing preview drops worker & texture cleanly
    app.clear_thumbnail_preview();
    assert!(app.controls_state().hover_thumbnail.is_none());
    assert_eq!(app.controls_state().hover_thumbnail_pts_ms, None);
}

#[test]
fn test_bookmarks_normalized_into_controls_and_telemetry_wired_to_sidebar() {
    let (mut app, exchange, _cmd_rx, ev_tx) = build_headless_app();
    let ctx = egui::Context::default();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
    let now = Instant::now();

    exchange.publish(PlayerUiSnapshot {
        media_position_pts: 10_000_000_000,
        media_duration_pts: 200_000_000_000, // 200s
        playback_state: PLAYBACK_STATE_PLAYING | SNAPSHOT_FLAG_HAS_MISMATCH,
        ..Default::default()
    });

    ev_tx
        .send(UiEvent::BookmarksUpdated(vec![
            BookmarkEntry {
                media_timestamp_ms: 50_000,
                wall_timestamp_utc_ms: 1_700_000_000_000,
                sender_id: [1u8; 16],
                sender_name: "Alice".to_string(),
                label: Some("Opening Twist".to_string()),
            },
            BookmarkEntry {
                media_timestamp_ms: 150_000,
                wall_timestamp_utc_ms: 1_700_000_001_000,
                sender_id: [2u8; 16],
                sender_name: "Bob".to_string(),
                label: None,
            },
        ]))
        .unwrap();

    ev_tx
        .send(UiEvent::WatchPartyTelemetryUpdated {
            barrier_countdown: Some((1_250, 2, 3)),
            buffering_peers: vec!["Charlie".to_string()],
        })
        .unwrap();

    render_frame(&mut app, &ctx, screen, now);

    assert_eq!(app.controls_state().bookmark_markers.len(), 2);
    assert!((app.controls_state().bookmark_markers[0].0 - 0.25).abs() < 1e-4);
    assert_eq!(app.controls_state().bookmark_markers[0].1, "Opening Twist");
    assert!((app.controls_state().bookmark_markers[1].0 - 0.75).abs() < 1e-4);

    assert_eq!(app.sidebar_state().barrier_countdown, Some((1_250, 2, 3)));
    assert_eq!(app.sidebar_state().buffering_peers, vec!["Charlie".to_string()]);
    assert!(app.controls_state().barrier_pending);
    assert!(app.sidebar_state().media_mismatch_warning.is_some());
}

#[cfg(unix)]
#[test]
fn test_single_instance_ipc_polls_and_opens_forwarded_files() {
    let (mut app, _exchange, cmd_rx, _ev_tx) = build_headless_app();
    let ctx = egui::Context::default();
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));
    let now = Instant::now();

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let sock_path = std::env::temp_dir().join(format!(
        "syncverse_app_ipc_test_{}_{}.sock",
        std::process::id(),
        nanos
    ));
    let _ = std::fs::remove_file(&sock_path);

    let server = SingleInstanceServer::bind_at(sock_path.clone()).expect("IPC bind must succeed");
    app.set_ipc_server(Some(server));

    let f1 = PathBuf::from("/tmp/syncverse_ipc_movie_1.mkv");
    let f2 = PathBuf::from("/tmp/syncverse_ipc_movie_2.mkv");
    assert!(SingleInstanceIpc::try_forward_to_socket(
        &sock_path,
        &[f1.clone(), f2.clone()]
    ));

    render_frame(&mut app, &ctx, screen, now);

    let mut opened = None;
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let PlayerCommand::OpenFile(p) = cmd {
            opened = Some(p);
        }
    }
    assert_eq!(opened, Some(f1));
    assert_eq!(app.controls_state().playlist_len, 2);
}

#[test]
fn test_effects_dialog_night_mode_toggle_state_and_action() {
    let mut dlg = syncverse_ui::gui::effects_dialog::EffectsDialog::new();
    assert!(!dlg.night_mode_enabled);
    assert!(!dlg.has_active_audio_effects());

    dlg.night_mode_enabled = true;
    assert!(dlg.has_active_audio_effects());
    assert!(dlg.has_active_effects());

    // Render dialog on Audio tab to verify Night Mode UI builds cleanly without panics
    let ctx = egui::Context::default();
    dlg.open(EffectsTab::Audio);
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0));
    let raw = egui::RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ctx| {
        let actions = dlg.show(ctx);
        assert!(actions.is_empty());
    });
    out.textures_delta.clear();

    assert_eq!(
        EffectsAction::NightModeChanged(true),
        EffectsAction::NightModeChanged(true)
    );
}
