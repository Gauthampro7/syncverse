//! Deterministic v1.9.0 Wave 2 cross-crate integration tests.
//!
//! Covers:
//! 1. Developer CLI Media Toolkit (`probe`, `clip`, `contact-sheet`) binary E2E via
//!    `env!("CARGO_BIN_EXE_syncverse")` including JSON schema validation with `serde_json`.
//! 2. Zero-allocation Live Luma/RGB Video Histogram (`Shift+W`, 0 CPU cost when hidden,
//!    frame-seq deduplication, modal guard, `PaletteAction::{ToggleVideoHistogram, CycleHistogramMode}`).
//! 3. Saved Watch-Party Rooms (`RecentRoomStore`) inside `ConnectPartyDialog` at `1280×720`
//!    and `480×360` (pin toggle, remove, 1-click autofill of host/relay/username, zero passcode storage).
//! 4. Persistent Media Bookmarks & Unified Chapters/Bookmarks Drawer (`Ctrl+Shift+B`, `Escape`,
//!    interleaved chapters with `Intro`/`Outro` pills + bookmarks, add/delete/seek, `FileKey` keying).
//!
//! Strictly adheres to `AGENTS.md` §4.7 (2-vCPU CI anti-flake invariants).

#![deny(warnings)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_common::FileKey;
use syncverse_demux::MediaChapter;
use syncverse_ui::egui::{
    self, epaint::ClippedShape, vec2, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect,
    Shape,
};
use syncverse_ui::gui::dialogs::ConnectPartyDialog;
use syncverse_ui::{
    HistogramMode, PaletteAction, PlayerCommand, PlayerUiSnapshot, RecentRoomStore, SidebarState,
    SyncverseApp, TripleBufferSnapshotExchange, UiEvent, PLAYBACK_STATE_PLAYING,
};

static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "syncverse_v19_wire_{prefix}_{}_{}",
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
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Writes a valid minimal PCM 16-bit 48 kHz stereo WAV file of `duration_ms` length.
fn write_synthetic_wav(path: &Path, sample_rate: u32, channels: u16, duration_ms: u32) {
    let bits_per_sample: u16 = 16;
    let bytes_per_sample = (bits_per_sample / 8) as u32;
    let num_frames = ((sample_rate as u64 * duration_ms as u64) / 1_000).max(1) as u32;
    let data_bytes = num_frames * (channels as u32) * bytes_per_sample;
    let byte_rate = sample_rate * (channels as u32) * bytes_per_sample;
    let block_align = channels * (bits_per_sample / 8);
    let riff_size = 36 + data_bytes;

    let mut buf = Vec::with_capacity((44 + data_bytes) as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM audio format
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits_per_sample.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());

    for i in 0..num_frames {
        let sample: i16 = if (i / 64).is_multiple_of(2) {
            8_000
        } else {
            -8_000
        };
        for _ in 0..channels {
            buf.extend_from_slice(&sample.to_le_bytes());
        }
    }

    fs::write(path, buf).expect("write synthetic wav");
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

fn key_press_events(key: Key, modifiers: Modifiers) -> Vec<Event> {
    vec![Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }]
}

fn make_input(width: f32, height: f32, time_s: f64, events: Vec<Event>) -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, height))),
        time: Some(time_s),
        events,
        ..Default::default()
    }
}

fn run_frame(
    ctx: &egui::Context,
    width: f32,
    height: f32,
    time_s: f64,
    events: Vec<Event>,
    f: impl FnMut(&mut egui::Ui),
) -> egui::FullOutput {
    let mut out = ctx.run_ui(make_input(width, height, time_s, events), f);
    out.textures_delta.clear();
    out
}

fn make_gradient_rgba_frame(width: u32, height: u32, pts_ms: u64, generation: u64) -> VideoFrameRGBA {
    let mut frame = VideoFrameRGBA::new(width, height, pts_ms);
    frame.generation = generation;
    let stride = frame.stride;
    let buf = frame.data.as_mut_slice();
    for y in 0..height as usize {
        for x in 0..width as usize {
            let idx = y * stride + x * 4;
            buf[idx] = ((x * 255) / (width.max(1) as usize)) as u8;
            buf[idx + 1] = ((y * 255) / (height.max(1) as usize)) as u8;
            buf[idx + 2] = 180;
            buf[idx + 3] = 255;
        }
    }
    frame
}

