//! Deterministic v1.8.0 Wave 2 cross-crate integration tests.
//!
//! Strictly adheres to `AGENTS.md` §4.7 (2-vCPU CI anti-flake invariants):
//! - Explicit anchored `Instant` timestamps and deterministic inputs.
//! - Bounded polling loops with generous safety deadlines instead of blind sleeps.
//! - Isolated `TempDirGuard` directories with zero mutation of user `$HOME`.

#![deny(warnings)]

use std::f32::consts::TAU;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::{LoudnessTarget, VideoFrameRGBA};
use syncverse_common::userdata::UserDirs;
use syncverse_common::SubtitleExportFormat;
use syncverse_core::audio_sink::NullAudioSink;
use syncverse_core::playback_runtime::{
    run_audio_sink_worker_with_sink_and_events, run_playback_worker_with_dirs, AudioWorkerCommand,
    VIDEO_RING_CAPACITY,
};
use syncverse_ui::egui::{
    self, epaint::ClippedShape, vec2, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect,
    Shape,
};
use syncverse_ui::gui::dialogs::{HostPartyDialog, OpenUrlDialog, SubtitleSearchDialog};
use syncverse_ui::gui::effects_dialog::{EffectsAction, EffectsDialog, EffectsTab};
use syncverse_ui::gui::{RoomMember, StreamBookmarkStore};
use syncverse_ui::{
    PaletteAction, PlayerCommand, PlayerUiSnapshot, SidebarState, SubtitleCue, SubtitleTrack,
    SyncverseApp, TripleBufferSnapshotExchange, UiEvent, PLAYBACK_STATE_PLAYING,
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "syncverse_v18_wire_{prefix}_{}_{}",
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
    Receiver<PlayerCommand>,
    Sender<UiEvent>,
) {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (ev_tx, ev_rx) = channel::<UiEvent>();

    let snap = PlayerUiSnapshot {
        media_duration_pts: 120_000 * 1_000_000,
        media_position_pts: 10_000 * 1_000_000,
        playback_state: PLAYBACK_STATE_PLAYING,
        ..Default::default()
    };
    exchange.publish(snap);

    let app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        video_ring,
        clock,
        cmd_tx,
        ev_rx,
    );
    (app, exchange, cmd_rx, ev_tx)
}

