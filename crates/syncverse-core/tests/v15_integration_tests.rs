//! Deterministic v1.5.0 Wave 2 cross-crate integration tests.
//!
//! Strictly adheres to `AGENTS.md` §4.7 (2-vCPU CI anti-flake invariants):
//! - Explicit anchored `Instant` timestamps for deterministic UI frames.
//! - Bounded polling loops with generous deadlines instead of blind `thread::sleep`.
//! - Isolated `TempDirGuard` directories with zero mutation of user `$HOME`.

#![deny(warnings)]

use std::net::{SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_common::keybindings::{KeyAction, KeyBindings, KeyCombo, KeybindPreset, LogicalKey};
use syncverse_common::userdata::UserDirs;
use syncverse_core::playback_runtime::{
    run_playback_worker_with_dirs, AudioWorkerCommand, VIDEO_RING_CAPACITY,
};
use syncverse_sync::client::ClientConnectionState;
use syncverse_sync::wire::{HelloStatus, ModerationAction};
use syncverse_sync::ClientNode;
use syncverse_ui::egui::{
    self, epaint::ClippedShape, vec2, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect,
    Shape,
};
use syncverse_ui::event::{PartyConnectionState, PartyFailReason};
use syncverse_ui::gui::dialogs::ShortcutsDialog;
use syncverse_ui::gui::effects_dialog::{EffectsAction, EffectsDialog, EffectsTab};
use syncverse_ui::gui::playlist::PlaylistManager;
use syncverse_ui::gui::sidebar::SidebarState;
use syncverse_ui::gui::video_effects::VideoDeinterlaceMode;
use syncverse_ui::gui::viewport::VideoViewport;
use syncverse_ui::{
    PlayerCommand, PlayerUiSnapshot, RoomMember, SyncverseApp, TripleBufferSnapshotExchange,
    UiEvent,
};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("{}_{}_{}", prefix, std::process::id(), nanos));
        let _ = std::fs::create_dir_all(&dir);
        Self(dir)
    }

    fn user_dirs(&self) -> UserDirs {
        let config = self.0.join("config");
        let state = self.0.join("state");
        let _ = std::fs::create_dir_all(&config);
        let _ = std::fs::create_dir_all(&state);
        UserDirs { config, state }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .expect("ephemeral UDP bind")
        .local_addr()
        .expect("local addr")
        .port()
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

fn collect_events_until<F>(rx: &Receiver<UiEvent>, timeout: Duration, mut done: F) -> Vec<UiEvent>
where
    F: FnMut(&[UiEvent]) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut events = Vec::new();
    while Instant::now() < deadline {
        if done(&events) {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(remaining.min(Duration::from_millis(25))) {
            Ok(ev) => {
                events.push(ev);
                if done(&events) {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    events
}

#[test]
fn test_effects_dialog_video_tab_emits_rotate_flip_deinterlace_and_viewport_aspect() {
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1024.0, 960.0));
    let mut dlg = EffectsDialog::new();
    dlg.open(EffectsTab::Video);

    let run_frame = |dlg: &mut EffectsDialog, events: Vec<Event>| -> (egui::FullOutput, Vec<EffectsAction>) {
        let mut actions = Vec::new();
        let mut out = ctx.run_ui(
            RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui_ctx| {
                actions = dlg.show(ui_ctx);
            },
        );
        out.textures_delta.clear();
        (out, actions)
    };

    // Settle layout across two frames
    let _ = run_frame(&mut dlg, Vec::new());
    let (out, _) = run_frame(&mut dlg, Vec::new());

    // 1. Click "Rotate 90° CW (0°)" -> emits user_rotation_degrees == 90
    let rot_pos = find_text_center(&out.shapes, "Rotate 90° CW (0°)")
        .expect("Video tab must render Rotate 90° CW (0°) button");
    let (_, actions) = run_frame(&mut dlg, click_events(rot_pos));
    assert!(
        actions.iter().any(|a| matches!(
            a,
            EffectsAction::VideoAdjustmentsChanged(adj) if adj.user_rotation_degrees == 90
        )),
        "Clicking Rotate 90° CW must emit VideoAdjustmentsChanged with 90° rotation, got {:?}",
        actions
    );
    let (out_after_rot, _) = run_frame(&mut dlg, Vec::new());
    assert!(
        find_text_center(&out_after_rot.shapes, "Rotate 90° CW (90°)").is_some(),
        "Rotate button must show updated 90° badge"
    );

    // 2. Click "Flip H" -> emits flip_horizontal == true
    let flip_h_pos = find_text_center(&out_after_rot.shapes, "Flip H")
        .expect("Video tab must render Flip H checkbox");
    let (out_after_fliph, actions) = run_frame(&mut dlg, click_events(flip_h_pos));
    assert!(
        actions.iter().any(|a| matches!(
            a,
            EffectsAction::VideoAdjustmentsChanged(adj) if adj.flip_horizontal && adj.user_rotation_degrees == 90
        )),
        "Clicking Flip H must emit VideoAdjustmentsChanged with flip_horizontal=true"
    );

    // 3. Click "Flip V" -> emits flip_vertical == true
    let flip_v_pos = find_text_center(&out_after_fliph.shapes, "Flip V")
        .expect("Video tab must render Flip V checkbox");
    let (out_after_flipv, actions) = run_frame(&mut dlg, click_events(flip_v_pos));
    assert!(
        actions.iter().any(|a| matches!(
            a,
            EffectsAction::VideoAdjustmentsChanged(adj) if adj.flip_vertical && adj.flip_horizontal
        )),
        "Clicking Flip V must emit VideoAdjustmentsChanged with flip_vertical=true"
    );

    // 4. Open Deinterlace ComboBox and select "Bob / Spatial (GPU)"
    let deint_combo_pos = collect_rendered_texts(&out_after_flipv.shapes)
        .into_iter()
        .find(|(t, _)| t.trim() == "Off")
        .map(|(_, r)| r.center())
        .expect("Video tab must render Deinterlace ComboBox showing Off");
    let (out_combo_click, _) = run_frame(&mut dlg, click_events(deint_combo_pos));
    let bob_pos = find_text_center(&out_combo_click.shapes, "Bob / Spatial")
        .or_else(|| {
            let (out_combo_open, _) = run_frame(&mut dlg, Vec::new());
            find_text_center(&out_combo_open.shapes, "Bob / Spatial")
        })
        .expect("Deinterlace ComboBox popup must list Bob / Spatial");
    let (out_after_deint, actions) = run_frame(&mut dlg, click_events(bob_pos));
    let final_adj = actions
        .iter()
        .find_map(|a| match a {
            EffectsAction::VideoAdjustmentsChanged(adj) => Some(*adj),
            _ => None,
        })
        .expect("Selecting Bob / Spatial must emit VideoAdjustmentsChanged");
    assert_eq!(final_adj.deinterlace, VideoDeinterlaceMode::BobSpatial);
    assert_eq!(final_adj.user_rotation_degrees, 90);
    assert!(final_adj.flip_horizontal);
    assert!(final_adj.flip_vertical);

    // 5. Verify VideoViewport swaps display aspect width/height on 90°/270° effective rotation
    let mut viewport = VideoViewport::new();
    viewport.set_video_dimensions(1920, 1080);
    assert_eq!(viewport.effective_display_dimensions(), (1920.0, 1080.0));
    viewport.set_video_adjustments(&ctx, final_adj);
    assert_eq!(viewport.effective_rotation_degrees(), 90);
    assert_eq!(
        viewport.effective_display_dimensions(),
        (1080.0, 1920.0),
        "90° user rotation must swap display width and height for aspect calculation"
    );
    // Container 90° + user 90° = 180° -> unswapped landscape
    viewport.set_rotation_degrees(90);
    assert_eq!(viewport.effective_rotation_degrees(), 180);
    assert_eq!(viewport.effective_display_dimensions(), (1920.0, 1080.0));

    // 6. Click "Reset to Defaults" -> returns everything to identity
    let reset_pos = find_text_center(&out_after_deint.shapes, "Reset to Defaults")
        .expect("Video tab must render Reset to Defaults button");
    let (_, reset_actions) = run_frame(&mut dlg, click_events(reset_pos));
    let reset_adj = reset_actions
        .iter()
        .find_map(|a| match a {
            EffectsAction::VideoAdjustmentsChanged(adj) => Some(*adj),
            _ => None,
        })
        .expect("Reset to Defaults must emit VideoAdjustmentsChanged");
    assert!(reset_adj.is_identity());
    assert_eq!(reset_adj.user_rotation_degrees, 0);
    assert!(!reset_adj.flip_horizontal);
    assert!(!reset_adj.flip_vertical);
    assert_eq!(reset_adj.deinterlace, VideoDeinterlaceMode::Off);
}

#[test]
fn test_shortcuts_dialog_preset_switching_rebind_and_app_keybinding_dispatch() {
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1024.0, 768.0));
    let mut dialog = ShortcutsDialog::default();
    let mut bindings = KeyBindings::from_preset(KeybindPreset::SyncverseDefault);
    dialog.open();

    // Settle layout
    let mut out_settle = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |c| {
            let _ = dialog.show_with_bindings(c, &mut bindings);
        },
    );
    out_settle.textures_delta.clear();
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |c| {
            let _ = dialog.show_with_bindings(c, &mut bindings);
        },
    );
    out.textures_delta.clear();
    assert_eq!(bindings.preset(), Some(KeybindPreset::SyncverseDefault));

    // Switch preset SyncverseDefault -> Mpv via UI click
    let mpv_pos =
        find_text_center(&out.shapes, "mpv").expect("ShortcutsDialog must render mpv preset");
    let mut mpv_res = Default::default();
    let mut out_mpv = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: click_events(mpv_pos),
            ..Default::default()
        },
        |c| {
            mpv_res = dialog.show_with_bindings(c, &mut bindings);
        },
    );
    out_mpv.textures_delta.clear();
    assert!(mpv_res.changed);
    assert_eq!(bindings.preset(), Some(KeybindPreset::Mpv));
    assert_eq!(
        bindings.binding_for(KeyAction::Stop),
        Some(KeyCombo::plain(LogicalKey::Q))
    );

    // Switch preset Mpv -> YouTube via UI click
    let yt_pos = find_text_center(&out_mpv.shapes, "YouTube")
        .expect("ShortcutsDialog must render YouTube preset");
    let mut yt_res = Default::default();
    let mut out_yt = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: click_events(yt_pos),
            ..Default::default()
        },
        |c| {
            yt_res = dialog.show_with_bindings(c, &mut bindings);
        },
    );
    out_yt.textures_delta.clear();
    assert!(yt_res.changed);
    assert_eq!(bindings.preset(), Some(KeybindPreset::YouTube));
    assert_eq!(
        bindings.binding_for(KeyAction::TogglePlayPause),
        Some(KeyCombo::plain(LogicalKey::K))
    );

    // Interactive rebind capture: rebind RotateVideo to Ctrl+Shift+T
    dialog.capturing_action = Some(KeyAction::RotateVideo);
    let mut rebind_res = Default::default();
    let mut out_rebind = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![key_press_event(
                Key::T,
                Modifiers {
                    ctrl: true,
                    shift: true,
                    ..Default::default()
                },
            )],
            ..Default::default()
        },
        |c| {
            rebind_res = dialog.show_with_bindings(c, &mut bindings);
        },
    );
    out_rebind.textures_delta.clear();
    assert!(rebind_res.changed);
    assert!(!dialog.is_capturing());
    assert_eq!(
        bindings.binding_for(KeyAction::RotateVideo),
        Some(KeyCombo::new(true, false, true, LogicalKey::T))
    );

    // Verify SyncverseApp dispatches configurable shortcuts (Ctrl+R rotate, Shift+H flip, YouTube K pause)
    let (mut app, _exchange, _ev_tx, cmd_rx) = make_headless_app();
    let app_ctx = egui::Context::default();
    let now = Instant::now();
    let mut out_init = app_ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_init.textures_delta.clear();

    // Default preset: Ctrl+R rotates video to 90°
    let mut out_rot = app_ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![key_press_event(Key::R, Modifiers::CTRL)],
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_rot.textures_delta.clear();
    assert_eq!(app.viewport().effective_rotation_degrees(), 90);

    // Default preset: Shift+H toggles horizontal flip
    let mut out_flip = app_ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![key_press_event(Key::H, Modifiers::SHIFT)],
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_flip.textures_delta.clear();
    assert!(app.viewport().video_adjustments().flip_horizontal);

    // Switch app to YouTube preset: K triggers TogglePause (and NOT AdjustAudioDelay)
    *app.keybindings_mut() = KeyBindings::from_preset(KeybindPreset::YouTube);
    let mut out_k = app_ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![key_press_event(Key::K, Modifiers::NONE)],
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_k.textures_delta.clear();
    let mut cmds = Vec::new();
    while let Ok(c) = cmd_rx.try_recv() {
        cmds.push(c);
    }
    assert!(
        cmds.iter().any(|c| matches!(c, PlayerCommand::TogglePause)),
        "YouTube preset K must dispatch TogglePause, got {:?}",
        cmds
    );
    assert!(
        !cmds
            .iter()
            .any(|c| matches!(c, PlayerCommand::AdjustAudioDelay(_))),
        "YouTube preset K must not double-fire AdjustAudioDelay, got {:?}",
        cmds
    );
}

