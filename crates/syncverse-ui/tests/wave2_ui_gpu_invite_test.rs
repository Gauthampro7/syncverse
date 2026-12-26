//! Wave 2 UI, GPU Video Shader, and `syncverse://` Room Invite integration tests.

#![deny(warnings)]

use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Context, CursorIcon, Event, Key, Modifiers, Pos2, RawInput, Rect, Vec2};
use syncverse_chat::ChatRecord;
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::{
    PlanarPixelFormat, VideoColorPrimaries, VideoColorRange, VideoColorSpace, VideoColorimetry,
    VideoFramePlanar, VideoFrameRGBA, VideoTransferFunction,
};
use syncverse_sync::invite::RoomInvite;
use syncverse_ui::gui::dialogs::{ConnectPartyDialog, HostPartyDialog};
use syncverse_ui::gui::gpu_video::{
    convert_planar_frame_cpu, sdr_bt709_colorimetry, ToneMapOperator, VideoShaderUniforms,
    GPU_VIDEO_WGSL,
};
use syncverse_ui::gui::playlist::PlaylistRepeatMode;
use syncverse_ui::gui::sidebar::SidebarState;
use syncverse_ui::gui::video_effects::VideoColorAdjustments;
use syncverse_ui::overlay::TransportGlyphKind;
use syncverse_ui::snapshot::{
    PlayerUiSnapshot, TripleBufferSnapshotExchange, PLAYBACK_STATE_PAUSED, PLAYBACK_STATE_PLAYING,
    SNAPSHOT_FLAG_FORCE_PLAY, SNAPSHOT_FLAG_GATE_BLOCKED, SNAPSHOT_FLAG_HAS_MISMATCH,
    SNAPSHOT_FLAG_LOCAL_READY, SNAPSHOT_FLAG_LOOP_ENABLED, SNAPSHOT_FLAG_MUTED,
};
use syncverse_ui::{PlayerCommand, SyncverseApp, UiEvent};

fn run_frame_at(
    ctx: &Context,
    app: &mut SyncverseApp,
    events: Vec<Event>,
    now: Instant,
) {
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0))),
        events,
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        app.render_ui_at(ui, now);
    });
    out.textures_delta.clear();
}

fn key_event(key: Key) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

#[test]
fn test_wave1_theme_controls_state_and_snapshot_flags_wired_in_app() {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    // Also verifies generic SpscRingBuffer<VideoFrameRGBA, 8> works seamlessly!
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, _cmd_rx) = channel::<PlayerCommand>();
    let (_ev_tx, ev_rx) = channel::<UiEvent>();

    let mut app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        Arc::clone(&video_ring),
        clock,
        cmd_tx,
        ev_rx,
    );
    let ctx = Context::default();
    let t0 = Instant::now();

    // Configure UI state to verify all new ControlsBarState fields populate every frame
    app.sidebar_state_mut().is_expanded = true;
    app.playlist_manager_mut()
        .add_file(PathBuf::from("/tmp/ep01.mkv"));
    app.playlist_manager_mut()
        .add_file(PathBuf::from("/tmp/ep02.mkv"));
    app.effects_dialog_mut().compressor_enabled = true;
    app.select_subtitle_track(Some(0));

    // Add anchored, unanchored, and tombstoned chat records
    let anchored = ChatRecord::new_text(1000, 30_000, [1u8; 16], "Alice".into(), "great scene");
    let unanchored = ChatRecord::new_text(1001, u64::MAX, [1u8; 16], "Alice".into(), "hi");
    let mut tombstoned = ChatRecord::new_text(1002, 60_000, [2u8; 16], "Bob".into(), "deleted");
    tombstoned.flags |= 0x01;
    app.add_chat_record(anchored);
    app.add_chat_record(unanchored);
    app.add_chat_record(tombstoned);

    // Publish snapshot with readiness, force-play, gate-blocked, and mismatch flags
    exchange.publish(PlayerUiSnapshot {
        media_position_pts: 15_000 * 1_000_000,
        media_duration_pts: 120_000 * 1_000_000,
        playback_state: PLAYBACK_STATE_PAUSED
            | SNAPSHOT_FLAG_LOCAL_READY
            | SNAPSHOT_FLAG_FORCE_PLAY
            | SNAPSHOT_FLAG_GATE_BLOCKED
            | SNAPSHOT_FLAG_HAS_MISMATCH,
        peer_count: 2,
        peers_ready: 1,
        ..Default::default()
    });

    run_frame_at(&ctx, &mut app, Vec::new(), t0);

    // 1. Theme applied on first frame with PointingHand cursor
    assert!(app.is_theme_applied());
    assert_eq!(
        ctx.global_style().visuals.interact_cursor,
        Some(CursorIcon::PointingHand)
    );

    // 2. All ControlsBarState fields populated accurately
    let cs = app.controls_state();
    assert!(cs.sidebar_open);
    assert!(!cs.playlist_open);
    assert!(!cs.media_info_open);
    assert!(!cs.fullscreen_active);
    assert!(cs.subtitles_active);
    assert!(cs.audio_fx_active);
    assert!(cs.gate_blocked);
    assert_eq!(cs.playlist_len, 2);
    assert_eq!(cs.timeline_markers.len(), 1);
    assert!((cs.timeline_markers[0] - 0.25).abs() < 1e-4);

    // 3. Snapshot flags reconciled into sidebar state
    assert!(app.sidebar_state().local_ready);
    assert!(app.sidebar_state().force_play);
}

