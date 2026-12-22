//! v0.8.0 Wave 1 UI/UX Edge Cases & Watch-Party Prompts headless `egui` tests.
//!
//! Verifies:
//! 1. Late-joiner empty-viewport host-watching prompt & "Open Matching File" CTA.
//! 2. Collapsed-sidebar media mismatch amber top banner (cached formatting, dismiss & re-show on file change).
//! 3. Audio-only Now-Playing viewport card (filename, Playing/Paused state, codec/channels/sample-rate).
//! 4. Focus-loss seekbar drag release guard (both `SyncverseApp` and standalone `PlaybackControlsBar`).
//! 5. Shortcut-vs-TextEdit isolation (`ctx.wants_keyboard_input()`) & `is_loading_file` cleanup on `Stop`/`Escape`.

#![deny(warnings)]

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Instant;

use egui::epaint::{ClippedShape, Shape};
use egui::{Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect};
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_ui::gui::controls::{ControlsBarAction, ControlsBarState, PlaybackControlsBar};
use syncverse_ui::gui::dialogs::AudioTrackItem;
use syncverse_ui::gui::sidebar::RoomMember;
use syncverse_ui::gui::viewport::{AudioNowPlayingContext, VideoViewport, WelcomeHubContext};
use syncverse_ui::gui::SyncverseApp;
use syncverse_ui::{
    PlayerCommand, PlayerUiSnapshot, TripleBufferSnapshotExchange, UiEvent, PLAYBACK_STATE_PAUSED,
    PLAYBACK_STATE_PLAYING, SNAPSHOT_FLAG_HAS_MISMATCH,
};

fn build_headless_app() -> (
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
    let app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        video_ring,
        clock,
        cmd_tx,
        ev_rx,
    );
    (app, exchange, cmd_rx, ev_tx)
}

fn collect_texts_from_shape(shape: &Shape, out: &mut Vec<String>) {
    match shape {
        Shape::Text(text_shape) => {
            out.push(text_shape.galley.text().to_string());
        }
        Shape::Vec(shapes) => {
            for s in shapes {
                collect_texts_from_shape(s, out);
            }
        }
        _ => {}
    }
}

fn collect_rendered_texts(shapes: &[ClippedShape]) -> Vec<String> {
    let mut out = Vec::new();
    for cs in shapes {
        collect_texts_from_shape(&cs.shape, &mut out);
    }
    out
}

fn find_text_center(shapes: &[ClippedShape], needle: &str) -> Option<Pos2> {
    for cs in shapes {
        if let Some(pos) = find_text_center_in_shape(&cs.shape, needle) {
            return Some(pos);
        }
    }
    None
}

fn find_text_center_in_shape(shape: &Shape, needle: &str) -> Option<Pos2> {
    match shape {
        Shape::Text(text_shape) => {
            if text_shape.galley.text().contains(needle) {
                let rect = text_shape.galley.rect.translate(text_shape.pos.to_vec2());
                return Some(rect.center());
            }
            None
        }
        Shape::Vec(shapes) => {
            for s in shapes {
                if let Some(pos) = find_text_center_in_shape(s, needle) {
                    return Some(pos);
                }
            }
            None
        }
        _ => None,
    }
}

fn render_frame_with_input(
    app: &mut SyncverseApp,
    ctx: &egui::Context,
    raw: RawInput,
    now: Instant,
) -> Vec<ClippedShape> {
    let mut out = ctx.run_ui(raw, |ui| {
        app.render_ui_at(ui, now);
    });
    out.textures_delta.clear();
    out.shapes
}

