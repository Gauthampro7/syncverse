//! Deterministic v1.6.0 Wave 2 cross-crate integration tests.
//!
//! Strictly adheres to `AGENTS.md` §4.7 (2-vCPU CI anti-flake invariants):
//! - Explicit anchored `Instant` timestamps for deterministic UI frames and sleep timer math.
//! - Bounded polling loops with generous deadlines instead of blind `thread::sleep`.
//! - Isolated `TempDirGuard` directories with zero mutation of user `$HOME`.

#![deny(warnings)]

use std::f32::consts::TAU;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::audio::AudioOutputMode;
use syncverse_codecs::{PlanarPixelFormat, VideoFramePlanar, VideoFrameRGBA};
use syncverse_common::userdata::UserDirs;
use syncverse_common::{ChapterSkipPolicy, SleepTimerMode};
use syncverse_core::playback_runtime::{
    run_playback_worker_with_dirs, AudioWorkerCommand, VIDEO_RING_CAPACITY,
};
use syncverse_demux::MediaChapter;
use syncverse_ui::egui::{
    self, epaint::ClippedShape, vec2, Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape,
};
use syncverse_ui::event::PartyConnectionState;
use syncverse_ui::gui::cube_lut::{CubeLut3D, CubeLutPreset};
use syncverse_ui::gui::effects_dialog::{EffectsAction, EffectsDialog, EffectsTab};
use syncverse_ui::gui::gpu_video::{
    sdr_bt709_colorimetry, GpuVideoPresenter, GpuVideoResources, ToneMapOperator,
    VideoShaderUniforms, GPU_VIDEO_WGSL,
};
use syncverse_ui::gui::sidebar::SidebarState;
use syncverse_ui::gui::video_effects::VideoColorAdjustments;
use syncverse_ui::sync_graph::SyncTelemetrySample;
use syncverse_ui::wgpu;
use syncverse_ui::{
    PlayerCommand, PlayerUiSnapshot, RoomMember, SyncverseApp, TripleBufferSnapshotExchange,
    UiEvent, PLAYBACK_STATE_PLAYING,
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "syncverse_v16_wire_{prefix}_{}_{}",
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

/// Synthesizes a valid RIFF/WAVE 16-bit PCM stereo audio file at `path`.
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
        let sample = (TAU * freq_hz * t).sin() * 0.45;
        let s16 = (sample * i16::MAX as f32).round() as i16;
        for _ in 0..channels {
            buf.extend_from_slice(&s16.to_le_bytes());
        }
    }

    fs::write(path, &buf).expect("write synthetic WAV file");
}

fn poll_ready_or_spin<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = TaskContext::from_waker(waker);
    loop {
        if let Poll::Ready(val) = fut.as_mut().poll(&mut cx) {
            return val;
        }
        thread::yield_now();
    }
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

fn collect_events_until<F>(rx: &Receiver<UiEvent>, timeout: Duration, mut done: F) -> Vec<UiEvent>
where
    F: FnMut(&UiEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_millis(25))) {
            Ok(ev) => {
                let stop = done(&ev);
                out.push(ev);
                if stop {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    out
}

fn drain_commands(rx: &Receiver<PlayerCommand>) -> Vec<PlayerCommand> {
    let mut cmds = Vec::new();
    while let Ok(c) = rx.try_recv() {
        cmds.push(c);
    }
    cmds
}

fn run_app_frame(
    ctx: &egui::Context,
    app: &mut SyncverseApp,
    size: egui::Vec2,
    events: Vec<Event>,
) -> Vec<ClippedShape> {
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
        events,
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        app.render_ui(ui);
    });
    out.textures_delta.clear();
    out.shapes
}

// =============================================================================
// 1. External Audio Track Playback, Auto-Discovery & Clear/Revert Wiring
// =============================================================================

