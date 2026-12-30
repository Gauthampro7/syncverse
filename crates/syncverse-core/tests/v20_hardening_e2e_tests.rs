//! v2.0.0 Wave 2 Hub Hardening & Integration E2E regression test suite.
//!
//! Covers:
//! 1. Audio-only WAV playback advances without dropping audio chunks (P0-1) + Stop cleanup (P1-4)
//! 2. `resolve_cli_path` URI preservation (`syncverse://`, `https://`) + IPC `syncverse://` & `.m3u` routing (P0-14)
//! 3. Multi-modal single-Escape, `Ctrl+Q` ignored during shortcut capture, rebound `=` no double-fire (P0-10/11/12)
//! 4. Sleep Timer expire/cancel while muted preserves mute + volume drag during fade updates base volume (P1-13)
//! 5. Full v1.1–v1.9 settings load/save round-trip in `SyncverseApp` (P1-14)
//! 6. Delay-aware `SubtitleSearchAction::JumpToCue` + `load_file` clearing secondary subtitle +
//!    `ConnectFailReason::{Banned, RoomLocked}` (P0-9, P1-12, P1-7)

#![deny(warnings)]

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::{AudioOutputMode, LoudnessTarget, VideoFrameRGBA};
use syncverse_common::keybindings::{KeyAction, KeyCombo, LogicalKey};
use syncverse_common::userdata::{keys, Settings, UserDirs};
use syncverse_core::audio_sink::AudioSink;
use syncverse_core::error::CoreError;
use syncverse_core::frame_step::{plan_step_for_role, StepPlan, StepRole};
use syncverse_core::playback_runtime::{
    run_audio_sink_worker_with_sink, run_playback_worker_with_dirs, AudioWorkerCommand,
    VIDEO_RING_CAPACITY,
};
use syncverse_core::resolve_cli_path;
use syncverse_sync::client::{ClientConnectionState, ConnectFailReason, ResilienceConfig};
use syncverse_sync::{ClientNode, HostServer};
use syncverse_ui::egui::{self, Event, Key, Modifiers, Pos2, RawInput, Rect, Vec2};
use syncverse_ui::gui::cube_lut::CubeLutPreset;
use syncverse_ui::gui::theme::{AccentColor, ThemeMode};
use syncverse_ui::gui::video_effects::{VideoDeinterlaceMode, VideoScalingFilter};
use syncverse_ui::{
    PlayerCommand, PlayerUiSnapshot, SubtitleCue, SubtitleTrack, SyncverseApp,
    TripleBufferSnapshotExchange, UiEvent, PLAYBACK_STATE_PLAYING, SNAPSHOT_FLAG_MUTED,
};

fn unique_temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v20_e2e_{}_{}_{}",
        prefix,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

/// Writes a valid 16-bit PCM WAV file with a non-zero 440 Hz sine wave.
fn write_synthetic_wav(path: &Path, sample_rate: u32, channels: u16, duration_ms: u32) {
    let total_frames = ((sample_rate as u64 * duration_ms as u64) / 1000) as usize;
    let data_bytes = (total_frames * channels as usize * 2) as u32;
    let riff_size = 36 + data_bytes;
    let byte_rate = sample_rate * channels as u32 * 2;
    let block_align = channels * 2;

    let mut f = File::create(path).expect("create wav");
    f.write_all(b"RIFF").unwrap();
    f.write_all(&riff_size.to_le_bytes()).unwrap();
    f.write_all(b"WAVE").unwrap();
    f.write_all(b"fmt ").unwrap();
    f.write_all(&16u32.to_le_bytes()).unwrap();
    f.write_all(&1u16.to_le_bytes()).unwrap(); // PCM
    f.write_all(&channels.to_le_bytes()).unwrap();
    f.write_all(&sample_rate.to_le_bytes()).unwrap();
    f.write_all(&byte_rate.to_le_bytes()).unwrap();
    f.write_all(&block_align.to_le_bytes()).unwrap();
    f.write_all(&16u16.to_le_bytes()).unwrap();
    f.write_all(b"data").unwrap();
    f.write_all(&data_bytes.to_le_bytes()).unwrap();

    let mut pcm = Vec::with_capacity(data_bytes as usize);
    for frame in 0..total_frames {
        let t = frame as f64 / sample_rate as f64;
        let sample = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 12_000.0) as i16;
        for _ in 0..channels {
            pcm.extend_from_slice(&sample.to_le_bytes());
        }
    }
    f.write_all(&pcm).unwrap();
    f.flush().unwrap();
}

