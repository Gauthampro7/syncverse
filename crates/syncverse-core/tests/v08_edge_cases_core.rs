//! v0.8.0 Wave 1 watch-party & playback lifecycle edge-case integration tests.
//!
//! Fast, deterministic verification of real-world watch-party state-machine edge cases:
//! 1. Late-joiner `session.is_none()` clock guard (neither `RoomState` nor `BarrierCommit`
//!    may transition `clock` to `Playing` or emit `AudioWorkerCommand::Resume`).
//! 2. Late-joiner `OpenFile` snaps directly to Host's live position & pause state before frame 1
//!    (zero `00:00` audio/video flash) and skips solo `resume.tsv`.
//! 3. Host opening a new file mid-party with connected peers starts paused at `0` and broadcasts
//!    paused `RoomState` while waiting for peers.
//! 4. Host auto-pauses when any peer reports buffering (`⏳ Paused — waiting for <peer> to buffer`),
//!    initiates two-phase barrier auto-resume once buffering clears, and clears auto-pause on manual seek.
//! 5. Shorter-cut remote seek / `RoomState` clamping (`duration_ms.saturating_sub(1)`) prevents
//!    infinite EOF seek loops.
//! 6. `PlayerCommand::Stop` resets `local_ready`, `current_media_hash`, active loop state, and
//!    immediately broadcasts `PeerStatus(has_media: false, is_ready: false)`.
//! 7. Live host migration evaluation on `ConnectFailReason::HostLost` (`evaluate_host_lost_migration`
//!    + `HostServer::seed_from_migration`).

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
use syncverse_codecs::VideoFrameRGBA;
use syncverse_common::userdata::{keys, FileKey, ResumeEntry, ResumeStore, Settings, UserDirs};
use syncverse_core::playback_runtime::{
    clamp_remote_seek_target, evaluate_host_lost_migration, run_playback_worker_with_dirs,
    AudioWorkerCommand, HostLostDecision,
};
use syncverse_sync::migration::MigrationTimelineSnapshot;
use syncverse_sync::{ClientNode, HostServer, PeerStatusPayload};
use syncverse_ui::event::PartyConnectionState;
use syncverse_ui::{
    PlayerCommand, TripleBufferSnapshotExchange, UiEvent, PLAYBACK_STATE_PAUSED,
    SNAPSHOT_FLAG_LOCAL_READY, SNAPSHOT_FLAG_LOOP_ENABLED,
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

#[test]
fn test_late_joiner_no_media_clock_guard_blocks_room_state_and_barrier_resume() {
    let tmp = TempDirGuard::new("syncverse_v08_no_media_guard");
    let dirs = UserDirs::under(&tmp.0);

    // Real HostServer actively playing at 15_000ms and also triggering a barrier commit.
    let mut host = HostServer::bind("127.0.0.1:0").expect("host bind");
    let host_addr = host.local_addr().expect("host addr");
    host.set_media_state(15_000, 1.0, false);

    let host_running = Arc::new(AtomicBool::new(true));
    let host_thread = thread::spawn({
        let host_running = Arc::clone(&host_running);
        move || {
            let mut barrier_sent = false;
            let mut commit_target: Option<u64> = None;
            let mut last_bcast = Instant::now();
            while host_running.load(Ordering::Relaxed) {
                while let Ok(Some(_)) = host.poll_and_process() {}
                let _ = host.flush_welcome_to_new_peers();

                if !host.clients().is_empty() && !barrier_sent {
                    if let Ok(target) = host.prepare_barrier_unpause(30) {
                        commit_target = Some(target);
                        barrier_sent = true;
                    }
                }
                if let Some(target) = commit_target {
                    if host.are_all_clients_ready()
                        || host.is_barrier_prepare_timed_out(Duration::from_millis(120))
                    {
                        let _ = host.commit_barrier_unpause(target);
                        commit_target = None;
                    }
                }
                if last_bcast.elapsed() >= Duration::from_millis(30) {
                    last_bcast = Instant::now();
                    host.set_media_state(15_000, 1.0, false);
                    let _ = host.broadcast_room_state();
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
    });

    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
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

    cmd_tx
        .send(PlayerCommand::ConnectParty {
            addr: host_addr.to_string(),
            room: "guard-room".to_string(),
            username: "LateJoiner".to_string(),
            password: None,
        })
        .unwrap();

    let connected = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            UiEvent::PartyConnectionState {
                state: PartyConnectionState::Connected
            }
        )
    });
    assert!(connected.is_some(), "late joiner must connect to HostServer");

    // Let multiple playing RoomState broadcasts AND BarrierCommit pass while session.is_none().
    thread::sleep(Duration::from_millis(300));

    assert_eq!(
        clock.state(),
        PlaybackState::Paused,
        "clock must NEVER transition to Playing while session.is_none()"
    );

    running.store(false, Ordering::SeqCst);
    host_running.store(false, Ordering::SeqCst);
    drop(cmd_tx);
    let _ = worker.join();
    let _ = host_thread.join();

    let mut saw_resume = false;
    while let Ok(cmd) = audio_rx.try_recv() {
        if matches!(cmd, AudioWorkerCommand::Resume) {
            saw_resume = true;
        }
    }
    assert!(
        !saw_resume,
        "AudioWorkerCommand::Resume must NEVER be emitted while session.is_none()"
    );
}

#[test]
fn test_late_joiner_open_file_snaps_to_host_and_skips_solo_resume() {
    let tmp = TempDirGuard::new("syncverse_v08_late_join_snap");
    let media_path = tmp.0.join("party_movie.mp4");
    if !generate_test_mp4(&media_path, 6) {
        return;
    }

    // Configure user dirs with ResumePolicy::Always and a saved resume position in resume.tsv
    // so we prove Client OpenFile ignores solo resume.tsv and trusts Host's timeline.
    let dirs = UserDirs::under(tmp.0.join("user_dirs"));
    let _ = std::fs::create_dir_all(&dirs.config);
    let _ = std::fs::create_dir_all(&dirs.state);
    let mut settings = Settings::default();
    settings.set(keys::RESUME_POLICY, "always");
    settings.save(&dirs.settings_path()).expect("save settings");

    let key = FileKey::from_path(&media_path).expect("file key");
    let mut rstore = ResumeStore::default();
    rstore.put(ResumeEntry {
        key,
        pos_ms: 5_000,
        dur_ms: 6_000,
        updated: 1_700_000_000,
        audio: -1,
        sub: -1,
        audio_delay_ms: 0,
        sub_delay_ms: 0,
        aspect: "auto".to_string(),
        last_path: None,
    });
    rstore.save(&dirs.resume_path()).expect("save resume store");

    // --- Subtest A: Host is PAUSED at 3_000ms ---
    {
        let mut host = HostServer::bind("127.0.0.1:0").expect("host bind");
        let host_addr = host.local_addr().expect("host addr");
        host.set_media_state(3_000, 1.0, true);

        let host_running = Arc::new(AtomicBool::new(true));
        let host_thread = thread::spawn({
            let host_running = Arc::clone(&host_running);
            move || {
                let mut last_bcast = Instant::now();
                while host_running.load(Ordering::Relaxed) {
                    while let Ok(Some(_)) = host.poll_and_process() {}
                    let _ = host.flush_welcome_to_new_peers();
                    if last_bcast.elapsed() >= Duration::from_millis(25) {
                        last_bcast = Instant::now();
                        let _ = host.broadcast_room_state();
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
        });

        let exchange = Arc::new(TripleBufferSnapshotExchange::new());
        let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
        let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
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

        cmd_tx
            .send(PlayerCommand::ConnectParty {
                addr: host_addr.to_string(),
                room: "snap-paused".to_string(),
                username: "LatePeer".to_string(),
                password: None,
            })
            .unwrap();

        assert!(
            wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
                matches!(
                    ev,
                    UiEvent::PartyConnectionState {
                        state: PartyConnectionState::Connected
                    }
                )
            })
            .is_some(),
            "client must connect to paused host"
        );
        // Allow initial NTP + RoomState(3_000, paused) to arrive.
        thread::sleep(Duration::from_millis(180));
        while audio_rx.try_recv().is_ok() {}
        while video_ring.try_pop().is_some() {}

        cmd_tx
            .send(PlayerCommand::OpenFile(media_path.clone()))
            .unwrap();

        let mut saw_resume_offer = false;
        let opened = wait_for_event(&ev_rx, Duration::from_secs(5), |ev| {
            if matches!(ev, UiEvent::ResumeAvailable { .. }) {
                saw_resume_offer = true;
            }
            matches!(ev, UiEvent::VideoMetadataDiscovered(_))
        });
        assert!(opened.is_some(), "client must open party_movie.mp4");
        thread::sleep(Duration::from_millis(80));

        assert!(
            !saw_resume_offer,
            "Client OpenFile must skip solo resume.tsv offers"
        );
        assert_eq!(
            clock.state(),
            PlaybackState::Paused,
            "Client opening media while Host is paused must stay Paused"
        );
        let pts = clock.current_pts(Instant::now());
        assert!(
            (2_700.0..=3_300.0).contains(&pts),
            "Client must snap immediately to Host's 3000ms (got {pts:.1}ms)"
        );

        // First presented video frame must be near 3000ms (zero 00:00 frame flash).
        if let Some(first_frame) = video_ring.try_pop() {
            assert!(
                first_frame.pts_ms >= 2_500,
                "first video frame flashed 00:00! pts_ms={}",
                first_frame.pts_ms
            );
        }

        // Zero AudioWorkerCommand::Resume sent while Host is paused.
        let mut saw_resume_cmd = false;
        while let Ok(cmd) = audio_rx.try_recv() {
            if matches!(cmd, AudioWorkerCommand::Resume) {
                saw_resume_cmd = true;
            }
        }
        assert!(
            !saw_resume_cmd,
            "Client opening media while Host is paused must NEVER send AudioWorkerCommand::Resume"
        );

        running.store(false, Ordering::SeqCst);
        host_running.store(false, Ordering::SeqCst);
        drop(cmd_tx);
        let _ = worker.join();
        let _ = host_thread.join();
    }

    // --- Subtest B: Host is PLAYING at 2_500ms ---
    {
        let mut host = HostServer::bind("127.0.0.1:0").expect("host bind");
        let host_addr = host.local_addr().expect("host addr");
        let host_start = Instant::now();
        host.set_media_state(2_500, 1.0, false);

        let host_running = Arc::new(AtomicBool::new(true));
        let host_thread = thread::spawn({
            let host_running = Arc::clone(&host_running);
            move || {
                let mut last_bcast = Instant::now();
                while host_running.load(Ordering::Relaxed) {
                    while let Ok(Some(_)) = host.poll_and_process() {}
                    let _ = host.flush_welcome_to_new_peers();
                    if last_bcast.elapsed() >= Duration::from_millis(25) {
                        last_bcast = Instant::now();
                        let live_pts = 2_500 + (host_start.elapsed().as_millis() as u64).min(1_500);
                        host.set_media_state(live_pts, 1.0, false);
                        let _ = host.broadcast_room_state();
                    }
                    thread::sleep(Duration::from_millis(5));
                }
            }
        });

        let exchange = Arc::new(TripleBufferSnapshotExchange::new());
        let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
        let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
        let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
        let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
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

        cmd_tx
            .send(PlayerCommand::ConnectParty {
                addr: host_addr.to_string(),
                room: "snap-playing".to_string(),
                username: "LatePeer".to_string(),
                password: None,
            })
            .unwrap();

        assert!(
            wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
                matches!(
                    ev,
                    UiEvent::PartyConnectionState {
                        state: PartyConnectionState::Connected
                    }
                )
            })
            .is_some()
        );
        thread::sleep(Duration::from_millis(180));
        // Confirm still paused while no media is open.
        assert!(!clock.is_playing());
        while audio_rx.try_recv().is_ok() {}
        while video_ring.try_pop().is_some() {}

        cmd_tx
            .send(PlayerCommand::OpenFile(media_path.clone()))
            .unwrap();
        assert!(
            wait_for_event(&ev_rx, Duration::from_secs(5), |ev| {
                matches!(ev, UiEvent::VideoMetadataDiscovered(_))
            })
            .is_some()
        );
        thread::sleep(Duration::from_millis(80));

        assert!(
            clock.is_playing(),
            "Client opening media while Host is playing must transition to Playing after snapping"
        );
        let pts = clock.current_pts(Instant::now());
        assert!(
            pts >= 2_200.0,
            "Client must snap to Host's live playing timeline (>=2200ms, got {pts:.1}ms)"
        );
        if let Some(first_frame) = video_ring.try_pop() {
            assert!(
                first_frame.pts_ms >= 2_000,
                "first presented video frame must NOT flash 00:00 (got {}ms)",
                first_frame.pts_ms
            );
        }
        while let Ok(cmd) = audio_rx.try_recv() {
            if let AudioWorkerCommand::TimestampedSamples { pts_ms, .. } = cmd {
                assert!(
                    pts_ms >= 2_000,
                    "audio samples must NOT flash 00:00 before snapping (got {}ms)",
                    pts_ms
                );
            }
        }

        running.store(false, Ordering::SeqCst);
        host_running.store(false, Ordering::SeqCst);
        drop(cmd_tx);
        let _ = worker.join();
        let _ = host_thread.join();
    }
}