#[test]
fn test_v16_external_audio_discovery_load_seek_and_clear_wiring() {
    let temp = TempDirGuard::new("ext_audio_wire");
    let primary_wav = temp.path().join("Episode01.wav");
    let sibling_en_wav = temp.path().join("Episode01.en.wav");
    let sibling_comm_wav = temp.path().join("Episode01.commentary.wav");

    write_synthetic_wav(&primary_wav, 48_000, 2, 2.0, 220.0);
    write_synthetic_wav(&sibling_en_wav, 44_100, 2, 2.0, 440.0);
    write_synthetic_wav(&sibling_comm_wav, 48_000, 1, 2.0, 660.0);

    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let (ev_tx, ev_rx) = channel::<UiEvent>();
    let running = Arc::new(AtomicBool::new(true));
    let dirs = temp.user_dirs();

    let worker = {
        let exchange = Arc::clone(&exchange);
        let video_ring = Arc::clone(&video_ring);
        let clock = Arc::clone(&clock);
        let running = Arc::clone(&running);
        thread::spawn(move || {
            run_playback_worker_with_dirs(
                cmd_rx,
                audio_tx,
                ev_tx,
                exchange,
                video_ring,
                clock,
                running,
                Some(dirs),
            );
        })
    };

    // 1. Open primary file -> worker auto-discovers sibling external audio tracks
    cmd_tx.send(PlayerCommand::OpenFile(primary_wav.clone())).unwrap();
    let open_events = collect_events_until(&ev_rx, Duration::from_secs(5), |ev| {
        matches!(ev, UiEvent::ExternalAudioChanged { .. })
    });
    let discovered_ev = open_events
        .iter()
        .find_map(|ev| match ev {
            UiEvent::ExternalAudioChanged {
                active_label,
                discovered,
            } => Some((active_label.clone(), discovered.clone())),
            _ => None,
        })
        .expect("OpenFile must emit UiEvent::ExternalAudioChanged with sibling tracks");
    assert!(discovered_ev.0.is_none());
    assert_eq!(discovered_ev.1.len(), 2, "expected 2 discovered sibling WAVs");

    // 2. Load external audio track (44.1 kHz sibling) with Hi-Res preservation enabled
    cmd_tx
        .send(PlayerCommand::SetPreserveNativeSampleRate(true))
        .unwrap();
    cmd_tx
        .send(PlayerCommand::LoadExternalAudio(sibling_en_wav.clone()))
        .unwrap();
    let load_events = collect_events_until(&ev_rx, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            UiEvent::ExternalAudioChanged {
                active_label: Some(_),
                ..
            }
        )
    });
    let active_label = load_events
        .iter()
        .find_map(|ev| match ev {
            UiEvent::ExternalAudioChanged { active_label, .. } => active_label.clone(),
            _ => None,
        })
        .expect("LoadExternalAudio must emit active_label = Some(...)");
    assert!(
        active_label.contains("English"),
        "expected English label for Episode01.en.wav, got: {active_label}"
    );

    // Verify audio worker received ConfigureFormat (44_100 Hz) + TimestampedSamples from external source
    let mut saw_44100_format = false;
    let mut saw_external_samples = false;
    let audio_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < audio_deadline && !(saw_44100_format && saw_external_samples) {
        match audio_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(AudioWorkerCommand::ConfigureFormat {
                sample_rate: 44_100,
                channels: 2,
            }) => saw_44100_format = true,
            Ok(AudioWorkerCommand::TimestampedSamples { samples, .. }) if !samples.is_empty() => {
                saw_external_samples = true;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(
        saw_44100_format,
        "External audio with Hi-Res preserve must configure audio sink to native 44100 Hz"
    );
    assert!(
        saw_external_samples,
        "External audio must stream decoded PCM samples to audio sink"
    );

    // 3. Switch output mode to Mono + seek to 500 ms and confirm external audio stays synchronized
    cmd_tx
        .send(PlayerCommand::SetAudioOutputMode(AudioOutputMode::Mono))
        .unwrap();
    cmd_tx.send(PlayerCommand::Seek(500)).unwrap();
    let mut saw_mono_after_seek = false;
    let seek_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < seek_deadline && !saw_mono_after_seek {
        match audio_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(AudioWorkerCommand::ConfigureFormat { channels: 1, .. }) => {
                saw_mono_after_seek = true;
            }
            Ok(_) => {}
            Err(_) => {}
        }
    }
    assert!(
        saw_mono_after_seek,
        "SetAudioOutputMode(Mono) + Seek must reconfigure external audio sink to 1 channel"
    );

    // 4. Clear external audio -> reverts cleanly to embedded audio and clears active_label
    cmd_tx.send(PlayerCommand::ClearExternalAudio).unwrap();
    let clear_events = collect_events_until(&ev_rx, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            UiEvent::ExternalAudioChanged {
                active_label: None,
                ..
            }
        )
    });
    assert!(
        clear_events.iter().any(|ev| matches!(
            ev,
            UiEvent::ExternalAudioChanged {
                active_label: None,
                ..
            }
        )),
        "ClearExternalAudio must emit ExternalAudioChanged with active_label: None"
    );

    running.store(false, Ordering::Release);
    let _ = cmd_tx.send(PlayerCommand::Stop);
    worker.join().expect("playback worker must exit cleanly");
}