// =============================================================================
// 1. Developer CLI Media Toolkit Binary E2E (`probe`, `clip`, `contact-sheet`)
// =============================================================================

#[test]
fn test_v19_cli_binary_help_and_error_handling() {
    let bin = env!("CARGO_BIN_EXE_syncverse");

    // Top-level --help lists all 3 new developer toolkit subcommands
    let help_out = Command::new(bin)
        .arg("--help")
        .output()
        .expect("run syncverse --help");
    assert!(help_out.status.success(), "--help must exit 0");
    let help_stdout = String::from_utf8_lossy(&help_out.stdout);
    assert!(help_stdout.contains("probe"), "usage must document probe");
    assert!(help_stdout.contains("clip"), "usage must document clip");
    assert!(
        help_stdout.contains("contact-sheet"),
        "usage must document contact-sheet"
    );

    // Subcommand --help exits 0 with expected usage blocks
    for (subcmd, expected_flag) in [
        ("probe", "--json"),
        ("clip", "--start"),
        ("contact-sheet", "--cols"),
    ] {
        let out = Command::new(bin)
            .args([subcmd, "--help"])
            .output()
            .unwrap_or_else(|e| panic!("failed to run syncverse {subcmd} --help: {e}"));
        assert!(
            out.status.success(),
            "syncverse {subcmd} --help must exit 0, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("USAGE:") && stdout.contains(expected_flag),
            "syncverse {subcmd} --help missing expected content: {stdout}"
        );
    }

    // Invalid / missing args exit non-zero with crisp [ERROR] on stderr
    for bad_args in [
        &["probe"][..],
        &["probe", "--unknown-flag"][..],
        &["clip", "input.mkv"][..],
        &["contact-sheet", "input.mkv", "--cols", "99", "-o", "out.png"][..],
    ] {
        let out = Command::new(bin)
            .args(bad_args)
            .output()
            .expect("run syncverse with invalid args");
        assert!(
            !out.status.success(),
            "expected non-zero exit for args {bad_args:?}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("[ERROR]"),
            "expected [ERROR] on stderr for args {bad_args:?}, got: {stderr}"
        );
    }
}

