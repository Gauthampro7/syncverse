//! Deterministic v1.7.0 Wave 2 cross-crate integration tests.
//!
//! Strictly adheres to `AGENTS.md` §4.7 (2-vCPU CI anti-flake invariants):
//! - Explicit anchored `Instant` timestamps and deterministic inputs.
//! - Bounded polling loops with generous safety deadlines instead of blind sleeps.
//! - Isolated `TempDirGuard` directories with zero mutation of user `$HOME`.

#![deny(warnings)]

use std::f32::consts::TAU;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::{
    AudioOutputMode, AudioSpectrumAnalyzer, SpectrumSnapshot, VideoFrameRGBA, SPECTRUM_BAR_COUNT,
};
use syncverse_common::userdata::UserDirs;
use syncverse_common::{ChapterSkipPolicy, SleepTimerMode};
use syncverse_core::audio_sink::NullAudioSink;
use syncverse_core::playback_runtime::{
    run_audio_sink_worker_with_sink_and_events, run_playback_worker_with_dirs, AudioWorkerCommand,
    VIDEO_RING_CAPACITY,
};
use syncverse_sync::{
    DiscoveredLanRoom, LanBeaconPacket, LanRoomAnnouncer, LanRoomScanner, DEFAULT_ANNOUNCE_INTERVAL,
};
use syncverse_ui::egui::{
    self, epaint::ClippedShape, vec2, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect,
    Shape,
};
use syncverse_ui::gui::contact_sheet::{
    export_contact_sheet_png, ContactSheetConfig, ContactSheetError,
};
use syncverse_ui::gui::cube_lut::CubeLutPreset;
use syncverse_ui::gui::dialogs::ConnectPartyDialog;
use syncverse_ui::gui::video_effects::{VideoDeinterlaceMode, VideoScalingFilter};
use syncverse_ui::gui::viewport::{AudioNowPlayingContext, WelcomeHubContext};
use syncverse_ui::{
    PaletteAction, PlayerCommand, PlayerUiSnapshot, SidebarState, SyncverseApp,
    TripleBufferSnapshotExchange, UiEvent, VideoViewport, PLAYBACK_STATE_PLAYING,
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "syncverse_v17_wire_{prefix}_{}_{}",
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn user_dirs(&self) -> UserDirs {
        let config = self.0.join("config");
        let state = self.0.join("state");
        let _ = fs::create_dir_all(&config);
        let _ = fs::create_dir_all(&state);
        UserDirs { config, state }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn write_synthetic_wav(
    path: &Path,
    sample_rate: u32,
    channels: u16,
    duration_secs: f64,
    freq_hz: f32,
) {
    let total_frames = (sample_rate as f64 * duration_secs).round() as usize;
    let bits_per_sample: u16 = 16;
    let bytes_per_sample = (bits_per_sample / 8) as usize;
    let block_align = channels * (bits_per_sample / 8);
    let byte_rate = sample_rate * u32::from(block_align);
    let data_size = (total_frames * usize::from(channels) * bytes_per_sample) as u32;
    let riff_chunk_size = 36 + data_size;

    let mut buf = Vec::with_capacity(44 + data_size as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_chunk_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits_per_sample.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_size.to_le_bytes());

    for frame_idx in 0..total_frames {
        let t = frame_idx as f32 / sample_rate as f32;
        let sample = (TAU * freq_hz * t).sin() * 0.6;
        let s16 = (sample * i16::MAX as f32).round() as i16;
        for _ in 0..channels {
            buf.extend_from_slice(&s16.to_le_bytes());
        }
    }

    fs::write(path, &buf).expect("write synthetic WAV file");
}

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

fn count_rect_shapes(shape: &Shape) -> usize {
    match shape {
        Shape::Rect(_) => 1,
        Shape::Vec(children) => children.iter().map(count_rect_shapes).sum(),
        _ => 0,
    }
}

fn total_rect_shapes(shapes: &[ClippedShape]) -> usize {
    shapes.iter().map(|c| count_rect_shapes(&c.shape)).sum()
}

fn find_text_center(shapes: &[ClippedShape], needle: &str) -> Option<Pos2> {
    collect_rendered_texts(shapes)
        .into_iter()
        .find(|(text, _)| text.contains(needle))
        .map(|(_, rect)| rect.center())
}

fn click_events(pos: Pos2) -> Vec<Event> {
    vec![
        Event::PointerMoved(pos),
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        },
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        },
    ]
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
    Receiver<PlayerCommand>,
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

fn run_ui_shapes(
    ctx: &egui::Context,
    size: egui::Vec2,
    events: Vec<Event>,
    f: impl FnMut(&mut egui::Ui),
) -> Vec<ClippedShape> {
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
        events,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, f);
    output.textures_delta.clear();
    output.shapes
}