#[test]
fn test_optimistic_mute_and_loop_no_flicker_and_playlist_repeat_sync() {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 32>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Playing));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (_ev_tx, ev_rx) = channel::<UiEvent>();

    let mut app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        video_ring,
        clock,
        cmd_tx,
        ev_rx,
    );
    let ctx = Context::default();
    let t0 = Instant::now();

    exchange.publish(PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PLAYING,
        ..Default::default()
    });
    run_frame_at(&ctx, &mut app, Vec::new(), t0);
    assert!(!app.controls_state().volume.is_muted);
    assert!(!app.is_loop_enabled());

    // Press M (mute) and L (loop) while snapshot still reports unmuted/unlooped
    run_frame_at(
        &ctx,
        &mut app,
        vec![key_event(Key::M), key_event(Key::L)],
        t0 + Duration::from_millis(20),
    );
    assert!(app.controls_state().volume.is_muted);
    assert!(app.is_loop_enabled());
    assert_eq!(
        app.playlist_manager().repeat_mode,
        PlaylistRepeatMode::Track,
        "enabling loop_enabled must sync PlaylistRepeatMode::Track"
    );

    // Next frame 50ms later with stale snapshot still reporting false -> NO 1-frame flicker!
    run_frame_at(&ctx, &mut app, Vec::new(), t0 + Duration::from_millis(70));
    assert!(
        app.controls_state().volume.is_muted,
        "mute toggle must hold optimistic value during 250ms grace window"
    );
    assert!(
        app.is_loop_enabled(),
        "loop toggle must hold optimistic value during 250ms grace window"
    );

    // Core catches up with SNAPSHOT_FLAG_MUTED | SNAPSHOT_FLAG_LOOP_ENABLED
    exchange.publish(PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PLAYING | SNAPSHOT_FLAG_MUTED | SNAPSHOT_FLAG_LOOP_ENABLED,
        ..Default::default()
    });
    run_frame_at(&ctx, &mut app, Vec::new(), t0 + Duration::from_millis(100));
    assert!(app.controls_state().volume.is_muted);
    assert!(app.is_loop_enabled());

    // Disabling loop clears PlaylistRepeatMode::Track back to Off
    app.set_loop_enabled(false);
    assert!(!app.is_loop_enabled());
    assert_eq!(app.playlist_manager().repeat_mode, PlaylistRepeatMode::Off);

    // Verify commands were dispatched
    let cmds: Vec<PlayerCommand> = cmd_rx.try_iter().collect();
    assert!(cmds.iter().any(|c| matches!(c, PlayerCommand::ToggleMute)));
    assert!(cmds.iter().any(|c| matches!(c, PlayerCommand::SetLoop(true))));
    assert!(cmds.iter().any(|c| matches!(c, PlayerCommand::SetLoop(false))));
}