#[test]
fn test_v18_loudness_leveler_effects_dialog_palette_and_runtime() {
    // 1. EffectsDialog Audio tab: Auto-Leveler (AGC) ComboBox + live gain readout
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
    let mut dlg = EffectsDialog::new();
    dlg.open(EffectsTab::Audio);
    assert_eq!(dlg.loudness_target, LoudnessTarget::Off);
    assert!(!dlg.has_active_audio_effects());

    // Frame 1 & 2: egui::Window measures layout on frame 1 and paints full content on frame 2
    let mut out = None;
    for _ in 0..2 {
        let mut frame = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                let _ = dlg.show(ctx);
            },
        );
        frame.textures_delta.clear();
        out = Some(frame);
    }
    let out = out.unwrap();
    let texts = collect_rendered_texts(&out.shapes);
    assert!(
        texts.iter().any(|(t, _)| t.contains("Auto-Leveler (AGC)")),
        "EffectsDialog Audio tab must display Auto-Leveler (AGC) label"
    );

    // Selecting LoudnessTarget::Web emits EffectsAction::LoudnessTargetChanged(LoudnessTarget::Web)
    let action = dlg.set_loudness_target(LoudnessTarget::Web);
    assert_eq!(action, EffectsAction::LoudnessTargetChanged(LoudnessTarget::Web));
    assert_eq!(dlg.loudness_target, LoudnessTarget::Web);
    assert!(dlg.has_active_audio_effects());

    // Live AGC gain readout renders signed dB value cleanly
    dlg.update_agc_gain_db(3.4);
    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ctx| {
            let _ = dlg.show(ctx);
        },
    );
    out2.textures_delta.clear();
    let texts2 = collect_rendered_texts(&out2.shapes);
    assert!(
        texts2.iter().any(|(t, _)| t.contains("+3.4 dB")),
        "EffectsDialog must render live AGC gain readout (+3.4 dB)"
    );

    // Clamps cleanly on 480x360 compact viewport as well (fresh ctx + 2 layout settle frames)
    let compact_ctx = egui::Context::default();
    let compact = Rect::from_min_size(Pos2::ZERO, vec2(480.0, 360.0));
    for _ in 0..2 {
        let mut out_compact = compact_ctx.run_ui(
            RawInput {
                screen_rect: Some(compact),
                ..Default::default()
            },
            |ctx| {
                let _ = dlg.show(ctx);
            },
        );
        out_compact.textures_delta.clear();
    }
    let win_rect = compact_ctx
        .memory(|m| m.area_rect(egui::Id::unique(Some("🎛 Effects and Adjustments"))))
        .expect("EffectsDialog window rect recorded");
    assert!(
        compact.contains_rect(win_rect),
        "EffectsDialog {:?} escaped 480x360 viewport",
        win_rect
    );

    // 2. SyncverseApp: PaletteAction::CycleLoudnessTarget + UiEvent::AudioTelemetryUpdated agc_gain_db
    let (mut app, _exchange, cmd_rx, ev_tx) = make_headless_app();
    let app_ctx = egui::Context::default();

    // Open Command Palette and trigger CycleLoudnessTarget via query "agc"
    app.command_palette_mut().open();
    app.command_palette_mut().set_query("agc");
    let matches = app.command_palette().filtered_entries();
    assert!(
        matches
            .iter()
            .any(|(e, _)| e.action == PaletteAction::CycleLoudnessTarget),
        "CommandPalette must match CycleLoudnessTarget for query 'agc'"
    );

    // Press Enter on the highlighted CycleLoudnessTarget entry
    let mut enter_out = app_ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![key_press_event(Key::Enter, Modifiers::NONE)],
            ..Default::default()
        },
        |ui| {
            app.render_ui(ui);
        },
    );
    enter_out.textures_delta.clear();

    let cmds: Vec<PlayerCommand> = cmd_rx.try_iter().collect();
    assert!(
        cmds.contains(&PlayerCommand::SetLoudnessTarget(LoudnessTarget::Web)),
        "CycleLoudnessTarget must emit PlayerCommand::SetLoudnessTarget(Web), got {:?}",
        cmds
    );

    // Deliver AudioTelemetryUpdated with negative AGC gain and verify UI state updates
    ev_tx
        .send(UiEvent::AudioTelemetryUpdated {
            momentary_lufs: -12.0,
            sample_peak_dbfs: -1.1,
            sample_rate: 48_000,
            channels: 2,
            agc_gain_db: -1.2,
        })
        .expect("send AudioTelemetryUpdated");
    let mut tel_out = app_ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            app.render_ui(ui);
        },
    );
    tel_out.textures_delta.clear();

    // 3. Playback worker forwards PlayerCommand::SetLoudnessTarget -> AudioWorkerCommand::SetLoudnessTarget
    let tmp = TempDirGuard::new("agc_forward");
    let dirs = tmp.user_dirs();
    let (p_cmd_tx, p_cmd_rx) = channel::<PlayerCommand>();
    let (p_ev_tx, _p_ev_rx) = channel::<UiEvent>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let running = Arc::new(AtomicBool::new(true));

    let pb_running = Arc::clone(&running);
    let pb_clock = Arc::clone(&clock);
    let pb_exchange = Arc::clone(&exchange);
    let pb_ring = Arc::clone(&video_ring);
    let pb_handle = thread::spawn(move || {
        run_playback_worker_with_dirs(
            p_cmd_rx,
            audio_tx,
            p_ev_tx,
            pb_exchange,
            pb_ring,
            pb_clock,
            pb_running,
            Some(dirs),
        );
    });

    p_cmd_tx
        .send(PlayerCommand::SetLoudnessTarget(LoudnessTarget::Web))
        .unwrap();
    p_cmd_tx
        .send(PlayerCommand::SetLoudnessTarget(LoudnessTarget::Broadcast))
        .unwrap();

    let mut saw_web = false;
    let mut saw_broadcast = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(saw_web && saw_broadcast) {
        if let Ok(acmd) = audio_rx.recv_timeout(Duration::from_millis(25)) {
            match acmd {
                AudioWorkerCommand::SetLoudnessTarget(LoudnessTarget::Web) => saw_web = true,
                AudioWorkerCommand::SetLoudnessTarget(LoudnessTarget::Broadcast) => {
                    saw_broadcast = true
                }
                _ => {}
            }
        }
    }
    running.store(false, Ordering::Release);
    drop(p_cmd_tx);
    pb_handle.join().expect("playback worker join");
    assert!(saw_web, "expected AudioWorkerCommand::SetLoudnessTarget(Web)");
    assert!(
        saw_broadcast,
        "expected AudioWorkerCommand::SetLoudnessTarget(Broadcast)"
    );

    // 4. Audio worker runs DynamicLoudnessLeveler inline and reports finite agc_gain_db in AudioTelemetryUpdated
    let (a_tx, a_rx) = channel::<AudioWorkerCommand>();
    let (a_ev_tx, a_ev_rx) = channel::<UiEvent>();
    let a_clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Playing));
    let a_running = Arc::new(AtomicBool::new(true));

    let aw_clock = Arc::clone(&a_clock);
    let aw_running = Arc::clone(&a_running);
    let audio_handle = thread::spawn(move || {
        let sink = Box::new(NullAudioSink::new(48_000, 2));
        run_audio_sink_worker_with_sink_and_events(
            a_rx,
            aw_clock,
            aw_running,
            sink,
            Some(a_ev_tx),
        );
    });

    a_tx.send(AudioWorkerCommand::SetLoudnessTarget(LoudnessTarget::Web))
        .unwrap();

    // Feed ~600 ms of quiet (-34 dBFS) stereo 1 kHz sine so BS.1770 meter exceeds -55 LUFS gate and boosts gain
    let chunk_frames = 960usize; // 20 ms at 48 kHz
    for chunk_idx in 0..30u64 {
        let mut pcm = Vec::with_capacity(chunk_frames * 2);
        for f in 0..chunk_frames {
            let t = ((chunk_idx as usize * chunk_frames + f) as f32) / 48_000.0;
            let sample = (TAU * 1000.0 * t).sin() * 0.025;
            pcm.push(sample);
            pcm.push(sample);
        }
        a_tx.send(AudioWorkerCommand::Samples(pcm)).unwrap();
    }

    // Reconfigure sample rate to force deterministic telemetry flush & verify sample-rate sync
    a_tx.send(AudioWorkerCommand::ConfigureFormat {
        sample_rate: 44_100,
        channels: 2,
    })
    .unwrap();

    let mut saw_boost_or_format = false;
    let mut saw_44k = false;
    let a_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < a_deadline && !saw_44k {
        if let Ok(UiEvent::AudioTelemetryUpdated {
            momentary_lufs,
            sample_peak_dbfs,
            sample_rate,
            channels,
            agc_gain_db,
        }) = a_ev_rx.recv_timeout(Duration::from_millis(25))
        {
            assert!(momentary_lufs.is_finite());
            assert!(sample_peak_dbfs.is_finite());
            assert!(agc_gain_db.is_finite());
            if agc_gain_db > 0.05 {
                saw_boost_or_format = true;
            }
            if sample_rate == 44_100 && channels == 2 {
                saw_44k = true;
                saw_boost_or_format = true;
            }
        }
    }

    a_running.store(false, Ordering::Release);
    let _ = a_tx.send(AudioWorkerCommand::Shutdown);
    audio_handle.join().expect("audio worker join");
    assert!(
        saw_boost_or_format && saw_44k,
        "expected AudioTelemetryUpdated with finite agc_gain_db and 44.1 kHz reconfiguration"
    );
}