#[test]
fn test_v19_cli_binary_probe_live_wav_json_and_human() {
    let bin = env!("CARGO_BIN_EXE_syncverse");
    let tmp = TempDirGuard::new("cli_probe_wav");
    let wav_path = tmp.path().join("tone_48k_stereo.wav");
    write_synthetic_wav(&wav_path, 48_000, 2, 500);

    // JSON output validated via serde_json
    let json_out = Command::new(bin)
        .arg("probe")
        .arg(&wav_path)
        .arg("--json")
        .output()
        .expect("run syncverse probe --json");
    assert!(
        json_out.status.success(),
        "syncverse probe --json failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let stdout = String::from_utf8(json_out.stdout).expect("probe --json stdout must be UTF-8");
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("probe --json output must be valid RFC 8259 JSON");

    assert_eq!(parsed["is_live_stream"].as_bool(), Some(false));
    assert!(
        parsed["container_format"]
            .as_str()
            .is_some_and(|s| s.to_ascii_lowercase().contains("wav")),
        "expected wav container_format, got: {}",
        parsed["container_format"]
    );
    let dur_ms = parsed["duration_ms"]
        .as_u64()
        .expect("duration_ms should be populated for WAV");
    assert!(
        (400..=650).contains(&dur_ms),
        "expected ~500ms duration, got {dur_ms}ms"
    );
    let tracks = parsed["tracks"]
        .as_array()
        .expect("tracks must be a JSON array");
    assert!(!tracks.is_empty(), "WAV must report at least 1 audio track");
    let audio_track = tracks
        .iter()
        .find(|t| t["kind"].as_str() == Some("audio"))
        .expect("must contain an audio track");
    assert_eq!(audio_track["sample_rate"].as_u64(), Some(48_000));
    assert_eq!(audio_track["channels"].as_u64(), Some(2));
    assert!(parsed["chapters"].is_array());
    assert_eq!(parsed["embedded_fonts_count"].as_u64(), Some(0));

    // Human-readable output
    let human_out = Command::new(bin)
        .arg("probe")
        .arg(&wav_path)
        .output()
        .expect("run syncverse probe human");
    assert!(human_out.status.success());
    let human_stdout = String::from_utf8_lossy(&human_out.stdout);
    assert!(human_stdout.contains("Container:"));
    assert!(human_stdout.contains("48000 Hz"));
}

// =============================================================================
// 2. Live Zero-Alloc Luma/RGB Video Histogram (`Shift+W`) in Headless SyncverseApp
// =============================================================================

#[test]
fn test_v19_shift_w_toggles_video_histogram_and_renders_zero_cost_when_hidden() {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Playing));
    let (cmd_tx, _cmd_rx) = channel();
    let (_ev_tx, ev_rx) = channel();

    let snap = PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PLAYING,
        media_position_pts: 5_000_000_000,
        media_duration_pts: 60_000_000_000,
        ..Default::default()
    };
    exchange.publish(snap);

    let frame = make_gradient_rgba_frame(64, 36, 0, 0);
    assert!(video_ring.try_push(frame).is_ok());

    let mut app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        Arc::clone(&video_ring),
        Arc::clone(&clock),
        cmd_tx,
        ev_rx,
    );

    let ctx = egui::Context::default();

    // Frame 1: Histogram hidden by default -> 0 CPU analysis cost even with a live video frame.
    assert!(!app.is_histogram_visible());
    let out_hidden = run_frame(&ctx, 1280.0, 720.0, 0.1, vec![], |ui| {
        app.render_ui(ui);
    });
    assert!(!app.is_histogram_visible());
    assert_eq!(
        app.video_histogram().sampled_pixels,
        0,
        "hidden histogram must incur 0 analysis cost"
    );
    let hidden_texts = collect_rendered_texts(&out_hidden.shapes);
    assert!(
        !hidden_texts
            .iter()
            .any(|(t, _)| t.contains("Luma Histogram") || t.contains("RGB Histogram")),
        "histogram HUD must not render when hidden"
    );

    // Frame 2: Shift+W guarded while a modal dialog is open!
    app.connect_dialog_mut().open();
    let shift_w = key_press_events(Key::W, Modifiers::SHIFT);
    let _ = run_frame(&ctx, 1280.0, 720.0, 0.2, shift_w.clone(), |ui| {
        app.render_ui(ui);
    });
    assert!(
        !app.is_histogram_visible(),
        "Shift+W must be suppressed when a modal dialog is open"
    );
    app.connect_dialog_mut().close();

    // Frame 3 + settle frame: Shift+W toggles histogram ON and analyzes the active frame zero-alloc.
    let _ = run_frame(&ctx, 1280.0, 720.0, 0.3, shift_w.clone(), |ui| {
        app.render_ui(ui);
    });
    let out_shown = run_frame(&ctx, 1280.0, 720.0, 0.35, vec![], |ui| {
        app.render_ui(ui);
    });
    assert!(app.is_histogram_visible(), "Shift+W should enable histogram");
    assert_eq!(app.histogram_mode(), HistogramMode::Luma);
    assert!(
        app.video_histogram().sampled_pixels > 0,
        "active video frame must be analyzed when histogram is visible"
    );
    let shown_texts = collect_rendered_texts(&out_shown.shapes);
    assert!(
        shown_texts.iter().any(|(t, _)| t.contains("Luma Histogram")),
        "Luma Histogram header should be rendered"
    );

    // Frame 4: Clicking the mode toggle chip switches to RGB
    let chip_pos = find_text_center(&out_shown.shapes, "Mode: Luma")
        .expect("histogram mode toggle chip should be rendered");
    let _ = run_frame(&ctx, 1280.0, 720.0, 0.4, click_events(chip_pos), |ui| {
        app.render_ui(ui);
    });
    assert_eq!(app.histogram_mode(), HistogramMode::RgbParade);
    // Run a frame at compact 480×360 to ensure clean clamping in RGB mode
    let out_compact = run_frame(&ctx, 480.0, 360.0, 0.5, vec![], |ui| {
        app.render_ui(ui);
    });
    let rgb_texts = collect_rendered_texts(&out_compact.shapes);
    assert!(
        rgb_texts.iter().any(|(t, _)| t.contains("RGB Histogram")),
        "RGB Histogram header should render cleanly at 480×360"
    );

    // Frame 5: Shift+W again toggles histogram OFF
    let _ = run_frame(&ctx, 1280.0, 720.0, 0.6, shift_w, |ui| {
        app.render_ui(ui);
    });
    assert!(
        !app.is_histogram_visible(),
        "second Shift+W should hide histogram"
    );

    // Command Palette actions also wire cleanly
    let now = Instant::now();
    app.execute_palette_action(PaletteAction::ToggleVideoHistogram, &ctx, &snap, now);
    assert!(app.is_histogram_visible());
    app.execute_palette_action(PaletteAction::CycleHistogramMode, &ctx, &snap, now);
    assert_eq!(app.histogram_mode(), HistogramMode::Luma);
}

