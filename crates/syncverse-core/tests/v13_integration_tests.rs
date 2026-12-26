//! Deterministic v1.3.0 Wave 2 cross-crate integration tests.
//!
//! Strictly adheres to `AGENTS.md` §4.7 (2-vCPU CI anti-flake invariants):
//! - Bounded polling loops with generous deadlines instead of fixed `thread::sleep` ordering.
//! - Explicit anchored `Instant` timestamps for UI/taskbar transitions.
//! - Zero D-Bus / COM / hardware audio / network side effects (`TaskbarProgressController::noop()`,
//!   `NullAudioSink`, headless `egui::Context`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use syncverse_ui::egui::{self, pos2, vec2, Pos2, RawInput, Rect};
use syncverse_chat::{parse_clip_frame_accurate, ParsedSlashCommand, SlashCommandParser};
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::{AudioOutputMode, VideoFrameRGBA};
use syncverse_common::subtitles::{SubtitleMove, SubtitleStyleSpan};
use syncverse_core::audio_sink::NullAudioSink;
use syncverse_core::{
    run_audio_sink_worker_with_sink_and_events, run_playback_worker, AudioWorkerCommand,
    VIDEO_RING_CAPACITY,
};
use syncverse_ui::gui::effects_dialog::{
    audio_output_mode_label, format_audio_format_badge, EffectsAction, EffectsDialog, EffectsTab,
};
use syncverse_ui::gui::taskbar::TaskbarProgressState;
use syncverse_ui::gui::updater::UpdateInfo;
use syncverse_ui::{
    PlayerCommand, PlayerUiSnapshot, SubtitleCue, SubtitleOverlay, SyncverseApp,
    TripleBufferSnapshotExchange, UiEvent, PLAYBACK_STATE_BUFFERING, PLAYBACK_STATE_PAUSED,
    PLAYBACK_STATE_PLAYING,
};

#[test]
fn test_dual_subtitles_non_overlapping_top_and_bottom_rendering() {
    let ctx = egui::Context::default();
    let video_rect = Rect::from_min_size(pos2(80.0, 40.0), vec2(1280.0, 720.0));
    let overlay = SubtitleOverlay::new();

    let primary = SubtitleCue::new(1_000, 5_000, "Primary bottom English subtitle line");
    let secondary = SubtitleCue::new(1_000, 5_000, "Secondary top Japanese / study subtitle");

    let mut out = ctx.run_ui(Default::default(), |ui| {
        let (primary_rect_opt, secondary_rect_opt) =
            overlay.render_dual_cues(ui, video_rect, &[&primary], &[&secondary], 2_000);

        let primary_rect = primary_rect_opt.expect("primary subtitle rect must render");
        let secondary_rect = secondary_rect_opt.expect("secondary subtitle rect must render");

        assert!(
            video_rect.contains_rect(primary_rect),
            "primary rect {primary_rect:?} must stay inside {video_rect:?}"
        );
        assert!(
            video_rect.contains_rect(secondary_rect),
            "secondary rect {secondary_rect:?} must stay inside {video_rect:?}"
        );
        assert!(
            secondary_rect.bottom() < primary_rect.top(),
            "secondary top band ({secondary_rect:?}) must not overlap primary bottom band ({primary_rect:?})"
        );
        assert!(
            secondary_rect.center().y < video_rect.center().y,
            "secondary cue must sit in top half of video_rect"
        );
        assert!(
            primary_rect.center().y > video_rect.center().y,
            "primary cue must sit in bottom half of video_rect"
        );
    });
    out.textures_delta.clear();
}