#[test]
fn test_transport_glyphs_and_screenshot_shutter_flash() {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, _cmd_rx) = channel::<PlayerCommand>();
    let (_ev_tx, ev_rx) = channel::<UiEvent>();

    let mut app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        video_ring,
        clock,
        cmd_tx,
        ev_rx,
    );
    let ctx = Context::default();
    let t0 = Instant::now();

    // Upload a frame so screenshot capture has a valid frame
    let frame = VideoFrameRGBA::new(16, 16, 100);
    app.viewport_mut().upload_frame(&ctx, frame);

    // Play/Pause glyph
    run_frame_at(&ctx, &mut app, vec![key_event(Key::Space)], t0);
    assert_eq!(
        app.active_transport_glyph().map(|g| g.kind),
        Some(TransportGlyphKind::Play)
    );

    // Stop glyph
    run_frame_at(
        &ctx,
        &mut app,
        vec![key_event(Key::S)],
        t0 + Duration::from_millis(20),
    );
    assert_eq!(
        app.active_transport_glyph().map(|g| g.kind),
        Some(TransportGlyphKind::Stop)
    );

    // Volume glyph
    run_frame_at(
        &ctx,
        &mut app,
        vec![key_event(Key::ArrowUp)],
        t0 + Duration::from_millis(40),
    );
    assert_eq!(
        app.active_transport_glyph().map(|g| g.kind),
        Some(TransportGlyphKind::Volume)
    );

    // Speed glyph
    run_frame_at(
        &ctx,
        &mut app,
        vec![key_event(Key::CloseBracket)],
        t0 + Duration::from_millis(60),
    );
    assert_eq!(
        app.active_transport_glyph().map(|g| g.kind),
        Some(TransportGlyphKind::Speed)
    );

    // FrameStep glyph
    run_frame_at(
        &ctx,
        &mut app,
        vec![key_event(Key::Period)],
        t0 + Duration::from_millis(80),
    );
    assert_eq!(
        app.active_transport_glyph().map(|g| g.kind),
        Some(TransportGlyphKind::FrameStep)
    );

    // ShutterFlash on screenshot
    let shot_t = t0 + Duration::from_millis(100);
    app.take_screenshot(shot_t);
    assert!(app.shutter_flash().start_time_secs.is_some());
    // Render while flash is active (should paint cleanly without panic)
    run_frame_at(&ctx, &mut app, Vec::new(), shot_t + Duration::from_millis(20));
}

#[test]
fn test_viewport_planar_gpu_fallback_and_shader_uniforms() {
    assert!(GPU_VIDEO_WGSL.contains("fn vs_main("));
    assert!(GPU_VIDEO_WGSL.contains("fn fs_main("));
    assert_eq!(std::mem::size_of::<VideoShaderUniforms>(), VideoShaderUniforms::SIZE_BYTES);
    assert_eq!(std::mem::size_of::<VideoShaderUniforms>() % 16, 0);

    let hdr_color = VideoColorimetry {
        color_space: VideoColorSpace::Bt2020Ncl,
        color_range: VideoColorRange::Limited,
        transfer: VideoTransferFunction::Hlg,
        primaries: VideoColorPrimaries::Bt2020,
        bit_depth: 10,
        max_cll_nits: None,
        mastering_max_nits: None,
    };
    let mut planar = VideoFramePlanar::new(8, 8, 500, 3, PlanarPixelFormat::P010Le, hdr_color);
    let y_word: u16 = 600 << 6;
    let c_word: u16 = 512 << 6;
    for y in 0..8 {
        for x in 0..8 {
            let o = y * planar.stride_y + x * 2;
            planar.y_plane[o..o + 2].copy_from_slice(&y_word.to_le_bytes());
        }
    }
    for y in 0..4 {
        for x in 0..4 {
            let o = y * planar.stride_uv + x * 4;
            planar.uv_plane[o..o + 2].copy_from_slice(&c_word.to_le_bytes());
            planar.uv_plane[o + 2..o + 4].copy_from_slice(&c_word.to_le_bytes());
        }
    }

    let rgba = convert_planar_frame_cpu(&planar, &VideoColorAdjustments::default(), ToneMapOperator::Hable);
    assert_eq!(rgba.width, 8);
    assert_eq!(rgba.height, 8);
    assert!(rgba.data[0] > 30);

    // Verify VideoViewport planar upload + headless CPU fallback render + screenshot capture
    let ctx = Context::default();
    let mut app = SyncverseApp::new();
    assert!(!app.viewport().is_wgpu_enabled());
    let i420 = Arc::new(VideoFramePlanar::new(
        8,
        8,
        600,
        4,
        PlanarPixelFormat::Yuv420p8,
        sdr_bt709_colorimetry(),
    ));
    app.viewport_mut().upload_planar_frame(i420);
    assert!(app.viewport().has_texture());
    assert!(app.viewport().capture_frame().is_some());
    run_frame_at(&ctx, &mut app, Vec::new(), Instant::now());
}

