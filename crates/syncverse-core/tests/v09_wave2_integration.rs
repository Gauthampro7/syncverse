//! v0.9.0 Wave 2 cross-crate integration tests.
//!
//! Deterministically verifies the 5 cross-crate bridges wired in Wave 2:
//! 1. Live `/export [md|json]` slash command bridge (`ChatStore::export_to_path` + OSD + system chat).
//! 2. Non-elected client host migration (`HostCandidate::from_peer_status`, `HostLostDecision::ReconnectToNewHost`,
//!    and live `ClientNode::migrate_host` loopback reconnection to the newly promoted host).
//! 3. Styled subtitle forwarding (`UniversalSubtitleDecoder` -> `to_ui_subtitle_cue` / `to_ui_subtitle_tracks`
//!    preserving `style_spans` and `\an1..9` `alignment`).
//! 4. ReplayGain mode persistence (`Settings::replay_gain_mode` -> `parse_replay_gain_mode` ->
//!    `compute_session_replay_gain_linear`).
//! 5. Embedded cover art bridge (`UiEvent::CoverArtDiscovered(None)` on `Stop`, and attached-pic
//!    extraction on `OpenFile` when `ffmpeg` CLI is available).

#![deny(warnings)]

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::audio::ReplayGainMode;
use syncverse_codecs::subtitle_decoder::{DecodedSubtitleEvent, UniversalSubtitleDecoder};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_common::subtitles::{SubtitleCue as CommonSubtitleCue, SubtitleSource, SubtitleTrack};
use syncverse_common::time::MediaTime;
use syncverse_common::userdata::{Settings, UserDirs};
use syncverse_core::playback_runtime::{
    compute_session_replay_gain_linear, evaluate_host_lost_migration,
    evaluate_host_lost_migration_with_metrics, parse_replay_gain_mode,
    run_playback_worker_with_dirs, AudioWorkerCommand, HostLostDecision, VIDEO_RING_CAPACITY,
};
use syncverse_core::{to_ui_subtitle_cue, to_ui_subtitle_tracks};
use syncverse_demux::ReplayGainTags;
use syncverse_sync::client::{ClientConnectionState, ConnectionEvent};
use syncverse_sync::migration::MigrationTimelineSnapshot;
use syncverse_sync::{ClientNode, HostServer, NatMapping, PeerStatusPayload};
use syncverse_ui::{PlayerCommand, TripleBufferSnapshotExchange, UiEvent};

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

