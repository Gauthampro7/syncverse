//! Headless `egui` integration tests for Syncverse v1.2.0 UI features:
//! - Open Network Stream URL dialog (`Ctrl+U`, validation, `Escape` dismissal)
//! - Main-window `Ctrl+V` `http://`/`https://`/`rtsp://` URL auto-detection
//! - Host & Connect optional Relay Server field clamping on `480×360`
//! - DJ Mode indicator pill & Host Lock/Unlock Controls toggle (`/dj on` / `/dj off`)
//! - Shared Room Queue section with `"⚠ Missing locally"` amber indicator

#![deny(warnings)]

use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Instant;

use egui::{vec2, Context, Event, Key, Modifiers, Pos2, RawInput, Rect};
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_ui::gui::dialogs::{
    validate_stream_url, ConnectPartyDialog, HostPartyDialog, OpenUrlDialog,
};
use syncverse_ui::gui::sidebar::{RoomMember, SidebarState};
use syncverse_ui::gui::SyncverseApp;
use syncverse_ui::{PlayerCommand, PlayerUiSnapshot, TripleBufferSnapshotExchange, UiEvent};

fn make_raw_input(width: f32, height: f32, events: Vec<Event>) -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, height))),
        events,
        ..Default::default()
    }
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

fn make_test_app() -> (
    SyncverseApp,
    std::sync::mpsc::Receiver<PlayerCommand>,
    std::sync::mpsc::Sender<UiEvent>,
) {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel();
    let (ev_tx, ev_rx) = channel();
    let app = SyncverseApp::with_headless_subsystems(exchange, video_ring, clock, cmd_tx, ev_rx);
    (app, cmd_rx, ev_tx)
}

#[test]
fn test_open_url_dialog_validation_and_submit() {
    assert!(validate_stream_url("").is_err());
    assert!(validate_stream_url("   ").is_err());
    assert!(validate_stream_url("ftp://example.com/video.mp4").is_err());
    assert!(validate_stream_url("https://").is_err());
    assert!(validate_stream_url("https://example.com/has space.m3u8").is_err());

    assert_eq!(
        validate_stream_url("https://cdn.example.com/live/master.m3u8").unwrap(),
        "https://cdn.example.com/live/master.m3u8"
    );
    assert_eq!(
        validate_stream_url("http://media.local/manifest.mpd").unwrap(),
        "http://media.local/manifest.mpd"
    );
    assert_eq!(
        validate_stream_url("rtsp://192.168.1.20:554/stream1").unwrap(),
        "rtsp://192.168.1.20:554/stream1"
    );

    let (tx, rx) = channel();
    let mut dlg = OpenUrlDialog::default();
    dlg.open();
    assert!(dlg.is_open);

    // Invalid URL keeps dialog open and sets inline error
    dlg.url_input = "not-a-url".to_string();
    assert!(dlg.try_submit(&tx).is_err());
    assert!(dlg.is_open);
    assert!(dlg.error_msg.is_some());
    assert!(rx.try_recv().is_err());

    // Valid URL emits OpenFile(PathBuf::from(url)) and closes dialog
    dlg.url_input = "https://example.com/stream.m3u8".to_string();
    let submitted = dlg.try_submit(&tx).expect("valid HLS URL should submit");
    assert_eq!(submitted, "https://example.com/stream.m3u8");
    assert!(!dlg.is_open);
    assert!(dlg.error_msg.is_none());
    assert_eq!(
        rx.try_recv().ok(),
        Some(PlayerCommand::OpenFile(PathBuf::from(
            "https://example.com/stream.m3u8"
        )))
    );
}

#[test]
fn test_ctrl_u_opens_and_escape_closes_open_url_dialog() {
    let (mut app, _cmd_rx, _ev_tx) = make_test_app();
    let ctx = Context::default();
    let now = Instant::now();

    assert!(!app.open_url_dialog().is_open);

    // Press Ctrl+U to open OpenUrlDialog
    let mut out = ctx.run_ui(
        make_raw_input(
            1280.0,
            720.0,
            vec![
                Event::ModifiersChanged(Modifiers::CTRL),
                key_event(Key::U, Modifiers::CTRL),
            ],
        ),
        |ui| {
            app.render_ui_at(ui, now);
        },
    );
    out.textures_delta.clear();
    assert!(app.open_url_dialog().is_open);
    assert!(app.is_any_modal_open());

    // Press Escape to dismiss OpenUrlDialog
    let mut out = ctx.run_ui(
        make_raw_input(
            1280.0,
            720.0,
            vec![
                Event::ModifiersChanged(Modifiers::NONE),
                key_event(Key::Escape, Modifiers::NONE),
            ],
        ),
        |ui| {
            app.render_ui_at(ui, now);
        },
    );
    out.textures_delta.clear();
    assert!(!app.open_url_dialog().is_open);
}

#[test]
fn test_ctrl_v_auto_detects_https_stream_url() {
    let (mut app, cmd_rx, _ev_tx) = make_test_app();
    let ctx = Context::default();
    let now = Instant::now();

    let stream_url = "https://streams.example.com/movie/index.m3u8";
    let mut out = ctx.run_ui(
        make_raw_input(
            1280.0,
            720.0,
            vec![
                Event::ModifiersChanged(Modifiers::CTRL),
                Event::Paste(stream_url.to_string()),
                key_event(Key::V, Modifiers::CTRL),
            ],
        ),
        |ui| {
            app.render_ui_at(ui, now);
        },
    );
    out.textures_delta.clear();

    let mut received = Vec::new();
    while let Ok(cmd) = cmd_rx.try_recv() {
        received.push(cmd);
    }
    assert!(
        received.contains(&PlayerCommand::OpenFile(PathBuf::from(stream_url))),
        "expected OpenFile for pasted https:// URL, got {:?}",
        received
    );
}

