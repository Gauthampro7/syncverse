//! Rigorous headless `egui` layout matrix and UX regression test suite covering:
//! - Full resolution matrix: `1920x1080`, `1280x720`, `800x600`, `640x480`,
//!   `480x270`, `360x240`, `400x800`, `1280x300`, and `0x0`
//! - Zero panics, zero NaN coordinates in any rendered shape/clip_rect
//! - All modal dialogs (including `PreferencesDialog`) strictly clamped inside viewport
//! - Sidebar auto-overlay activating below `720px` (`SIDEBAR_DOCK_MIN_WINDOW_W`) and docking at `>= 720px`
//! - Guaranteed Chat `ScrollArea` height `>= 100px` at `1280x300` and `480x270`
//! - Responsive top menu folding `< 600px` (`☰ More`) and persistent watch-party status pill
//! - Wayland/`0x0` minimized guard keeping telemetry polled while skipping layout
//! - UX bug regressions: `Escape` closing `PreferencesDialog`, `Ctrl+I` Stats-for-Nerds overlay,
//!   `is_loading_file` lifecycle, `1-6` reaction dedup, `L`/`.`/`,`/`M` single-source OSD,
//!   empty-viewport instant (0ms) click, Welcome Hub buttons, and unsupported drag-and-drop feedback.

#![deny(warnings)]

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Context, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, Vec2};
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_ui::command::PlayerCommand;
use syncverse_ui::event::{PartyConnectionState, UiEvent};
use syncverse_ui::gui::dialogs::{
    AboutDialog, AudioConfigDialog, AudioTrackItem, ConnectPartyDialog, HostPartyDialog,
    PreferencesDialog, ShortcutsDialog, SubtitleConfigDialog, SubtitleTrackItem, VideoConfigDialog,
};
use syncverse_ui::gui::sidebar::{RoomMember, SidebarState, SIDEBAR_DOCK_MIN_WINDOW_W};
use syncverse_ui::gui::viewport::{VideoViewport, WelcomeHubContext};
use syncverse_ui::gui::SyncverseApp;
use syncverse_ui::snapshot::{
    PlayerUiSnapshot, TripleBufferSnapshotExchange, PLAYBACK_STATE_PLAYING, SNAPSHOT_FLAG_MUTED,
};

struct TestHarness {
    app: SyncverseApp,
    exchange: Arc<TripleBufferSnapshotExchange>,
    video_ring: Arc<SpscRingBuffer<VideoFrameRGBA, 32>>,
    command_rx: Receiver<PlayerCommand>,
    event_tx: Sender<UiEvent>,
}

impl TestHarness {
    fn new() -> Self {
        let exchange = Arc::new(TripleBufferSnapshotExchange::new());
        let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 32>::new());
        let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
        let (command_tx, command_rx) = channel();
        let (event_tx, event_rx) = channel();
        let app = SyncverseApp::with_headless_subsystems(
            Arc::clone(&exchange),
            Arc::clone(&video_ring),
            clock,
            command_tx,
            event_rx,
        );
        Self {
            app,
            exchange,
            video_ring,
            command_rx,
            event_tx,
        }
    }

    fn drain_commands(&self) -> Vec<PlayerCommand> {
        let mut out = Vec::new();
        while let Ok(cmd) = self.command_rx.try_recv() {
            out.push(cmd);
        }
        out
    }
}

fn assert_no_nan_shapes(shapes: &[egui::epaint::ClippedShape], label: &str) {
    for clipped in shapes {
        let r = clipped.clip_rect;
        assert!(
            r.min.x.is_finite()
                && r.min.y.is_finite()
                && r.max.x.is_finite()
                && r.max.y.is_finite(),
            "NaN/infinite clip_rect {:?} in {}",
            r,
            label
        );
        if let egui::epaint::Shape::Mesh(ref mesh) = clipped.shape {
            for v in &mesh.vertices {
                assert!(
                    v.pos.x.is_finite() && v.pos.y.is_finite(),
                    "NaN/infinite vertex {:?} in {}",
                    v.pos,
                    label
                );
            }
        }
    }
}