fn has_ffmpeg_cli() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn wait_for_event<F>(rx: &Receiver<UiEvent>, timeout: Duration, mut pred: F) -> Option<UiEvent>
where
    F: FnMut(&UiEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match rx.recv_timeout(remaining.min(Duration::from_millis(25))) {
            Ok(ev) => {
                if pred(&ev) {
                    return Some(ev);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

fn collect_matching_events_until<F>(
    rx: &Receiver<UiEvent>,
    timeout: Duration,
    mut done: F,
) -> Vec<UiEvent>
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
fn test_live_export_slash_command_markdown_json_and_invalid_format() {
    let tmp = TempDirGuard::new("syncverse_v09_export_cmd");
    let dirs = tmp.user_dirs();
    let state_dir = dirs.state.clone();

    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));

    let worker_running = Arc::clone(&running);
    let worker_dirs = dirs.clone();
    let worker = thread::spawn(move || {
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

    // Seed two real chat messages into the persistent ChatStore via PlayerCommand::SendChatMessage.
    cmd_tx
        .send(PlayerCommand::SendChatMessage("Hello Wave 2 export!".to_string()))
        .unwrap();
    cmd_tx
        .send(PlayerCommand::SendChatMessage("Second transcript line".to_string()))
        .unwrap();
    let seeded = collect_matching_events_until(&event_rx, Duration::from_secs(5), |evs| {
        evs.iter()
            .filter(|e| matches!(e, UiEvent::NewChatRecord(_)))
            .count()
            >= 2
    });
    assert!(
        seeded
            .iter()
            .filter(|e| matches!(e, UiEvent::NewChatRecord(_)))
            .count()
            >= 2,
        "expected 2 seeded chat records"
    );

    // 1. `/export md` writes `<state_dir>/syncverse_chat_<epoch_secs>.md` and emits OSD + system chat.
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand("/export md".to_string()))
        .unwrap();
    let md_events = collect_matching_events_until(&event_rx, Duration::from_secs(5), |evs| {
        let has_hud = evs.iter().any(|e| {
            matches!(e, UiEvent::HudNotification { text, .. } if text.contains("Exported 2 chat messages") && text.contains(".md"))
        });
        let has_chat = evs.iter().any(|e| {
            matches!(e, UiEvent::NewChatRecord(rec) if String::from_utf8_lossy(&rec.payload).contains("Exported 2 chat messages") && String::from_utf8_lossy(&rec.payload).contains(".md"))
        });
        has_hud && has_chat
    });
    let md_hud_text = md_events
        .iter()
        .find_map(|e| match e {
            UiEvent::HudNotification { text, .. }
                if text.contains("Exported 2 chat messages") && text.contains(".md") =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("expected OSD notification for /export md");
    assert!(
        md_events.iter().any(|e| matches!(
            e,
            UiEvent::NewChatRecord(rec)
                if String::from_utf8_lossy(&rec.payload).contains("Exported 2 chat messages")
                    && String::from_utf8_lossy(&rec.payload).contains(".md")
        )),
        "expected system chat message for /export md"
    );
    let md_path = md_hud_text
        .split(" to ")
        .nth(1)
        .map(PathBuf::from)
        .expect("HUD text should include destination path");
    assert_eq!(md_path.parent(), Some(state_dir.as_path()));
    assert!(
        md_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("syncverse_chat_") && n.ends_with(".md")),
        "unexpected markdown filename: {:?}",
        md_path
    );
    let md_contents = std::fs::read_to_string(&md_path).expect("read exported markdown");
    assert!(md_contents.contains("Hello Wave 2 export!"));
    assert!(md_contents.contains("Second transcript line"));

    // 2. `/export json` writes `<state_dir>/syncverse_chat_<epoch_secs>.json` and emits OSD + system chat.
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand("/export json".to_string()))
        .unwrap();
    let json_events = collect_matching_events_until(&event_rx, Duration::from_secs(5), |evs| {
        let has_hud = evs.iter().any(|e| {
            matches!(e, UiEvent::HudNotification { text, .. } if text.contains("Exported 2 chat messages") && text.contains(".json"))
        });
        let has_chat = evs.iter().any(|e| {
            matches!(e, UiEvent::NewChatRecord(rec) if String::from_utf8_lossy(&rec.payload).contains("Exported 2 chat messages") && String::from_utf8_lossy(&rec.payload).contains(".json"))
        });
        has_hud && has_chat
    });
    let json_hud_text = json_events
        .iter()
        .find_map(|e| match e {
            UiEvent::HudNotification { text, .. }
                if text.contains("Exported 2 chat messages") && text.contains(".json") =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("expected OSD notification for /export json");
    let json_path = json_hud_text
        .split(" to ")
        .nth(1)
        .map(PathBuf::from)
        .expect("HUD text should include destination path");
    assert_eq!(json_path.parent(), Some(state_dir.as_path()));
    assert!(
        json_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("syncverse_chat_") && n.ends_with(".json")),
        "unexpected json filename: {:?}",
        json_path
    );
    let json_contents = std::fs::read_to_string(&json_path).expect("read exported json");
    let parsed: serde_json::Value =
        serde_json::from_str(&json_contents).expect("exported json must be valid JSON");
    assert!(parsed.to_string().contains("Hello Wave 2 export!"));
    assert!(parsed.to_string().contains("Second transcript line"));

    // 3. Invalid `/export xml` emits an error OSD + system chat without crashing.
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand("/export xml".to_string()))
        .unwrap();
    let err_ev = wait_for_event(&event_rx, Duration::from_secs(5), |ev| {
        matches!(ev, UiEvent::HudNotification { text, .. } if text.contains("Command Error"))
    });
    assert!(err_ev.is_some(), "expected Command Error OSD for /export xml");

    // 4. `PlayerCommand::Stop` emits `UiEvent::CoverArtDiscovered(None)` to clear album art.
    cmd_tx.send(PlayerCommand::Stop).unwrap();
    let stop_cover = wait_for_event(&event_rx, Duration::from_secs(5), |ev| {
        matches!(ev, UiEvent::CoverArtDiscovered(None))
    });
    assert!(
        stop_cover.is_some(),
        "expected UiEvent::CoverArtDiscovered(None) on Stop"
    );

    running.store(false, Ordering::Release);
    drop(cmd_tx);
    worker.join().expect("worker thread exits cleanly");
}

#[test]
fn test_non_elected_client_host_migration_reconnects_to_observed_addr() {
    let timeline = MigrationTimelineSnapshot {
        ref_media_pts_ms: 88_400,
        target_speed: 1.0,
        is_paused: false,
        last_room_sequence: 120,
    };

    // Case 1: Peer Alice (client_id=2) has real observed_addr + EndpointIndependent NAT (tier=1),
    // outranking local Bob (client_id=5, Unknown NAT tier=2) -> ReconnectToNewHost.
    let alice_addr: SocketAddr = "198.51.100.42:5711".parse().unwrap();
    let mut peers = HashMap::new();
    peers.insert(
        0,
        PeerStatusPayload::with_hash(0, true, true, 120_000, 1000, "OldHost", "movie.mkv", [9; 32]),
    );
    peers.insert(
        2,
        PeerStatusPayload::with_hash(2, true, true, 120_000, 1000, "Alice", "movie.mkv", [9; 32])
            .with_migration_endpoint(Some(alice_addr), 24, 1),
    );
    peers.insert(
        7,
        PeerStatusPayload::with_hash(7, true, true, 120_000, 1000, "Charlie", "movie.mkv", [9; 32])
            .with_migration_endpoint(Some("203.0.113.7:5711".parse().unwrap()), 5, 3),
    );

    match evaluate_host_lost_migration(5, "Bob", None, true, &peers, Some(42), timeline) {
        HostLostDecision::ReconnectToNewHost {
            new_host_addr,
            new_host_name,
        } => {
            assert_eq!(new_host_addr, alice_addr);
            assert_eq!(new_host_name, "Alice");
        }
        other => panic!("expected ReconnectToNewHost(Alice), got {other:?}"),
    }

    // Case 2: Same NAT tier (Unknown=2), lower RTT remote peer beats higher RTT local peer.
    let mut rtt_peers = HashMap::new();
    rtt_peers.insert(
        0,
        PeerStatusPayload::with_hash(0, true, true, 120_000, 1000, "OldHost", "movie.mkv", [9; 32]),
    );
    let low_rtt_addr: SocketAddr = "127.0.0.1:49222".parse().unwrap();
    rtt_peers.insert(
        9,
        PeerStatusPayload::with_hash(9, true, true, 120_000, 1000, "LowRttPeer", "movie.mkv", [9; 32])
            .with_migration_endpoint(Some(low_rtt_addr), 18, 2),
    );
    match evaluate_host_lost_migration_with_metrics(
        3,
        "LocalPeer",
        None,
        true,
        65,
        NatMapping::Unknown,
        &rtt_peers,
        Some(42),
        timeline,
    ) {
        HostLostDecision::ReconnectToNewHost {
            new_host_addr,
            new_host_name,
        } => {
            assert_eq!(new_host_addr, low_rtt_addr);
            assert_eq!(new_host_name, "LowRttPeer");
        }
        other => panic!("expected ReconnectToNewHost(LowRttPeer), got {other:?}"),
    }

    // Case 3: End-to-end live loopback `ClientNode::migrate_host` following the decision.
    let mut new_host = HostServer::bind("127.0.0.1:0").expect("bind promoted host");
    new_host.seed_from_migration(&timeline);
    let new_host_addr = new_host.local_addr().expect("promoted host addr");

    let dead_port = free_udp_port();
    let dead_host_addr: SocketAddr = format!("127.0.0.1:{dead_port}").parse().unwrap();
    let mut client =
        ClientNode::bind("127.0.0.1:0", dead_host_addr, 5).expect("bind migrating client");

    let mut live_peers = HashMap::new();
    live_peers.insert(
        2,
        PeerStatusPayload::with_hash(2, true, true, 120_000, 1000, "PromotedAlice", "m.mkv", [7; 32])
            .with_migration_endpoint(Some(new_host_addr), 12, 0),
    );

    let decision = evaluate_host_lost_migration(5, "Bob", None, true, &live_peers, Some(7), timeline);
    match decision {
        HostLostDecision::ReconnectToNewHost {
            new_host_addr: target,
            new_host_name,
        } => {
            assert_eq!(target, new_host_addr);
            assert_eq!(new_host_name, "PromotedAlice");
            client.migrate_host(target);
        }
        other => panic!("expected ReconnectToNewHost, got {other:?}"),
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut connected = false;
    while Instant::now() < deadline && !connected {
        let _ = new_host.poll_and_process();
        let _ = client.poll_and_process();
        for ev in client.poll_connection_events() {
            if matches!(
                ev,
                ConnectionEvent::StateChanged(ClientConnectionState::Connected)
            ) {
                connected = true;
            }
        }
        if !connected {
            thread::sleep(Duration::from_millis(2));
        }
    }
    assert!(
        connected,
        "non-elected client must connect to promoted host via migrate_host"
    );
    assert_eq!(client.host_addr(), new_host_addr);
}

#[test]
fn test_styled_subtitle_spans_and_alignment_forwarded_to_ui_cue_and_tracks() {
    // 1. Embedded ASS dialogue packet with `\an8`, bold, yellow color (`&H00FFFF&` -> RGB 255,255,0), italic, underline.
    let mut ass_dec = UniversalSubtitleDecoder::new_packet_parser("ass");
    let ass_pkt = b"0,0,Default,,0,0,0,,{\\an8\\b1\\c&H00FFFF&}Top Bold{\\b0\\i1\\u1} Italic";
    let ass_events = ass_dec
        .decode_packet(ass_pkt, 2_000, Some(3_000))
        .expect("ASS decode");
    let common_ass_cue = match ass_events.into_iter().next() {
        Some(DecodedSubtitleEvent::Cue(cue)) => cue,
        other => panic!("expected ASS Cue, got {other:?}"),
    };

    let ui_cue = to_ui_subtitle_cue(&common_ass_cue);
    assert_eq!(ui_cue.start_ms, 2_000);
    assert_eq!(ui_cue.end_ms, 5_000);
    assert_eq!(ui_cue.alignment, Some(8));
    assert!(ui_cue.is_styled());
    assert_eq!(ui_cue.style_spans.len(), 2);
    assert_eq!(ui_cue.style_spans[0].text, "Top Bold");
    assert!(ui_cue.style_spans[0].bold);
    assert!(!ui_cue.style_spans[0].italic);
    assert_eq!(ui_cue.style_spans[0].color, Some([255, 255, 0, 255]));
    assert_eq!(ui_cue.style_spans[1].text, " Italic");
    assert!(!ui_cue.style_spans[1].bold);
    assert!(ui_cue.style_spans[1].italic);
    assert!(ui_cue.style_spans[1].underline);

    // 2. Track batch conversion (`UiEvent::SubtitleDataDiscovered`) preserves styling as well.
    let track = SubtitleTrack::new(
        0,
        SubtitleSource::Embedded,
        "ass",
        Some("en".to_string()),
        "English ASS",
        vec![common_ass_cue],
    );
    let ui_tracks = to_ui_subtitle_tracks(&[track]);
    assert_eq!(ui_tracks.len(), 1);
    assert_eq!(ui_tracks[0].cues.len(), 1);
    assert_eq!(ui_tracks[0].cues[0], ui_cue);

    // 3. SubRip/WebVTT inline markup cue forwarding.
    let mut srt_dec = UniversalSubtitleDecoder::new_packet_parser("subrip");
    let srt_pkt = b"<b>Bold</b> <u>Underlined</u>";
    let srt_events = srt_dec
        .decode_packet(srt_pkt, 6_000, Some(2_000))
        .expect("SRT decode");
    let common_srt_cue = match srt_events.into_iter().next() {
        Some(DecodedSubtitleEvent::Cue(cue)) => cue,
        other => panic!("expected SRT Cue, got {other:?}"),
    };
    let ui_srt_cue = to_ui_subtitle_cue(&common_srt_cue);
    assert_eq!(ui_srt_cue.alignment, Some(2));
    assert!(ui_srt_cue.style_spans.iter().any(|s| s.bold && s.text.contains("Bold")));
    assert!(ui_srt_cue
        .style_spans
        .iter()
        .any(|s| s.underline && s.text.contains("Underlined")));

    // 4. Plain unstyled cue remains clean with empty spans and None alignment.
    let plain_common =
        CommonSubtitleCue::new(MediaTime::from_millis(100), MediaTime::from_millis(500), "Plain");
    let plain_ui = to_ui_subtitle_cue(&plain_common);
    assert!(!plain_ui.is_styled());
    assert!(plain_ui.style_spans.is_empty());
    assert_eq!(plain_ui.alignment, None);
}

#[test]
fn test_replay_gain_mode_persistence_roundtrip_and_gain_selection() {
    let tmp = TempDirGuard::new("syncverse_v09_rg_settings");
    let dirs = tmp.user_dirs();
    let settings_path = dirs.settings_path();

    let tags = ReplayGainTags {
        track_gain_db: Some(-6.0),
        track_peak: Some(1.0),
        album_gain_db: Some(-12.0),
        album_peak: Some(1.0),
        r128_track_gain_db: None,
        r128_album_gain_db: None,
    };

    // Default (unset) -> Track
    let default_settings = Settings::load(&settings_path);
    assert_eq!(
        parse_replay_gain_mode(default_settings.replay_gain_mode()),
        ReplayGainMode::Track
    );

    // Persisted "off" -> unity 1.0
    let mut s = Settings::default();
    s.set_replay_gain_mode("off");
    s.save(&settings_path).expect("save off");
    let reloaded_off = Settings::load(&settings_path);
    let mode_off = parse_replay_gain_mode(reloaded_off.replay_gain_mode());
    assert_eq!(mode_off, ReplayGainMode::Off);
    assert!(
        (compute_session_replay_gain_linear(Some(&tags), None, mode_off) - 1.0).abs() < 1e-6
    );

    // Persisted "album" -> uses album gain (-12 dB ~= 0.2512) rather than track gain (-6 dB ~= 0.5012)
    s.set_replay_gain_mode("album");
    s.save(&settings_path).expect("save album");
    let reloaded_album = Settings::load(&settings_path);
    let mode_album = parse_replay_gain_mode(reloaded_album.replay_gain_mode());
    assert_eq!(mode_album, ReplayGainMode::Album);
    let g_album = compute_session_replay_gain_linear(Some(&tags), None, mode_album);
    let g_track = compute_session_replay_gain_linear(Some(&tags), None, ReplayGainMode::Track);
    assert!(
        g_album < g_track * 0.6,
        "album gain ({g_album}) should be significantly lower than track gain ({g_track})"
    );
}

#[test]
fn test_cover_art_bridge_emits_attached_pic_on_open_and_none_on_stop() {
    if !has_ffmpeg_cli() {
        return;
    }
    let tmp = TempDirGuard::new("syncverse_v09_cover_art");
    let dirs = tmp.user_dirs();
    let cover_png = tmp.0.join("cover.png");
    let audio_with_cover = tmp.0.join("song_with_cover.mp3");
    let audio_without_cover = tmp.0.join("song_plain.mp3");

    // Generate a tiny 16x16 PNG cover image and an MP3 with attached_pic + a plain MP3 without cover.
    let gen_png = Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=16x16:d=0.1",
            "-frames:v",
            "1",
            cover_png.to_str().unwrap(),
        ])
        .status();
    if !gen_png.is_ok_and(|s| s.success()) {
        return;
    }

    let gen_with_cover = Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=0.3",
            "-i",
            cover_png.to_str().unwrap(),
            "-map",
            "0:a",
            "-map",
            "1:v",
            "-c:a",
            "libmp3lame",
            "-c:v",
            "png",
            "-disposition:v:0",
            "attached_pic",
            audio_with_cover.to_str().unwrap(),
        ])
        .status();
    let gen_plain = Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=0.3",
            "-c:a",
            "libmp3lame",
            audio_without_cover.to_str().unwrap(),
        ])
        .status();
    if !gen_with_cover.is_ok_and(|s| s.success()) || !gen_plain.is_ok_and(|s| s.success()) {
        return;
    }
    if !Path::new(&audio_with_cover).exists() || !Path::new(&audio_without_cover).exists() {
        return;
    }

    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));

    let worker_running = Arc::clone(&running);
    let worker = thread::spawn(move || {
        run_playback_worker_with_dirs(
            cmd_rx,
            audio_tx,
            event_tx,
            exchange,
            video_ring,
            clock,
            worker_running,
            Some(dirs),
        );
    });

    // Opening audio with attached cover art emits CoverArtDiscovered(Some(non_empty_bytes)).
    cmd_tx
        .send(PlayerCommand::OpenFile(audio_with_cover))
        .unwrap();
    let ev_some = wait_for_event(&event_rx, Duration::from_secs(5), |ev| {
        matches!(ev, UiEvent::CoverArtDiscovered(_))
    });
    match ev_some {
        Some(UiEvent::CoverArtDiscovered(Some(bytes))) => {
            assert!(!bytes.is_empty(), "cover art payload must be non-empty");
        }
        other => panic!("expected CoverArtDiscovered(Some(_)), got {other:?}"),
    }

    // Opening audio without cover art emits CoverArtDiscovered(None).
    cmd_tx
        .send(PlayerCommand::OpenFile(audio_without_cover))
        .unwrap();
    let ev_none_open = wait_for_event(&event_rx, Duration::from_secs(5), |ev| {
        matches!(ev, UiEvent::CoverArtDiscovered(None))
    });
    assert!(
        ev_none_open.is_some(),
        "expected CoverArtDiscovered(None) when opening file with no attached picture"
    );

    // Stop emits CoverArtDiscovered(None).
    cmd_tx.send(PlayerCommand::Stop).unwrap();
    let ev_none_stop = wait_for_event(&event_rx, Duration::from_secs(5), |ev| {
        matches!(ev, UiEvent::CoverArtDiscovered(None))
    });
    assert!(
        ev_none_stop.is_some(),
        "expected CoverArtDiscovered(None) on Stop"
    );

    running.store(false, Ordering::Release);
    drop(cmd_tx);
    worker.join().expect("worker thread exits cleanly");
}