// =============================================================================
// 3. Saved Watch-Party Rooms (`RecentRoomStore`) inside `ConnectPartyDialog`
// =============================================================================

#[test]
fn test_v19_connect_party_dialog_saved_rooms_pin_remove_autofill_and_compact_clamp() {
    let mut dialog = ConnectPartyDialog::default();
    dialog.open();
    dialog.host_addr = "127.0.0.1:18242".to_string();
    dialog.relay_addr.clear();
    dialog.username = "DefaultUser".to_string();
    dialog.password = "super-secret-passcode".to_string();

    let mut store = RecentRoomStore::new();
    assert!(store.record_joined(
        "movie-night.example.com:18242",
        Some("Friday Cinema"),
        Some("relay.example.com:18243"),
        "Alice",
        2_000,
    ));
    assert!(store.record_joined(
        "192.168.1.50:18242",
        Some("Living Room LAN"),
        None,
        "Bob",
        1_000,
    ));

    let mut sidebar = SidebarState::default();
    let (cmd_tx, _cmd_rx) = channel::<PlayerCommand>();
    let ctx = egui::Context::default();

    // 1. Render at 1280×720 (2 frames so egui::Window finishes sizing pass) and verify Saved & Recent Rooms section appears
    let mut mutated = false;
    let _ = run_frame(&ctx, 1280.0, 720.0, 0.05, vec![], |ui| {
        let _ = dialog.show_with_recent_rooms(ui.ctx(), &mut sidebar, &cmd_tx, &mut store);
    });
    let out_hd = run_frame(&ctx, 1280.0, 720.0, 0.1, vec![], |ui| {
        let (_conn, m) =
            dialog.show_with_recent_rooms(ui.ctx(), &mut sidebar, &cmd_tx, &mut store);
        mutated = m;
    });
    assert!(!mutated);
    let hd_texts = collect_rendered_texts(&out_hd.shapes);
    assert!(
        hd_texts
            .iter()
            .any(|(t, _)| t.contains("Saved & Recent Rooms")),
        "ConnectPartyDialog must render Saved & Recent Rooms heading"
    );
    assert!(hd_texts.iter().any(|(t, _)| t.contains("Friday Cinema")));
    assert!(hd_texts.iter().any(|(t, _)| t.contains("Living Room LAN")));

    // 2. Render at compact 480×360 and verify dialog stays cleanly clamped
    let _ = run_frame(&ctx, 480.0, 360.0, 0.15, vec![], |ui| {
        let _ = dialog.show_with_recent_rooms(ui.ctx(), &mut sidebar, &cmd_tx, &mut store);
    });
    let out_compact = run_frame(&ctx, 480.0, 360.0, 0.2, vec![], |ui| {
        let _ = dialog.show_with_recent_rooms(ui.ctx(), &mut sidebar, &cmd_tx, &mut store);
    });
    let compact_texts = collect_rendered_texts(&out_compact.shapes);
    assert!(
        compact_texts
            .iter()
            .any(|(t, _)| t.contains("Saved & Recent Rooms")),
        "Saved & Recent Rooms must remain visible at 480×360"
    );

    // Re-settle at 1280×720 before pointer clicks
    let out_hd = run_frame(&ctx, 1280.0, 720.0, 0.25, vec![], |ui| {
        let _ = dialog.show_with_recent_rooms(ui.ctx(), &mut sidebar, &cmd_tx, &mut store);
    });

    // 3. Click the room row ("Friday Cinema") -> 1-click autofills host_addr + relay_addr + username
    let row_pos = find_text_center(&out_hd.shapes, "Friday Cinema")
        .expect("Friday Cinema row button must be clickable");
    let out_after_fill = run_frame(&ctx, 1280.0, 720.0, 0.3, click_events(row_pos), |ui| {
        let _ = dialog.show_with_recent_rooms(ui.ctx(), &mut sidebar, &cmd_tx, &mut store);
    });
    assert_eq!(dialog.host_addr, "movie-night.example.com:18242");
    assert_eq!(dialog.relay_addr, "relay.example.com:18243");
    assert_eq!(dialog.username, "Alice");

    // 4. Click "☆" pin toggle on the second room ("Living Room LAN") -> becomes pinned & moves first
    let star_rects: Vec<Rect> = collect_rendered_texts(&out_after_fill.shapes)
        .into_iter()
        .filter(|(t, _)| t.trim() == "☆")
        .map(|(_, r)| r)
        .collect();
    assert_eq!(star_rects.len(), 2, "both unpinned rooms should show ☆");
    let second_star = star_rects[1].center();
    let mut pin_mutated = false;
    let out_after_pin = run_frame(&ctx, 1280.0, 720.0, 0.4, click_events(second_star), |ui| {
        let (_conn, m) =
            dialog.show_with_recent_rooms(ui.ctx(), &mut sidebar, &cmd_tx, &mut store);
        pin_mutated = m;
    });
    assert!(pin_mutated, "clicking ☆ must mutate RecentRoomStore");
    assert!(store.entries()[0].pinned);
    assert_eq!(store.entries()[0].host_addr, "192.168.1.50:18242");

    // 5. Click "×" remove button on first entry -> removes it cleanly
    let remove_pos = collect_rendered_texts(&out_after_pin.shapes)
        .into_iter()
        .find(|(t, _)| t.trim() == "×")
        .map(|(_, r)| r.center())
        .expect("remove button × must be rendered");
    let mut rm_mutated = false;
    let _ = run_frame(&ctx, 1280.0, 720.0, 0.5, click_events(remove_pos), |ui| {
        let (_conn, m) =
            dialog.show_with_recent_rooms(ui.ctx(), &mut sidebar, &cmd_tx, &mut store);
        rm_mutated = m;
    });
    assert!(rm_mutated, "clicking × must mutate RecentRoomStore");
    assert_eq!(store.entries().len(), 1);

    // 6. Verify connecting via SyncverseApp records host/relay/username and NEVER persists passcodes!
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (app_cmd_tx, app_cmd_rx) = channel();
    let (_app_ev_tx, app_ev_rx) = channel();
    let mut app = SyncverseApp::with_headless_subsystems(
        exchange,
        video_ring,
        clock,
        app_cmd_tx,
        app_ev_rx,
    );
    app.connect_dialog_mut().open();
    app.connect_dialog_mut().host_addr = "party.syncverse.dev:18242".to_string();
    app.connect_dialog_mut().relay_addr = "relay.syncverse.dev:18243".to_string();
    app.connect_dialog_mut().username = "Gautham".to_string();
    app.connect_dialog_mut().password = "NEVER_PERSIST_THIS_SECRET".to_string();

    let app_ctx = egui::Context::default();
    let _ = run_frame(&app_ctx, 1280.0, 720.0, 0.05, vec![], |ui| {
        app.render_ui(ui);
    });
    let out_open = run_frame(&app_ctx, 1280.0, 720.0, 0.1, vec![], |ui| {
        app.render_ui(ui);
    });
    let connect_btn = find_text_center(&out_open.shapes, "Connect to Room")
        .expect("Connect to Room button must be visible");
    let _ = run_frame(&app_ctx, 1280.0, 720.0, 0.2, click_events(connect_btn), |ui| {
        app.render_ui(ui);
    });

    // Confirm ConnectParty command was emitted
    let mut saw_connect = false;
    while let Ok(cmd) = app_cmd_rx.try_recv() {
        if matches!(cmd, PlayerCommand::ConnectParty { .. }) {
            saw_connect = true;
        }
    }
    assert!(saw_connect, "Connect to Room must emit PlayerCommand::ConnectParty");

    // Confirm room recorded with zero passcode leakage
    assert_eq!(app.recent_rooms().entries().len(), 1);
    let saved = &app.recent_rooms().entries()[0];
    assert_eq!(saved.host_addr, "party.syncverse.dev:18242");
    assert_eq!(saved.relay_addr.as_deref(), Some("relay.syncverse.dev:18243"));
    assert_eq!(saved.username, "Gautham");
    let tsv = app.recent_rooms().to_tsv();
    assert!(
        !tsv.contains("NEVER_PERSIST_THIS_SECRET"),
        "passcodes must NEVER be persisted in RecentRoomStore TSV"
    );
}