#[test]
fn test_host_new_file_mid_party_starts_paused_and_broadcasts_paused_state() {
    let tmp = TempDirGuard::new("syncverse_v08_host_new_file");
    let ep2 = tmp.0.join("episode_02.mp4");
    if !generate_test_mp4(&ep2, 3) {
        return;
    }

    let dirs = UserDirs::under(tmp.0.join("user_dirs"));
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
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
            room: "midparty-switch".to_string(),
            username: "HostUser".to_string(),
            password: None,
            enable_upnp: false,
        })
        .unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::RoomMembersUpdated(m) if m.iter().any(|u| u.is_host))
        })
        .is_some()
    );

    // Connect a real ClientNode so server.clients().len() > 0.
    let host_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut peer = ClientNode::bind("127.0.0.1:0", host_addr, 11).expect("peer bind");
    peer.begin_join("BobPeer");
    let join_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < join_deadline && !peer.is_connected() {
        let _ = peer.poll_and_process();
        thread::sleep(Duration::from_millis(5));
    }
    assert!(peer.is_connected(), "BobPeer must join HostParty");
    peer.send_peer_status(true, true, 3_000, 1_000, "BobPeer", "episode_01.mp4")
        .unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::RoomMembersUpdated(m) if m.iter().any(|u| u.username == "BobPeer"))
        })
        .is_some()
    );

    while audio_rx.try_recv().is_ok() {}

    // Host opens a new file mid-party while BobPeer is connected (force_play == false).
    cmd_tx.send(PlayerCommand::OpenFile(ep2)).unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(5), |ev| {
            matches!(ev, UiEvent::VideoMetadataDiscovered(_))
        })
        .is_some()
    );

    // Poll BobPeer to receive the Host's broadcast RoomState.
    let state_deadline = Instant::now() + Duration::from_secs(2);
    let mut received_paused_zero = false;
    while Instant::now() < state_deadline {
        let _ = peer.poll_and_process();
        if let Some(rs) = peer.latest_room_state() {
            if rs.is_paused && rs.tau_ref_media_ms == 0 {
                received_paused_zero = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }

    assert_eq!(
        clock.state(),
        PlaybackState::Paused,
        "Host opening new file mid-party with connected peers must start Paused"
    );
    assert!(
        clock.current_pts(Instant::now()) < 50.0,
        "Host must start at 0ms when opening new file mid-party"
    );
    assert!(
        received_paused_zero,
        "Host must broadcast RoomState(pts=0, paused=true) to connected peers"
    );
    let snap = exchange.poll_latest_snapshot();
    assert_eq!(
        snap.playback_state & 0xFF,
        PLAYBACK_STATE_PAUSED,
        "published snapshot must report PAUSED"
    );

    let mut saw_resume = false;
    while let Ok(cmd) = audio_rx.try_recv() {
        if matches!(cmd, AudioWorkerCommand::Resume) {
            saw_resume = true;
        }
    }
    assert!(
        !saw_resume,
        "Host must NOT send AudioWorkerCommand::Resume when opening new file mid-party"
    );

    running.store(false, Ordering::SeqCst);
    drop(cmd_tx);
    let _ = worker.join();
}

#[test]
fn test_host_auto_pause_on_peer_buffering_and_barrier_auto_resume() {
    let tmp = TempDirGuard::new("syncverse_v08_buffering_autopause");
    let media = tmp.0.join("sync_movie.mp4");
    if !generate_test_mp4(&media, 8) {
        return;
    }

    let dirs = UserDirs::under(tmp.0.join("user_dirs"));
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

    // Open media first (starts playing), then HostParty.
    cmd_tx.send(PlayerCommand::OpenFile(media)).unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(5), |ev| {
            matches!(ev, UiEvent::VideoMetadataDiscovered(_))
        })
        .is_some()
    );
    let play_deadline = Instant::now() + Duration::from_secs(3);
    while !clock.is_playing() && Instant::now() < play_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(clock.is_playing(), "Host should be playing before peer joins");

    cmd_tx
        .send(PlayerCommand::HostParty {
            port,
            room: "buffer-room".to_string(),
            username: "HostUser".to_string(),
            password: None,
            enable_upnp: false,
        })
        .unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::RoomMembersUpdated(m) if m.iter().any(|u| u.is_host))
        })
        .is_some()
    );

    // Connect AlicePeer and advertise ready status.
    let host_addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut alice = ClientNode::bind("127.0.0.1:0", host_addr, 17).expect("alice bind");
    alice.begin_join("AlicePeer");
    let join_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < join_deadline && !alice.is_connected() {
        let _ = alice.poll_and_process();
        thread::sleep(Duration::from_millis(5));
    }
    assert!(alice.is_connected(), "AlicePeer must connect");
    alice
        .send_peer_status(true, true, 8_000, 1_000, "AlicePeer", "sync_movie.mp4")
        .unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(ev, UiEvent::RoomMembersUpdated(m) if m.iter().any(|u| u.username == "AlicePeer"))
        })
        .is_some()
    );

    // 1. Alice starts buffering -> Host auto-pauses and emits OSD/system announcement.
    alice.send_buffering_telemetry(true, 220).unwrap();
    let pause_notice = wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
        matches!(
            ev,
            UiEvent::HudNotification { text, .. }
                if text.contains("Paused — waiting for AlicePeer to buffer")
        )
    });
    assert!(
        pause_notice.is_some(),
        "Host must emit auto-pause notification naming AlicePeer"
    );
    assert!(
        !clock.is_playing(),
        "Host clock must auto-pause when AlicePeer reports buffering"
    );

    // Verify Host broadcast paused RoomState to Alice.
    let paused_deadline = Instant::now() + Duration::from_secs(2);
    let mut alice_saw_pause = false;
    while Instant::now() < paused_deadline {
        let _ = alice.poll_and_process();
        if alice.latest_room_state().is_some_and(|rs| rs.is_paused) {
            alice_saw_pause = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        alice_saw_pause,
        "Host must broadcast paused RoomState on peer buffering"
    );

    // 2. Alice finishes buffering -> Host initiates two-phase barrier auto-resume!
    alice.send_buffering_telemetry(false, 0).unwrap();
    let resume_deadline = Instant::now() + Duration::from_secs(3);
    let mut host_resumed = false;
    while Instant::now() < resume_deadline {
        let _ = alice.poll_and_process();
        let _ = alice.check_scheduled_unpause();
        if clock.is_playing() {
            host_resumed = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        host_resumed,
        "Host must automatically barrier-unpause once all peers clear buffering"
    );

    // 3. Manual seek while auto-paused clears auto_paused_for_buffering (no unwanted auto-resume).
    alice.send_buffering_telemetry(true, 180).unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(
                ev,
                UiEvent::HudNotification { text, .. } if text.contains("waiting for AlicePeer")
            )
        })
        .is_some()
    );
    assert!(!clock.is_playing());
    cmd_tx.send(PlayerCommand::Seek(1_000)).unwrap();
    thread::sleep(Duration::from_millis(120));
    alice.send_buffering_telemetry(false, 0).unwrap();
    let stay_paused_deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < stay_paused_deadline {
        let _ = alice.poll_and_process();
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !clock.is_playing(),
        "manual Seek during buffering auto-pause must clear auto_paused_for_buffering"
    );

    running.store(false, Ordering::SeqCst);
    drop(cmd_tx);
    let _ = worker.join();
}