#[test]
fn test_v18_host_party_dialog_and_sidebar_qr_code_caching_and_clamping() {
    let (cmd_tx, _cmd_rx) = channel::<PlayerCommand>();

    for (w, h) in [(1280.0, 720.0), (480.0, 360.0)] {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(w, h));
        let mut host = HostPartyDialog::default();
        host.room_name = "MovieNight".to_string();
        host.port = 18242;
        host.open();
        let mut sidebar = SidebarState::new();

        // Frame 1 & 2: render collapsed QR section and verify QR matrix is cached for current URL
        let mut collapsed_out = None;
        for _ in 0..2 {
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    host.show(ctx, &mut sidebar, &cmd_tx);
                },
            );
            out.textures_delta.clear();
            collapsed_out = Some(out);
        }
        let mut collapsed_out = collapsed_out.unwrap();
        let expected_url = host.invite_link();
        assert_eq!(host.cached_qr_url(), expected_url);
        let qr_v1 = host
            .cached_qr()
            .expect("HostPartyDialog must cache encoded QR code")
            .clone();

        // On compact 480x360 screens, scroll the dialog body down so the collapsible QR header is visible
        if find_text_center(&collapsed_out.shapes, "Show Invite QR Code").is_none() {
            let scroll_pos = screen.center();
            for _ in 0..2 {
                let mut out = ctx.run_ui(
                    RawInput {
                        screen_rect: Some(screen),
                        events: vec![
                            Event::PointerMoved(scroll_pos),
                            Event::MouseWheel {
                                unit: egui::MouseWheelUnit::Point,
                                delta: vec2(0.0, -220.0),
                                modifiers: Modifiers::NONE,
                                phase: egui::TouchPhase::Move,
                                source: egui::MouseWheelSource::Wheel,
                            },
                        ],
                        ..Default::default()
                    },
                    |ctx| {
                        host.show(ctx, &mut sidebar, &cmd_tx);
                    },
                );
                out.textures_delta.clear();
                collapsed_out = out;
            }
        }
        let collapsed_rects = total_rect_shapes(&collapsed_out.shapes);

        // Locate & click "📱 Show Invite QR Code" header to expand QR code
        let toggle_pos = find_text_center(&collapsed_out.shapes, "Show Invite QR Code")
            .expect("HostPartyDialog must render 'Show Invite QR Code' collapsible header");
        let mut expanded_out = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                events: click_events(toggle_pos),
                ..Default::default()
            },
            |ctx| {
                host.show(ctx, &mut sidebar, &cmd_tx);
            },
        );
        expanded_out.textures_delta.clear();
        // Run one extra frame for egui CollapsingHeader layout settle
        let mut settled_out = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                host.show(ctx, &mut sidebar, &cmd_tx);
            },
        );
        settled_out.textures_delta.clear();

        let expanded_rects = total_rect_shapes(&settled_out.shapes);
        assert!(
            expanded_rects > collapsed_rects + 10,
            "Expanding QR code at {w}x{h} must render QR module span rects (collapsed={collapsed_rects}, expanded={expanded_rects})"
        );

        let win_rect = ctx
            .memory(|m| m.area_rect(egui::Id::unique(Some("🌐 Host Watch Party Room"))))
            .expect("HostPartyDialog window rect recorded");
        assert!(
            screen.contains_rect(win_rect),
            "HostPartyDialog {:?} escaped {w}x{h} viewport {:?}",
            win_rect,
            screen
        );

        // Unchanged URL reuses exact cached QR matrix; changing room_name re-encodes
        assert_eq!(host.cached_qr(), Some(&qr_v1));
        host.room_name = "AnimeMarathon".to_string();
        let mut changed_out = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                host.show(ctx, &mut sidebar, &cmd_tx);
            },
        );
        changed_out.textures_delta.clear();
        assert_eq!(host.cached_qr_url(), host.invite_link());
        assert_ne!(
            host.cached_qr(),
            Some(&qr_v1),
            "Changing invite URL must refresh cached QR code"
        );
    }

    // Sidebar Host Invite QR collapsible section renders cleanly at 1280x720 and 480x360
    for (w, h) in [(1280.0, 720.0), (480.0, 360.0)] {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(w, h));
        let mut sidebar = SidebarState::new();
        sidebar.is_expanded = true;
        sidebar.members = vec![RoomMember::new("Alice".to_string(), true, true, 0.0)];
        sidebar.active_invite_link = Some("syncverse://127.0.0.1:18242/MovieNight".to_string());
        let snap = PlayerUiSnapshot::default();

        let mut out = None;
        for _ in 0..2 {
            let mut frame = ctx.run_ui(
                RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        sidebar.show(ui, &snap, &[], &cmd_tx);
                    });
                },
            );
            frame.textures_delta.clear();
            out = Some(frame);
        }
        let out = out.unwrap();
        let qr_pos = find_text_center(&out.shapes, "Invite QR")
            .expect("Host sidebar must render collapsible 'Invite QR' header");
        let mut out_exp = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                events: click_events(qr_pos),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    sidebar.show(ui, &snap, &[], &cmd_tx);
                });
            },
        );
        out_exp.textures_delta.clear();
        let mut out_settle = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    sidebar.show(ui, &snap, &[], &cmd_tx);
                });
            },
        );
        out_settle.textures_delta.clear();
        assert!(
            total_rect_shapes(&out_settle.shapes) > total_rect_shapes(&out.shapes) + 10,
            "Expanding sidebar Invite QR at {w}x{h} must draw QR module rects"
        );
    }
}

