//! v1.1.0 Wave 2 core runtime wiring integration tests.
//!
//! Verifies end-to-end wiring in `syncverse-core::playback_runtime`:
//! - `/dj on|off|allow|deny` gating of `PeerControl` commands via `HostServer::can_peer_control`.
//! - `/poll`, `/vote`, and `/poll close` broadcasting authoritative `PollStatePayload` (`0x0B`) to clients.
//! - `/transfer-host <user>` broadcasting voluntary `HostHandoffPayload` (`0x0C`) to clients.
//! - Media-hash-scoped `/bookmark` isolation (`ChatRecord::new_bookmark_for_media` + `bookmarks_for_media`).
//! - MKV embedded font discovery emitting `UiEvent::EmbeddedFontsDiscovered` on `OpenFile`.

#![deny(warnings)]

use std::net::{SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_common::userdata::UserDirs;
use syncverse_core::playback_runtime::{run_playback_worker_with_dirs, AudioWorkerCommand};
use syncverse_sync::{ClientNode, PeerControlAction, PollStatePayload};
use syncverse_ui::{PlayerCommand, TripleBufferSnapshotExchange, UiEvent};

static TEST_NONCE: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "syncverse_v11_core_{}_{}_{}",
            prefix,
            std::process::id(),
            TEST_NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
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

fn generate_test_mp4(path: &Path, color: &str, freq_hz: u32) -> bool {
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
            &format!("color=c={color}:s=64x64:d=1:r=10"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency={freq_hz}:sample_rate=48000:duration=1"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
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
        match rx.recv_timeout(rem.min(Duration::from_millis(25))) {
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

fn connect_client(host_addr: SocketAddr, client_id: u32, username: &str) -> ClientNode {
    let mut client = ClientNode::bind("127.0.0.1:0", host_addr, client_id).expect("bind client");
    client.begin_join(username);
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let _ = client.poll_and_process();
        if client.is_connected() {
            let _ = client.send_peer_status(false, true, 0, 0, username, "");
            return client;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("client {username} failed to complete handshake with {host_addr}");
}

#[test]
fn test_dj_lock_gates_peer_controls_and_announces_in_runtime() {
    let tmp = TempDirGuard::new("dj_lock");
    let dirs = UserDirs::under(&tmp.0);
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(10_000.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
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

    let port = free_udp_port();
    cmd_tx
        .send(PlayerCommand::HostParty {
            port,
            room: "dj-room".to_string(),
            username: "HostUser".to_string(),
            password: None,
            enable_upnp: false,
        })
        .unwrap();

    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::NewChatRecord(r) if String::from_utf8_lossy(&r.payload).contains("Hosting watch party"))
        })
        .is_some(),
        "host server must start"
    );

    let host_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut alice = connect_client(host_addr, 11, "Alice");
    let mut bob = connect_client(host_addr, 22, "Bob");

    // Wait for host to register both peers' usernames
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::RoomMembersUpdated(members) if members.iter().any(|m| m.username == "Alice") && members.iter().any(|m| m.username == "Bob"))
        })
        .is_some(),
        "host must register Alice and Bob usernames"
    );

    // 1. Enable DJ lock (`/dj on`): announces in HUD & chat and propagates host_locked flag.
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand("/dj on".to_string()))
        .unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::HudNotification { text, .. } if text.contains("DJ Lock enabled"))
        })
        .is_some(),
        "/dj on must emit OSD announcement"
    );

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !bob.is_host_locked() {
        let _ = bob.poll_and_process();
        thread::sleep(Duration::from_millis(10));
    }
    assert!(bob.is_host_locked(), "client must receive host_locked flag");

    // 2. While locked, Bob's PeerControl::Seek is rejected and must not move Host clock.
    bob.send_peer_control(PeerControlAction::Seek, 55_000, 1.0)
        .unwrap();
    thread::sleep(Duration::from_millis(120));
    assert!(
        (clock.current_pts(Instant::now()) - 10_000.0).abs() < 10.0,
        "locked host must ignore unauthorized Bob seek"
    );

    // 3. Grant Alice DJ permission (`/dj allow Alice`) -> Alice's seek succeeds.
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/dj allow Alice".to_string(),
        ))
        .unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::HudNotification { text, .. } if text.contains("Granted DJ playback control to Alice"))
        })
        .is_some()
    );

    alice
        .send_peer_control(PeerControlAction::Seek, 25_000, 1.0)
        .unwrap();
    let seek_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < seek_deadline
        && (clock.current_pts(Instant::now()) - 25_000.0).abs() > 10.0
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        (clock.current_pts(Instant::now()) - 25_000.0).abs() < 10.0,
        "allowed DJ Alice must be able to seek"
    );

    // 4. Revoke Alice (`/dj deny Alice`) -> Alice's seek is blocked again.
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/dj deny Alice".to_string(),
        ))
        .unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::HudNotification { text, .. } if text.contains("Revoked DJ playback control from Alice"))
        })
        .is_some()
    );
    alice
        .send_peer_control(PeerControlAction::Seek, 77_000, 1.0)
        .unwrap();
    thread::sleep(Duration::from_millis(120));
    assert!(
        (clock.current_pts(Instant::now()) - 25_000.0).abs() < 10.0,
        "revoked DJ Alice must be blocked"
    );

    // 5. Disable DJ lock (`/dj off`) -> Bob's seek now succeeds.
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand("/dj off".to_string()))
        .unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::HudNotification { text, .. } if text.contains("DJ Lock disabled"))
        })
        .is_some()
    );
    bob.send_peer_control(PeerControlAction::Seek, 42_000, 1.0)
        .unwrap();
    let unlock_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < unlock_deadline
        && (clock.current_pts(Instant::now()) - 42_000.0).abs() > 10.0
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        (clock.current_pts(Instant::now()) - 42_000.0).abs() < 10.0,
        "unlocked host must accept Bob seek"
    );

    running.store(false, Ordering::Relaxed);
    let _ = worker.join();
}