// =============================================================================
// 2. 3D Cube LUT GPU Pipeline, WGSL Compilation & EffectsDialog Wiring
// =============================================================================

#[test]
fn test_v16_cube_lut_wgsl_gpu_presenter_and_effects_dialog_wiring() {
    // 1. WGSL structural checks + 16-byte std140 uniform layout
    assert!(GPU_VIDEO_WGSL.contains("@group(0) @binding(5) var tex_lut: texture_2d<f32>;"));
    assert!(GPU_VIDEO_WGSL.contains("fn sample_cube_lut_3d("));
    assert!(GPU_VIDEO_WGSL.contains("if (lut_intensity > 0.0 && lut_size >= 2.0)"));
    assert_eq!(
        std::mem::size_of::<VideoShaderUniforms>(),
        VideoShaderUniforms::SIZE_BYTES
    );
    assert_eq!(VideoShaderUniforms::SIZE_BYTES % 16, 0);

    // 2. Live wgpu / Naga compilation + RenderPipeline creation with binding 5 (`tex_lut`)
    let instance = wgpu::Instance::default();
    let adapter = poll_ready_or_spin(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .or_else(|_| {
        poll_ready_or_spin(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: true,
            ..Default::default()
        }))
    });

    if let Ok(adapter) = adapter {
        if let Ok((device, _queue)) =
            poll_ready_or_spin(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        {
            let res = GpuVideoResources::new(&device, wgpu::TextureFormat::Bgra8UnormSrgb);
            assert!(res.target_is_srgb());
        }
    }

    // 3. Uniform packing + GpuVideoPresenter generation caching & CPU fallback LUT grading
    let lut = Arc::new(
        CubeLutPreset::MonochromeNoir
            .generate_lut()
            .expect("MonochromeNoir preset LUT"),
    );
    let mut frame = VideoFramePlanar::new(
        4,
        4,
        100,
        1,
        PlanarPixelFormat::Yuv420p8,
        sdr_bt709_colorimetry(),
    );
    // Vivid colored frame (non-neutral Cb/Cr)
    frame.y_plane.fill(140);
    frame.uv_plane.fill(40);
    if let Some(ref mut v) = frame.v_plane {
        v.fill(220);
    }

    let u_off = VideoShaderUniforms::from_frame(
        &frame,
        &VideoColorAdjustments::default(),
        ToneMapOperator::None,
        false,
    );
    assert_eq!(u_off.lut_params, [0.0, 0.0, 0.0, 0.0]);

    let u_on = u_off.with_cube_lut(Some(&lut), 0.75);
    assert_eq!(u_on.lut_params[0], lut.size as f32);
    assert!((u_on.lut_params[1] - 0.75).abs() < 1e-5);

    let mut presenter = GpuVideoPresenter::new(false);
    assert_eq!(presenter.lut_generation(), 0);
    presenter.set_cube_lut(Some(Arc::clone(&lut)), 1.0);
    let gen1 = presenter.lut_generation();
    assert_eq!(gen1, 1);

    // Changing only intensity MUST NOT bump lut_generation (zero GPU texture re-upload)
    presenter.set_cube_lut(Some(Arc::clone(&lut)), 0.5);
    assert_eq!(presenter.lut_generation(), gen1);

    // Switching to another LUT MUST bump lut_generation
    let warm = Arc::new(
        CubeLutPreset::WarmCinema2383
            .generate_lut()
            .expect("WarmCinema2383 preset LUT"),
    );
    presenter.set_cube_lut(Some(warm), 0.8);
    assert_eq!(presenter.lut_generation(), gen1 + 1);

    // 4. EffectsDialog preset emission -> SyncverseApp -> VideoViewport CPU fallback & screenshot
    let mut dlg = EffectsDialog::new();
    dlg.open(EffectsTab::Video);
    let action = dlg.set_cube_lut_preset(CubeLutPreset::MonochromeNoir);
    assert!(dlg.has_active_effects());
    match action {
        EffectsAction::CubeLutChanged {
            lut: Some(emitted_lut),
            intensity,
            label: Some(lbl),
        } => {
            assert_eq!(lbl, "Monochrome Noir");
            assert!((intensity - 1.0).abs() < 1e-5);

            let ctx = egui::Context::default();
            let (mut app, _exchange, _ev_tx, _cmd_rx) = make_headless_app();
            app.viewport_mut().upload_planar_frame(Arc::new(frame));
            let before = app.viewport().capture_frame().expect("capture before LUT");
            // Non-grayscale source pixel (R != B)
            assert_ne!(before.data[0], before.data[2]);

            app.viewport_mut()
                .set_cube_lut(&ctx, Some(emitted_lut), intensity);
            let after = app.viewport().capture_frame().expect("capture after LUT");
            // Monochrome Noir forces R == G == B (within 1 LSB rounding)
            assert!(
                after.data[0].abs_diff(after.data[1]) <= 1
                    && after.data[1].abs_diff(after.data[2]) <= 1,
                "Monochrome Noir LUT must produce grayscale pixels, got {:?}",
                &after.data[0..3]
            );
        }
        other => panic!("Expected EffectsAction::CubeLutChanged(Some), got {other:?}"),
    }

    // Verify custom .cube parsing round-trip via CubeLut3D::parse + set_custom_cube_lut
    let custom_cube = CubeLut3D::parse(
        "TITLE \"Test Custom\"\nLUT_3D_SIZE 2\n\
         0 0 0\n1 0 0\n0 1 0\n1 1 0\n\
         0 0 1\n1 0 1\n0 1 1\n1 1 1\n",
    )
    .expect("valid 2x2x2 cube");
    let custom_action = dlg.set_custom_cube_lut(Arc::new(custom_cube), "Test Custom".to_string());
    assert!(matches!(
        custom_action,
        EffectsAction::CubeLutChanged {
            lut: Some(_),
            label: Some(_),
            ..
        }
    ));
    let cleared = dlg.clear_cube_lut();
    assert!(matches!(
        cleared,
        EffectsAction::CubeLutChanged {
            lut: None,
            label: None,
            ..
        }
    ));
}