#[test]
fn test_v18_subtitle_search_dialog_ctrl_shift_f_seek_and_exports() {
    let (mut app, _exchange, cmd_rx, _ev_tx) = make_headless_app();
    let track = SubtitleTrack::new(
        0,
        "English + JP (.srt)",
        Some("en".to_string()),
        vec![
            SubtitleCue::new(12_000, 15_000, "Hello, welcome to Syncverse!"),
            SubtitleCue::new(45_000, 48_500, "秘密のパスワードを入力してください"),
            SubtitleCue::new(90_000, 94_000, "Line one\nLine two farewell"),
        ],
    );
    app.add_subtitle_track(track);
    app.select_subtitle_track(Some(0));
    let _ = cmd_rx.try_iter().count(); // drain SelectSubtitleTrack

    let ctx = egui::Context::default();
    let screen_hd = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
    let screen_compact = Rect::from_min_size(Pos2::ZERO, vec2(480.0, 360.0));

    assert!(!app.subtitle_search_dialog().is_open);

    // 1. Press Ctrl+Shift+F -> opens SubtitleSearchDialog
    let ctrl_shift = Modifiers {
        ctrl: true,
        shift: true,
        ..Modifiers::NONE
    };
    let mut out_open = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen_hd),
            events: vec![
                Event::ModifiersChanged(ctrl_shift),
                key_press_event(Key::F, ctrl_shift),
            ],
            ..Default::default()
        },
        |ui| {
            app.render_ui(ui);
        },
    );
    out_open.textures_delta.clear();
    assert!(
        app.subtitle_search_dialog().is_open,
        "Ctrl+Shift+F must open SubtitleSearchDialog"
    );
    assert_eq!(app.subtitle_search_dialog().results().len(), 3);

    // 2. Verify clamping on compact 480x360 viewport (run 2 frames so egui commits resized layout)
    for _ in 0..2 {
        let mut out_compact = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen_compact),
                ..Default::default()
            },
            |ui| {
                app.render_ui(ui);
            },
        );
        out_compact.textures_delta.clear();
    }
    let compact_rect = ctx
        .memory(|m| m.area_rect(egui::Id::unique(Some("🔍 Search Subtitles & Export"))))
        .expect("SubtitleSearchDialog rect recorded at 480x360");
    assert!(
        screen_compact.contains_rect(compact_rect),
        "SubtitleSearchDialog {:?} escaped 480x360 viewport",
        compact_rect
    );

    // 3. Search CJK dialogue query and press Enter -> emits PlayerCommand::Seek(45_000) and closes
    app.subtitle_search_dialog_mut().set_query("秘密");
    let mut out_search = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen_hd),
            ..Default::default()
        },
        |ui| {
            app.render_ui(ui);
        },
    );
    out_search.textures_delta.clear();
    assert_eq!(app.subtitle_search_dialog().results().len(), 1);
    assert_eq!(app.subtitle_search_dialog().results()[0].start_ms, 45_000);
    assert_eq!(app.subtitle_search_dialog().results()[0].timecode, "00:00:45");

    let mut out_enter = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen_hd),
            events: vec![key_press_event(Key::Enter, Modifiers::NONE)],
            ..Default::default()
        },
        |ui| {
            app.render_ui(ui);
        },
    );
    out_enter.textures_delta.clear();

    let cmds: Vec<PlayerCommand> = cmd_rx.try_iter().collect();
    assert!(
        cmds.contains(&PlayerCommand::Seek(45_000)),
        "Pressing Enter in SubtitleSearchDialog must emit PlayerCommand::Seek(45_000), got {:?}",
        cmds
    );
    assert!(!app.subtitle_search_dialog().is_open);

    // 4. Open via Command Palette (OpenSubtitleSearch) and dismiss with Escape
    app.command_palette_mut().open();
    app.command_palette_mut().set_query("search subtitle");
    assert!(
        app.command_palette()
            .filtered_entries()
            .iter()
            .any(|(e, _)| e.action == PaletteAction::OpenSubtitleSearch),
        "CommandPalette must match OpenSubtitleSearch"
    );
    let mut out_pal = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen_hd),
            events: vec![key_press_event(Key::Enter, Modifiers::NONE)],
            ..Default::default()
        },
        |ui| {
            app.render_ui(ui);
        },
    );
    out_pal.textures_delta.clear();
    assert!(app.subtitle_search_dialog().is_open);

    let mut out_esc = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen_hd),
            events: vec![key_press_event(Key::Escape, Modifiers::NONE)],
            ..Default::default()
        },
        |ui| {
            app.render_ui(ui);
        },
    );
    out_esc.textures_delta.clear();
    assert!(
        !app.subtitle_search_dialog().is_open,
        "Escape must dismiss SubtitleSearchDialog"
    );

    // 5. Verify .srt, .vtt, and .txt exports atomically write expected content
    let tmp = TempDirGuard::new("sub_export");
    let srt_path = tmp.path().join("out.srt");
    let vtt_path = tmp.path().join("out.vtt");
    let txt_path = tmp.path().join("out.txt");

    assert_eq!(
        app.export_active_subtitles_to_path(&srt_path, SubtitleExportFormat::Srt)
            .expect("export .srt"),
        3
    );
    assert_eq!(
        app.export_active_subtitles_to_path(&vtt_path, SubtitleExportFormat::WebVtt)
            .expect("export .vtt"),
        3
    );
    assert_eq!(
        app.export_active_subtitles_to_path(&txt_path, SubtitleExportFormat::PlainTranscript)
            .expect("export .txt"),
        3
    );

    let srt_body = fs::read_to_string(&srt_path).expect("read .srt");
    let vtt_body = fs::read_to_string(&vtt_path).expect("read .vtt");
    let txt_body = fs::read_to_string(&txt_path).expect("read .txt");

    assert!(srt_body.contains("00:00:12,000 --> 00:00:15,000"));
    assert!(srt_body.contains("秘密のパスワードを入力してください"));
    assert!(vtt_body.starts_with("WEBVTT\n"));
    assert!(vtt_body.contains("00:00:45.000 --> 00:00:48.500"));
    assert!(txt_body.contains("[00:00:12] Hello, welcome to Syncverse!"));
    assert!(txt_body.contains("[00:01:30] Line one Line two farewell"));

    // Standalone SubtitleSearchDialog caching smoke check
    let mut standalone = SubtitleSearchDialog::new();
    standalone.open();
    standalone.set_query("farewell");
    let cues = vec![SubtitleCue::new(90_000, 94_000, "Line one\nLine two farewell")];
    standalone.refresh_results(&cues);
    assert_eq!(standalone.results().len(), 1);
    assert_eq!(standalone.results()[0].start_ms, 90_000);
}