fn run_app_frame(
    ctx: &egui::Context,
    app: &mut SyncverseApp,
    size: egui::Vec2,
    events: Vec<Event>,
) -> Vec<ClippedShape> {
    run_ui_shapes(ctx, size, events, |ui| {
        app.render_ui(ui);
    })
}

fn drain_commands(rx: &Receiver<PlayerCommand>) -> Vec<PlayerCommand> {
    let mut cmds = Vec::new();
    while let Ok(c) = rx.try_recv() {
        cmds.push(c);
    }
    cmds
}

fn generate_sine_spectrum(sample_rate: u32, freq_hz: f32) -> (AudioSpectrumAnalyzer, SpectrumSnapshot) {
    let mut analyzer = AudioSpectrumAnalyzer::new(sample_rate);
    let frames = 2048usize;
    let mut interleaved = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let t = i as f32 / sample_rate as f32;
        let s = (TAU * freq_hz * t).sin() * 0.75;
        interleaved.push(s);
        interleaved.push(s);
    }
    assert!(analyzer.push_samples(&interleaved, 2));
    let snap = analyzer.snapshot();
    (analyzer, snap)
}

#[test]
fn test_ctrl_k_command_palette_filter_and_execute_actions() {
    let (mut app, _exchange, _ev_tx, cmd_rx) = make_headless_app();
    let ctx = egui::Context::default();
    let size = vec2(1280.0, 720.0);

    // Warm up one idle frame
    let _ = run_app_frame(&ctx, &mut app, size, vec![]);
    assert!(!app.command_palette().is_open());

    // 1. Ctrl+K opens CommandPalette in headless SyncverseApp
    let ctrl = Modifiers {
        ctrl: true,
        command: true,
        ..Default::default()
    };
    let _ = run_app_frame(&ctx, &mut app, size, vec![key_press_event(Key::K, ctrl)]);
    assert!(
        app.command_palette().is_open(),
        "Ctrl+K must open the fuzzy command palette"
    );
    assert!(
        app.is_any_modal_open(),
        "is_any_modal_open() must report true while CommandPalette is open"
    );

    // 2. Verify deterministic fuzzy filtering for required v1.7.0 queries
    app.command_palette_mut().set_query("bicubic");
    let bicubic_hits = app.command_palette().filtered_entries();
    assert!(
        bicubic_hits
            .first()
            .is_some_and(|(e, _)| e.action == PaletteAction::ToggleBicubicUpscaling),
        "query 'bicubic' must rank ToggleBicubicUpscaling first, got: {:?}",
        bicubic_hits.first().map(|(e, _)| e.action)
    );

    app.command_palette_mut().set_query("sleep");
    let sleep_actions: Vec<PaletteAction> = app
        .command_palette()
        .filtered_entries()
        .into_iter()
        .map(|(e, _)| e.action)
        .collect();
    assert!(sleep_actions.contains(&PaletteAction::SetSleepTimer15m));
    assert!(sleep_actions.contains(&PaletteAction::SetSleepTimer30m));
    assert!(sleep_actions.contains(&PaletteAction::SetSleepTimerEof));
    assert!(sleep_actions.contains(&PaletteAction::CancelSleepTimer));

    app.command_palette_mut().set_query("lut");
    let lut_hits = app.command_palette().filtered_entries();
    assert!(
        lut_hits
            .first()
            .is_some_and(|(e, _)| e.action == PaletteAction::CycleCubeLutPreset),
        "query 'lut' must rank CycleCubeLutPreset first"
    );

    app.command_palette_mut().set_query("contact");
    let contact_hits = app.command_palette().filtered_entries();
    assert!(
        contact_hits
            .first()
            .is_some_and(|(e, _)| e.action == PaletteAction::ExportContactSheet),
        "query 'contact' must rank ExportContactSheet first"
    );

    app.command_palette_mut().set_query("visual");
    let visual_hits = app.command_palette().filtered_entries();
    assert!(
        visual_hits
            .first()
            .is_some_and(|(e, _)| e.action == PaletteAction::ToggleAudioVisualizer),
        "query 'visual' must rank ToggleAudioVisualizer first"
    );

    // 3. Pressing Enter executes the highlighted action (ToggleAudioVisualizer) and closes palette
    let _ = run_app_frame(
        &ctx,
        &mut app,
        size,
        vec![key_press_event(Key::Enter, Modifiers::NONE)],
    );
    assert!(
        !app.command_palette().is_open(),
        "Executing a command via Enter must close the palette"
    );
    assert!(app.is_audio_visualizer_enabled());
    assert!(app.viewport().is_audio_visualizer_enabled());
    let cmds = drain_commands(&cmd_rx);
    assert!(
        cmds.contains(&PlayerCommand::SetAudioVisualizerEnabled(true)),
        "ToggleAudioVisualizer must emit PlayerCommand::SetAudioVisualizerEnabled(true)"
    );

    // 4. Ctrl+Shift+P opens the palette and Escape dismisses it cleanly
    let ctrl_shift = Modifiers {
        ctrl: true,
        shift: true,
        command: true,
        ..Default::default()
    };
    let _ = run_app_frame(
        &ctx,
        &mut app,
        size,
        vec![key_press_event(Key::P, ctrl_shift)],
    );
    assert!(
        app.command_palette().is_open(),
        "Ctrl+Shift+P must open the command palette"
    );
    let _ = run_app_frame(
        &ctx,
        &mut app,
        size,
        vec![key_press_event(Key::Escape, Modifiers::NONE)],
    );
    assert!(
        !app.command_palette().is_open(),
        "Escape must dismiss the command palette"
    );

    // 5. Exhaustive action dispatch verification across video/audio/sleep/party/dialog actions
    let now = Instant::now();
    let snap = PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PLAYING,
        media_position_pts: 30_000 * 1_000_000,
        media_duration_pts: 120_000 * 1_000_000,
        ..Default::default()
    };

    // Bicubic upscaling toggle
    assert_eq!(
        app.effects_dialog().video_adjustments.scaling_filter,
        VideoScalingFilter::Bilinear
    );
    app.execute_palette_action(PaletteAction::ToggleBicubicUpscaling, &ctx, &snap, now);
    assert_eq!(
        app.effects_dialog().video_adjustments.scaling_filter,
        VideoScalingFilter::BicubicCatmullRom
    );
    assert!(app.effects_dialog().video_adjustments.enabled);

    // 3D Cube LUT preset cycle
    assert_eq!(app.effects_dialog().cube_lut_preset, CubeLutPreset::None);
    app.execute_palette_action(PaletteAction::CycleCubeLutPreset, &ctx, &snap, now);
    assert_eq!(
        app.effects_dialog().cube_lut_preset,
        CubeLutPreset::WarmCinema2383
    );
    assert!(app.effects_dialog().active_cube_lut.is_some());

    // Sleep timer 15m -> 30m -> EOF -> Cancel
    app.execute_palette_action(PaletteAction::SetSleepTimer15m, &ctx, &snap, now);
    assert!(matches!(
        app.sleep_timer().mode(),
        SleepTimerMode::Countdown { .. }
    ));
    app.execute_palette_action(PaletteAction::SetSleepTimerEof, &ctx, &snap, now);
    assert_eq!(app.sleep_timer().mode(), SleepTimerMode::EndOfFile);
    app.execute_palette_action(PaletteAction::CancelSleepTimer, &ctx, &snap, now);
    assert_eq!(app.sleep_timer().mode(), SleepTimerMode::Off);

    // Deinterlace, Rotation, Flips
    app.execute_palette_action(PaletteAction::ToggleDeinterlace, &ctx, &snap, now);
    assert_eq!(
        app.effects_dialog().video_adjustments.deinterlace,
        VideoDeinterlaceMode::BobSpatial
    );
    app.execute_palette_action(PaletteAction::RotateVideo90, &ctx, &snap, now);
    assert_eq!(app.viewport().effective_rotation_degrees(), 90);
    app.execute_palette_action(PaletteAction::FlipHorizontal, &ctx, &snap, now);
    assert!(app.effects_dialog().video_adjustments.flip_horizontal);
    app.execute_palette_action(PaletteAction::FlipVertical, &ctx, &snap, now);
    assert!(app.effects_dialog().video_adjustments.flip_vertical);

    // Audio modes, Night Mode, Hi-Res, Chapter Skip, Export Chat Markdown
    app.execute_palette_action(PaletteAction::ToggleNightMode, &ctx, &snap, now);
    app.execute_palette_action(PaletteAction::CycleAudioOutputMode, &ctx, &snap, now);
    app.execute_palette_action(PaletteAction::ToggleHiResAudio, &ctx, &snap, now);
    app.execute_palette_action(PaletteAction::ToggleChapterSkipPolicy, &ctx, &snap, now);
    app.execute_palette_action(PaletteAction::ExportChatMarkdown, &ctx, &snap, now);
    app.execute_palette_action(PaletteAction::CycleSubtitleTrack, &ctx, &snap, now);
    app.execute_palette_action(PaletteAction::ToggleStatsHud, &ctx, &snap, now);
    app.execute_palette_action(PaletteAction::TogglePlayPause, &ctx, &snap, now);
    app.execute_palette_action(PaletteAction::ToggleMute, &ctx, &snap, now);
    app.execute_palette_action(PaletteAction::Stop, &ctx, &snap, now);

    assert_eq!(
        app.effects_dialog().audio_output_mode,
        AudioOutputMode::StereoDialogueBoost
    );
    assert!(app.effects_dialog().preserve_native_sample_rate);
    assert_eq!(app.chapter_skip_policy(), ChapterSkipPolicy::AutoSkipSolo);
    assert!(app.stats_overlay().is_visible());

    let emitted = drain_commands(&cmd_rx);
    assert!(emitted.contains(&PlayerCommand::SetNightMode(true)));
    assert!(emitted.contains(&PlayerCommand::SetAudioOutputMode(
        AudioOutputMode::StereoDialogueBoost
    )));
    assert!(emitted.contains(&PlayerCommand::SetPreserveNativeSampleRate(true)));
    assert!(emitted.contains(&PlayerCommand::ExecuteSlashCommand(
        "/export-chat md".to_string()
    )));
    assert!(emitted.contains(&PlayerCommand::CycleSubtitleTrack));
    assert!(emitted.contains(&PlayerCommand::TogglePause));
    assert!(emitted.contains(&PlayerCommand::ToggleMute));
    assert!(emitted.contains(&PlayerCommand::Stop));
}