#[test]
fn test_late_joiner_empty_viewport_shows_host_watching_prompt_and_cta() {
    let (mut app, exchange, _cmd_rx, _ev_tx) = build_headless_app();
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 720.0));
    let now = Instant::now();

    // No local media loaded (duration == 0), but Host in watch party has media loaded
    exchange.publish(PlayerUiSnapshot {
        media_duration_pts: 0,
        playback_state: PLAYBACK_STATE_PAUSED,
        peer_count: 2,
        ..Default::default()
    });
    app.sidebar_state_mut().members = vec![
        RoomMember::with_media(
            "HostAlice".to_string(),
            false,
            true,
            18.0,
            Some("dune_part_two.mkv".to_string()),
            Some(9_960_000), // 02:46:00
            None,
            true,
        ),
        RoomMember::new("LateJoinerBob".to_string(), true, false, 0.0),
    ];

    let shapes = render_frame_with_input(
        &mut app,
        &ctx,
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        now,
    );
    let texts = collect_rendered_texts(&shapes);

    assert!(
        texts
            .iter()
            .any(|t| t.contains("Host is watching: dune_part_two.mkv (02:46:00)")),
        "Expected late-joiner host prompt in viewport, got: {:?}",
        texts
    );
    assert!(
        texts.iter().any(|t| t.contains("Open Matching File")),
        "Expected 'Open Matching File' CTA button in viewport, got: {:?}",
        texts
    );

    // Also verify clicking the "Open Matching File" button inside VideoViewport emits open_file
    let mut vp = VideoViewport::new();
    let vp_ctx = egui::Context::default();
    let vp_screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 500.0));
    let mut out1 = vp_ctx.run_ui(
        RawInput {
            screen_rect: Some(vp_screen),
            ..Default::default()
        },
        |ui| {
            let hub = WelcomeHubContext {
                host_watching_prompt: Some("🎬 Host is watching: dune_part_two.mkv (02:46:00)"),
                ..Default::default()
            };
            let _ = vp.show_with_hub_and_context_menu(ui, hub, |_| {});
        },
    );
    out1.textures_delta.clear();
    let btn_pos = find_text_center(&out1.shapes, "Open Matching File")
        .expect("Open Matching File button should be rendered");

    let mut action = Default::default();
    let mut out2 = vp_ctx.run_ui(
        RawInput {
            screen_rect: Some(vp_screen),
            events: vec![
                Event::PointerMoved(btn_pos),
                Event::PointerButton {
                    pos: btn_pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: btn_pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            let hub = WelcomeHubContext {
                host_watching_prompt: Some("🎬 Host is watching: dune_part_two.mkv (02:46:00)"),
                ..Default::default()
            };
            action = vp.show_with_hub_and_context_menu(ui, hub, |_| {});
        },
    );
    out2.textures_delta.clear();
    assert!(
        action.open_file,
        "Clicking 'Open Matching File' must emit ViewportAction::open_file"
    );
}

#[test]
fn test_collapsed_sidebar_media_mismatch_top_banner_and_dismissal() {
    let (mut app, exchange, _cmd_rx, _ev_tx) = build_headless_app();
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 720.0));
    let now = Instant::now();

    // Collapse sidebar and configure mismatched host vs local media
    app.sidebar_state_mut().is_expanded = false;
    app.sidebar_state_mut().members = vec![
        RoomMember::with_media(
            "HostAlice".to_string(),
            false,
            true,
            24.0,
            Some("host_movie.mkv".to_string()),
            Some(5_400_000), // 01:30:00
            None,
            true,
        ),
        RoomMember::with_media(
            "LocalBob".to_string(),
            true,
            false,
            0.0,
            Some("local_cut.mkv".to_string()),
            Some(5_100_000), // 01:25:00
            None,
            false,
        ),
    ];
    exchange.publish(PlayerUiSnapshot {
        media_duration_pts: 5_100_000_000_000,
        playback_state: PLAYBACK_STATE_PAUSED | SNAPSHOT_FLAG_HAS_MISMATCH,
        peer_count: 2,
        ..Default::default()
    });

    let shapes = render_frame_with_input(
        &mut app,
        &ctx,
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        now,
    );
    let texts = collect_rendered_texts(&shapes);

    assert!(
        texts.iter().any(|t| t.contains(
            "File mismatch — Host: host_movie.mkv (01:30:00) | Yours: local_cut.mkv (01:25:00)"
        )),
        "Expected mismatch top banner with host & local file comparison, got: {:?}",
        texts
    );
    assert!(texts.iter().any(|t| t.contains("Open File")));
    let dismiss_pos =
        find_text_center(&shapes, "✕").expect("Expected '✕' dismiss button on mismatch banner");

    // Click '✕' to dismiss for this file pair
    let _ = render_frame_with_input(
        &mut app,
        &ctx,
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::PointerMoved(dismiss_pos),
                Event::PointerButton {
                    pos: dismiss_pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: dismiss_pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        now,
    );

    // Next frame with same file pair: banner stays dismissed
    let shapes_after_dismiss = render_frame_with_input(
        &mut app,
        &ctx,
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        now,
    );
    let texts_after_dismiss = collect_rendered_texts(&shapes_after_dismiss);
    assert!(
        !texts_after_dismiss
            .iter()
            .any(|t| t.contains("File mismatch —")),
        "Mismatch banner must stay hidden after dismissal for the same file pair"
    );

    // Host switches to a different file -> banner must re-appear automatically
    app.sidebar_state_mut().members[0].file_name = Some("episode_02.mkv".to_string());
    app.sidebar_state_mut().members[0].duration_ms = Some(2_700_000); // 00:45:00
    let shapes_new_pair = render_frame_with_input(
        &mut app,
        &ctx,
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        now,
    );
    let texts_new_pair = collect_rendered_texts(&shapes_new_pair);
    assert!(
        texts_new_pair.iter().any(|t| t.contains(
            "File mismatch — Host: episode_02.mkv (00:45:00) | Yours: local_cut.mkv (01:25:00)"
        )),
        "Mismatch banner must re-appear when host/local file pair changes, got: {:?}",
        texts_new_pair
    );
}