#[test]
fn test_poll_close_poll_state_and_transfer_host_handoff_wiring() {
    let tmp = TempDirGuard::new("poll_and_handoff");
    let dirs = UserDirs::under(&tmp.0);
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(30_000.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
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

    let port = free_udp_port();
    cmd_tx
        .send(PlayerCommand::HostParty {
            port,
            room: "poll-room".to_string(),
            username: "HostUser".to_string(),
            password: None,
            enable_upnp: false,
        })
        .unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::NewChatRecord(r) if String::from_utf8_lossy(&r.payload).contains("Hosting watch party"))
        })
        .is_some()
    );

    let host_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut alice = connect_client(host_addr, 77, "Alice");
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::RoomMembersUpdated(members) if members.iter().any(|m| m.username == "Alice"))
        })
        .is_some()
    );

    // 1. Host creates poll -> Alice receives authoritative PollState (open).
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/poll Best Lang? | Rust | Zig".to_string(),
        ))
        .unwrap();
    let mut received_polls: Vec<PollStatePayload> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && received_polls.is_empty() {
        let _ = alice.poll_and_process();
        received_polls.extend(alice.poll_poll_states());
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        received_polls
            .iter()
            .any(|p| p.question == "Best Lang?" && !p.is_closed && p.votes == vec![0, 0]),
        "client must receive open PollState: {received_polls:?}"
    );

    // 2. Host votes `/vote 1` and closes `/poll close` -> Alice receives closed PollState with votes [1, 0].
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand("/vote 1".to_string()))
        .unwrap();
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/poll close".to_string(),
        ))
        .unwrap();

    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::HudNotification { text, .. } if text.contains("Poll closed"))
        })
        .is_some(),
        "/poll close must emit HUD notification"
    );

    let close_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < close_deadline && !received_polls.iter().any(|p| p.is_closed) {
        let _ = alice.poll_and_process();
        received_polls.extend(alice.poll_poll_states());
        thread::sleep(Duration::from_millis(10));
    }
    let closed = received_polls
        .iter()
        .find(|p| p.is_closed)
        .expect("client must receive closed PollState");
    assert_eq!(closed.question, "Best Lang?");
    assert_eq!(closed.votes, vec![1, 0]);

    // 3. Voluntary host handoff via `/transfer-host Alice` -> Alice receives HostHandoffPayload.
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/transfer-host Alice".to_string(),
        ))
        .unwrap();

    let mut handoff = None;
    let handoff_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < handoff_deadline && handoff.is_none() {
        let _ = alice.poll_and_process();
        handoff = alice.poll_host_handoff();
        thread::sleep(Duration::from_millis(10));
    }
    let handoff = handoff.expect("client Alice must receive HostHandoffPayload");
    assert_eq!(handoff.target_client_id, 77);
    assert_eq!(handoff.target_addr.port(), alice.local_addr().unwrap().port());

    running.store(false, Ordering::Relaxed);
    let _ = worker.join();
}