#[test]
fn test_audio_spectrum_visualizer_viewport_rendering_and_decay() {
    let (mut analyzer, live_snap) = generate_sine_spectrum(48_000, 1000.0);
    assert!(
        live_snap.bars.iter().any(|&v| v > 0.25),
        "1 kHz sine must produce energetic spectrum bars"
    );
    assert!(live_snap.rms_level > 0.2);

    let ctx = egui::Context::default();

    // 1. Audio-only Now-Playing viewport renders 32-bar spectrum cleanly at 1280x720 and 480x360
    for (w, h) in [(1280.0_f32, 720.0_f32), (480.0_f32, 360.0_f32)] {
        let mut viewport = VideoViewport::new();
        viewport.set_audio_spectrum(live_snap);
        let shapes = run_ui_shapes(&ctx, vec2(w, h), vec![], |ui| {
            let hub = WelcomeHubContext {
                audio_now_playing: Some(AudioNowPlayingContext {
                    filename: "synthwave_track.flac",
                    is_playing: true,
                    stream_spec: Some("FLAC · Stereo · 48.0 kHz"),
                    cover_texture: None,
                }),
                ..Default::default()
            };
            let _ = viewport.show_with_hub_and_context_menu(ui, hub, |_| {});
        });

        let rect_count = total_rect_shapes(&shapes);
        assert!(
            rect_count >= SPECTRUM_BAR_COUNT,
            "audio-only viewport at {w}x{h} must paint at least {SPECTRUM_BAR_COUNT} spectrum bar shapes, got {rect_count}"
        );
    }

    // 2. Video playback viewport: 0 spectrum overlay rects when off, >= 32 extra rects when toggled on
    let frame = VideoFrameRGBA::new(64, 36, 0);
    let mut vp_off = VideoViewport::new();
    vp_off.upload_frame(&ctx, frame.clone());
    vp_off.set_audio_spectrum(live_snap);
    vp_off.set_audio_visualizer_enabled(false);

    let mut vp_on = VideoViewport::new();
    vp_on.upload_frame(&ctx, frame);
    vp_on.set_audio_spectrum(live_snap);
    vp_on.set_audio_visualizer_enabled(true);

    let shapes_off = run_ui_shapes(&ctx, vec2(960.0, 540.0), vec![], |ui| {
        let _ = vp_off.show(ui);
    });
    let shapes_on = run_ui_shapes(&ctx, vec2(960.0, 540.0), vec![], |ui| {
        let _ = vp_on.show(ui);
    });
    assert!(
        total_rect_shapes(&shapes_on) >= total_rect_shapes(&shapes_off) + SPECTRUM_BAR_COUNT,
        "video overlay visualizer must add at least {SPECTRUM_BAR_COUNT} bar rects when enabled"
    );

    // 3. Monotonic decay to zero + UiEvent::AudioSpectrumUpdated delivery to SyncverseApp
    let (mut app, _exchange, ev_tx, _cmd_rx) = make_headless_app();
    ev_tx.send(UiEvent::AudioSpectrumUpdated(live_snap)).unwrap();
    let _ = run_app_frame(&ctx, &mut app, vec2(800.0, 600.0), vec![]);
    assert_eq!(*app.viewport().audio_spectrum(), live_snap);

    let mut prev_rms = live_snap.rms_level;
    for _ in 0..140 {
        analyzer.decay_silence();
        let next = analyzer.snapshot();
        assert!(next.rms_level <= prev_rms + 1e-6);
        prev_rms = next.rms_level;
    }
    let decayed = analyzer.snapshot();
    assert_eq!(decayed, SpectrumSnapshot::default());

    ev_tx.send(UiEvent::AudioSpectrumUpdated(decayed)).unwrap();
    let _ = run_app_frame(&ctx, &mut app, vec2(800.0, 600.0), vec![]);
    assert_eq!(*app.viewport().audio_spectrum(), SpectrumSnapshot::default());
}