#[test]
fn test_audio_only_now_playing_viewport_card() {
    let (mut app, exchange, _cmd_rx, ev_tx) = build_headless_app();
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 720.0));
    let now = Instant::now();

    // Load an audio-only file (duration > 0, no video frame, not loading)
    app.load_file(PathBuf::from("/music/interstellar_ost.flac"));
    app.clear_loading_file();

    let mut track = AudioTrackItem::new(0, "Main Audio", "flac");
    track.channels = Some(2);
    track.sample_rate = Some(48_000.0);
    app.controls_state_mut().audio_dialog.tracks = vec![track];
    let _ = ev_tx;

    // Playing state
    exchange.publish(PlayerUiSnapshot {
        media_position_pts: 30_000_000_000,
        media_duration_pts: 240_000_000_000,
        playback_state: PLAYBACK_STATE_PLAYING,
        ..Default::default()
    });

    let shapes_playing = render_frame_with_input(
        &mut app,
        &ctx,
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        now,
    );
    let texts_playing = collect_rendered_texts(&shapes_playing);

    assert!(
        texts_playing.iter().any(|t| t.contains("Audio Now Playing")),
        "Expected Audio Now Playing header, got: {:?}",
        texts_playing
    );
    assert!(
        texts_playing
            .iter()
            .any(|t| t.contains("interstellar_ost.flac")),
        "Expected audio filename in viewport, got: {:?}",
        texts_playing
    );
    assert!(
        texts_playing.iter().any(|t| t.contains("Playing")),
        "Expected Playing status badge, got: {:?}",
        texts_playing
    );
    assert!(
        texts_playing
            .iter()
            .any(|t| t.contains("FLAC · Stereo · 48.0 kHz")),
        "Expected audio stream specification, got: {:?}",
        texts_playing
    );
    assert!(
        !texts_playing.iter().any(|t| t.contains("Open Media")),
        "Must not show empty Welcome Hub when audio-only file is loaded"
    );

    // Paused state
    exchange.publish(PlayerUiSnapshot {
        media_position_pts: 30_000_000_000,
        media_duration_pts: 240_000_000_000,
        playback_state: PLAYBACK_STATE_PAUSED,
        ..Default::default()
    });
    let shapes_paused = render_frame_with_input(
        &mut app,
        &ctx,
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        now,
    );
    let texts_paused = collect_rendered_texts(&shapes_paused);
    assert!(
        texts_paused.iter().any(|t| t.contains("Paused")),
        "Expected Paused status badge when audio is paused, got: {:?}",
        texts_paused
    );

    // Verify clicking Audio Now-Playing card does NOT trigger open_file
    let mut vp = VideoViewport::new();
    let vp_ctx = egui::Context::default();
    let vp_screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(800.0, 500.0));
    let mut action = Default::default();
    let mut out = vp_ctx.run_ui(
        RawInput {
            screen_rect: Some(vp_screen),
            events: vec![
                Event::PointerMoved(vp_screen.center()),
                Event::PointerButton {
                    pos: vp_screen.center(),
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: vp_screen.center(),
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            let hub = WelcomeHubContext {
                audio_now_playing: Some(AudioNowPlayingContext {
                    filename: "interstellar_ost.flac",
                    is_playing: true,
                    stream_spec: Some("FLAC · Stereo · 48.0 kHz"),
                    cover_texture: None,
                }),
                ..Default::default()
            };
            action = vp.show_with_hub_and_context_menu(ui, hub, |_| {});
        },
    );
    out.textures_delta.clear();
    assert!(
        !action.open_file,
        "Clicking Audio Now-Playing card must not open file dialog"
    );
}

#[test]
fn test_focus_loss_releases_seekbar_drag_cleanly() {
    // 1. Standalone PlaybackControlsBar focus-loss guard
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 120.0));
    let now = Instant::now();
    let snap = PlayerUiSnapshot {
        media_position_pts: 10_000_000_000,
        media_duration_pts: 120_000_000_000,
        playback_state: PLAYBACK_STATE_PLAYING,
        ..Default::default()
    };
    let mut state = ControlsBarState {
        drag_pts_ms: Some(45_000),
        ..Default::default()
    };

    let mut actions = Vec::new();
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            focused: false,
            ..Default::default()
        },
        |ui| {
            actions = PlaybackControlsBar::show(ui, &snap, &mut state, now);
        },
    );
    out.textures_delta.clear();

    assert_eq!(
        state.drag_pts_ms, None,
        "Seekbar drag_pts_ms must be cleared when window loses focus"
    );
    assert!(
        actions.contains(&ControlsBarAction::Seek(45_000)),
        "Focus loss mid-drag must emit final Seek(45_000), got: {:?}",
        actions
    );

    // 2. Full SyncverseApp focus-loss guard
    let (mut app, exchange, cmd_rx, _ev_tx) = build_headless_app();
    let app_ctx = egui::Context::default();
    let app_screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 720.0));
    exchange.publish(snap);
    app.controls_state_mut().drag_pts_ms = Some(62_000);

    let _ = render_frame_with_input(
        &mut app,
        &app_ctx,
        RawInput {
            screen_rect: Some(app_screen),
            focused: false,
            ..Default::default()
        },
        now,
    );

    assert_eq!(
        app.controls_state_mut().drag_pts_ms,
        None,
        "SyncverseApp must clear seekbar drag_pts_ms on OS focus loss"
    );
    let cmds: Vec<PlayerCommand> = cmd_rx.try_iter().collect();
    assert!(
        cmds.iter().any(|c| matches!(c, PlayerCommand::Seek(62_000))),
        "SyncverseApp focus loss mid-drag must commit Seek(62_000), got: {:?}",
        cmds
    );
}