// =============================================================================
// 3. Smart Chapter Skip Floating Pill + Sleep Timer Fade & Pause
// =============================================================================

#[test]
fn test_v16_smart_chapter_skip_pill_click_to_seek_and_sleep_timer_fade() {
    let ctx = egui::Context::default();
    let (mut app, exchange, ev_tx, cmd_rx) = make_headless_app();

    // Deliver container chapters including an skippable Intro [10s..95s]
    ev_tx
        .send(UiEvent::ChaptersDiscovered(vec![
            MediaChapter {
                id: 0,
                start_ms: 0,
                end_ms: 10_000,
                title: "Cold Open".to_string(),
            },
            MediaChapter {
                id: 1,
                start_ms: 10_000,
                end_ms: 95_000,
                title: "Opening Theme".to_string(),
            },
            MediaChapter {
                id: 2,
                start_ms: 95_000,
                end_ms: 1_200_000,
                title: "Main Episode".to_string(),
            },
        ]))
        .unwrap();

    // Publish playing snapshot positioned inside Intro (25_000 ms)
    let playing_snap = PlayerUiSnapshot {
        media_position_pts: 25_000 * 1_000_000,
        media_duration_pts: 1_200_000 * 1_000_000,
        playback_state: PLAYBACK_STATE_PLAYING,
        ..Default::default()
    };
    exchange.publish(playing_snap);

    // Frame 1-2: evaluates chapters -> egui commits RIGHT_BOTTOM Area layout and paints "⏭ Skip Intro" pill
    let _ = run_app_frame(&ctx, &mut app, vec2(1280.0, 720.0), Vec::new());
    let shapes = run_app_frame(&ctx, &mut app, vec2(1280.0, 720.0), Vec::new());
    let prompt = app
        .active_chapter_skip_prompt()
        .expect("Skip Intro prompt must be active inside Intro chapter");
    assert_eq!(prompt.label, "⏭ Skip Intro");
    assert_eq!(prompt.end_ms, 95_000);

    let pill_center = find_text_center(&shapes, "Skip Intro")
        .expect("Floating '⏭ Skip Intro' pill text must be rendered");

    // Frame 2: click the floating pill -> dispatches PlayerCommand::Seek(95_000) & dismisses prompt
    let _ = run_app_frame(&ctx, &mut app, vec2(1280.0, 720.0), click_events(pill_center));
    let cmds = drain_commands(&cmd_rx);
    assert!(
        cmds.contains(&PlayerCommand::Seek(95_000)),
        "Clicking Skip Intro pill must emit PlayerCommand::Seek(95_000), got {cmds:?}"
    );
    assert!(
        app.active_chapter_skip_prompt().is_none(),
        "Prompt must clear after clicking Skip Intro"
    );

    // Verify AutoSkipSolo falls back to Prompt in Watch Parties (never disrupts room sync)
    app.controls_state_mut().pending_seek_ms = None;
    app.set_chapter_skip_policy(ChapterSkipPolicy::AutoSkipSolo);
    app.sidebar_state_mut().members = vec![
        RoomMember::new("Alice".to_string(), true, false, 15.0),
        RoomMember::new("Bob".to_string(), false, true, 20.0),
    ];
    ev_tx
        .send(UiEvent::ChaptersDiscovered(vec![MediaChapter {
            id: 1,
            start_ms: 10_000,
            end_ms: 95_000,
            title: "OP1".to_string(),
        }]))
        .unwrap();
    let _ = run_app_frame(&ctx, &mut app, vec2(1280.0, 720.0), Vec::new());
    let party_cmds = drain_commands(&cmd_rx);
    assert!(
        !party_cmds.iter().any(|c| matches!(c, PlayerCommand::Seek(_))),
        "AutoSkipSolo must NOT auto-seek during an active Watch Party"
    );
    assert!(
        app.active_chapter_skip_prompt().is_some(),
        "AutoSkipSolo must fall back to manual prompt in Watch Party"
    );

    // --- Sleep Timer deterministic countdown, 5s smooth fade-out, pause & base volume restore ---
    let t0 = Instant::now();
    app.controls_state_mut().volume.set_volume(0.8);
    app.arm_sleep_timer_countdown(Duration::from_secs(10), t0);
    assert_eq!(
        app.sleep_timer().mode(),
        SleepTimerMode::Countdown { duration_secs: 10 }
    );
    assert!(app.controls_state().sleep_timer_badge.is_some());

    // At t0 + 2s (8s remaining, outside 5s fade window): no fade SetVolume emitted yet
    app.tick_sleep_timer(&playing_snap, t0 + Duration::from_secs(2));
    assert!(drain_commands(&cmd_rx).is_empty());

    // At t0 + 7.5s (2.5s remaining, mid-fade): smoothstep(0.5) == 0.5 -> SetVolume(~0.4)
    app.tick_sleep_timer(&playing_snap, t0 + Duration::from_millis(7_500));
    let fade_cmds = drain_commands(&cmd_rx);
    let faded_vol = fade_cmds
        .iter()
        .find_map(|c| match c {
            PlayerCommand::SetVolume(v) => Some(*v),
            _ => None,
        })
        .expect("Sleep timer must emit faded SetVolume during final 5s");
    assert!(
        (faded_vol - 0.4).abs() < 0.05,
        "Expected ~0.4 faded volume at midpoint of 5s fade from 0.8, got {faded_vol}"
    );

    // At t0 + 10.1s (expired): emits TogglePause + restores base volume 0.8 + clears badge
    app.tick_sleep_timer(&playing_snap, t0 + Duration::from_millis(10_100));
    let end_cmds = drain_commands(&cmd_rx);
    assert!(
        end_cmds.contains(&PlayerCommand::TogglePause),
        "Expired sleep timer must pause playback, got {end_cmds:?}"
    );
    assert!(
        end_cmds
            .iter()
            .any(|c| matches!(c, PlayerCommand::SetVolume(v) if (*v - 0.8).abs() < 1e-4)),
        "Expired sleep timer must restore base volume 0.8 after pausing, got {end_cmds:?}"
    );
    assert_eq!(app.sleep_timer().mode(), SleepTimerMode::Off);
    assert!(app.controls_state().sleep_timer_badge.is_none());

    // End-of-file mode: triggers on UiEvent::PlaybackEofReached and suppresses auto-advance
    app.arm_sleep_timer_eof(t0);
    assert_eq!(
        app.controls_state().sleep_timer_badge.as_deref(),
        Some("🌙 EOF")
    );
    ev_tx.send(UiEvent::PlaybackEofReached).unwrap();
    let _ = run_app_frame(&ctx, &mut app, vec2(1280.0, 720.0), Vec::new());
    assert_eq!(app.sleep_timer().mode(), SleepTimerMode::Off);
    assert!(app.controls_state().sleep_timer_badge.is_none());
}