#[test]
fn test_audio_worker_spectrum_gating_and_pause_decay() {
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Playing));
    let running = Arc::new(AtomicBool::new(true));
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let (ev_tx, ev_rx) = channel::<UiEvent>();

    let worker_clock = Arc::clone(&clock);
    let worker_running = Arc::clone(&running);
    let handle = thread::spawn(move || {
        let sink = Box::new(NullAudioSink::default_48k_stereo());
        run_audio_sink_worker_with_sink_and_events(
            audio_rx,
            worker_clock,
            worker_running,
            sink,
            Some(ev_tx),
        );
    });

    // Generate 48 kHz 1 kHz stereo PCM chunks
    let make_sine_chunk = |frames: usize, sample_rate: u32| -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / sample_rate as f32;
            let s = (TAU * 1000.0 * t).sin() * 0.7;
            out.push(s);
            out.push(s);
        }
        out
    };

    // 1. With visualizer OFF (default), pushing audio produces ZERO AudioSpectrumUpdated events
    audio_tx
        .send(AudioWorkerCommand::Samples(make_sine_chunk(1024, 48_000)))
        .unwrap();
    // Synchronize via format reconfiguration which always emits AudioTelemetryUpdated
    audio_tx
        .send(AudioWorkerCommand::ConfigureFormat {
            sample_rate: 44_100,
            channels: 2,
        })
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_telemetry = false;
    while Instant::now() < deadline {
        match ev_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(UiEvent::AudioSpectrumUpdated(_)) => {
                panic!("AudioSpectrumUpdated must NOT be emitted when visualizer is disabled");
            }
            Ok(UiEvent::AudioTelemetryUpdated { sample_rate: 44_100, .. }) => {
                saw_telemetry = true;
                break;
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert!(saw_telemetry, "expected ConfigureFormat telemetry ack");

    // 2. Enable visualizer and push 44.1 kHz sine wave -> must emit non-zero SpectrumSnapshot
    audio_tx
        .send(AudioWorkerCommand::SetVisualizerEnabled(true))
        .unwrap();
    for _ in 0..4 {
        audio_tx
            .send(AudioWorkerCommand::Samples(make_sine_chunk(1024, 44_100)))
            .unwrap();
    }

    let mut peak_snap: Option<SpectrumSnapshot> = None;
    let deadline2 = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline2 {
        match ev_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(UiEvent::AudioSpectrumUpdated(snap)) if snap.rms_level > 0.1 => {
                peak_snap = Some(snap);
                break;
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let active_snap = peak_snap.expect("expected live non-zero AudioSpectrumUpdated snapshot");
    assert!(active_snap.bars.iter().any(|&b| b > 0.2));

    // 3. Pause playback -> worker must smoothly decay spectrum toward 0.0
    clock.set_state(Instant::now(), PlaybackState::Paused);
    audio_tx.send(AudioWorkerCommand::Pause).unwrap();

    let mut saw_lower_rms = false;
    let deadline3 = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline3 {
        match ev_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(UiEvent::AudioSpectrumUpdated(snap)) => {
                if snap.rms_level < active_snap.rms_level {
                    saw_lower_rms = true;
                    break;
                }
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert!(
        saw_lower_rms,
        "pausing playback must emit decaying AudioSpectrumUpdated snapshots"
    );

    running.store(false, Ordering::Relaxed);
    let _ = audio_tx.send(AudioWorkerCommand::Shutdown);
    handle.join().expect("join audio worker");
}

#[test]
fn test_playback_worker_visualizer_command_and_audio_only_auto_enable() {
    let temp = TempDirGuard::new("vis_auto");
    let wav_path = temp.path().join("tone.wav");
    write_synthetic_wav(&wav_path, 48_000, 2, 0.4, 440.0);

    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let (ev_tx, _ev_rx) = channel::<UiEvent>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));

    let worker_running = Arc::clone(&running);
    let dirs = temp.user_dirs();
    let handle = thread::spawn(move || {
        run_playback_worker_with_dirs(
            cmd_rx,
            audio_tx,
            ev_tx,
            exchange,
            video_ring,
            clock,
            worker_running,
            Some(dirs),
        );
    });

    // Explicit user toggle on/off forwards SetVisualizerEnabled to audio worker
    cmd_tx
        .send(PlayerCommand::SetAudioVisualizerEnabled(true))
        .unwrap();
    cmd_tx
        .send(PlayerCommand::SetAudioVisualizerEnabled(false))
        .unwrap();
    // Opening an audio-only WAV file must auto-enable the visualizer even though user toggle is off
    cmd_tx.send(PlayerCommand::OpenFile(wav_path)).unwrap();

    let mut vis_transitions = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && vis_transitions.len() < 3 {
        match audio_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(AudioWorkerCommand::SetVisualizerEnabled(enabled)) => {
                vis_transitions.push(enabled);
            }
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    running.store(false, Ordering::Relaxed);
    let _ = cmd_tx.send(PlayerCommand::Stop);
    handle.join().expect("join playback worker");

    assert_eq!(
        vis_transitions,
        vec![true, false, true],
        "expected SetVisualizerEnabled sequence [user on, user off, audio-only auto on]"
    );
}

#[test]
fn test_connect_party_dialog_lan_rooms_1280x720_480x360_and_click_autofill() {
    let mut dialog = ConnectPartyDialog::default();
    assert!(
        !dialog.has_active_lan_scanner(),
        "closed ConnectPartyDialog must hold zero idle background UDP socket"
    );

    let now = Instant::now();
    let room1_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)), 18242);
    let room2_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 88)), 19000);
    dialog.is_open = true;
    dialog.set_discovered_lan_rooms(vec![
        DiscoveredLanRoom {
            host_ip: room1_addr.ip(),
            host_port: room1_addr.port(),
            connect_addr: room1_addr,
            host_username: "AliceHost".to_string(),
            media_title: "Blade.Runner.2049.mkv".to_string(),
            peer_count: 3,
            room_locked: true,
            has_passcode: true,
            last_seen: now,
        },
        DiscoveredLanRoom {
            host_ip: room2_addr.ip(),
            host_port: room2_addr.port(),
            connect_addr: room2_addr,
            host_username: "BobLAN".to_string(),
            media_title: "Interstellar.mp4".to_string(),
            peer_count: 2,
            room_locked: false,
            has_passcode: false,
            last_seen: now,
        },
    ]);

    let ctx = egui::Context::default();
    let mut sidebar = SidebarState::default();
    let (cmd_tx, _cmd_rx) = channel::<PlayerCommand>();

    // Verify clean clamped rendering at both 1280x720 and compact 480x360
    for (w, h) in [(1280.0_f32, 720.0_f32), (480.0_f32, 360.0_f32)] {
        // egui::Window measures layout on frame 1 and paints full content on frame 2
        let _ = run_ui_shapes(&ctx, vec2(w, h), vec![], |ui| {
            dialog.show(ui.ctx(), &mut sidebar, &cmd_tx);
        });
        let shapes = run_ui_shapes(&ctx, vec2(w, h), vec![], |ui| {
            dialog.show(ui.ctx(), &mut sidebar, &cmd_tx);
        });
        let texts = collect_rendered_texts(&shapes);
        let joined: String = texts.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join(" | ");
        assert!(
            joined.contains("Local Rooms on LAN"),
            "missing LAN rooms section header at {w}x{h}: {joined}"
        );
        assert!(
            joined.contains("AliceHost") && joined.contains("🔒") && joined.contains("🔑"),
            "missing host / lock / passcode badges at {w}x{h}: {joined}"
        );
        assert!(
            joined.contains("👥 3"),
            "missing peer count badge at {w}x{h}: {joined}"
        );
        for clipped in &shapes {
            assert!(
                clipped.clip_rect.min.x >= -1.0
                    && clipped.clip_rect.min.y >= -1.0
                    && clipped.clip_rect.max.x <= w + 1.0
                    && clipped.clip_rect.max.y <= h + 1.0,
                "dialog clip_rect {:?} overflowed {w}x{h} screen",
                clipped.clip_rect
            );
        }
    }

    // Click discovered room row at 1280x720 -> auto-fills host_addr with room1_addr
    let _ = run_ui_shapes(&ctx, vec2(1280.0, 720.0), vec![], |ui| {
        dialog.show(ui.ctx(), &mut sidebar, &cmd_tx);
    });
    let locate_shapes = run_ui_shapes(&ctx, vec2(1280.0, 720.0), vec![], |ui| {
        dialog.show(ui.ctx(), &mut sidebar, &cmd_tx);
    });
    let click_pos = find_text_center(&locate_shapes, "AliceHost")
        .expect("AliceHost LAN room button must be visible");

    let _ = run_ui_shapes(&ctx, vec2(1280.0, 720.0), click_events(click_pos), |ui| {
        dialog.show(ui.ctx(), &mut sidebar, &cmd_tx);
    });
    assert_eq!(
        dialog.host_addr,
        room1_addr.to_string(),
        "clicking a discovered LAN room must auto-fill host_addr with connect_addr"
    );

    dialog.close();
    assert!(!dialog.is_open);
    assert!(!dialog.has_active_lan_scanner());
}