#[test]
fn test_shorter_cut_eof_seek_clamp_prevents_infinite_seek_loop() {
    // 1. Pure clamping boundary checks
    assert_eq!(clamp_remote_seek_target(12_000, 5_000), 4_999);
    assert_eq!(clamp_remote_seek_target(5_000, 5_000), 4_999);
    assert_eq!(clamp_remote_seek_target(4_999, 5_000), 4_999);
    assert_eq!(clamp_remote_seek_target(2_500, 5_000), 2_500);
    assert_eq!(clamp_remote_seek_target(12_000, 0), 12_000);
    assert_eq!(clamp_remote_seek_target(100, 1), 0);

    // 2. End-to-end runtime test: Client holds a shorter 2s cut while Host broadcasts 10s!
    let tmp = TempDirGuard::new("syncverse_v08_shorter_cut");
    let short_cut = tmp.0.join("short_cut.mp4");
    if !generate_test_mp4(&short_cut, 2) {
        return;
    }

    let mut host = HostServer::bind("127.0.0.1:0").expect("host bind");
    let host_addr = host.local_addr().expect("host addr");
    host.set_media_state(10_000, 1.0, false);

    let host_running = Arc::new(AtomicBool::new(true));
    let host_thread = thread::spawn({
        let host_running = Arc::clone(&host_running);
        move || {
            let mut last_bcast = Instant::now();
            while host_running.load(Ordering::Relaxed) {
                while let Ok(Some(_)) = host.poll_and_process() {}
                let _ = host.flush_welcome_to_new_peers();
                if last_bcast.elapsed() >= Duration::from_millis(25) {
                    last_bcast = Instant::now();
                    host.set_media_state(10_000, 1.0, false);
                    let _ = host.broadcast_room_state();
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
    });

    let dirs = UserDirs::under(tmp.0.join("user_dirs"));
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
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

    cmd_tx
        .send(PlayerCommand::ConnectParty {
            addr: host_addr.to_string(),
            room: "short-cut-room".to_string(),
            username: "ShortCutPeer".to_string(),
            password: None,
        })
        .unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(3), |ev| {
            matches!(
                ev,
                UiEvent::PartyConnectionState {
                    state: PartyConnectionState::Connected
                }
            )
        })
        .is_some()
    );
    thread::sleep(Duration::from_millis(160));

    cmd_tx.send(PlayerCommand::OpenFile(short_cut)).unwrap();
    assert!(
        wait_for_event(&ev_rx, Duration::from_secs(5), |ev| {
            matches!(ev, UiEvent::VideoMetadataDiscovered(_))
        })
        .is_some()
    );

    // Drain initial open commands, then observe 350ms of continued RoomState(10_000, playing).
    thread::sleep(Duration::from_millis(80));
    while audio_rx.try_recv().is_ok() {}

    thread::sleep(Duration::from_millis(350));

    let mut post_clamp_resets = 0usize;
    while let Ok(cmd) = audio_rx.try_recv() {
        if matches!(cmd, AudioWorkerCommand::Reset) {
            post_clamp_resets += 1;
        }
    }
    assert!(
        post_clamp_resets <= 1,
        "shorter-cut client entered repeated EOF seek loop ({post_clamp_resets} resets)"
    );
    assert!(
        !clock.is_playing(),
        "shorter-cut client past its own EOF must remain cleanly paused"
    );
    assert!(
        clock.current_pts(Instant::now()) <= 2_500.0,
        "shorter-cut clock must remain clamped within local file duration"
    );

    running.store(false, Ordering::SeqCst);
    host_running.store(false, Ordering::SeqCst);
    drop(cmd_tx);
    let _ = worker.join();
    let _ = host_thread.join();
}

#[test]
fn test_stop_clears_local_ready_media_hash_loop_and_broadcasts_peer_status() {
    let tmp = TempDirGuard::new("syncverse_v08_stop_hygiene");
    let clip = tmp.0.join("clip.mp4");
    if !generate_test_mp4(&clip, 3) {
        return;
    }

    let mut host = HostServer::bind("127.0.0.1:0").expect("host bind");
    let host_addr = host.local_addr().expect("host addr");
    host.set_media_state(0, 1.0, true);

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

    cmd_tx
        .send(PlayerCommand::ConnectParty {
            addr: host_addr.to_string(),
            room: "stop-room".to_string(),
            username: "StopPeer".to_string(),
            password: None,
        })
        .unwrap();

    // Drive host until client connects.
    let conn_deadline = Instant::now() + Duration::from_secs(3);
    let mut connected = false;
    while Instant::now() < conn_deadline {
        while let Ok(Some(_)) = host.poll_and_process() {}
        let _ = host.flush_welcome_to_new_peers();
        if let Ok(UiEvent::PartyConnectionState {
            state: PartyConnectionState::Connected,
        }) = ev_rx.try_recv()
        {
            connected = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(connected, "client must connect to HostServer");

    // Open file + enable loop -> verify ready, loop flag, and non-zero hash on Host.
    cmd_tx.send(PlayerCommand::OpenFile(clip.clone())).unwrap();
    cmd_tx.send(PlayerCommand::SetLoop(true)).unwrap();

    let ready_deadline = Instant::now() + Duration::from_secs(5);
    let mut host_saw_media = false;
    while Instant::now() < ready_deadline {
        while let Ok(Some(_)) = host.poll_and_process() {}
        let snap = exchange.poll_latest_snapshot();
        let peer_ready = host.clients().values().any(|c| {
            c.has_media && c.is_user_ready && c.media_hash != [0u8; 32]
        });
        if peer_ready
            && (snap.playback_state & SNAPSHOT_FLAG_LOCAL_READY) != 0
            && (snap.playback_state & SNAPSHOT_FLAG_LOOP_ENABLED) != 0
        {
            host_saw_media = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        host_saw_media,
        "Host should see has_media=true, is_ready=true, non-zero hash, and loop enabled before Stop"
    );

    // Send Stop -> must clear local_ready, loop state, media hash, and notify Host immediately!
    cmd_tx.send(PlayerCommand::Stop).unwrap();

    let stop_deadline = Instant::now() + Duration::from_secs(3);
    let mut host_saw_stopped = false;
    while Instant::now() < stop_deadline {
        while let Ok(Some(_)) = host.poll_and_process() {}
        let snap = exchange.poll_latest_snapshot();
        let peer_stopped = host.clients().values().any(|c| {
            !c.has_media && !c.is_user_ready && c.media_hash == [0u8; 32]
        });
        if peer_stopped
            && (snap.playback_state & SNAPSHOT_FLAG_LOCAL_READY) == 0
            && (snap.playback_state & SNAPSHOT_FLAG_LOOP_ENABLED) == 0
            && (snap.playback_state & 0xFF) == PLAYBACK_STATE_PAUSED
        {
            host_saw_stopped = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        host_saw_stopped,
        "Stop must reset local_ready=false, loop=false, media_hash=[0;32], and broadcast PeerStatus(has_media=false, is_ready=false)"
    );

    // Also verify OpenFile clears an active loop flag cleanly.
    cmd_tx.send(PlayerCommand::SetLoop(true)).unwrap();
    let loop_on_deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < loop_on_deadline {
        if (exchange.poll_latest_snapshot().playback_state & SNAPSHOT_FLAG_LOOP_ENABLED) != 0 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_ne!(
        exchange.poll_latest_snapshot().playback_state & SNAPSHOT_FLAG_LOOP_ENABLED,
        0
    );

    cmd_tx.send(PlayerCommand::OpenFile(clip)).unwrap();
    let clear_deadline = Instant::now() + Duration::from_secs(3);
    let mut loop_cleared_on_open = false;
    while Instant::now() < clear_deadline {
        while let Ok(Some(_)) = host.poll_and_process() {}
        let snap = exchange.poll_latest_snapshot();
        if (snap.playback_state & SNAPSHOT_FLAG_LOCAL_READY) != 0
            && (snap.playback_state & SNAPSHOT_FLAG_LOOP_ENABLED) == 0
        {
            loop_cleared_on_open = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        loop_cleared_on_open,
        "OpenFile must clear active loop state cleanly"
    );

    running.store(false, Ordering::SeqCst);
    drop(cmd_tx);
    let _ = worker.join();
}

#[test]
fn test_host_lost_migration_promotion_and_solo_fallback() {
    let timeline = MigrationTimelineSnapshot {
        ref_media_pts_ms: 42_500,
        target_speed: 1.25,
        is_paused: false,
        last_room_sequence: 77,
    };

    // Case 1: Local peer (client_id=2) wins election with surviving peer Bob (client_id=5).
    let mut peers_win = HashMap::new();
    peers_win.insert(
        0,
        PeerStatusPayload::with_hash(0, true, true, 60_000, 1000, "OldHost", "m.mkv", [1; 32]),
    );
    peers_win.insert(
        5,
        PeerStatusPayload::with_hash(5, true, true, 60_000, 1000, "Bob", "m.mkv", [1; 32]),
    );
    match evaluate_host_lost_migration(
        2,
        "Alice",
        Some("127.0.0.1:5002".parse().unwrap()),
        true,
        &peers_win,
        Some(99),
        timeline,
    ) {
        HostLostDecision::PromoteToHost { plan, timeline: tl } => {
            assert!(plan.is_local_elected(2));
            assert_eq!(tl, timeline);
            let mut promoted = HostServer::bind("127.0.0.1:0").expect("bind promoted host");
            promoted.seed_from_migration(&tl);
            assert_eq!(promoted.ref_media_pts_ms(), 42_500);
            assert!(!promoted.is_paused());
        }
        other => panic!("expected PromoteToHost, got {other:?}"),
    }

    // Case 2: Another peer (Alice, client_id=2) wins election over local peer (client_id=5).
    let mut peers_other = HashMap::new();
    peers_other.insert(
        0,
        PeerStatusPayload::with_hash(0, true, true, 60_000, 1000, "OldHost", "m.mkv", [1; 32]),
    );
    peers_other.insert(
        2,
        PeerStatusPayload::with_hash(2, true, true, 60_000, 1000, "Alice", "m.mkv", [1; 32]),
    );
    match evaluate_host_lost_migration(5, "Bob", None, true, &peers_other, Some(99), timeline) {
        HostLostDecision::FallbackToSolo { reason_message } => {
            assert!(
                reason_message.contains("Alice"),
                "fallback reason should name elected successor Alice: {reason_message}"
            );
        }
        other => panic!("expected FallbackToSolo, got {other:?}"),
    }

    // Case 3: No other surviving peers remain (only outgoing host client_id=0) -> solo fallback.
    let mut peers_alone = HashMap::new();
    peers_alone.insert(
        0,
        PeerStatusPayload::with_hash(0, true, true, 60_000, 1000, "OldHost", "m.mkv", [1; 32]),
    );
    match evaluate_host_lost_migration(2, "Alice", None, true, &peers_alone, Some(99), timeline) {
        HostLostDecision::FallbackToSolo { reason_message } => {
            assert!(
                reason_message.contains("no other peers"),
                "solo fallback message should explain no peers remain: {reason_message}"
            );
        }
        other => panic!("expected FallbackToSolo when no other peers exist, got {other:?}"),
    }
}