#[test]
fn test_syncverse_room_invite_host_and_connect_dialogs() {
    let mut host = HostPartyDialog::default();
    host.local_ip = "192.168.1.42".to_string();
    host.port = 18242;
    host.room_name = "Movie Night 🎬".to_string();
    host.password = "s3cr&t=pw".to_string();

    // Local LAN invite link round-trip
    let lan_uri = host.invite_link();
    assert!(lan_uri.starts_with("syncverse://192.168.1.42:18242/"));
    let decoded = RoomInvite::decode(&lan_uri).expect("host invite link must decode");
    assert_eq!(decoded.host, "192.168.1.42");
    assert_eq!(decoded.port, 18242);
    assert_eq!(decoded.room, "Movie Night 🎬");
    assert_eq!(decoded.password.as_deref(), Some("s3cr&t=pw"));

    // Public STUN endpoint takes precedence when discovered
    host.public_addr = Some("203.0.113.99:45123".to_string());
    let wan_uri = host.invite_link();
    assert!(wan_uri.starts_with("syncverse://203.0.113.99:45123/"));

    // ConnectPartyDialog parses valid invite and auto-fills all fields
    let mut connect = ConnectPartyDialog::default();
    let applied = connect
        .try_apply_invite(&wan_uri)
        .expect("connect dialog must parse host invite");
    assert_eq!(applied.port, 45123);
    assert_eq!(connect.host_addr, "203.0.113.99:45123");
    assert_eq!(connect.room_name, "Movie Night 🎬");
    assert_eq!(connect.password, "s3cr&t=pw");
    assert!(connect.invite_parsed);
    assert!(connect.invite_error.is_none());

    // IPv6 invite link brackets host cleanly
    let ipv6_uri = RoomInvite::new("2001:db8::7", 7777, "anime", None).encode();
    connect
        .try_apply_invite(&ipv6_uri)
        .expect("IPv6 invite must parse");
    assert_eq!(connect.host_addr, "[2001:db8::7]:7777");
    assert_eq!(connect.room_name, "anime");
    assert!(connect.password.is_empty());
    assert!(connect.invite_parsed);

    // Invalid invite sets inline error and clears parsed badge
    assert!(connect.try_apply_invite("syncverse://bad-no-port/room").is_err());
    assert!(!connect.invite_parsed);
    assert!(connect.invite_error.is_some());

    // Smoke-render both dialogs on headless egui context
    let ctx = Context::default();
    let mut sidebar = SidebarState::default();
    let (cmd_tx, _cmd_rx) = channel::<PlayerCommand>();
    host.open();
    connect.open();
    let _ = connect.try_apply_invite(&wan_uri);
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        host.show(ui.ctx(), &mut sidebar, &cmd_tx);
        connect.show(ui.ctx(), &mut sidebar, &cmd_tx);
    });
    out.textures_delta.clear();
}