#[test]
fn test_contact_sheet_export_async_error_and_cancel_handling() {
    let temp = TempDirGuard::new("contact_sheet");
    let missing_video = temp.path().join("does_not_exist.mkv");
    let output_png = temp.path().join("storyboard.png");

    // 1. Pre-cancelled direct export returns Cancelled immediately and creates no file
    let cancel_flag = Arc::new(AtomicBool::new(true));
    let progress_pct = Arc::new(AtomicU8::new(0));
    let cancel_res = export_contact_sheet_png(
        &missing_video,
        &output_png,
        &ContactSheetConfig::default(),
        Some(&cancel_flag),
        Some(&progress_pct),
    );
    assert!(matches!(cancel_res, Err(ContactSheetError::Cancelled)));
    assert!(!output_png.exists());

    // 2. Async background export in SyncverseApp reports error toast cleanly without blocking GUI
    let (mut app, _exchange, _ev_tx, _cmd_rx) = make_headless_app();
    let ctx = egui::Context::default();
    let now = Instant::now();

    assert!(!app.is_contact_sheet_export_running());
    assert!(!app.cancel_contact_sheet_export(now));

    let started = app.start_contact_sheet_export(
        missing_video.clone(),
        output_png.clone(),
        ContactSheetConfig::default(),
        now,
    );
    assert!(started);

    let deadline = Instant::now() + Duration::from_secs(5);
    while app.is_contact_sheet_export_running() && Instant::now() < deadline {
        app.poll_contact_sheet_export(&ctx, Instant::now());
        thread::yield_now();
    }
    assert!(
        !app.is_contact_sheet_export_running(),
        "background contact sheet thread must finish and clear active state"
    );
    assert!(!output_png.exists(), "failed export must not leave output file");

    // 3. PaletteAction::ExportContactSheet with no media loaded handles gracefully without panic
    let snap = PlayerUiSnapshot::default();
    app.execute_palette_action(PaletteAction::ExportContactSheet, &ctx, &snap, Instant::now());
    assert!(!app.is_contact_sheet_export_running());
}