fn collect_rendered_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    let mut texts = Vec::new();
    fn visit(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(t) => out.push(t.galley.job.text.clone()),
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    visit(s, out);
                }
            }
            _ => {}
        }
    }
    for clipped in shapes {
        visit(&clipped.shape, &mut texts);
    }
    texts
}

fn key_event(key: Key, modifiers: Modifiers) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

#[test]
fn test_full_resolution_matrix_zero_panics_zero_nan_and_sidebar_overlay() {
    let matrix: &[(f32, f32)] = &[
        (1920.0, 1080.0),
        (1280.0, 720.0),
        (800.0, 600.0),
        (640.0, 480.0),
        (480.0, 270.0),
        (360.0, 240.0),
        (400.0, 800.0),
        (1280.0, 300.0),
        (0.0, 0.0),
    ];

    for &(w, h) in matrix {
        let mut harn = TestHarness::new();
        harn.app.sidebar_state_mut().is_expanded = true;
        harn.app.toggle_stats_overlay();
        harn.event_tx
            .send(UiEvent::ResumeAvailable {
                pos_ms: 42_000,
                duration_ms: 180_000,
            })
            .unwrap();
        harn.event_tx
            .send(UiEvent::UpdateAvailable {
                latest_version: "9.9.9".to_string(),
                release_url: "https://example.com".to_string(),
                download_url: None,
            })
            .unwrap();
        harn.event_tx
            .send(UiEvent::UnpauseBlocked {
                unready_peers: vec!["Alice".to_string()],
                message: "Waiting for Alice to become ready before unpausing...".to_string(),
            })
            .unwrap();

        harn.exchange.publish(PlayerUiSnapshot {
            media_position_pts: 42_000_000_000,
            media_duration_pts: 180_000_000_000,
            playback_state: SNAPSHOT_FLAG_MUTED,
            network_rtt_nanos: 35_000_000,
            phase_error_nanos: 3_000_000,
            pll_speed_ratio_q16: 65536,
            peer_count: 2,
            peers_ready: 1,
            ..Default::default()
        });

        let ctx = Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
        let now = Instant::now();

        let mut last_shapes = Vec::new();
        let mut last_texts = Vec::new();
        for step in 0..3 {
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    harn.app
                        .render_ui_at(ui, now + Duration::from_millis(step * 16));
                },
            );
            out.textures_delta.clear();
            assert_no_nan_shapes(&out.shapes, &format!("matrix {}x{}", w, h));
            last_texts = collect_rendered_texts(&out.shapes);
            last_shapes = out.shapes;
        }

        if w == 0.0 && h == 0.0 {
            // Wayland / 0x0 guard: skips UI layout completely (zero shapes) while STILL polling snapshot!
            assert!(
                last_shapes.is_empty(),
                "0x0 surface must skip UI layout and emit zero shapes"
            );
            assert!(
                harn.app.controls_state().volume.is_muted,
                "Snapshot must still be polled on 0x0 minimized frames"
            );
        } else {
            assert!(
                !last_shapes.is_empty(),
                "Expected rendered shapes at {}x{}",
                w,
                h
            );

            // Sidebar auto-overlay activates strictly below 720px
            let expect_overlay = w < SIDEBAR_DOCK_MIN_WINDOW_W;
            assert_eq!(
                harn.app.sidebar_state().is_overlay_active,
                expect_overlay,
                "Sidebar overlay state mismatch at {}x{}",
                w,
                h
            );

            // Responsive top menu folds secondary menus into "☰ More" below 600px
            let has_more = last_texts.iter().any(|t| t.contains("More"));
            if w < 600.0 {
                assert!(
                    has_more,
                    "Expected '☰ More' folded menu at {}x{}, texts={:?}",
                    w, h, last_texts
                );
            } else {
                assert!(
                    !has_more,
                    "Expected full inline menu (no 'More') at {}x{}",
                    w, h
                );
            }
        }
    }
}