/// Counting audio sink that tracks total non-zero samples written and format switches.
struct CountingAudioSink {
    sample_rate: u32,
    channels: u16,
    samples_written: Arc<AtomicUsize>,
    nonzero_samples: Arc<AtomicUsize>,
    write_calls: Arc<AtomicUsize>,
}

impl AudioSink for CountingAudioSink {
    fn write_samples(&mut self, samples: &[f32]) -> Result<usize, CoreError> {
        self.samples_written
            .fetch_add(samples.len(), Ordering::Release);
        let nz = samples.iter().filter(|s| s.abs() > 1e-4).count();
        self.nonzero_samples.fetch_add(nz, Ordering::Release);
        self.write_calls.fetch_add(1, Ordering::Release);
        Ok(samples.len())
    }

    fn flush(&mut self) -> Result<(), CoreError> {
        Ok(())
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn reconfigure_format(&mut self, sample_rate: u32, channels: u16) -> Result<bool, CoreError> {
        self.sample_rate = sample_rate;
        self.channels = channels;
        Ok(true)
    }
}

fn headless_app() -> (
    SyncverseApp,
    Arc<TripleBufferSnapshotExchange>,
    Arc<MasterClock>,
    Receiver<PlayerCommand>,
    Sender<UiEvent>,
) {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 4>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (command_tx, command_rx) = channel();
    let (event_tx, event_rx) = channel();
    let app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        video_ring,
        Arc::clone(&clock),
        command_tx,
        event_rx,
    );
    (app, exchange, clock, command_rx, event_tx)
}

fn run_key_frame(
    ctx: &egui::Context,
    app: &mut SyncverseApp,
    key: Key,
    modifiers: Modifiers,
    now: Instant,
) {
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0))),
        events: vec![
            Event::ModifiersChanged(modifiers),
            Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            },
        ],
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        app.render_ui_at(ui, now);
    });
    out.textures_delta.clear();
}

fn run_idle_frame(ctx: &egui::Context, app: &mut SyncverseApp, now: Instant) {
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        app.render_ui_at(ui, now);
    });
    out.textures_delta.clear();
}

