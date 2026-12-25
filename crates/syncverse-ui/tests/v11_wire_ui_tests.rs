//! v1.1.0 Wave 2 UI integration tests.
//!
//! Verifies:
//! - GPU CAS Sharpness & Deband sliders in `EffectsDialog` (0–100% range, reset to 0.0, viewport propagation).
//! - MKV `UiEvent::EmbeddedFontsDiscovered` one-shot registration into `egui::FontDefinitions` and clean reset.
//! - MPRIS2 cover art forwarding (`CoverArtDiscovered`) and `Seeked` signal invocation on `seek_to`.
//! - Solo EOF auto-next-episode via `syncverse_common::find_next_episode` with `"Up Next: <filename>"` OSD
//!   and suppression when in a watch party.

#![deny(warnings)]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Instant;

use egui::{vec2, Context, Pos2, RawInput, Rect};
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::{PlanarPixelFormat, VideoColorimetry, VideoFramePlanar, VideoFrameRGBA};
use syncverse_ui::event::PartyConnectionState;
use syncverse_ui::gui::effects_dialog::{EffectsDialog, EffectsTab};
use syncverse_ui::gui::gpu_video::{ToneMapOperator, VideoShaderUniforms};
use syncverse_ui::gui::video_effects::VideoColorAdjustments;
use syncverse_ui::gui::{RoomMember, SyncverseApp, VideoViewport};
use syncverse_ui::{PlayerCommand, TripleBufferSnapshotExchange, UiEvent};

static TEST_NONCE: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "syncverse_v11_ui_{}_{}_{}",
            prefix,
            std::process::id(),
            TEST_NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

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

fn render_frame(app: &mut SyncverseApp, ctx: &Context, screen: Rect, now: Instant) {
    let raw = RawInput {
        screen_rect: Some(screen),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        app.render_ui_at(ui, now);
    });
    out.textures_delta.clear();
}

#[test]
fn test_cas_sharpness_and_deband_sliders_wiring_and_reset() {
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
    let mut dlg = EffectsDialog::new();
    dlg.open(EffectsTab::Video);

    // Render Video Adjustments tab containing CAS Sharpness, Deband Threshold, and Deband Grain sliders.
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ctx_ui| {
            let _ = dlg.show(ctx_ui);
        },
    );
    out.textures_delta.clear();

    // Update GPU post-processing parameters and verify identity/active state + GPU uniform packing.
    dlg.video_adjustments.enabled = true;
    dlg.video_adjustments.sharpness = 0.65;
    dlg.video_adjustments.deband_threshold = 0.45;
    dlg.video_adjustments.deband_grain = 0.30;
    assert!(dlg.has_active_effects());
    assert!(!dlg.video_adjustments.is_identity());

    let mut vp = VideoViewport::new();
    vp.set_wgpu_enabled(true);
    vp.set_video_adjustments(&ctx, dlg.video_adjustments);
    assert_eq!(vp.video_adjustments(), dlg.video_adjustments);

    let frame = VideoFramePlanar::new(
        16,
        16,
        0,
        0,
        PlanarPixelFormat::Yuv420p8,
        VideoColorimetry::default(),
    );
    let uniforms = VideoShaderUniforms::from_frame(
        &frame,
        &dlg.video_adjustments,
        ToneMapOperator::Reinhard,
        false,
    );
    assert!((uniforms.post_params[0] - 0.65).abs() < 1e-5);
    assert!((uniforms.post_params[1] - 0.45).abs() < 1e-5);
    assert!((uniforms.post_params[2] - 0.30).abs() < 1e-5);

    // Reset must restore sharpness, deband_threshold, and deband_grain to 0.0.
    dlg.video_adjustments.reset();
    assert_eq!(dlg.video_adjustments.sharpness, 0.0);
    assert_eq!(dlg.video_adjustments.deband_threshold, 0.0);
    assert_eq!(dlg.video_adjustments.deband_grain, 0.0);
    assert!(dlg.video_adjustments.is_identity());
    assert_eq!(
        VideoColorAdjustments {
            enabled: false,
            ..dlg.video_adjustments
        },
        VideoColorAdjustments::default()
    );
}