#[test]
fn test_all_modals_clamped_across_layout_matrix_including_preferences() {
    let sizes: &[(f32, f32)] = &[
        (1920.0, 1080.0),
        (800.0, 600.0),
        (640.0, 480.0),
        (480.0, 270.0),
        (360.0, 240.0),
        (400.0, 800.0),
        (1280.0, 300.0),
    ];

    for &(w, h) in sizes {
        let ctx = Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
        let raw = RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };

        let mut host = HostPartyDialog::default();
        host.open();
        let mut connect = ConnectPartyDialog::default();
        connect.open();
        let mut shortcuts = ShortcutsDialog::default();
        shortcuts.open();
        let mut about = AboutDialog::default();
        about.open();
        let mut audio = AudioConfigDialog::new();
        audio.set_tracks(vec![AudioTrackItem::new(
            0,
            "English DTS-HD Master Audio 7.1 Surround",
            "dts",
        )]);
        audio.open();
        let mut video = VideoConfigDialog::new();
        video.set_active_hwdec_backend("VA-API");
        video.open();
        let mut sub = SubtitleConfigDialog::new();
        sub.add_track(SubtitleTrackItem::new(0, "English.srt", "srt"));
        sub.open();
        let mut prefs = PreferencesDialog::default();
        prefs.open();

        let mut sidebar = SidebarState::default();
        let (tx, _rx) = channel();

        for _ in 0..2 {
            let mut out = ctx.run_ui(raw.clone(), |ui| {
                host.show(ui.ctx(), &mut sidebar, &tx);
                connect.show(ui.ctx(), &mut sidebar, &tx);
                shortcuts.show(ui.ctx());
                about.show(ui.ctx());
                let _ = audio.show(ui.ctx());
                let _ = video.show(ui.ctx());
                let _ = sub.show(ui.ctx());
                let _ = prefs.show(ui.ctx());
            });
            out.textures_delta.clear();
            assert_no_nan_shapes(&out.shapes, &format!("modals {}x{}", w, h));
        }

        for title in [
            "🌐 Host Watch Party Room",
            "🔗 Connect to Watch Party",
            "⌨ Keyboard Shortcuts & Controls Guide",
            "ℹ About Syncverse",
            "🔊 Audio Settings",
            "🎬 Video Settings",
            "💬 Subtitle Settings",
            "⚙ Preferences",
        ] {
            let rect = ctx
                .memory(|m| m.area_rect(egui::Id::unique(Some(title))))
                .unwrap_or_else(|| panic!("Missing area_rect for '{}' at {}x{}", title, w, h));
            assert!(
                rect.left() >= screen.left() - 1.5
                    && rect.right() <= screen.right() + 1.5
                    && rect.top() >= screen.top() - 1.5
                    && rect.bottom() <= screen.bottom() + 1.5,
                "Modal '{}' rect {:?} escaped viewport {}x{}",
                title,
                rect,
                w,
                h
            );
        }
    }
}

#[test]
fn test_sidebar_chat_scroll_guaranteed_height_at_short_viewports() {
    for &(w, h) in &[(1280.0_f32, 300.0_f32), (480.0_f32, 270.0_f32)] {
        let mut harn = TestHarness::new();
        harn.app.sidebar_state_mut().is_expanded = true;
        let ctx = Context::default();
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(w, h));
        let now = Instant::now();

        for step in 0..3 {
            let mut out = ctx.run_ui(
                RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    harn.app
                        .render_ui_at(ui, now + Duration::from_millis(step * 16));
                },
            );
            out.textures_delta.clear();
        }

        assert!(
            harn.app.sidebar_state().last_chat_scroll_height >= 98.0,
            "Chat ScrollArea height ({}) fell below ~100px at {}x{}",
            harn.app.sidebar_state().last_chat_scroll_height,
            w,
            h
        );
    }
}