#[test]
fn test_textedit_focus_blocks_playback_and_reaction_hotkeys_and_loading_clears_on_stop_or_escape() {
    let (mut app, exchange, cmd_rx, _ev_tx) = build_headless_app();
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 720.0));
    let now = Instant::now();

    exchange.publish(PlayerUiSnapshot {
        media_position_pts: 20_000_000_000,
        media_duration_pts: 120_000_000_000,
        playback_state: PLAYBACK_STATE_PLAYING,
        ..Default::default()
    });

    // Expand sidebar so Chat TextEdit is rendered (not a modal dialog!)
    app.sidebar_state_mut().is_expanded = true;

    // Frame 1: render once to establish sidebar layout & focus the Chat TextEdit
    let mut text_buf = String::new();
    let text_edit_id = egui::Id::unique("test_focused_text_edit");
    let mut out1 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            // Simulate any TextEdit widget owning keyboard focus
            let resp = ui.add(egui::TextEdit::singleline(&mut text_buf).id(text_edit_id));
            resp.request_focus();
            app.render_ui_at(ui, now);
        },
    );
    out1.textures_delta.clear();

    // Drain any initial commands
    let _ = cmd_rx.try_iter().count();

    // Frame 2: with TextEdit focused (ctx.wants_keyboard_input() == true), press Space, M, S, F, and Num1..Num3
    let mut wants_kb = false;
    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::Key {
                    key: Key::Space,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
                Event::Key {
                    key: Key::M,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
                Event::Key {
                    key: Key::S,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
                Event::Key {
                    key: Key::F,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
                Event::Key {
                    key: Key::Num1,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
                Event::Key {
                    key: Key::Num2,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            let _ = ui.add(egui::TextEdit::singleline(&mut text_buf).id(text_edit_id));
            wants_kb = ui.ctx().egui_wants_keyboard_input();
            app.render_ui_at(ui, now);
        },
    );
    out2.textures_delta.clear();

    assert!(wants_kb, "Focused TextEdit must assert wants_keyboard_input()");
    let cmds: Vec<PlayerCommand> = cmd_rx.try_iter().collect();
    assert!(
        cmds.is_empty(),
        "Focused TextEdit must block all playback & reaction hotkeys, but got: {:?}",
        cmds
    );
    assert!(
        !app.controls_state_mut().is_fullscreen,
        "Focused TextEdit must block 'F' fullscreen toggle"
    );

    // Clear focus and verify `is_loading_file` clears cleanly on Escape
    ctx.memory_mut(|m| m.surrender_focus(text_edit_id));
    app.load_file(PathBuf::from("/videos/stalled_open.mkv"));
    assert_eq!(app.is_loading_file(), Some("stalled_open.mkv"));

    let _ = render_frame_with_input(
        &mut app,
        &ctx,
        RawInput {
            screen_rect: Some(screen),
            events: vec![Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        },
        now,
    );
    assert_eq!(
        app.is_loading_file(),
        None,
        "Escape must clear in-progress is_loading_file spinner"
    );

    // Verify `is_loading_file` also clears cleanly on Stop ('S' hotkey)
    app.load_file(PathBuf::from("/videos/stalled_open_2.mkv"));
    assert_eq!(app.is_loading_file(), Some("stalled_open_2.mkv"));
    let _ = render_frame_with_input(
        &mut app,
        &ctx,
        RawInput {
            screen_rect: Some(screen),
            events: vec![Event::Key {
                key: Key::S,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
            ..Default::default()
        },
        now,
    );
    assert_eq!(
        app.is_loading_file(),
        None,
        "Stop ('S') must clear in-progress is_loading_file spinner"
    );
}