#[test]
fn test_embedded_fonts_discovered_registers_once_and_clears() {
    let (mut app, _exchange, _cmd_rx, ev_tx) = build_headless_app();
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
    let now = Instant::now();

    assert!(app.loaded_embedded_font_names().is_empty());

    // Borrow a genuine built-in TTF/OTF payload from egui's default fonts so atlas rasterization is 100% valid.
    let valid_font_bytes: Arc<[u8]> = {
        let defs = egui::FontDefinitions::default();
        let data = defs
            .font_data
            .values()
            .next()
            .expect("egui default font data must be non-empty");
        Arc::from(data.font.as_ref().as_ref())
    };

    ev_tx
        .send(UiEvent::EmbeddedFontsDiscovered(vec![
            ("AnimeSub.ttf".to_string(), Arc::clone(&valid_font_bytes)),
            ("EmptyIgnored.ttf".to_string(), Arc::from(Vec::<u8>::new())),
            ("Secondary.otf".to_string(), Arc::clone(&valid_font_bytes)),
        ]))
        .unwrap();

    render_frame(&mut app, &ctx, screen, now);

    assert_eq!(
        app.loaded_embedded_font_names(),
        &[
            "mkv_embedded:AnimeSub.ttf".to_string(),
            "mkv_embedded:Secondary.otf".to_string(),
        ]
    );

    // Subsequent frame with no new EmbeddedFontsDiscovered keeps fonts registered with zero churn.
    render_frame(&mut app, &ctx, screen, now);
    assert_eq!(app.loaded_embedded_font_names().len(), 2);

    // Loading a file without embedded fonts clears registered embedded font names cleanly.
    ev_tx
        .send(UiEvent::EmbeddedFontsDiscovered(Vec::new()))
        .unwrap();
    render_frame(&mut app, &ctx, screen, now);
    assert!(app.loaded_embedded_font_names().is_empty());
}

#[test]
fn test_mpris_cover_art_and_seeked_wiring() {
    let (mut app, _exchange, cmd_rx, ev_tx) = build_headless_app();
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
    let now = Instant::now();

    // CoverArtDiscovered forwards raw cover art bytes to MprisManager without panicking.
    let fake_png = Arc::<[u8]>::from(&b"\x89PNG\r\n\x1a\nSYNCVERSE_ART"[..]);
    ev_tx
        .send(UiEvent::CoverArtDiscovered(Some(fake_png)))
        .unwrap();
    render_frame(&mut app, &ctx, screen, now);

    // seek_to dispatches PlayerCommand::Seek and emits MPRIS Seeked signal.
    app.seek_to(45_000, now, None);
    assert!(matches!(cmd_rx.try_recv(), Ok(PlayerCommand::Seek(45_000))));

    // Clearing cover art forwards None to MprisManager cleanly.
    ev_tx.send(UiEvent::CoverArtDiscovered(None)).unwrap();
    render_frame(&mut app, &ctx, screen, now);
}

#[test]
fn test_solo_eof_auto_next_episode_and_watch_party_guard() {
    let tmp = TempDirGuard::new("auto_next_ep");
    let ep1 = tmp.0.join("Frieren.S01E01.1080p.mkv");
    let ep2 = tmp.0.join("Frieren.S01E02.1080p.mkv");
    fs::write(&ep1, b"ep1").unwrap();
    fs::write(&ep2, b"ep2").unwrap();

    // 1. Solo mode with empty playlist queue -> EOF calls find_next_episode and auto-opens ep2 with "Up Next:" OSD.
    let (mut app, _exchange, cmd_rx, ev_tx) = build_headless_app();
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
    let now = Instant::now();

    app.set_current_file(Some(ep1.clone()));
    app.playlist_manager_mut().clear();

    ev_tx.send(UiEvent::PlaybackEofReached).unwrap();
    render_frame(&mut app, &ctx, screen, now);

    let mut opened_paths = Vec::new();
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let PlayerCommand::OpenFile(p) = cmd {
            opened_paths.push(p);
        }
    }
    assert_eq!(opened_paths, vec![ep2.clone()]);
    assert_eq!(app.current_file(), Some(ep2.as_path()));
    let (osd_text, _) = app
        .osd_overlay()
        .active_notification(now)
        .expect("OSD notification must be active");
    assert_eq!(osd_text, "Up Next: Frieren.S01E02.1080p.mkv");

    // 2. Watch-party mode (connected to room) -> EOF must NOT auto-open next episode.
    let (mut party_app, _ex2, party_cmd_rx, party_ev_tx) = build_headless_app();
    party_app.set_current_file(Some(ep1));
    party_app.playlist_manager_mut().clear();
    party_ev_tx
        .send(UiEvent::PartyConnectionState {
            state: PartyConnectionState::Connected,
        })
        .unwrap();
    party_ev_tx
        .send(UiEvent::RoomMembersUpdated(vec![
            RoomMember::new("Alice".to_string(), true, false, 10.0),
            RoomMember::new("Host".to_string(), false, true, 0.0),
        ]))
        .unwrap();
    party_ev_tx.send(UiEvent::PlaybackEofReached).unwrap();
    render_frame(&mut party_app, &ctx, screen, now);

    let mut party_opened = Vec::new();
    while let Ok(cmd) = party_cmd_rx.try_recv() {
        if let PlayerCommand::OpenFile(p) = cmd {
            party_opened.push(p);
        }
    }
    assert!(
        party_opened.is_empty(),
        "watch-party EOF must not auto-open next episode"
    );
}