#[test]
fn test_media_hash_scoped_bookmarks_and_mkv_embedded_fonts_discovered() {
    if !has_ffmpeg_cli() {
        return;
    }

    let tmp = TempDirGuard::new("bookmarks_and_fonts");
    let dirs = UserDirs::under(&tmp.0);
    let movie_a = tmp.0.join("movie_a.mp4");
    let movie_b = tmp.0.join("movie_b.mp4");
    assert!(generate_test_mp4(&movie_a, "red", 440));
    assert!(generate_test_mp4(&movie_b, "blue", 880));

    // Also generate a small MKV with an embedded TrueType font attachment.
    let font_path = tmp.0.join("SampleSubFont.ttf");
    let font_payload = vec![0x00, 0x01, 0x00, 0x00, b'S', b'Y', b'N', b'C', 1, 2, 3, 4];
    std::fs::write(&font_path, &font_payload).unwrap();
    let mkv_with_font = tmp.0.join("subbed.mkv");
    let mkv_ok = Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=64x64:d=0.5:r=10",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
            "-attach",
            font_path.to_str().unwrap(),
            "-metadata:s:t:0",
            "mimetype=application/x-truetype-font",
            "-metadata:s:t:0",
            "filename=SampleSubFont.ttf",
        ])
        .arg(&mkv_with_font)
        .status()
        .is_ok_and(|s| s.success());
    assert!(mkv_ok, "ffmpeg must mux MKV with font attachment");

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

    // 1. Open Movie A -> bookmark "Scene A"
    cmd_tx.send(PlayerCommand::OpenFile(movie_a.clone())).unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(5), |ev| {
            matches!(ev, UiEvent::BookmarksUpdated(list) if list.is_empty())
        })
        .is_some()
    );

    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/bookmark Scene A".to_string(),
        ))
        .unwrap();
    let bm_a = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(ev, UiEvent::BookmarksUpdated(list) if list.len() == 1 && list[0].label.as_deref() == Some("Scene A"))
    });
    assert!(bm_a.is_some(), "Movie A must show Scene A bookmark");

    // 2. Open Movie B -> Movie A's bookmark must NOT appear; bookmark "Scene B" is isolated to Movie B.
    cmd_tx.send(PlayerCommand::OpenFile(movie_b.clone())).unwrap();
    let bm_b_empty = wait_for_event(&ev_rx, Duration::from_secs(5), |ev| {
        matches!(ev, UiEvent::BookmarksUpdated(list) if list.is_empty())
    });
    assert!(
        bm_b_empty.is_some(),
        "Movie B must not inherit Movie A's bookmarks"
    );

    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/bookmark Scene B".to_string(),
        ))
        .unwrap();
    let bm_b = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(ev, UiEvent::BookmarksUpdated(list) if list.len() == 1 && list[0].label.as_deref() == Some("Scene B"))
    });
    assert!(bm_b.is_some(), "Movie B must show only Scene B bookmark");

    // 3. Re-open Movie A -> only "Scene A" returns!
    cmd_tx.send(PlayerCommand::OpenFile(movie_a)).unwrap();
    let bm_a_restored = wait_for_event(&ev_rx, Duration::from_secs(5), |ev| {
        matches!(ev, UiEvent::BookmarksUpdated(list) if list.len() == 1 && list[0].label.as_deref() == Some("Scene A"))
    });
    assert!(
        bm_a_restored.is_some(),
        "Re-opening Movie A must restore only Scene A bookmark"
    );

    // 4. Open MKV with embedded font attachment -> EmbeddedFontsDiscovered emits SampleSubFont.ttf bytes!
    cmd_tx.send(PlayerCommand::OpenFile(mkv_with_font)).unwrap();
    let fonts_ev = wait_for_event(&ev_rx, Duration::from_secs(5), |ev| {
        matches!(
            ev,
            UiEvent::EmbeddedFontsDiscovered(fonts)
                if fonts.len() == 1
                    && fonts[0].0 == "SampleSubFont.ttf"
                    && fonts[0].1.as_ref() == font_payload.as_slice()
        )
    });
    assert!(
        fonts_ev.is_some(),
        "Opening MKV with font attachment must emit UiEvent::EmbeddedFontsDiscovered"
    );

    running.store(false, Ordering::Relaxed);
    let _ = worker.join();
}