#[test]
fn test_v11_cas_deband_hdr10_bt2390_and_native_p010() {
    use syncverse_ui::gui::gpu_video::{
        cas_luma_5tap, pq_eotf_to_nits, pq_oetf_from_nits, tonemap_bt2390,
        DEFAULT_SDR_WHITE_NITS, SHADER_PIXEL_FORMAT_P010LE, SHADER_PIXEL_FORMAT_P010LE_NATIVE16,
    };

    // 1. VideoColorAdjustments CAS/deband defaults preserve is_identity()
    let mut adj = VideoColorAdjustments::default();
    assert_eq!(adj.sharpness, 0.0);
    assert_eq!(adj.deband_threshold, 0.0);
    assert_eq!(adj.deband_grain, 0.0);
    assert!(adj.is_identity());
    adj.enabled = true;
    assert!(adj.is_identity());
    adj.sharpness = 0.6;
    adj.deband_threshold = 0.35;
    adj.deband_grain = 0.15;
    assert!(!adj.is_identity());

    // 2. Uniform alignment (96B = 6 * 16B), HDR10 peak propagation, CAS/deband packing, native P010LE
    let hdr10 = VideoColorimetry {
        color_space: VideoColorSpace::Bt2020Ncl,
        color_range: VideoColorRange::Limited,
        transfer: VideoTransferFunction::Pq,
        primaries: VideoColorPrimaries::Bt2020,
        bit_depth: 10,
        max_cll_nits: Some(1800.0),
        mastering_max_nits: Some(4000.0),
    };
    let frame = VideoFramePlanar::new(1920, 1080, 0, 1, PlanarPixelFormat::P010Le, hdr10);
    let u_packed = VideoShaderUniforms::from_frame(&frame, &adj, ToneMapOperator::Bt2390, false);
    assert_eq!(std::mem::size_of_val(&u_packed), VideoShaderUniforms::SIZE_BYTES);
    assert_eq!(u_packed.color_params[0], SHADER_PIXEL_FORMAT_P010LE);
    assert_eq!(u_packed.tonemap_params[0], ToneMapOperator::Bt2390.as_shader_f32());
    assert!((u_packed.tonemap_params[2] - 1800.0).abs() < 1e-3);
    assert!((u_packed.post_params[0] - 0.6).abs() < 1e-5);
    assert!((u_packed.post_params[1] - 0.35).abs() < 1e-5);
    assert!((u_packed.post_params[2] - 0.15).abs() < 1e-5);
    let u_native = u_packed.with_native_p010(true);
    assert_eq!(u_native.color_params[0], SHADER_PIXEL_FORMAT_P010LE_NATIVE16);

    // 3. WGSL contains CAS, debanding, BT.2390, native P010LE, and balanced braces
    assert!(GPU_VIDEO_WGSL.contains("tonemap_bt2390"));
    assert!(GPU_VIDEO_WGSL.contains("post_params: vec4<f32>"));
    assert!(GPU_VIDEO_WGSL.contains("fmt == 1u || fmt == 3u"));
    assert_eq!(
        GPU_VIDEO_WGSL.chars().filter(|&c| c == '{').count(),
        GPU_VIDEO_WGSL.chars().filter(|&c| c == '}').count()
    );

    // 4. BT.2390 preserves hue ratios and rolls off monotonically
    let pq_rt = pq_eotf_to_nits(pq_oetf_from_nits(4000.0));
    assert!((pq_rt - 4000.0).abs() < 2.0);
    let mapped = tonemap_bt2390([8.0, 4.0, 2.0], DEFAULT_SDR_WHITE_NITS, 4000.0);
    assert!(mapped[0] > 0.5 && mapped[0] <= 1.0);
    assert!(((mapped[0] / mapped[1]) - 2.0).abs() < 1e-5);
    assert!(((mapped[1] / mapped[2]) - 2.0).abs() < 1e-5);

    // 5. CAS 5-tap luma preserves flat fields and sharpens edges
    assert!((cas_luma_5tap(0.5, 0.5, 0.5, 0.5, 0.5, 1.0) - 0.5).abs() < 1e-5);
    assert!(cas_luma_5tap(0.65, 0.35, 0.35, 0.35, 0.35, 0.75) > 0.65);

    // 6. Reset restores identity
    adj.reset();
    assert!(adj.is_identity());
}