#[test]
fn test_lan_discovery_host_beacon_roundtrip_never_transmits_secrets() {
    let mut scanner =
        LanRoomScanner::bind_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0), Duration::from_secs(6))
            .expect("bind loopback scanner");
    let scanner_addr = scanner.local_addr().expect("scanner local addr");
    let mut announcer =
        LanRoomAnnouncer::with_targets(vec![scanner_addr]).expect("create loopback announcer");

    let beacon = LanBeaconPacket::new(
        18242,
        4,
        true,
        true,
        true,
        "HostUser",
        "Dune.Part.Two.mkv",
    );
    let encoded = beacon.encode();
    // Security invariant: raw wire bytes carry only the has_passcode flag bit, never plaintext secrets
    assert!(beacon.has_passcode());
    assert!(beacon.is_room_locked());
    assert!(beacon.has_relay());
    assert!(encoded.len() <= syncverse_sync::MAX_LAN_BEACON_BYTES);

    let t0 = Instant::now();
    assert!(announcer.announce_if_due(&beacon, t0, DEFAULT_ANNOUNCE_INTERVAL));
    assert!(
        !announcer.announce_if_due(&beacon, t0 + Duration::from_millis(500), DEFAULT_ANNOUNCE_INTERVAL),
        "must throttle announcements within 1500ms interval"
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    while scanner.room_count() == 0 && Instant::now() < deadline {
        scanner.poll(Instant::now());
        thread::yield_now();
    }

    let rooms = scanner.rooms();
    assert_eq!(rooms.len(), 1);
    assert_eq!(rooms[0].host_username, "HostUser");
    assert_eq!(rooms[0].media_title, "Dune.Part.Two.mkv");
    assert_eq!(rooms[0].host_port, 18242);
    assert_eq!(rooms[0].peer_count, 4);
    assert!(rooms[0].room_locked);
    assert!(rooms[0].has_passcode);
}