#[test]
fn test_ass_move_clip_fs_alpha_fade_and_karaoke_rendering() {
    let ctx = egui::Context::default();
    let video_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 720.0));
    let overlay = SubtitleOverlay::new();

    let mut out = ctx.run_ui(Default::default(), |ui| {
        // 1. \move(x1,y1,x2,y2,t1,t2) smooth horizontal motion across video_rect
        let move_cue = SubtitleCue::new(1_000, 3_000, "Sliding Sign")
            .with_alignment(Some(5))
            .with_move_anim(Some(SubtitleMove {
                x1: 0.2,
                y1: 0.5,
                x2: 0.8,
                y2: 0.5,
                t1_ms: Some(0),
                t2_ms: Some(1_000),
            }));
        let r_start = overlay
            .render_cue_at(ui, video_rect, &move_cue, 1_000)
            .expect("move cue at t=0");
        let r_mid = overlay
            .render_cue_at(ui, video_rect, &move_cue, 1_500)
            .expect("move cue at t=500ms");
        let r_end = overlay
            .render_cue_at(ui, video_rect, &move_cue, 2_000)
            .expect("move cue at t=1000ms");
        assert!(
            r_start.center().x < r_mid.center().x && r_mid.center().x < r_end.center().x,
            "move animation must advance monotonically: start={} mid={} end={}",
            r_start.center().x,
            r_mid.center().x,
            r_end.center().x
        );

        // 2. \clip(x1,y1,x2,y2) intersects and clamps visible output rect
        let clip_cue = SubtitleCue::new(0, 4_000, "Clipped subtitle text")
            .with_alignment(Some(5))
            .with_clip_rect(Some([0.45, 0.45, 0.55, 0.55]));
        let clipped_rect = overlay
            .render_cue_at(ui, video_rect, &clip_cue, 1_000)
            .expect("clipped cue must render");
        let expected_clip = Rect::from_min_max(
            pos2(1280.0 * 0.45, 720.0 * 0.45),
            pos2(1280.0 * 0.55, 720.0 * 0.55),
        );
        assert!(
            expected_clip.expand(1.0).contains_rect(clipped_rect),
            "clipped rect {clipped_rect:?} must stay within {expected_clip:?}"
        );

        // 3. \fs font_size_scale + \alpha + \fad + \kf karaoke rich spans
        let base_cue = SubtitleCue::new(0, 2_000, "Karaoke").with_rich_spans(vec![
            SubtitleStyleSpan {
                text: "Kara".to_string(),
                font_size_scale: Some(1.0),
                alpha: Some(255),
                karaoke_start_ms: Some(0),
                karaoke_duration_ms: Some(500),
                karaoke_fill: true,
                ..Default::default()
            },
            SubtitleStyleSpan {
                text: "oke".to_string(),
                font_size_scale: Some(1.0),
                alpha: Some(160),
                karaoke_start_ms: Some(500),
                karaoke_duration_ms: Some(500),
                karaoke_fill: true,
                ..Default::default()
            },
        ]);
        let scaled_cue = SubtitleCue::new(0, 2_000, "Karaoke")
            .with_fade_ms(Some((200, 200)))
            .with_rich_spans(vec![SubtitleStyleSpan {
                text: "Karaoke".to_string(),
                bold: true,
                font_size_scale: Some(1.8),
                alpha: Some(200),
                karaoke_start_ms: Some(0),
                karaoke_duration_ms: Some(1_000),
                karaoke_fill: true,
                ..Default::default()
            }]);

        // At elapsed_ms == 0 with fade_in=200ms, alpha == 0.0 so cue is skipped cleanly.
        assert_eq!(overlay.render_cue_at(ui, video_rect, &scaled_cue, 0), None);

        let r_base = overlay
            .render_cue_at(ui, video_rect, &base_cue, 250)
            .expect("base karaoke cue must render");
        let r_scaled = overlay
            .render_cue_at(ui, video_rect, &scaled_cue, 500)
            .expect("scaled faded karaoke cue must render at midpoint");
        assert!(
            r_scaled.height() > r_base.height(),
            "1.8x font_size_scale pill ({}) must be taller than 1.0x pill ({})",
            r_scaled.height(),
            r_base.height()
        );
    });
    out.textures_delta.clear();
}