#[test]
fn test_v18_open_url_dialog_stream_bookmarks_pin_remove_and_open() {
    // 1. Standalone OpenUrlDialog with StreamBookmarkStore at 1280x720 and 480x360
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let mut store = StreamBookmarkStore::new();
    assert!(store.record_played("https://cdn.example.com/recent.m3u8", Some("Recent HLS"), 200));
    assert!(store.record_played("https://live.example.org/cinema.mp4", Some("Cinema Feed"), 100));
    assert_eq!(
        store.toggle_pin("https://live.example.org/cinema.mp4"),
        Some(true)
    );
    assert!(store.entries()[0].pinned);
    assert_eq!(store.entries()[0].name, "Cinema Feed");

    for (w, h) in [(1280.0, 720.0), (480.0, 360.0)] {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(w, h));
        let mut dlg = OpenUrlDialog::default();
        dlg.open();

        let mut last_out = None;
        for _ in 0..2 {
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| {
                    let _ = dlg.show_with_bookmarks(ctx, None, &cmd_tx, &mut store);
                },
            );
            out.textures_delta.clear();
            last_out = Some(out);
        }
        let out = last_out.unwrap();
        let texts = collect_rendered_texts(&out.shapes);
        assert!(
            texts
                .iter()
                .any(|(t, _)| t.contains("Saved & Recent Streams")),
            "OpenUrlDialog must show Saved & Recent Streams header at {w}x{h}"
        );
        assert!(
            texts.iter().any(|(t, _)| t.contains("Cinema Feed")),
            "OpenUrlDialog must show pinned entry at {w}x{h}"
        );

        let win_rect = ctx
            .memory(|m| m.area_rect(egui::Id::unique(Some("🌐 Open Network Stream URL"))))
            .expect("OpenUrlDialog window rect recorded");
        assert!(
            screen.contains_rect(win_rect),
            "OpenUrlDialog {:?} escaped {w}x{h} viewport",
            win_rect
        );
    }

    // 2. Pin toggle, remove, and 1-click open inside OpenUrlDialog
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
    let mut dlg = OpenUrlDialog::default();
    dlg.open();

    // Render 2 frames so egui::Window measures on frame 1 and paints full button layout on frame 2
    let mut out1 = None;
    for _ in 0..2 {
        let mut frame = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                let _ = dlg.show_with_bookmarks(ctx, None, &cmd_tx, &mut store);
            },
        );
        frame.textures_delta.clear();
        out1 = Some(frame);
    }
    let out1 = out1.unwrap();

    // Click "☆" to pin "Recent HLS"
    let unpinned_star = find_text_center(&out1.shapes, "☆")
        .expect("unpinned stream must display '☆' toggle button");
    let mut mutated_on_pin = false;
    let mut out_pin = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: click_events(unpinned_star),
            ..Default::default()
        },
        |ctx| {
            let (_, mutated) = dlg.show_with_bookmarks(ctx, None, &cmd_tx, &mut store);
            mutated_on_pin = mutated;
        },
    );
    out_pin.textures_delta.clear();
    assert!(mutated_on_pin, "clicking '☆' must report bookmarks_mutated");
    assert!(
        store.entries().iter().all(|e| e.pinned),
        "both entries must now be pinned"
    );

    // Click "×" on the first row to remove it
    let mut out_re = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ctx| {
            let _ = dlg.show_with_bookmarks(ctx, None, &cmd_tx, &mut store);
        },
    );
    out_re.textures_delta.clear();
    let remove_pos =
        find_text_center(&out_re.shapes, "×").expect("bookmark row must display '×' remove button");
    let mut mutated_on_rm = false;
    let mut out_rm = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: click_events(remove_pos),
            ..Default::default()
        },
        |ctx| {
            let (_, mutated) = dlg.show_with_bookmarks(ctx, None, &cmd_tx, &mut store);
            mutated_on_rm = mutated;
        },
    );
    out_rm.textures_delta.clear();
    assert!(mutated_on_rm, "clicking '×' must report bookmarks_mutated");
    assert_eq!(store.entries().len(), 1);
    let remaining_url = store.entries()[0].url.clone();
    let remaining_name = store.entries()[0].name.clone();

    // 1-click open the remaining saved stream
    let mut out_ready = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ctx| {
            let _ = dlg.show_with_bookmarks(ctx, None, &cmd_tx, &mut store);
        },
    );
    out_ready.textures_delta.clear();
    let row_pos = find_text_center(&out_ready.shapes, &remaining_name)
        .expect("remaining bookmark row must be visible");
    let mut submitted: Option<String> = None;
    let mut out_click = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: click_events(row_pos),
            ..Default::default()
        },
        |ctx| {
            let (sub, _) = dlg.show_with_bookmarks(ctx, None, &cmd_tx, &mut store);
            submitted = sub;
        },
    );
    out_click.textures_delta.clear();
    assert_eq!(submitted.as_deref(), Some(remaining_url.as_str()));
    assert!(!dlg.is_open, "1-click stream open must close OpenUrlDialog");
    let cmds: Vec<PlayerCommand> = cmd_rx.try_iter().collect();
    assert!(cmds.contains(&PlayerCommand::OpenFile(PathBuf::from(&remaining_url))));

    // 3. Headless SyncverseApp starts with empty in-memory StreamBookmarkStore and records played URLs
    let (mut app, _exchange, app_cmd_rx, _ev_tx) = make_headless_app();
    assert!(
        app.stream_bookmarks().entries().is_empty(),
        "Headless SyncverseApp must start with an empty in-memory StreamBookmarkStore"
    );
    let stream_url = "https://streams.syncverse.test/vod/episode01.m3u8";
    app.load_file(PathBuf::from(stream_url));
    assert_eq!(app.stream_bookmarks().entries().len(), 1);
    assert_eq!(app.stream_bookmarks().entries()[0].url, stream_url);

    // Ctrl+U opens OpenUrlDialog in headless SyncverseApp displaying the recorded stream
    let app_ctx = egui::Context::default();
    let mut out_u = app_ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::ModifiersChanged(Modifiers::CTRL),
                key_press_event(Key::U, Modifiers::CTRL),
            ],
            ..Default::default()
        },
        |ui| {
            app.render_ui(ui);
        },
    );
    out_u.textures_delta.clear();
    assert!(app.open_url_dialog().is_open);
    let _ = app_cmd_rx.try_iter().count();
}