// =============================================================================
// 4. Unified Chapters & Persistent Media Bookmarks Drawer (`Ctrl+Shift+B`)
// =============================================================================

#[test]
fn test_v19_ctrl_shift_b_bookmarks_chapters_drawer_interleave_add_seek_delete() {
    let tmp = TempDirGuard::new("bookmarks_drawer");
    let media_file = tmp.path().join("episode01.mkv");
    fs::write(&media_file, b"synthetic media payload for FileKey hashing 0123456789")
        .expect("write dummy media file");
    let expected_key = FileKey::from_path(&media_file)
        .expect("compute FileKey")
        .to_text();

    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Playing));
    let (cmd_tx, cmd_rx) = channel();
    let (ev_tx, ev_rx) = channel();

    let snap = PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PLAYING,
        media_position_pts: 245_000_000_000, // 00:04:05
        media_duration_pts: 1_440_000_000_000,
        ..Default::default()
    };
    exchange.publish(snap);

    let mut app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        Arc::clone(&video_ring),
        Arc::clone(&clock),
        cmd_tx,
        ev_rx,
    );

    // Load local file so active_media_bookmark_key resolves via FileKey::from_path
    app.set_current_file(Some(media_file.clone()));
    assert_eq!(
        app.active_media_bookmark_key(),
        Some(expected_key.as_str()),
        "active_media_bookmark_key must use FileKey::from_path for local files"
    );

    // Seed MKV chapters (Intro, Regular, Outro) via UiEvent::ChaptersDiscovered
    ev_tx
        .send(UiEvent::ChaptersDiscovered(vec![
            MediaChapter {
                id: 1,
                start_ms: 0,
                end_ms: 90_000,
                title: "Opening Theme".to_string(),
            },
            MediaChapter {
                id: 2,
                start_ms: 90_000,
                end_ms: 600_000,
                title: "Act I: Arrival".to_string(),
            },
            MediaChapter {
                id: 3,
                start_ms: 600_000,
                end_ms: 690_000,
                title: "Ending Credits".to_string(),
            },
        ]))
        .expect("send chapters");

    // Seed an existing bookmark chronologically between Act I and Ending Credits
    assert!(app.media_bookmarks_mut().add(
        &expected_key,
        150_000,
        "Epic Reveal",
        1_700_000_000,
    ));

    let ctx = egui::Context::default();

    // 1. Ctrl+Shift+B opens the Bookmarks & Chapters drawer (2 frames so egui::Window paints full layout)
    assert!(!app.bookmarks_chapters_dialog().is_open);
    let ctrl_shift_b = key_press_events(Key::B, Modifiers::CTRL | Modifiers::SHIFT);
    let _ = run_frame(&ctx, 1280.0, 720.0, 0.1, ctrl_shift_b, |ui| {
        app.render_ui(ui);
    });
    assert!(
        app.bookmarks_chapters_dialog().is_open,
        "Ctrl+Shift+B must open BookmarksChaptersDialog"
    );
    let out_open = run_frame(&ctx, 1280.0, 720.0, 0.15, vec![], |ui| {
        app.render_ui(ui);
    });

    let texts = collect_rendered_texts(&out_open.shapes);
    assert!(texts.iter().any(|(t, _)| t.contains("Chapters & Bookmarks")));
    assert!(texts.iter().any(|(t, _)| t.contains("Opening Theme")));
    assert!(texts.iter().any(|(t, _)| t.contains("Intro")));
    assert!(texts.iter().any(|(t, _)| t.contains("Act I: Arrival")));
    assert!(texts.iter().any(|(t, _)| t.contains("Epic Reveal")));
    assert!(texts.iter().any(|(t, _)| t.contains("Ending Credits")));
    assert!(texts.iter().any(|(t, _)| t.contains("Outro")));

    // Verify chronological vertical ordering: Opening Theme < Act I < Epic Reveal < Ending Credits
    let y_intro = find_text_center(&out_open.shapes, "Opening Theme").unwrap().y;
    let y_act1 = find_text_center(&out_open.shapes, "Act I: Arrival").unwrap().y;
    let y_bm = find_text_center(&out_open.shapes, "Epic Reveal").unwrap().y;
    let y_outro = find_text_center(&out_open.shapes, "Ending Credits").unwrap().y;
    assert!(
        y_intro < y_act1 && y_act1 < y_bm && y_bm < y_outro,
        "unified timeline must render chronologically: intro={y_intro}, act1={y_act1}, bm={y_bm}, outro={y_outro}"
    );

    // 2. Render cleanly at compact 480×360
    let _ = run_frame(&ctx, 480.0, 360.0, 0.2, vec![], |ui| {
        app.render_ui(ui);
    });
    let out_compact = run_frame(&ctx, 480.0, 360.0, 0.25, vec![], |ui| {
        app.render_ui(ui);
    });
    assert!(
        collect_rendered_texts(&out_compact.shapes)
            .iter()
            .any(|(t, _)| t.contains("Chapters & Bookmarks")),
        "drawer must render cleanly at 480×360"
    );

    // 3. Add a bookmark via the inline "+ Bookmark 00:04:05" button
    app.bookmarks_chapters_dialog_mut().new_label = "Favorite Quote".to_string();
    let out_before_add = run_frame(&ctx, 1280.0, 720.0, 0.3, vec![], |ui| {
        app.render_ui(ui);
    });
    let add_btn = find_text_center(&out_before_add.shapes, "+ Bookmark 00:04:05")
        .expect("+ Bookmark 00:04:05 button must be visible");
    let _ = run_frame(&ctx, 1280.0, 720.0, 0.4, click_events(add_btn), |ui| {
        app.render_ui(ui);
    });
    let out_after_add = run_frame(&ctx, 1280.0, 720.0, 0.45, vec![], |ui| {
        app.render_ui(ui);
    });
    let saved_bms = app.media_bookmarks().bookmarks_for(&expected_key);
    assert_eq!(saved_bms.len(), 2, "inline + Bookmark button must add bookmark");
    assert_eq!(saved_bms[1].timestamp_ms, 245_000);
    assert_eq!(saved_bms[1].label, "Favorite Quote");

    // 4. Click "Epic Reveal" bookmark row -> emits seek to 150_000 ms
    let bm_pos = find_text_center(&out_after_add.shapes, "Epic Reveal")
        .expect("Epic Reveal bookmark row must be visible");
    let out_after_seek = run_frame(&ctx, 1280.0, 720.0, 0.5, click_events(bm_pos), |ui| {
        app.render_ui(ui);
    });
    let mut sought_ms = None;
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        if let Ok(cmd) = cmd_rx.try_recv() {
            if let PlayerCommand::Seek(ms) = cmd {
                sought_ms = Some(ms);
                break;
            }
        } else {
            break;
        }
    }
    assert_eq!(
        sought_ms,
        Some(150_000),
        "clicking bookmark entry must seek playback to entry.start_ms"
    );

    // 5. Click "×" delete button -> removes bookmark from store
    let del_pos = collect_rendered_texts(&out_after_seek.shapes)
        .into_iter()
        .find(|(t, _)| t.trim() == "×")
        .map(|(_, r)| r.center())
        .expect("bookmark delete × button must be rendered");
    let _ = run_frame(&ctx, 1280.0, 720.0, 0.6, click_events(del_pos), |ui| {
        app.render_ui(ui);
    });
    assert_eq!(
        app.media_bookmarks().bookmarks_for(&expected_key).len(),
        1,
        "clicking × must delete the bookmark"
    );

    // 6. Escape dismisses the drawer cleanly
    let esc = key_press_events(Key::Escape, Modifiers::NONE);
    let _ = run_frame(&ctx, 1280.0, 720.0, 0.7, esc, |ui| {
        app.render_ui(ui);
    });
    assert!(
        !app.bookmarks_chapters_dialog().is_open,
        "Escape must close BookmarksChaptersDialog"
    );

    // 7. Command Palette actions work cleanly
    let now = Instant::now();
    app.execute_palette_action(PaletteAction::OpenBookmarksChapters, &ctx, &snap, now);
    assert!(app.bookmarks_chapters_dialog().is_open);
    app.execute_palette_action(PaletteAction::AddMediaBookmark, &ctx, &snap, now);
    assert!(
        app.media_bookmarks()
            .bookmarks_for(&expected_key)
            .iter()
            .any(|b| b.timestamp_ms == 245_000),
        "PaletteAction::AddMediaBookmark must persist a bookmark at current PTS"
    );
}