#[test]
fn test_sidebar_room_locked_badge_and_host_lock_unlock_and_export_chat_buttons() {
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));
    let mut sidebar = SidebarState::new();
    sidebar.is_expanded = true;
    sidebar.members = vec![RoomMember::new("Alice".to_string(), true, true, 0.0)];
    let snapshot = PlayerUiSnapshot::default();
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();

    // Frame 1: unlocked Host sees "Lock Room" and does NOT see "Room Locked" badge
    let mut out1 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            sidebar.show(ui, &snapshot, &[], &cmd_tx);
        },
    );
    out1.textures_delta.clear();
    assert!(
        find_text_center(&out1.shapes, "Room Locked").is_none(),
        "Room Locked badge must be hidden when room_locked is false"
    );
    let lock_pos = find_text_center(&out1.shapes, "Lock Room")
        .expect("Host sidebar must render Lock Room button");

    // Click "Lock Room" -> emits "/lock"
    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: click_events(lock_pos),
            ..Default::default()
        },
        |ui| {
            sidebar.show(ui, &snapshot, &[], &cmd_tx);
        },
    );
    out2.textures_delta.clear();
    assert_eq!(
        cmd_rx.try_recv().ok(),
        Some(PlayerCommand::ExecuteSlashCommand("/lock".to_string()))
    );

    // Set room_locked = true -> badge & "Unlock Room" button appear
    sidebar.room_locked = true;
    let mut out3 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            sidebar.show(ui, &snapshot, &[], &cmd_tx);
        },
    );
    out3.textures_delta.clear();
    assert!(
        find_text_center(&out3.shapes, "Room Locked").is_some(),
        "Sidebar must render Room Locked badge when room_locked is true"
    );
    let unlock_pos = find_text_center(&out3.shapes, "Unlock Room")
        .expect("Host sidebar must render Unlock Room button when locked");

    // Click "Unlock Room" -> emits "/unlock"
    let mut out4 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: click_events(unlock_pos),
            ..Default::default()
        },
        |ui| {
            sidebar.show(ui, &snapshot, &[], &cmd_tx);
        },
    );
    out4.textures_delta.clear();
    assert_eq!(
        cmd_rx.try_recv().ok(),
        Some(PlayerCommand::ExecuteSlashCommand("/unlock".to_string()))
    );

    // Click "Export Chat" -> emits "/export-chat md"
    let export_pos = find_text_center(&out4.shapes, "Export Chat")
        .expect("Sidebar must render Export Chat button");
    let mut out5 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: click_events(export_pos),
            ..Default::default()
        },
        |ui| {
            sidebar.show(ui, &snapshot, &[], &cmd_tx);
        },
    );
    out5.textures_delta.clear();
    assert_eq!(
        cmd_rx.try_recv().ok(),
        Some(PlayerCommand::ExecuteSlashCommand(
            "/export-chat md".to_string()
        ))
    );

    // Verify SyncverseApp applies UiEvent::RoomLockChanged(true / false)
    let (mut app, _exchange, ev_tx, _app_cmd_rx) = make_headless_app();
    let app_ctx = egui::Context::default();
    let now = Instant::now();
    ev_tx.send(UiEvent::RoomLockChanged(true)).unwrap();
    let mut out_l1 = app_ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_l1.textures_delta.clear();
    assert!(app.sidebar_state().room_locked);
    ev_tx.send(UiEvent::RoomLockChanged(false)).unwrap();
    let mut out_l2 = app_ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_l2.textures_delta.clear();
    assert!(!app.sidebar_state().room_locked);
}