// =============================================================================
// 4. Watch-Party Sidebar Sync Telemetry Graph (Narrow & Wide Widths + Disconnect)
// =============================================================================

#[test]
fn test_v16_watch_party_sidebar_sync_telemetry_graph_narrow_and_wide() {
    let ctx = egui::Context::default();
    let (cmd_tx, _cmd_rx) = channel::<PlayerCommand>();
    let mut sidebar = SidebarState::new();
    sidebar.is_expanded = true;
    sidebar.party_connection_state = Some(PartyConnectionState::Connected);
    sidebar.members = vec![
        RoomMember::new("Alice".to_string(), true, true, 0.0),
        RoomMember::new("Bob".to_string(), false, false, 42.0),
    ];
    sidebar.sync_transport_label = "Direct P2P".to_string();
    sidebar.sync_pll_zone_label = "Deadband".to_string();

    for i in 0..24 {
        sidebar.sync_telemetry_history.push(SyncTelemetrySample {
            rtt_ms: 35.0 + (i % 5) as f32 * 3.0,
            drift_ms: -6.0 + (i % 7) as f32 * 2.0,
            pll_rate: 1.0002,
            dispersion_ms: 5.0,
        });
    }
    assert_eq!(sidebar.sync_telemetry_history.len(), 24);

    let snap = PlayerUiSnapshot {
        network_rtt_nanos: 42_000_000,
        phase_error_nanos: 4_500_000,
        pll_speed_ratio_q16: 65536,
        peer_count: 2,
        ..Default::default()
    };

    // Render cleanly at narrow overlay drawer width (480x560), ultra-compact (480x360), and wide docked width (1280x720)
    for (w, h, expect_visible) in [
        (480.0, 560.0, true),
        (480.0, 360.0, false),
        (1280.0, 720.0, true),
    ] {
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(w, h))),
            ..Default::default()
        };
        let mut last_shapes = Vec::new();
        for _ in 0..2 {
            let mut out = ctx.run_ui(raw.clone(), |ui| {
                sidebar.show(ui, &snap, &[], &cmd_tx);
            });
            out.textures_delta.clear();
            last_shapes = out.shapes;
        }
        if expect_visible {
            let texts = collect_rendered_texts(&last_shapes);
            assert!(
                texts
                    .iter()
                    .any(|(t, _)| t.contains("Sync Telemetry Graph")),
                "Sidebar must render collapsible Sync Telemetry Graph header at {w}x{h}, got: {:?}",
                texts.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>()
            );
        }
    }

    // Verify SyncverseApp clears sync_telemetry_history on watch-party disconnect
    let (mut app, exchange, ev_tx, _cmd_rx) = make_headless_app();
    app.sidebar_state_mut().members = vec![
        RoomMember::new("Alice".to_string(), true, false, 18.0),
        RoomMember::new("Host".to_string(), false, true, 18.0),
    ];
    app.sidebar_state_mut().party_connection_state = Some(PartyConnectionState::Connected);
    exchange.publish(snap);
    let _ = run_app_frame(&ctx, &mut app, vec2(1280.0, 720.0), Vec::new());
    assert!(
        !app.sidebar_state().sync_telemetry_history.is_empty(),
        "Active watch-party frame must push live telemetry sample into SidebarState"
    );

    // Disconnect via PartyConnectionState::Closed clears history cleanly
    ev_tx
        .send(UiEvent::PartyConnectionState {
            state: PartyConnectionState::Closed,
        })
        .unwrap();
    app.sidebar_state_mut().members = vec![RoomMember::new("Alice".to_string(), true, false, 0.0)];
    let _ = run_app_frame(&ctx, &mut app, vec2(1280.0, 720.0), Vec::new());
    assert!(
        app.sidebar_state().sync_telemetry_history.is_empty(),
        "Watch-party disconnect must clear sync_telemetry_history"
    );
}