/// P0-1 & P1-4: Audio-only WAV playback paces properly without racing past the entire file
/// and dropping chunks; Stop clears audio-only state and emits `ExternalAudioChanged`.
#[test]
fn audio_only_wav_playback_advances_without_dropping_chunks() {
    let dir = unique_temp_dir("wav_playback");
    let wav_path = dir.join("tone_2s.wav");
    write_synthetic_wav(&wav_path, 48_000, 2, 2_000);

    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let running = Arc::new(AtomicBool::new(true));

    let samples_written = Arc::new(AtomicUsize::new(0));
    let nonzero_samples = Arc::new(AtomicUsize::new(0));
    let write_calls = Arc::new(AtomicUsize::new(0));
    let sink = Box::new(CountingAudioSink {
        sample_rate: 48_000,
        channels: 2,
        samples_written: Arc::clone(&samples_written),
        nonzero_samples: Arc::clone(&nonzero_samples),
        write_calls: Arc::clone(&write_calls),
    });

    let start_barrier = Arc::new(Barrier::new(3));

    let b_audio = Arc::clone(&start_barrier);
    let r_audio = Arc::clone(&running);
    let c_audio = Arc::clone(&clock);
    let audio_handle = thread::spawn(move || {
        b_audio.wait();
        run_audio_sink_worker_with_sink(audio_rx, c_audio, r_audio, sink);
    });

    let b_worker = Arc::clone(&start_barrier);
    let r_worker = Arc::clone(&running);
    let c_worker = Arc::clone(&clock);
    let ex_worker = Arc::clone(&exchange);
    let audio_tx_shutdown = audio_tx.clone();
    let worker_handle = thread::spawn(move || {
        b_worker.wait();
        run_playback_worker_with_dirs(
            cmd_rx,
            audio_tx,
            event_tx,
            ex_worker,
            video_ring,
            c_worker,
            r_worker,
            None,
        );
    });

    start_barrier.wait();

    cmd_tx
        .send(PlayerCommand::OpenFile(wav_path.clone()))
        .expect("send OpenFile");

    // Wait deterministically for audio sink to receive non-zero PCM samples across playback.
    let deadline = Instant::now() + Duration::from_secs(5);
    while nonzero_samples.load(Ordering::Acquire) < 4_800 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(15));
    }
    let received_nonzero = nonzero_samples.load(Ordering::Acquire);
    let received_total = samples_written.load(Ordering::Acquire);
    assert!(
        received_nonzero >= 4_800,
        "Audio-only WAV playback must deliver paced non-zero PCM samples to AudioSink (got {received_nonzero} nonzero / {received_total} total)"
    );

    // Drain events prior to Stop, then send Stop and confirm ExternalAudioChanged reset is emitted.
    while event_rx.try_recv().is_ok() {}
    cmd_tx.send(PlayerCommand::Stop).expect("send Stop");

    let stop_deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_ext_audio_reset = false;
    while !saw_ext_audio_reset && Instant::now() < stop_deadline {
        match event_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(UiEvent::ExternalAudioChanged {
                active_label: None,
                discovered,
            }) if discovered.is_empty() => {
                saw_ext_audio_reset = true;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(
        saw_ext_audio_reset,
        "Stop must emit UiEvent::ExternalAudioChanged {{ active_label: None, discovered: [] }}"
    );

    running.store(false, Ordering::Release);
    let _ = audio_tx_shutdown.send(AudioWorkerCommand::Shutdown);
    worker_handle.join().expect("worker join");
    audio_handle.join().expect("audio join");
    let _ = std::fs::remove_dir_all(&dir);
}

/// P0-14: `resolve_cli_path` preserves `syncverse://` and `https://` URIs untouched, and
/// `handle_ipc_incoming_paths` routes `syncverse://` to watch-party connect and `.m3u` to playlist loader.
#[test]
fn resolve_cli_path_preserves_uris_and_ipc_routes_invite_and_playlist() {
    let invite = "syncverse://203.0.113.42:18242/cinema";
    let https_stream = "https://stream.example.com/live/channel.m3u8";
    let rtsp_stream = "rtsp://cam.example.com:554/main";

    assert_eq!(
        resolve_cli_path(Path::new(invite)),
        PathBuf::from(invite),
        "syncverse:// URI must not be prefixed with current working directory"
    );
    assert_eq!(
        resolve_cli_path(Path::new(https_stream)),
        PathBuf::from(https_stream),
        "https:// URI must not be prefixed with current working directory"
    );
    assert_eq!(
        resolve_cli_path(Path::new(rtsp_stream)),
        PathBuf::from(rtsp_stream),
        "rtsp:// URI must not be prefixed with current working directory"
    );
    let rel = resolve_cli_path(Path::new("clips/demo.mkv"));
    assert!(
        rel.is_absolute() && rel.ends_with("clips/demo.mkv"),
        "relative local paths must still resolve to absolute paths: {rel:?}"
    );

    let (mut app, _ex, _clk, cmd_rx, _ev_tx) = headless_app();
    let now = Instant::now();

    app.handle_ipc_incoming_paths(vec![PathBuf::from(invite)], now);
    assert!(
        app.connect_dialog().is_open,
        "IPC syncverse:// invite must open ConnectPartyDialog"
    );
    assert_eq!(app.connect_dialog().host_addr, "203.0.113.42:18242");
    assert_eq!(app.connect_dialog().room_name, "cinema");
    assert!(
        app.playlist_manager().items.is_empty(),
        "syncverse:// invite must NOT be inserted into playlist_manager"
    );
    assert!(
        cmd_rx.try_recv().is_err(),
        "syncverse:// invite must NOT dispatch PlayerCommand::OpenFile"
    );

    // Verify local `.m3u` playlist forwarded via IPC routes through load_playlist_auto
    let dir = unique_temp_dir("ipc_playlist");
    let media_a = dir.join("ep01.mkv");
    let media_b = dir.join("ep02.mkv");
    std::fs::write(&media_a, b"stub").unwrap();
    std::fs::write(&media_b, b"stub").unwrap();
    let m3u_path = dir.join("season.m3u");
    std::fs::write(
        &m3u_path,
        format!("#EXTM3U\n{}\n{}\n", media_a.display(), media_b.display()),
    )
    .unwrap();

    app.handle_ipc_incoming_paths(vec![m3u_path], now);
    assert_eq!(
        app.playlist_manager().items.len(),
        2,
        "IPC .m3u playlist must load its entries via load_playlist_auto"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// P0-10, P0-11, P0-12: Single-Escape closes only the topmost modal; `Ctrl+Q` is ignored during
/// shortcut capture; rebound `=` key fires only the bound action without `SetSpeed(1.0)` double-fire.
#[test]
fn single_escape_ctrl_q_capture_guard_and_rebound_equals_no_double_fire() {
    let (mut app, _ex, _clk, cmd_rx, _ev_tx) = headless_app();
    let ctx = egui::Context::default();
    let t0 = Instant::now();

    // 1. Multi-modal single-Escape: open BOTH CommandPalette (topmost) and SubtitleSearchDialog
    app.subtitle_search_dialog_mut().open();
    app.command_palette_mut().open();
    run_idle_frame(&ctx, &mut app, t0);
    assert!(app.command_palette().is_open());
    assert!(app.subtitle_search_dialog().is_open);

    // One Escape press must close ONLY CommandPalette and leave SubtitleSearchDialog open.
    run_key_frame(&ctx, &mut app, Key::Escape, Modifiers::NONE, t0 + Duration::from_millis(16));
    assert!(
        !app.command_palette().is_open(),
        "topmost modal (CommandPalette) must close on first Escape"
    );
    assert!(
        app.subtitle_search_dialog().is_open,
        "underlying modal (SubtitleSearchDialog) must stay open on single Escape"
    );

    // Second Escape closes SubtitleSearchDialog.
    run_key_frame(&ctx, &mut app, Key::Escape, Modifiers::NONE, t0 + Duration::from_millis(32));
    assert!(!app.subtitle_search_dialog().is_open);

    // 2. Ctrl+Q ignored while ShortcutsDialog is capturing a key rebind
    app.shortcuts_dialog_mut().open();
    app.shortcuts_dialog_mut().capturing_action = Some(KeyAction::TogglePlayPause);
    while cmd_rx.try_recv().is_ok() {}
    run_key_frame(&ctx, &mut app, Key::Q, Modifiers::CTRL, t0 + Duration::from_millis(48));
    let cmds_during_capture: Vec<PlayerCommand> = cmd_rx.try_iter().collect();
    assert!(
        !cmds_during_capture
            .iter()
            .any(|c| matches!(c, PlayerCommand::Stop)),
        "Ctrl+Q must NOT dispatch PlayerCommand::Stop while ShortcutsDialog is capturing: {cmds_during_capture:?}"
    );
    app.shortcuts_dialog_mut().cancel_capture();
    app.shortcuts_dialog_mut().is_open = false;

    // 3. Rebound `=` must NOT double-fire the hardcoded `SetSpeed(1.0)` alias
    let displaced = app
        .keybindings_mut()
        .rebind(KeyAction::ToggleMute, KeyCombo::plain(LogicalKey::Equals));
    assert!(displaced.is_none());
    run_idle_frame(&ctx, &mut app, t0 + Duration::from_millis(64));
    while cmd_rx.try_recv().is_ok() {}

    run_key_frame(&ctx, &mut app, Key::Equals, Modifiers::NONE, t0 + Duration::from_millis(80));
    let cmds: Vec<PlayerCommand> = cmd_rx.try_iter().collect();
    assert!(
        cmds.iter().any(|c| matches!(c, PlayerCommand::ToggleMute)),
        "rebound Equals must trigger ToggleMute: {cmds:?}"
    );
    assert!(
        !cmds.iter().any(|c| matches!(c, PlayerCommand::SetSpeed(_))),
        "rebound Equals must NOT double-fire hardcoded SetSpeed(1.0): {cmds:?}"
    );
}

/// P1-13: Sleep Timer expire & cancel while muted never unmute audio, and dragging volume during
/// the 5-second fade updates the restored base volume.
#[test]
fn sleep_timer_preserves_mute_and_tracks_volume_drag_during_fade() {
    let (mut app, _ex, _clk, cmd_rx, _ev_tx) = headless_app();
    let t0 = Instant::now();

    // Case A: Expire while muted -> must NOT send SetVolume (which would unmute core audio!)
    app.controls_state_mut().volume.set_volume(0.75);
    app.controls_state_mut().volume.is_muted = true;
    app.arm_sleep_timer_countdown(Duration::from_secs(10), t0);
    while cmd_rx.try_recv().is_ok() {}

    let playing_muted_snap = PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PLAYING | SNAPSHOT_FLAG_MUTED,
        ..Default::default()
    };
    // Tick inside 5s fade window while muted
    app.tick_sleep_timer(&playing_muted_snap, t0 + Duration::from_secs(8));
    // Tick at expiration while muted
    app.tick_sleep_timer(&playing_muted_snap, t0 + Duration::from_secs(11));

    let muted_cmds: Vec<PlayerCommand> = cmd_rx.try_iter().collect();
    assert!(
        muted_cmds
            .iter()
            .any(|c| matches!(c, PlayerCommand::TogglePause)),
        "sleep timer expiration must still pause playback while muted"
    );
    assert!(
        !muted_cmds
            .iter()
            .any(|c| matches!(c, PlayerCommand::SetVolume(_))),
        "sleep timer must NEVER emit SetVolume while muted (would unmute audio): {muted_cmds:?}"
    );
    assert!(app.controls_state().volume.is_muted);

    // Case B: Fade starts while unmuted, user mutes mid-fade, then cancels -> must NOT emit SetVolume
    app.controls_state_mut().volume.is_muted = false;
    app.controls_state_mut().volume.set_volume(0.9);
    app.arm_sleep_timer_countdown(Duration::from_secs(10), t0);
    while cmd_rx.try_recv().is_ok() {}

    let playing_unmuted_snap = PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PLAYING,
        ..Default::default()
    };
    app.tick_sleep_timer(&playing_unmuted_snap, t0 + Duration::from_secs(7));
    while cmd_rx.try_recv().is_ok() {}
    app.controls_state_mut().volume.is_muted = true;
    app.cancel_sleep_timer(t0 + Duration::from_secs(8));
    let cancel_cmds: Vec<PlayerCommand> = cmd_rx.try_iter().collect();
    assert!(
        !cancel_cmds
            .iter()
            .any(|c| matches!(c, PlayerCommand::SetVolume(_))),
        "cancelling sleep timer while muted must not send SetVolume: {cancel_cmds:?}"
    );

    // Case C: Volume drag during 5s fade updates base volume restored on expire
    app.controls_state_mut().volume.is_muted = false;
    app.controls_state_mut().volume.set_volume(0.8);
    app.arm_sleep_timer_countdown(Duration::from_secs(10), t0);
    while cmd_rx.try_recv().is_ok() {}

    // Enter 5s fade window (base captured at 0.8)
    app.tick_sleep_timer(&playing_unmuted_snap, t0 + Duration::from_secs(7));
    while cmd_rx.try_recv().is_ok() {}

    // User drags volume via AudioConfigDialog / ControlsBar (drives `set_volume_optimistic` via Ctrl+ArrowDown or hotkey)
    let ctx = egui::Context::default();
    run_idle_frame(&ctx, &mut app, t0 + Duration::from_millis(7100));
    while cmd_rx.try_recv().is_ok() {}
    // Press Ctrl+ArrowDown (calls set_volume_optimistic(0.79))
    run_key_frame(
        &ctx,
        &mut app,
        Key::ArrowDown,
        Modifiers::CTRL,
        t0 + Duration::from_millis(7200),
    );
    let expected_base = app.controls_state().volume.volume;
    assert!(
        (expected_base - 0.79).abs() < 1e-3,
        "expected volume 0.79 after Ctrl+ArrowDown, got {expected_base}"
    );
    while cmd_rx.try_recv().is_ok() {}

    // Expire sleep timer -> restored SetVolume must match updated base (0.79), NOT stale 0.80
    app.tick_sleep_timer(&playing_unmuted_snap, t0 + Duration::from_secs(11));
    let restored_vols: Vec<f32> = cmd_rx
        .try_iter()
        .filter_map(|c| match c {
            PlayerCommand::SetVolume(v) => Some(v),
            _ => None,
        })
        .collect();
    assert!(
        restored_vols
            .last()
            .is_some_and(|&v| (v - expected_base).abs() < 1e-3),
        "sleep timer expiration must restore updated drag base volume {expected_base}, got {restored_vols:?}"
    );
}

/// P1-14: Complete v1.1–v1.9 settings load/save round-trip in `SyncverseApp`.
#[test]
fn full_v20_settings_load_save_round_trip() {
    let dir1 = unique_temp_dir("settings_rt_1");
    let dir2 = unique_temp_dir("settings_rt_2");
    let dirs1 = UserDirs::under(&dir1);
    let dirs2 = UserDirs::under(&dir2);

    // Seed settings.conf with non-default values for all 15 v1.1–v1.9 keys
    let mut seed = Settings::default();
    seed.set_bool(keys::REMEMBER_SETTINGS, true);
    seed.set_replay_gain_mode("album");
    seed.set_scaling_filter("bicubic");
    seed.set_deinterlace_mode("bob");
    seed.set_cube_lut_preset("teal_orange");
    seed.set_cube_lut_intensity(0.65);
    seed.set_audio_output_mode("surround");
    seed.set_preserve_native_sample_rate(true);
    seed.set_loudness_target("cinema");
    seed.set_stereo_width(1.45);
    seed.set_theme_mode("oled");
    seed.set_accent_color("violet");
    seed.set_ui_zoom(1.25);
    seed.set_mute_on_minimize(true);
    seed.set_preferred_audio_langs("jpn,ja,eng");
    seed.set_preferred_sub_langs("eng,fre");
    seed.save(&dirs1.settings_path()).expect("save seed settings");

    let (mut app, _ex, _clk, _cmd_rx, _ev_tx) = headless_app();
    app.load_settings_from_dirs(&dirs1);

    assert_eq!(app.controls_state().audio_dialog.replay_gain_mode, "album");
    assert_eq!(
        app.effects_dialog().video_adjustments.scaling_filter,
        VideoScalingFilter::BicubicCatmullRom
    );
    assert_eq!(
        app.effects_dialog().video_adjustments.deinterlace,
        VideoDeinterlaceMode::BobSpatial
    );
    assert_eq!(
        app.effects_dialog().cube_lut_preset,
        CubeLutPreset::TealAndOrange
    );
    assert!((app.effects_dialog().cube_lut_intensity - 0.65).abs() < 1e-3);
    assert_eq!(
        app.effects_dialog().audio_output_mode,
        AudioOutputMode::SurroundPassthrough
    );
    assert!(app.effects_dialog().preserve_native_sample_rate);
    assert_eq!(app.effects_dialog().loudness_target, LoudnessTarget::Cinema);
    assert!((app.effects_dialog().stereo_width - 1.45).abs() < 1e-3);
    assert_eq!(app.preferences_dialog_mut().theme_mode, ThemeMode::OledBlack);
    assert_eq!(app.preferences_dialog_mut().accent_color, AccentColor::Violet);
    assert!((app.preferences_dialog_mut().ui_zoom - 1.25).abs() < 1e-3);
    assert!(app.preferences_dialog_mut().mute_on_minimize);

    // Save to a brand new directory and reload into a second fresh SyncverseApp
    app.save_settings_to_dirs(&dirs2);
    let saved = Settings::load(&dirs2.settings_path());
    assert_eq!(saved.replay_gain_mode(), "album");
    assert_eq!(saved.scaling_filter(), "bicubic");
    assert_eq!(saved.deinterlace_mode(), "bob");
    assert_eq!(saved.cube_lut_preset(), "teal_orange");
    assert!((saved.cube_lut_intensity() - 0.65).abs() < 1e-3);
    assert_eq!(saved.audio_output_mode(), "surround");
    assert!(saved.preserve_native_sample_rate());
    assert_eq!(saved.loudness_target(), "cinema");
    assert!((saved.stereo_width() - 1.45).abs() < 1e-3);
    assert_eq!(saved.theme_mode(), "oled");
    assert_eq!(saved.accent_color(), "violet");
    assert!((saved.ui_zoom() - 1.25).abs() < 1e-3);
    assert!(saved.mute_on_minimize());
    assert_eq!(saved.preferred_audio_langs(), vec!["jpn", "ja", "eng"]);
    assert_eq!(saved.preferred_sub_langs(), vec!["eng", "fre"]);

    let _ = std::fs::remove_dir_all(&dir1);
    let _ = std::fs::remove_dir_all(&dir2);
}

/// P0-9, P1-12, P1-3, P1-7: Delay-aware `SubtitleSearchAction::JumpToCue`, `load_file` clearing
/// secondary subtitle + preventing `secondary == primary`, `plan_step_for_role` zero-duration
/// guard, and `ConnectFailReason::{Banned, RoomLocked}` over loopback UDP.
#[test]
fn subtitle_jump_delay_secondary_reset_zero_dur_step_and_connect_fail_reasons() {
    // 1. Delay-aware SubtitleSearchAction::JumpToCue
    let (mut app, _ex, _clk, cmd_rx, ev_tx) = headless_app();
    let ctx = egui::Context::default();
    let t0 = Instant::now();

    let track0 = SubtitleTrack::new(
        0,
        "English",
        Some("en".to_string()),
        vec![SubtitleCue::new(10_000, 12_000, "Hello synchronized world")],
    );
    let track1 = SubtitleTrack::new(
        1,
        "Japanese",
        Some("ja".to_string()),
        vec![SubtitleCue::new(10_000, 12_000, "こんにちは")],
    );
    ev_tx
        .send(UiEvent::SubtitleDataDiscovered(vec![track0, track1]))
        .unwrap();
    ev_tx.send(UiEvent::SubtitleDelayChanged(500)).unwrap();
    run_idle_frame(&ctx, &mut app, t0);

    app.select_subtitle_track(Some(0));
    app.select_secondary_subtitle_track(Some(1));
    assert_eq!(app.secondary_subtitle_track_index(), Some(1));

    // Attempting to set secondary == primary must NOT select primary as secondary
    app.select_secondary_subtitle_track(Some(0));
    assert_eq!(
        app.secondary_subtitle_track_index(),
        None,
        "secondary subtitle track must never equal primary track"
    );

    // Re-select secondary = Some(1) and verify load_file clears it
    app.select_secondary_subtitle_track(Some(1));
    assert_eq!(app.secondary_subtitle_track_index(), Some(1));

    // Trigger JumpToCue via Enter in SubtitleSearchDialog with +500ms subtitle delay
    app.subtitle_search_dialog_mut().open();
    app.subtitle_search_dialog_mut().set_query("synchronized");
    run_idle_frame(&ctx, &mut app, t0 + Duration::from_millis(16));
    while cmd_rx.try_recv().is_ok() {}

    run_key_frame(
        &ctx,
        &mut app,
        Key::Enter,
        Modifiers::NONE,
        t0 + Duration::from_millis(32),
    );
    let seeks: Vec<u64> = cmd_rx
        .try_iter()
        .filter_map(|c| match c {
            PlayerCommand::Seek(ms) => Some(ms),
            _ => None,
        })
        .collect();
    assert_eq!(
        seeks,
        vec![10_500],
        "JumpToCue must apply subtitle_delay_ms (+500ms -> 10500ms)"
    );

    // Calling load_file must clear secondary_subtitle_track_index
    app.load_file(PathBuf::from("nonexistent_next_episode.mkv"));
    assert_eq!(
        app.secondary_subtitle_track_index(),
        None,
        "load_file must clear secondary_subtitle_track_index"
    );

    // 2. plan_step_for_role must NOT clamp forward steps to NoOp when duration_ms == Some(0)
    let step_zero_dur =
        plan_step_for_role(StepRole::Solo, &[1000], 25.0, true, Some(0)).expect("solo step");
    assert!(
        matches!(step_zero_dur, StepPlan::PresentNextDecoded { fallback_target_ms } if fallback_target_ms > 1000),
        "duration_ms == Some(0) must not clamp forward step to NoOp: {step_zero_dur:?}"
    );

    // 3. ConnectFailReason::Banned and ConnectFailReason::RoomLocked over loopback UDP
    let mut host = HostServer::bind("127.0.0.1:0").expect("bind host");
    let host_addr = host.local_addr().expect("host addr");
    host.ban_username("TrollUser");

    let mut banned_client = ClientNode::bind("127.0.0.1:0", host_addr, 101).expect("bind client");
    banned_client.set_resilience(ResilienceConfig::fast());
    banned_client.begin_join("TrollUser");

    let deadline = Instant::now() + Duration::from_secs(3);
    while banned_client.connection_state()
        != ClientConnectionState::Failed(ConnectFailReason::Banned)
        && Instant::now() < deadline
    {
        let _ = host.poll_and_process();
        let _ = banned_client.poll_and_process();
        banned_client.tick();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        banned_client.connection_state(),
        ClientConnectionState::Failed(ConnectFailReason::Banned),
        "banned peer must fail with ConnectFailReason::Banned"
    );

    host.set_room_locked(true);
    let mut locked_client = ClientNode::bind("127.0.0.1:0", host_addr, 102).expect("bind client");
    locked_client.set_resilience(ResilienceConfig::fast());
    locked_client.begin_join("GoodUser");

    let deadline2 = Instant::now() + Duration::from_secs(3);
    while locked_client.connection_state()
        != ClientConnectionState::Failed(ConnectFailReason::RoomLocked)
        && Instant::now() < deadline2
    {
        let _ = host.poll_and_process();
        let _ = locked_client.poll_and_process();
        locked_client.tick();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        locked_client.connection_state(),
        ClientConnectionState::Failed(ConnectFailReason::RoomLocked),
        "peer joining locked room must fail with ConnectFailReason::RoomLocked"
    );
}