#[test]
fn test_e2e_moderation_slash_commands_and_chat_export() {
    let tmp = TempDirGuard::new("syncverse_v15_mod_export");
    let dirs = tmp.user_dirs();
    let state_dir = dirs.state.clone();
    let port = free_udp_port();
    let host_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));

    let worker_running = Arc::clone(&running);
    let worker_dirs = dirs.clone();
    let host_worker = thread::spawn(move || {
        run_playback_worker_with_dirs(
            cmd_rx,
            audio_tx,
            event_tx,
            exchange,
            video_ring,
            clock,
            worker_running,
            Some(worker_dirs),
        );
    });

    // 1. Start hosting watch party
    cmd_tx
        .send(PlayerCommand::HostParty {
            port,
            room: "ModRoom".to_string(),
            username: "Alice".to_string(),
            password: None,
            enable_upnp: false,
        })
        .unwrap();
    let host_ready = collect_events_until(&event_rx, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                UiEvent::NewChatRecord(r) if String::from_utf8_lossy(&r.payload).contains("Hosting watch party")
            )
        })
    });
    assert!(
        host_ready.iter().any(|e| matches!(
            e,
            UiEvent::NewChatRecord(r) if String::from_utf8_lossy(&r.payload).contains("Hosting watch party")
        )),
        "Host worker must confirm room bind"
    );

    // 2. Connect a real ClientNode ("Bob") over localhost
    let mut bob = ClientNode::bind("127.0.0.1:0", host_addr, 2).expect("bind Bob client");
    bob.begin_join("Bob");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        bob.tick();
        while let Ok(Some(_)) = bob.poll_and_process() {}
        if bob.connection_state() == ClientConnectionState::Connected {
            break;
        }
        thread::yield_now();
    }
    assert_eq!(
        bob.connection_state(),
        ClientConnectionState::Connected,
        "Bob must connect to hosted room"
    );

    // 3. Seed chat + bookmark and test `/export-chat` across md, txt, jsonl, bookmarks
    cmd_tx
        .send(PlayerCommand::SendChatMessage(
            "Hello v1.5 export!".to_string(),
        ))
        .unwrap();
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/bookmark Epic Intro".to_string(),
        ))
        .unwrap();
    let _ = collect_events_until(&event_rx, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                UiEvent::NewChatRecord(r) if r.is_bookmark()
            )
        })
    });

    for (cmd, expected_ext) in [
        ("/export-chat md", ".md"),
        ("/export-chat txt", ".txt"),
        ("/export-chat jsonl", ".jsonl"),
        ("/export-chat bookmarks", ".md"),
    ] {
        cmd_tx
            .send(PlayerCommand::ExecuteSlashCommand(cmd.to_string()))
            .unwrap();
        let evs = collect_events_until(&event_rx, Duration::from_secs(5), |evs| {
            evs.iter().any(|e| {
                matches!(
                    e,
                    UiEvent::HudNotification { text, .. } if text.contains("Exported") && text.contains(expected_ext)
                )
            })
        });
        let hud = evs
            .iter()
            .find_map(|e| match e {
                UiEvent::HudNotification { text, .. }
                    if text.contains("Exported") && text.contains(expected_ext) =>
                {
                    Some(text.clone())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("Expected export HUD toast for `{cmd}`, got {:?}", evs));
        let path_str = hud
            .split(" to ")
            .nth(1)
            .expect("Export HUD toast must include saved path");
        let saved_path = PathBuf::from(path_str);
        assert_eq!(saved_path.parent(), Some(state_dir.as_path()));
        let contents = std::fs::read_to_string(&saved_path).expect("read exported file");
        if cmd.ends_with("bookmarks") {
            assert!(
                contents.contains("Epic Intro"),
                "Bookmarks cue sheet must include bookmark label"
            );
        } else {
            assert!(
                contents.contains("Hello v1.5 export!"),
                "Export `{cmd}` must include seeded chat message"
            );
        }
    }

    // 4. `/lock`: Host emits RoomLockChanged(true), Bob receives RoomLocked notice, Carol rejected as RoomLocked
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand("/lock".to_string()))
        .unwrap();
    let lock_evs = collect_events_until(&event_rx, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| matches!(e, UiEvent::RoomLockChanged(true)))
    });
    assert!(
        lock_evs
            .iter()
            .any(|e| matches!(e, UiEvent::RoomLockChanged(true))),
        "Host /lock must emit UiEvent::RoomLockChanged(true)"
    );

    let mut bob_saw_lock = false;
    let lock_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < lock_deadline {
        bob.tick();
        while let Ok(Some(_)) = bob.poll_and_process() {}
        if bob
            .poll_moderation_notices()
            .iter()
            .any(|n| n.action == ModerationAction::RoomLocked)
        {
            bob_saw_lock = true;
            break;
        }
        thread::yield_now();
    }
    assert!(bob_saw_lock, "Bob must receive ModerationAction::RoomLocked");

    // Verify a client worker attempting to join the locked room surfaces PartyFailReason::RoomLocked
    let (c_cmd_tx, c_cmd_rx) = channel::<PlayerCommand>();
    let (c_ev_tx, c_ev_rx) = channel::<UiEvent>();
    let (c_audio_tx, _c_audio_rx) = channel::<AudioWorkerCommand>();
    let c_exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let c_video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let c_clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let c_running = Arc::new(AtomicBool::new(true));
    let c_worker_running = Arc::clone(&c_running);
    let carol_worker = thread::spawn(move || {
        run_playback_worker_with_dirs(
            c_cmd_rx,
            c_audio_tx,
            c_ev_tx,
            c_exchange,
            c_video_ring,
            c_clock,
            c_worker_running,
            None,
        );
    });
    c_cmd_tx
        .send(PlayerCommand::ConnectParty {
            addr: host_addr.to_string(),
            room: "ModRoom".to_string(),
            username: "Carol".to_string(),
            password: None,
        })
        .unwrap();
    let carol_evs = collect_events_until(&c_ev_rx, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                UiEvent::PartyConnectionState {
                    state: PartyConnectionState::Failed {
                        reason: PartyFailReason::RoomLocked
                    }
                }
            )
        })
    });
    assert!(
        carol_evs.iter().any(|e| matches!(
            e,
            UiEvent::PartyConnectionState {
                state: PartyConnectionState::Failed {
                    reason: PartyFailReason::RoomLocked
                }
            }
        )),
        "Joining a locked room must report PartyFailReason::RoomLocked, got {:?}",
        carol_evs
    );

    // Non-host permission notice check on Carol's solo/non-host worker
    c_cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand("/lock".to_string()))
        .unwrap();
    let perm_evs = collect_events_until(&c_ev_rx, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                UiEvent::HudNotification { text, .. } if text.contains("Only the room host")
            )
        })
    });
    assert!(
        perm_evs.iter().any(|e| matches!(
            e,
            UiEvent::HudNotification { text, .. } if text.contains("Only the room host")
        )),
        "Non-host /lock must emit clear permission notice"
    );

    c_running.store(false, Ordering::Release);
    drop(c_cmd_tx);
    let _ = carol_worker.join();

    // 5. `/unlock`: Host emits RoomLockChanged(false), Bob receives RoomUnlocked
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand("/unlock".to_string()))
        .unwrap();
    let unlock_evs = collect_events_until(&event_rx, Duration::from_secs(5), |evs| {
        evs.iter()
            .any(|e| matches!(e, UiEvent::RoomLockChanged(false)))
    });
    assert!(
        unlock_evs
            .iter()
            .any(|e| matches!(e, UiEvent::RoomLockChanged(false))),
        "Host /unlock must emit UiEvent::RoomLockChanged(false)"
    );

    // 6. `/kick Bob disruptive`: Bob receives ModerationAction::Kicked with reason
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/kick Bob disruptive".to_string(),
        ))
        .unwrap();
    let mut bob_kicked_reason = None;
    let kick_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < kick_deadline {
        bob.tick();
        while let Ok(Some(_)) = bob.poll_and_process() {}
        for notice in bob.poll_moderation_notices() {
            if notice.action == ModerationAction::Kicked {
                bob_kicked_reason = Some(notice.reason);
            }
        }
        if bob_kicked_reason.is_some() {
            break;
        }
        thread::yield_now();
    }
    assert_eq!(bob_kicked_reason.as_deref(), Some("disruptive"));

    // 7. `/ban OfflineTroll spamming` (offline fallback) -> verify rejected as Banned, then `/unban`
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/ban OfflineTroll spamming".to_string(),
        ))
        .unwrap();
    let ban_evs = collect_events_until(&event_rx, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                UiEvent::HudNotification { text, .. } if text.contains("OfflineTroll") && text.contains("Banned")
            )
        })
    });
    assert!(
        ban_evs.iter().any(|e| matches!(
            e,
            UiEvent::HudNotification { text, .. } if text.contains("OfflineTroll")
        )),
        "Offline /ban must fall back to ban_username and announce"
    );

    let mut troll = ClientNode::bind("127.0.0.1:0", host_addr, 3).expect("bind Troll");
    troll.begin_join("OfflineTroll");
    let ban_check_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < ban_check_deadline {
        troll.tick();
        while let Ok(Some(_)) = troll.poll_and_process() {}
        if troll.last_hello_reject_status() == Some(HelloStatus::Banned) {
            break;
        }
        thread::yield_now();
    }
    assert_eq!(
        troll.last_hello_reject_status(),
        Some(HelloStatus::Banned),
        "Offline-banned user must be rejected with HelloStatus::Banned"
    );

    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/unban OfflineTroll".to_string(),
        ))
        .unwrap();
    let unban_evs = collect_events_until(&event_rx, Duration::from_secs(5), |evs| {
        evs.iter().any(|e| {
            matches!(
                e,
                UiEvent::HudNotification { text, .. } if text.contains("Unbanned") && text.contains("OfflineTroll")
            )
        })
    });
    assert!(
        unban_evs.iter().any(|e| matches!(
            e,
            UiEvent::HudNotification { text, .. } if text.contains("Unbanned")
        )),
        "Host /unban must clear ban and announce"
    );

    running.store(false, Ordering::Release);
    drop(cmd_tx);
    let _ = host_worker.join();
}