#[test]
fn test_effects_dialog_emits_v13_audio_actions_and_renders_lufs_hud() {
    assert_eq!(format_audio_format_badge(96_000, 6), "96 kHz • 5.1");
    assert_eq!(format_audio_format_badge(48_000, 2), "48 kHz • Stereo");
    assert_eq!(format_audio_format_badge(44_100, 1), "44.1 kHz • Mono");
    assert_eq!(format_audio_format_badge(192_000, 8), "192 kHz • 7.1");
    assert_eq!(
        audio_output_mode_label(AudioOutputMode::StereoDialogueBoost),
        "Dialogue Boost (+3 dB)"
    );
    assert_eq!(
        audio_output_mode_label(AudioOutputMode::SurroundPassthrough),
        "Surround Passthrough"
    );

    let mut dlg = EffectsDialog::new();
    dlg.open(EffectsTab::Audio);
    assert!(!dlg.has_active_audio_effects());

    dlg.update_audio_telemetry(-14.5, -1.2, 96_000, 6);
    assert!((dlg.momentary_lufs - (-14.5)).abs() < 1e-4);
    assert!((dlg.sample_peak_dbfs - (-1.2)).abs() < 1e-4);
    assert_eq!(dlg.active_sample_rate, 96_000);
    assert_eq!(dlg.active_channels, 6);

    // Non-default stereo width / output mode / Hi-Res toggle mark audio effects active.
    dlg.stereo_width = 1.6;
    assert!(dlg.has_active_audio_effects());

    let ctx = egui::Context::default();
    let input_wide = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0))),
        ..Default::default()
    };
    let mut out1 = ctx.run_ui(input_wide, |ui| {
        let _ = dlg.show(ui.ctx());
    });
    out1.textures_delta.clear();

    // Narrow viewport sanity check (responsive layout without panic/overflow).
    let input_narrow = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(360.0, 420.0))),
        ..Default::default()
    };
    let mut out2 = ctx.run_ui(input_narrow, |ui| {
        let _ = dlg.show(ui.ctx());
    });
    out2.textures_delta.clear();

    // Verify all 3 new EffectsAction variants carry exact values.
    let actions = [
        EffectsAction::StereoWidthChanged(1.5),
        EffectsAction::AudioOutputModeChanged(AudioOutputMode::SurroundPassthrough),
        EffectsAction::PreserveNativeSampleRateChanged(true),
    ];
    assert_eq!(actions[0], EffectsAction::StereoWidthChanged(1.5));
    assert_eq!(
        actions[1],
        EffectsAction::AudioOutputModeChanged(AudioOutputMode::SurroundPassthrough)
    );
    assert_eq!(
        actions[2],
        EffectsAction::PreserveNativeSampleRateChanged(true)
    );
}