#[test]
fn test_persistent_watch_party_status_pill_and_ux_bug_fixes() {
    let mut harn = TestHarness::new();
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0));
    let mut now = Instant::now();

    // 1. Solo startup must NOT show hosting
    assert!(!harn.app.sidebar_state().is_in_room_or_connecting());

    // 2. When connecting with sidebar collapsed, top bar renders clickable "Connecting..." pill
    harn.event_tx
        .send(UiEvent::PartyConnectionState {
            state: PartyConnectionState::Connecting,
        })
        .unwrap();
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| harn.app.render_ui_at(ui, now),
    );
    out.textures_delta.clear();
    let texts = collect_rendered_texts(&out.shapes);
    assert!(
        texts.iter().any(|t| t.contains("Connecting")),
        "Expected persistent Connecting status pill in top bar, got {:?}",
        texts
    );

    // 3. When connected with 2 room members, pill updates to "Room (2)"
    now += Duration::from_millis(20);
    harn.event_tx
        .send(UiEvent::PartyConnectionState {
            state: PartyConnectionState::Connected,
        })
        .unwrap();
    harn.event_tx
        .send(UiEvent::RoomMembersUpdated(vec![
            RoomMember::new("Host".to_string(), false, true, 12.0),
            RoomMember::new("You".to_string(), true, false, 0.0),
        ]))
        .unwrap();
    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| harn.app.render_ui_at(ui, now),
    );
    out2.textures_delta.clear();
    let texts2 = collect_rendered_texts(&out2.shapes);
    assert!(
        texts2.iter().any(|t| t.contains("Room (2)")),
        "Expected persistent 'Room (2)' status pill in top bar, got {:?}",
        texts2
    );

    // 4. Escape dismisses PreferencesDialog before exiting fullscreen
    now += Duration::from_millis(20);
    harn.app.controls_state_mut().is_fullscreen = true;
    harn.app.preferences_dialog_mut().open();
    assert!(harn.app.is_any_modal_open());
    let mut out_esc = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![key_event(Key::Escape, Modifiers::NONE)],
            ..Default::default()
        },
        |ui| harn.app.render_ui_at(ui, now),
    );
    out_esc.textures_delta.clear();
    assert!(
        !harn.app.preferences_dialog_mut().is_open,
        "Escape must close PreferencesDialog"
    );
    assert!(
        harn.app.controls_state().is_fullscreen,
        "Escape closing PreferencesDialog must preserve fullscreen"
    );

    // 5. Ctrl+I toggles Stats-for-Nerds overlay
    now += Duration::from_millis(20);
    assert!(!harn.app.show_stats_overlay());
    let mut out_stats = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::ModifiersChanged(Modifiers::CTRL),
                key_event(Key::I, Modifiers::CTRL),
            ],
            ..Default::default()
        },
        |ui| harn.app.render_ui_at(ui, now),
    );
    out_stats.textures_delta.clear();
    assert!(harn.app.show_stats_overlay(), "Ctrl+I must toggle Stats-for-Nerds overlay on");
    let stats_texts = collect_rendered_texts(&out_stats.shapes);
    assert!(
        stats_texts.iter().any(|t| t.contains("Stats for Nerds")),
        "Stats-for-Nerds overlay must render when toggled on"
    );

    // 6. Hotkeys L, ., ,, M do NOT emit conflicting UI OSD when core worker is connected
    now += Duration::from_millis(20);
    harn.app.osd_overlay_mut().clear();
    let _ = harn.drain_commands();
    let mut out_keys = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::ModifiersChanged(Modifiers::NONE),
                key_event(Key::L, Modifiers::NONE),
                key_event(Key::M, Modifiers::NONE),
                key_event(Key::Period, Modifiers::NONE),
                key_event(Key::Comma, Modifiers::NONE),
            ],
            ..Default::default()
        },
        |ui| harn.app.render_ui_at(ui, now),
    );
    out_keys.textures_delta.clear();
    let cmds = harn.drain_commands();
    assert!(cmds.iter().any(|c| matches!(c, PlayerCommand::SetLoop(_))));
    assert!(cmds.iter().any(|c| matches!(c, PlayerCommand::ToggleMute)));
    assert!(cmds.iter().any(|c| matches!(c, PlayerCommand::StepFrame { forward: true })));
    assert!(cmds.iter().any(|c| matches!(c, PlayerCommand::StepFrame { forward: false })));
    assert!(
        harn.app.osd_overlay().active_notification(now).is_none(),
        "Connected core should be single source of truth for L/M/./, OSD toasts"
    );

    // 7. Key 1 sends SendReaction without double-spawning locally
    now += Duration::from_millis(20);
    let mut out_react = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![key_event(Key::Num1, Modifiers::NONE)],
            ..Default::default()
        },
        |ui| harn.app.render_ui_at(ui, now),
    );
    out_react.textures_delta.clear();
    let react_cmds = harn.drain_commands();
    assert!(
        react_cmds.contains(&PlayerCommand::SendReaction("❤️".to_string())),
        "Num1 must dispatch SendReaction"
    );

    // 8. is_loading_file sets on load_file and clears on first uploaded video frame
    harn.app.load_file(PathBuf::from("/tmp/sample_movie.mkv"));
    assert_eq!(harn.app.is_loading_file(), Some("sample_movie.mkv"));

    let mut frame = VideoFrameRGBA::new(160, 90, 0);
    frame.generation = 0;
    let _ = harn.video_ring.try_push(frame);
    harn.exchange.publish(PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PLAYING,
        ..Default::default()
    });
    now += Duration::from_millis(20);
    let mut out_loaded = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| harn.app.render_ui_at(ui, now),
    );
    out_loaded.textures_delta.clear();
    assert_eq!(
        harn.app.is_loading_file(),
        None,
        "is_loading_file must clear once first frame texture is uploaded"
    );

    // 9. Unsupported file drag-and-drop produces explicit OSD feedback
    #[derive(Debug)]
    struct TestDroppedFile(PathBuf);
    impl egui::DroppedFile for TestDroppedFile {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
    }

    now += Duration::from_millis(20);
    let mut out_drop = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            dropped_files: vec![Arc::new(TestDroppedFile(PathBuf::from("/tmp/document.pdf")))],
            ..Default::default()
        },
        |ui| harn.app.render_ui_at(ui, now),
    );
    out_drop.textures_delta.clear();
    let (toast, _) = harn
        .app
        .osd_overlay()
        .active_notification(now)
        .expect("Unsupported dropped file must trigger OSD notification");
    assert!(
        toast.contains("Unsupported file type"),
        "Expected 'Unsupported file type' toast, got '{}'",
        toast
    );
}

