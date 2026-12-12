//! v0.7.0 Wave 2 core runtime wiring integration tests.
//!
//! Verifies end-to-end wiring in `syncverse-core::playback_runtime`:
//! - Persistent `/bookmark` records (`ChatRecord::new_bookmark`) + `BookmarksUpdated` + `/clear` compaction.
//! - Lossless `/clip` export background worker & confirmation OSD/chat events.
//! - UDP chat deduplication via `ChatDeduplicator`.
//! - Host `buffering_peers()` telemetry surfacing via `UiEvent::WatchPartyTelemetryUpdated`.
//! - `PlayerCommand::SetNightMode(bool)` dispatch to the audio worker.

#![deny(warnings)]

use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use syncverse_chat::{ChatRecord, ChatStore, RECORD_TYPE_BOOKMARK};
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_common::userdata::UserDirs;
use syncverse_core::playback_runtime::{run_playback_worker_with_dirs, AudioWorkerCommand};
use syncverse_sync::ClientNode;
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

fn generate_test_mp4(path: &Path, duration_secs: u32) -> bool {
    if !has_ffmpeg_cli() {
        return false;
    }
    Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=size=160x120:rate=25:duration={duration_secs}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:sample_rate=48000:duration={duration_secs}"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "25",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ar",
            "48000",
            "-ac",
            "2",
        ])
        .arg(path)
        .status()
        .is_ok_and(|s| s.success())
}

fn wait_for_event<F>(rx: &Receiver<UiEvent>, timeout: Duration, mut pred: F) -> Option<UiEvent>
where
    F: FnMut(&UiEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem.min(Duration::from_millis(50))) {
            Ok(ev) => {
                if pred(&ev) {
                    return Some(ev);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
    None
}

#[test]
fn test_persistent_bookmarks_clear_compaction_and_night_mode_command() {
    let tmp = TempDirGuard::new("syncverse_v07_bookmarks");
    let dirs = UserDirs::under(&tmp.0);
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(15_000.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let (ev_tx, ev_rx) = channel::<UiEvent>();
    let running = Arc::new(AtomicBool::new(true));

    let worker = thread::spawn({
        let exchange = Arc::clone(&exchange);
        let video_ring = Arc::clone(&video_ring);
        let clock = Arc::clone(&clock);
        let running = Arc::clone(&running);
        let dirs = dirs.clone();
        move || {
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
        }
    });

    // 1. Toggle Night Mode DSP on/off and verify AudioWorkerCommand forwarding
    cmd_tx.send(PlayerCommand::SetNightMode(true)).unwrap();
    cmd_tx.send(PlayerCommand::SetNightMode(false)).unwrap();

    // 2. Send a normal chat message and a persistent /bookmark
    cmd_tx
        .send(PlayerCommand::SendChatMessage(
            "regular chat message".to_string(),
        ))
        .unwrap();
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/bookmark Opening Scene".to_string(),
        ))
        .unwrap();

    let bm_rec = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(ev, UiEvent::NewChatRecord(r) if r.record_type == RECORD_TYPE_BOOKMARK)
    });
    assert!(
        bm_rec.is_some(),
        "bookmark must be emitted as RECORD_TYPE_BOOKMARK"
    );

    let bm_list = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            UiEvent::BookmarksUpdated(list)
                if list.len() == 1 && list[0].label.as_deref() == Some("Opening Scene")
        )
    });
    assert!(
        bm_list.is_some(),
        "BookmarksUpdated should contain the persisted bookmark"
    );

    // 3. `/clear` preserves bookmarks while compacting away regular chat messages
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand("/clear".to_string()))
        .unwrap();
    let preserved = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(ev, UiEvent::BookmarksUpdated(list) if list.len() == 1)
    });
    assert!(preserved.is_some(), "/clear must preserve bookmarks");

    // 4. `/clear --all` clears bookmarks as well and compacts the log
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/clear --all".to_string(),
        ))
        .unwrap();
    let emptied = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(ev, UiEvent::BookmarksUpdated(list) if list.is_empty())
    });
    assert!(emptied.is_some(), "/clear --all must remove bookmarks");

    running.store(false, Ordering::SeqCst);
    drop(cmd_tx);
    let _ = worker.join();

    let mut saw_night_on = false;
    let mut saw_night_off = false;
    while let Ok(cmd) = audio_rx.try_recv() {
        match cmd {
            AudioWorkerCommand::SetNightMode(true) => saw_night_on = true,
            AudioWorkerCommand::SetNightMode(false) => saw_night_off = true,
            _ => {}
        }
    }
    assert!(
        saw_night_on && saw_night_off,
        "playback worker must forward SetNightMode(true/false) to audio worker"
    );

    // Verify persisted ChatStore on disk was actually compacted to 0 live records
    let store = ChatStore::open(dirs.state.join("syncplay_chat.bin")).expect("open chat log");
    assert_eq!(store.record_count(), 0);
    assert!(store.bookmarks().is_empty());
}