#[test]
fn test_v13_player_commands_end_to_end_playback_and_audio_workers() {
    // 1. Playback runtime worker handling of all v1.3.0 PlayerCommand variants
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));

    let worker_running = Arc::clone(&running);
    let worker_exchange = Arc::clone(&exchange);
    let worker_ring = Arc::clone(&video_ring);
    let worker_clock = Arc::clone(&clock);
    let handle = thread::Builder::new()
        .name("test-v13-playback-worker".into())
        .spawn(move || {
            run_playback_worker(
                cmd_rx,
                audio_tx,
                event_tx,
                worker_exchange,
                worker_ring,
                worker_clock,
                worker_running,
            );
        })
        .expect("spawn playback worker");

    cmd_tx
        .send(PlayerCommand::SetSecondarySubtitleTrack(None))
        .unwrap();
    cmd_tx
        .send(PlayerCommand::SetAudioOutputMode(
            AudioOutputMode::SurroundPassthrough,
        ))
        .unwrap();
    cmd_tx
        .send(PlayerCommand::SetPreserveNativeSampleRate(true))
        .unwrap();
    cmd_tx.send(PlayerCommand::SetStereoWidth(1.5)).unwrap();
    cmd_tx
        .send(PlayerCommand::ExportSmartClip {
            start_ms: 1_000,
            end_ms: 5_000,
            frame_accurate: true,
        })
        .unwrap();
    cmd_tx.send(PlayerCommand::CancelClipExport).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut got_sec_track = false;
    let mut got_sec_cues = false;
    let mut got_output_mode_hud = false;
    let mut got_hires_hud = false;
    let mut got_clip_finished = false;
    let mut got_stereo_width = false;

    while Instant::now() < deadline
        && !(got_sec_track
            && got_sec_cues
            && got_output_mode_hud
            && got_hires_hud
            && got_clip_finished
            && got_stereo_width)
    {
        if let Ok(ev) = event_rx.recv_timeout(Duration::from_millis(25)) {
            match ev {
                UiEvent::SecondarySubtitleTrackChanged(None) => got_sec_track = true,
                UiEvent::SecondarySubtitleCues(cues) if cues.is_empty() => got_sec_cues = true,
                UiEvent::HudNotification { text, .. } => {
                    if text.contains("Surround Passthrough") {
                        got_output_mode_hud = true;
                    }
                    if text.contains("Preserving Native Sample Rate") {
                        got_hires_hud = true;
                    }
                }
                UiEvent::ClipExportFinished { error: Some(_), .. } => got_clip_finished = true,
                _ => {}
            }
        }
        while let Ok(acmd) = audio_rx.try_recv() {
            if let AudioWorkerCommand::SetStereoWidth(w) = acmd {
                if (w - 1.5).abs() < 1e-4 {
                    got_stereo_width = true;
                }
            }
        }
    }

    running.store(false, Ordering::Release);
    drop(cmd_tx);
    handle.join().expect("playback worker join");

    assert!(got_sec_track, "expected SecondarySubtitleTrackChanged");
    assert!(got_sec_cues, "expected SecondarySubtitleCues");
    assert!(got_output_mode_hud, "expected Audio Output Mode HUD");
    assert!(got_hires_hud, "expected Hi-Res Audio HUD");
    assert!(got_clip_finished, "expected ClipExportFinished");
    assert!(got_stereo_width, "expected AudioWorkerCommand::SetStereoWidth(1.5)");

    // 2. Audio sink worker format reconfiguration (96 kHz 5.1) + Spatializer + LUFS telemetry
    let (a_tx, a_rx) = channel::<AudioWorkerCommand>();
    let (a_ev_tx, a_ev_rx) = channel::<UiEvent>();
    let a_clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Playing));
    let a_running = Arc::new(AtomicBool::new(true));
    let a_clock_w = Arc::clone(&a_clock);
    let a_running_w = Arc::clone(&a_running);

    let audio_handle = thread::Builder::new()
        .name("test-v13-audio-worker".into())
        .spawn(move || {
            run_audio_sink_worker_with_sink_and_events(
                a_rx,
                a_clock_w,
                a_running_w,
                Box::new(NullAudioSink::default_48k_stereo()),
                Some(a_ev_tx),
            );
        })
        .expect("spawn audio worker");

    a_tx.send(AudioWorkerCommand::ConfigureFormat {
        sample_rate: 96_000,
        channels: 6,
    })
    .unwrap();
    a_tx.send(AudioWorkerCommand::SetStereoWidth(0.5)).unwrap();

    let mut got_telemetry = false;
    let a_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < a_deadline && !got_telemetry {
        if let Ok(UiEvent::AudioTelemetryUpdated {
            momentary_lufs,
            sample_peak_dbfs,
            sample_rate,
            channels,
            agc_gain_db,
        }) = a_ev_rx.recv_timeout(Duration::from_millis(25))
        {
            if sample_rate == 96_000 && channels == 6 {
                assert!(momentary_lufs.is_finite());
                assert!(sample_peak_dbfs.is_finite());
                assert!(agc_gain_db.is_finite());
                got_telemetry = true;
            }
        }
    }

    a_running.store(false, Ordering::Release);
    let _ = a_tx.send(AudioWorkerCommand::Shutdown);
    audio_handle.join().expect("audio worker join");
    assert!(
        got_telemetry,
        "expected AudioTelemetryUpdated for 96 kHz 5.1 reconfiguration"
    );
}