#[test]
fn test_pls_and_xspf_playlist_auto_loading_and_drag_drop_integration() {
    let tmp = TempDirGuard::new("syncverse_v15_playlists");
    let media_a = tmp.0.join("ep01.mkv");
    let media_b = tmp.0.join("ep02.mkv");
    std::fs::write(&media_a, b"dummy_a").unwrap();
    std::fs::write(&media_b, b"dummy_b").unwrap();

    // 1. PLS round-trip & load_playlist_auto
    let pls_path = tmp.0.join("watch_night.pls");
    let mut pm_save = PlaylistManager::new();
    pm_save.add_file(media_a.clone());
    pm_save.add_file(media_b.clone());
    pm_save.save_to_pls(&pls_path).expect("save PLS");

    let mut pm_pls = PlaylistManager::new();
    let pls_count = pm_pls
        .load_playlist_auto(&pls_path)
        .expect("auto-load PLS");
    assert_eq!(pls_count, 2);
    assert_eq!(pm_pls.items[0].path, media_a);
    assert_eq!(pm_pls.items[1].path, media_b);

    // 2. XSPF round-trip & load_playlist_auto
    let xspf_path = tmp.0.join("watch_night.xspf");
    pm_save.save_to_xspf(&xspf_path).expect("save XSPF");

    let mut pm_xspf = PlaylistManager::new();
    let xspf_count = pm_xspf
        .load_playlist_auto(&xspf_path)
        .expect("auto-load XSPF");
    assert_eq!(xspf_count, 2);
    assert_eq!(pm_xspf.items[0].path, media_a);
    assert_eq!(pm_xspf.items[1].path, media_b);

    // 3. Drag-and-drop .xspf onto SyncverseApp triggers load_playlist_auto & auto-opens track 0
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

    let (mut app, _exchange, _ev_tx, cmd_rx) = make_headless_app();
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1024.0, 640.0));
    let now = Instant::now();
    let mut out_drop = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            dropped_files: vec![Arc::new(TestDroppedFile(xspf_path))],
            ..Default::default()
        },
        |ui| app.render_ui_at(ui, now),
    );
    out_drop.textures_delta.clear();

    let mut opened = None;
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let PlayerCommand::OpenFile(p) = cmd {
            opened = Some(p);
        }
    }
    assert_eq!(
        opened,
        Some(media_a),
        "Dropping .xspf playlist onto SyncverseApp must auto-load and open first track"
    );
}