#[test]
fn test_lossless_clip_export_command_wiring() {
    let tmp = TempDirGuard::new("syncverse_v07_clip");
    let dirs = UserDirs::under(tmp.0.join("user_dirs"));
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
    let (ev_tx, ev_rx) = channel::<UiEvent>();
    let running = Arc::new(AtomicBool::new(true));

    let worker = thread::spawn({
        let exchange = Arc::clone(&exchange);
        let video_ring = Arc::clone(&video_ring);
        let clock = Arc::clone(&clock);
        let running = Arc::clone(&running);
        move || {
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
        }
    });

    // Without a loaded media file, /clip reports a clear error confirmation
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/clip 0:00 0:02".to_string(),
        ))
        .unwrap();
    let err_ev = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(ev, UiEvent::HudNotification { text, .. } if text.contains("no media file loaded"))
    });
    assert!(
        err_ev.is_some(),
        "/clip with no loaded file should notify error"
    );

    // If ffmpeg CLI is available, generate a real MP4 and verify lossless clip export end-to-end
    let sample_mp4 = tmp.0.join("sample_movie.mp4");
    if generate_test_mp4(&sample_mp4, 4) {
        cmd_tx
            .send(PlayerCommand::OpenFile(sample_mp4.clone()))
            .unwrap();
        let opened = wait_for_event(&ev_rx, Duration::from_secs(5), |ev| {
            matches!(ev, UiEvent::VideoMetadataDiscovered(_))
        });
        assert!(opened.is_some(), "sample_movie.mp4 should open cleanly");

        cmd_tx
            .send(PlayerCommand::ExecuteSlashCommand(
                "/clip 0:00 0:02 ActionScene".to_string(),
            ))
            .unwrap();

        let exported_ev = wait_for_event(&ev_rx, Duration::from_secs(10), |ev| {
            matches!(ev, UiEvent::HudNotification { text, .. } if text.contains("exported:"))
        });
        assert!(
            exported_ev.is_some(),
            "lossless clip export should emit success OSD"
        );

        let expected_out = tmp.0.join("sample_movie_clip_00m00s-00m02s.mp4");
        assert!(
            expected_out.exists(),
            "exported clip must exist at {}",
            expected_out.display()
        );
        assert!(std::fs::metadata(&expected_out).unwrap().len() > 0);
    }

    running.store(false, Ordering::SeqCst);
    drop(cmd_tx);
    let _ = worker.join();
}

#[test]
fn test_host_buffering_peers_and_udp_chat_deduplication() {
    let tmp = TempDirGuard::new("syncverse_v07_party_telemetry");
    let dirs = UserDirs::under(&tmp.0);
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
    let (ev_tx, ev_rx) = channel::<UiEvent>();
    let running = Arc::new(AtomicBool::new(true));

    let port = free_udp_port();
    let worker = thread::spawn({
        let exchange = Arc::clone(&exchange);
        let video_ring = Arc::clone(&video_ring);
        let clock = Arc::clone(&clock);
        let running = Arc::clone(&running);
        move || {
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
        }
    });

    cmd_tx
        .send(PlayerCommand::HostParty {
            port,
            room: "v07-test".to_string(),
            username: "HostUser".to_string(),
            password: None,
            enable_upnp: false,
        })
        .unwrap();

    let host_ready = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(ev, UiEvent::RoomMembersUpdated(m) if m.iter().any(|u| u.is_host))
    });
    assert!(
        host_ready.is_some(),
        "HostParty should bind and report host member"
    );

    // Connect a real ClientNode over loopback UDP and register peer username
    let host_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut client = ClientNode::bind("127.0.0.1:0", host_addr, 7).expect("client bind");
    client
        .send_peer_status(true, true, 60_000, 1_000, "AlicePeer", "movie.mkv")
        .unwrap();

    // Wait briefly for host to register AlicePeer
    let peer_seen = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            UiEvent::RoomMembersUpdated(m) if m.iter().any(|u| u.username == "AlicePeer")
        )
    });
    assert!(peer_seen.is_some(), "Host should register AlicePeer");

    // 1. Send buffering telemetry -> Host surfaces AlicePeer in WatchPartyTelemetryUpdated
    client.send_buffering_telemetry(true, 120).unwrap();
    let buf_ev = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            UiEvent::WatchPartyTelemetryUpdated { buffering_peers, .. }
                if buffering_peers.iter().any(|p| p == "AlicePeer")
        )
    });
    assert!(
        buf_ev.is_some(),
        "Host should surface buffering_peers via WatchPartyTelemetryUpdated"
    );

    // 2. Send identical UDP chat record twice -> ChatDeduplicator drops duplicate retransmit
    let rec = ChatRecord::new_text(
        1_700_000_042_000,
        5_000,
        [7u8; 16],
        "AlicePeer".to_string(),
        "dedup-unique-payload-v07",
    );
    let wire = rec.to_network_bytes();
    client.send_chat_message_with_pts(&wire, 5_000).unwrap();
    client.send_chat_message_with_pts(&wire, 5_000).unwrap();

    let first_chat = wait_for_event(&ev_rx, Duration::from_secs(2), |ev| {
        matches!(ev, UiEvent::NewChatRecord(r) if String::from_utf8_lossy(&r.payload) == "dedup-unique-payload-v07")
    });
    assert!(first_chat.is_some(), "first copy of UDP chat should arrive");

    // Second duplicate copy must NOT be surfaced
    let dup_chat = wait_for_event(&ev_rx, Duration::from_millis(250), |ev| {
        matches!(ev, UiEvent::NewChatRecord(r) if String::from_utf8_lossy(&r.payload) == "dedup-unique-payload-v07")
    });
    assert!(
        dup_chat.is_none(),
        "duplicate UDP chat retransmit must be dropped by ChatDeduplicator"
    );

    running.store(false, Ordering::SeqCst);
    drop(cmd_tx);
    let _ = worker.join();
}