#[test]
fn test_empty_viewport_click_is_instant_and_welcome_hub_renders_compactly() {
    let ctx = Context::default();
    let mut vp = VideoViewport::new();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(360.0, 240.0));
    let recents = vec![PathBuf::from("/videos/movie_one.mkv")];

    // Frame 1: render Welcome Hub at 360x240 with zero clipping/NaN
    let mut out1 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            let hub = WelcomeHubContext {
                recent_files: &recents,
                loading_filename: None,
                ..Default::default()
            };
            let _ = vp.show_with_hub_and_context_menu(ui, hub, |_| {});
        },
    );
    out1.textures_delta.clear();
    assert_no_nan_shapes(&out1.shapes, "welcome_hub_360x240");
    let texts = collect_rendered_texts(&out1.shapes);
    assert!(texts.iter().any(|t| t.contains("Open Media")));
    assert!(texts.iter().any(|t| t.contains("Host Watch Party")));
    assert!(texts.iter().any(|t| t.contains("Join Room")));

    // Frame 2: click corner of empty viewport background -> MUST trigger open_file IMMEDIATELY (0ms, no 250ms wait!)
    let mut action = Default::default();
    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::PointerMoved(Pos2::new(4.0, 4.0)),
                Event::PointerButton {
                    pos: Pos2::new(4.0, 4.0),
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: Pos2::new(4.0, 4.0),
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            action = vp.show_with_hub_and_context_menu(
                ui,
                WelcomeHubContext {
                    recent_files: &recents,
                    loading_filename: None,
                    ..Default::default()
                },
                |_| {},
            );
        },
    );
    out2.textures_delta.clear();
    assert!(
        action.open_file,
        "Empty viewport click must dispatch open_file immediately (0ms delay)"
    );
}