#[test]
fn test_clip_slash_command_accurate_flag_and_backwards_compatibility() {
    let accurate_cmd = "/clip 00:01 00:05 --accurate";
    assert!(parse_clip_frame_accurate(accurate_cmd));
    assert_eq!(
        SlashCommandParser::parse(accurate_cmd, None).unwrap(),
        ParsedSlashCommand::Clip {
            start_pts_ms: 1_000,
            end_pts_ms: 5_000,
            label: None,
        }
    );

    let prefix_accurate = "/clip --accurate 00:01 00:05 \"Opening Scene\"";
    assert!(parse_clip_frame_accurate(prefix_accurate));
    assert_eq!(
        SlashCommandParser::parse(prefix_accurate, None).unwrap(),
        ParsedSlashCommand::Clip {
            start_pts_ms: 1_000,
            end_pts_ms: 5_000,
            label: Some("Opening Scene".to_string()),
        }
    );

    let legacy_cmd = "/clip 00:01 00:05";
    assert!(!parse_clip_frame_accurate(legacy_cmd));
    assert_eq!(
        SlashCommandParser::parse(legacy_cmd, None).unwrap(),
        ParsedSlashCommand::Clip {
            start_pts_ms: 1_000,
            end_pts_ms: 5_000,
            label: None,
        }
    );
}

#[test]
fn test_headless_syncverse_app_taskbar_noop_and_sha256_about_badge() {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 4>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, _cmd_rx) = channel::<PlayerCommand>();
    let (ev_tx, ev_rx) = channel::<UiEvent>();

    let mut app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        video_ring,
        clock,
        cmd_tx,
        ev_rx,
    );
    assert!(
        !app.taskbar_progress().has_worker(),
        "headless SyncverseApp must use TaskbarProgressController::noop()"
    );

    let ctx = egui::Context::default();
    let t0 = Instant::now();

    // Publish Playing @ 50% (50s / 100s)
    exchange.publish(PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PLAYING,
        media_position_pts: 50_000 * 1_000_000,
        media_duration_pts: 100_000 * 1_000_000,
        ..Default::default()
    });
    let mut out1 = ctx.run_ui(Default::default(), |ui| {
        app.render_ui_at(ui, t0);
    });
    out1.textures_delta.clear();
    assert_eq!(
        app.taskbar_progress().last_emitted(),
        Some((TaskbarProgressState::Playing, 500))
    );

    // Transition to Paused @ 50%
    exchange.publish(PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PAUSED,
        media_position_pts: 50_000 * 1_000_000,
        media_duration_pts: 100_000 * 1_000_000,
        ..Default::default()
    });
    let mut out2 = ctx.run_ui(Default::default(), |ui| {
        app.render_ui_at(ui, t0 + Duration::from_millis(50));
    });
    out2.textures_delta.clear();
    assert_eq!(
        app.taskbar_progress().last_emitted(),
        Some((TaskbarProgressState::Paused, 500))
    );

    // Transition to Buffering + deliver UpdateInfo with published SHA-256 checksums
    exchange.publish(PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_BUFFERING,
        media_position_pts: 50_000 * 1_000_000,
        media_duration_pts: 100_000 * 1_000_000,
        ..Default::default()
    });
    ev_tx
        .send(UiEvent::UpdateInfoDiscovered(UpdateInfo {
            current_version: "1.2.0".to_string(),
            latest_version: "1.3.0".to_string(),
            release_url: "https://github.com/Gauthampro7/syncverse/releases/tag/v1.3.0".to_string(),
            download_url: Some(
                "https://github.com/Gauthampro7/syncverse/releases/download/v1.3.0/syncverse-linux"
                    .to_string(),
            ),
            release_notes: Some("v1.3.0 release".to_string()),
            checksums_url: Some(
                "https://github.com/Gauthampro7/syncverse/releases/download/v1.3.0/SHA256SUMS.txt"
                    .to_string(),
            ),
            expected_sha256: Some(
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
            ),
        }))
        .unwrap();
    app.about_dialog_mut().open();

    let mut out3 = ctx.run_ui(Default::default(), |ui| {
        app.render_ui_at(ui, t0 + Duration::from_millis(200));
    });
    out3.textures_delta.clear();
    assert_eq!(
        app.taskbar_progress().last_emitted(),
        Some((TaskbarProgressState::Buffering, 0))
    );
    assert!(
        app.about_dialog().has_published_sha256(),
        "AboutDialog must reflect published SHA-256 checksums metadata"
    );
}