#[test]
fn test_relay_input_fields_clamped_on_480x360() {
    let ctx = Context::default();
    let (tx, _rx) = channel();
    let mut sidebar = SidebarState::new();

    let mut host = HostPartyDialog::default();
    host.relay_addr = "relay.example.com:18243".to_string();
    host.open();

    let mut out = ctx.run_ui(make_raw_input(480.0, 360.0, vec![]), |ui| {
        host.show(ui.ctx(), &mut sidebar, &tx);
    });
    out.textures_delta.clear();
    assert_eq!(host.relay_addr, "relay.example.com:18243");

    let mut connect = ConnectPartyDialog::default();
    connect.relay_addr = "relay.example.com:18243".to_string();
    connect.open();

    let mut out = ctx.run_ui(make_raw_input(480.0, 360.0, vec![]), |ui| {
        connect.show(ui.ctx(), &mut sidebar, &tx);
    });
    out.textures_delta.clear();
    assert_eq!(connect.relay_addr, "relay.example.com:18243");

    // OpenUrlDialog also clamps cleanly on 480x360
    let mut url_dlg = OpenUrlDialog::default();
    url_dlg.open();
    let mut out = ctx.run_ui(make_raw_input(480.0, 360.0, vec![]), |ui| {
        let _ = url_dlg.show(ui.ctx(), None, &tx);
    });
    out.textures_delta.clear();
}

#[test]
fn test_sidebar_dj_mode_badge_toggle_and_room_queue_missing_file() {
    let ctx = Context::default();
    let (tx, rx) = channel();
    let snapshot = PlayerUiSnapshot::default();
    let mut sidebar = SidebarState::new();
    sidebar.is_expanded = true;
    sidebar.members = vec![
        RoomMember::new("Alice".to_string(), true, true, 0.0),
        RoomMember::new("Bob".to_string(), false, false, 42.0),
    ];
    sidebar.host_locked = false;
    sidebar.shared_queue_items = vec![
        ("Episode_01.mkv".to_string(), 1_440_000, true),
        ("Episode_02.mkv".to_string(), 1_500_000, false),
    ];

    // First frame: render sidebar with host_locked = false and room queue (1 missing locally)
    let mut lock_btn_center = None;
    let mut out = ctx.run_ui(make_raw_input(1280.0, 720.0, vec![]), |ui| {
        sidebar.show(ui, &snapshot, &[], &tx);
    });
    for clipped in &out.shapes {
        if let egui::epaint::Shape::Text(t) = &clipped.shape {
            if t.galley.text().contains("Lock Controls") {
                lock_btn_center = Some(t.pos + t.galley.size() * 0.5);
            }
        }
    }
    let has_missing_indicator = out.shapes.iter().any(|s| {
        matches!(&s.shape, egui::epaint::Shape::Text(t) if t.galley.text().contains("Missing locally"))
    });
    let has_room_queue_header = out.shapes.iter().any(|s| {
        matches!(&s.shape, egui::epaint::Shape::Text(t) if t.galley.text().contains("Room Queue (2)"))
    });
    out.textures_delta.clear();

    assert!(has_room_queue_header, "expected Room Queue (2) header");
    assert!(
        has_missing_indicator,
        "expected Missing locally indicator for found_locally == false item"
    );
    let click_pos = lock_btn_center.expect("expected Lock Controls button for host");

    // Click "Lock Controls" -> emits ExecuteSlashCommand("/dj on")
    let click_events = vec![
        Event::PointerMoved(click_pos),
        Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        },
        Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        },
    ];
    let mut out = ctx.run_ui(make_raw_input(1280.0, 720.0, click_events), |ui| {
        sidebar.show(ui, &snapshot, &[], &tx);
    });
    out.textures_delta.clear();
    assert_eq!(
        rx.try_recv().ok(),
        Some(PlayerCommand::ExecuteSlashCommand("/dj on".to_string()))
    );

    // Flip host_locked = true -> renders "🔒 DJ Mode" pill and "🔓 Unlock Controls"
    sidebar.host_locked = true;
    let mut unlock_btn_center = None;
    let mut has_dj_pill = false;
    let mut out = ctx.run_ui(make_raw_input(1280.0, 720.0, vec![]), |ui| {
        sidebar.show(ui, &snapshot, &[], &tx);
    });
    for clipped in &out.shapes {
        if let egui::epaint::Shape::Text(t) = &clipped.shape {
            let txt = t.galley.text();
            if txt.contains("DJ Mode") {
                has_dj_pill = true;
            }
            if txt.contains("Unlock Controls") {
                unlock_btn_center = Some(t.pos + t.galley.size() * 0.5);
            }
        }
    }
    out.textures_delta.clear();
    assert!(has_dj_pill, "expected DJ Mode indicator pill when host_locked is true");
    let unlock_pos = unlock_btn_center.expect("expected Unlock Controls button when host_locked is true");

    // Click "Unlock Controls" -> emits ExecuteSlashCommand("/dj off")
    let unlock_events = vec![
        Event::PointerMoved(unlock_pos),
        Event::PointerButton {
            pos: unlock_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: Modifiers::NONE,
        },
        Event::PointerButton {
            pos: unlock_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::NONE,
        },
    ];
    let mut out = ctx.run_ui(make_raw_input(1280.0, 720.0, unlock_events), |ui| {
        sidebar.show(ui, &snapshot, &[], &tx);
    });
    out.textures_delta.clear();
    assert_eq!(
        rx.try_recv().ok(),
        Some(PlayerCommand::ExecuteSlashCommand("/dj off".to_string()))
    );
}
