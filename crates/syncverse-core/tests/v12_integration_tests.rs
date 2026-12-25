//! Deterministic Wave 2 integration tests for Syncverse v1.2.0 cross-crate wiring.
//!
//! Covers:
//! 1. `syncverse relay --help` CLI subcommand invocation via `env!("CARGO_BIN_EXE_syncverse")`.
//! 2. `?relay=` invite round-trip and command ordering in `HostPartyDialog` / `ConnectPartyDialog`.
//! 3. Network stream URL detection + `stream_cancel_flag` abort on `PlayerCommand::Stop`.
//! 4. `UiEvent::HostLockChanged` & `UiEvent::SharedPlaylistUpdated` propagation into `SidebarState`.
//! 5. Non-blocking off-thread DNS resolution for `.invalid` hosts without stalling playback.
//! 6. End-to-end Host -> Client shared playlist queue (`0x0F`) and DJ lock (`HostLockChanged`) sync.
//! 7. End-to-end encrypted `SVREL1` UDP relay fallback between `HostServer`, `ClientNode`, and `RelayServer`.

#![deny(warnings)]

use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_core::playback_runtime::{
    derive_stream_title, run_playback_worker_with_dirs, AudioWorkerCommand, VIDEO_RING_CAPACITY,
};
use syncverse_demux::{is_network_stream_url, validate_stream_url};
use syncverse_sync::{
    room_token_from_room, ClientNode, HostServer, MediaFingerprint, NatMux, PlaylistStatePayload,
    RelayConfig, RelayServer, RoomCryptoSession, RoomInvite, SharedPlaylistItem,
};
use syncverse_ui::event::{PartyConnectionState, PartyFailReason};
use syncverse_ui::gui::{ConnectPartyDialog, HostPartyDialog, SidebarState};
use syncverse_ui::{
    PlayerCommand, SyncverseApp, TripleBufferSnapshotExchange, UiEvent, SNAPSHOT_FLAG_MUTED,
};

struct TestWorker {
    cmd_tx: Sender<PlayerCommand>,
    event_rx: Receiver<UiEvent>,
    exchange: Arc<TripleBufferSnapshotExchange>,
    running: Arc<AtomicBool>,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl TestWorker {
    fn spawn() -> Self {
        let (cmd_tx, cmd_rx) = channel();
        let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
        let (event_tx, event_rx) = channel();
        let exchange = Arc::new(TripleBufferSnapshotExchange::new());
        let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
        let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
        let running = Arc::new(AtomicBool::new(true));

        let ex_w = Arc::clone(&exchange);
        let run_w = Arc::clone(&running);
        let join_handle = thread::Builder::new()
            .name("test-v12-worker".to_string())
            .spawn(move || {
                run_playback_worker_with_dirs(
                    cmd_rx, audio_tx, event_tx, ex_w, video_ring, clock, run_w, None,
                );
            })
            .expect("spawn playback worker");

        Self {
            cmd_tx,
            event_rx,
            exchange,
            running,
            join_handle: Some(join_handle),
        }
    }

    fn send(&self, cmd: PlayerCommand) {
        self.cmd_tx.send(cmd).expect("send command to worker");
    }

    fn wait_for_event<T>(
        &self,
        timeout: Duration,
        mut matcher: impl FnMut(&UiEvent) -> Option<T>,
    ) -> Option<T> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match self
                .event_rx
                .recv_timeout(remaining.min(Duration::from_millis(25)))
            {
                Ok(ev) => {
                    if let Some(found) = matcher(&ev) {
                        return Some(found);
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
            }
        }
        None
    }
}

impl Drop for TestWorker {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        let _ = self.cmd_tx.send(PlayerCommand::Stop);
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
    }
}

fn free_udp_port() -> u16 {
    UdpSocket::bind("127.0.0.1:0")
        .expect("ephemeral UDP bind")
        .local_addr()
        .expect("local addr")
        .port()
}

#[test]
fn test_syncverse_relay_cli_help_and_invalid_flag() {
    let bin = env!("CARGO_BIN_EXE_syncverse");

    let out = Command::new(bin)
        .args(["relay", "--help"])
        .output()
        .expect("execute syncverse relay --help");
    assert!(
        out.status.success(),
        "syncverse relay --help must exit 0, got {:?}, stderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--bind"), "help must document --bind");
    assert!(
        stdout.contains("--max-rooms"),
        "help must document --max-rooms"
    );
    assert!(
        stdout.contains("--max-peers"),
        "help must document --max-peers"
    );
    assert!(stdout.contains("SVREL1"), "help must reference SVREL1");

    let main_help = Command::new(bin)
        .arg("--help")
        .output()
        .expect("execute syncverse --help");
    assert!(main_help.status.success());
    assert!(
        String::from_utf8_lossy(&main_help.stdout).contains("relay"),
        "top-level --help must document relay subcommand"
    );

    let bad = Command::new(bin)
        .args(["relay", "--bogus-flag"])
        .output()
        .expect("execute syncverse relay --bogus-flag");
    assert!(
        !bad.status.success(),
        "unknown relay flag must exit non-zero"
    );
}

#[test]
fn test_relay_invite_roundtrip_and_dialog_command_ordering() {
    let mut host = HostPartyDialog::default();
    host.local_ip = "203.0.113.42".to_string();
    host.port = 18242;
    host.room_name = "cinema-night".to_string();
    host.username = "Alice".to_string();
    host.password = "secret".to_string();
    host.relay_addr = "  relay.example.com:18243  ".to_string();

    let invite = host.build_invite();
    assert_eq!(invite.relay.as_deref(), Some("relay.example.com:18243"));

    let uri = host.invite_link();
    assert!(
        uri.contains("relay=relay.example.com:18243"),
        "invite URI must carry ?relay= parameter: {uri}"
    );
    let decoded = RoomInvite::decode(&uri).expect("invite URI must decode");
    assert_eq!(decoded.relay.as_deref(), Some("relay.example.com:18243"));

    // Host submit emits SetRelayAddr BEFORE HostParty
    let mut host_sidebar = SidebarState::default();
    let (host_tx, host_rx) = channel();
    host.submit_host(&mut host_sidebar, &host_tx);
    let h1 = host_rx.try_recv().expect("host first cmd");
    let h2 = host_rx.try_recv().expect("host second cmd");
    assert_eq!(
        h1,
        PlayerCommand::SetRelayAddr(Some("relay.example.com:18243".to_string()))
    );
    assert!(matches!(
        h2,
        PlayerCommand::HostParty {
            port: 18242,
            ref room,
            ..
        } if room == "cinema-night"
    ));

    // Client paste auto-fills relay_addr and emits SetRelayAddr -> ConnectParty -> PunchPeer
    let mut connect = ConnectPartyDialog::default();
    connect.use_hole_punch = true;
    connect
        .try_apply_invite(&uri)
        .expect("connect dialog must parse invite");
    assert_eq!(connect.host_addr, "203.0.113.42:18242");
    assert_eq!(connect.room_name, "cinema-night");
    assert_eq!(connect.password, "secret");
    assert_eq!(connect.relay_addr, "relay.example.com:18243");

    let mut client_sidebar = SidebarState::default();
    let (client_tx, client_rx) = channel();
    assert!(connect.submit_connect(&mut client_sidebar, &client_tx));
    let c1 = client_rx.try_recv().expect("client first cmd");
    let c2 = client_rx.try_recv().expect("client second cmd");
    let c3 = client_rx.try_recv().expect("client third cmd");
    assert_eq!(
        c1,
        PlayerCommand::SetRelayAddr(Some("relay.example.com:18243".to_string()))
    );
    assert!(matches!(c2, PlayerCommand::ConnectParty { .. }));
    assert!(matches!(c3, PlayerCommand::PunchPeer(_)));
}

#[test]
fn test_stream_url_detection_and_cancel_flag_abort_on_stop() {
    assert!(is_network_stream_url("https://cdn.example.com/live/stream.m3u8?token=1"));
    assert!(is_network_stream_url("rtsp://cam.local:554/stream"));
    assert!(is_network_stream_url("rtmp://ingest.local/app/key"));
    assert!(!is_network_stream_url("/tmp/movie.mkv"));
    assert!(validate_stream_url("http://127.0.0.1:8080/live.m3u8").is_ok());
    assert!(validate_stream_url("file:///etc/passwd").is_err());

    let title = derive_stream_title("https://cdn.example.com/streams/channel1.m3u8?sig=abc");
    assert_eq!(title, "channel1.m3u8");
    let fp1 = MediaFingerprint::from_stream_url("https://cdn.example.com/live.m3u8", 0);
    let fp2 = MediaFingerprint::from_stream_url("https://cdn.example.com/live.m3u8", 0);
    assert_eq!(fp1.hash, fp2.hash);
    assert_ne!(fp1.hash, [0u8; 32]);

    // Spin up a stalled local HTTP TCP server (accepts socket, never sends HTTP response headers)
    // so FFmpeg's `open_url` blocks until `stream_cancel_flag` trips `AVIOInterruptCB`.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stalled HTTP server");
    let addr = listener.local_addr().expect("listener local addr");
    let (accepted_tx, accepted_rx) = channel();
    let (release_tx, release_rx) = channel::<()>();
    let server_thread = thread::spawn(move || {
        if let Ok((_stream, _peer)) = listener.accept() {
            let _ = accepted_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        }
    });

    let worker = TestWorker::spawn();
    worker.send(PlayerCommand::OpenFile(PathBuf::from(format!(
        "http://{addr}/live/stalled.m3u8"
    ))));

    // Wait until FFmpeg has connected to our stalled server (proving open_url is actively blocked).
    accepted_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("FFmpeg must connect to stalled local HTTP server");

    // Send Stop -> worker must flip stream_cancel_flag and immediately resume handling commands.
    worker.send(PlayerCommand::Stop);
    worker.send(PlayerCommand::ToggleMute);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut muted_observed = false;
    while Instant::now() < deadline {
        let snap = worker.exchange.poll_latest_snapshot();
        if (snap.playback_state & SNAPSHOT_FLAG_MUTED) != 0 {
            muted_observed = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        muted_observed,
        "playback worker must abort stalled stream on Stop and process subsequent commands"
    );

    let _ = release_tx.send(());
    drop(worker);
    let _ = server_thread.join();
}

#[test]
fn test_host_lock_and_shared_playlist_events_propagate_to_sidebar_state() {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, _cmd_rx) = channel();
    let (event_tx, event_rx) = channel();

    let mut app = SyncverseApp::with_headless_subsystems(
        exchange, video_ring, clock, cmd_tx, event_rx,
    );
    app.playlist_manager_mut()
        .add_file(PathBuf::from("/media/Episode_01.mkv"));

    event_tx.send(UiEvent::HostLockChanged(true)).unwrap();
    event_tx
        .send(UiEvent::SharedPlaylistUpdated(vec![
            ("Episode_01.mkv".to_string(), 1_440_000, false),
            ("Episode_02_Missing.mkv".to_string(), 1_500_000, false),
        ]))
        .unwrap();

    app.pump_headless_frame();

    assert!(
        app.sidebar_state().host_locked,
        "UiEvent::HostLockChanged(true) must update sidebar_state.host_locked"
    );
    assert_eq!(app.sidebar_state().shared_queue_items.len(), 2);
    assert_eq!(
        app.sidebar_state().shared_queue_items[0],
        ("Episode_01.mkv".to_string(), 1_440_000, true),
        "locally present playlist item must resolve found_locally = true"
    );
    assert_eq!(
        app.sidebar_state().shared_queue_items[1],
        ("Episode_02_Missing.mkv".to_string(), 1_500_000, false),
        "missing item must remain found_locally = false for amber warning highlight"
    );

    event_tx.send(UiEvent::HostLockChanged(false)).unwrap();
    app.pump_headless_frame();
    assert!(!app.sidebar_state().host_locked);
}

#[test]
fn test_non_blocking_dns_failure_does_not_hang_playback_worker() {
    let worker = TestWorker::spawn();

    worker.send(PlayerCommand::ConnectParty {
        addr: "nonexistent-syncverse-test.invalid:18242".to_string(),
        room: "dns-test".to_string(),
        username: "Bob".to_string(),
        password: None,
    });
    // Immediately dispatch a playback command behind ConnectParty; the worker must remain
    // responsive without blocking on synchronous DNS resolution.
    worker.send(PlayerCommand::ToggleMute);

    let responsive_deadline = Instant::now() + Duration::from_secs(3);
    let mut muted_observed = false;
    while Instant::now() < responsive_deadline {
        if (worker.exchange.poll_latest_snapshot().playback_state & SNAPSHOT_FLAG_MUTED) != 0 {
            muted_observed = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        muted_observed,
        "playback worker must process ToggleMute immediately while DNS resolves off-thread"
    );

    let failed = worker.wait_for_event(Duration::from_secs(10), |ev| match ev {
        UiEvent::PartyConnectionState {
            state: PartyConnectionState::Failed { reason },
        } => Some(reason.clone()),
        _ => None,
    });
    assert_eq!(
        failed,
        Some(PartyFailReason::InvalidAddress),
        "unresolvable .invalid host must asynchronously report PartyFailReason::InvalidAddress"
    );
}

#[test]
fn test_shared_playlist_and_dj_lock_end_to_end_host_to_client() {
    let port = free_udp_port();
    let host = TestWorker::spawn();
    let client = TestWorker::spawn();

    host.send(PlayerCommand::HostParty {
        port,
        room: "queue-room".to_string(),
        username: "Alice".to_string(),
        password: None,
        enable_upnp: false,
    });
    // Wait until Host emits initial RoomMembersUpdated proving HostServer is bound.
    assert!(
        host.wait_for_event(Duration::from_secs(5), |ev| {
            matches!(ev, UiEvent::RoomMembersUpdated(_)).then_some(())
        })
        .is_some(),
        "host must bind and emit initial RoomMembersUpdated"
    );

    client.send(PlayerCommand::ConnectParty {
        addr: format!("127.0.0.1:{port}"),
        room: "queue-room".to_string(),
        username: "Bob".to_string(),
        password: None,
    });
    assert!(
        client
            .wait_for_event(Duration::from_secs(5), |ev| {
                matches!(
                    ev,
                    UiEvent::PartyConnectionState {
                        state: PartyConnectionState::Connected
                    }
                )
                .then_some(())
            })
            .is_some(),
        "client must complete watch-party handshake"
    );

    // Seed Bob's local playlist with ep01.mkv so ep01 matches locally and ep02 highlights missing.
    client.send(PlayerCommand::SyncSharedPlaylist {
        items: vec![("ep01.mkv".to_string(), 1_440_000, [7u8; 32])],
        active_index: 0,
    });

    // Host broadcasts shared playlist (0x0F).
    host.send(PlayerCommand::SyncSharedPlaylist {
        items: vec![
            ("ep01.mkv".to_string(), 1_440_000, [7u8; 32]),
            ("ep02.mkv".to_string(), 1_500_000, [9u8; 32]),
        ],
        active_index: 0,
    });

    let client_queue = client
        .wait_for_event(Duration::from_secs(5), |ev| match ev {
            UiEvent::SharedPlaylistUpdated(items) if items.len() == 2 => Some(items.clone()),
            _ => None,
        })
        .expect("client must receive SharedPlaylistUpdated from Host 0x0F broadcast");

    assert_eq!(client_queue[0], ("ep01.mkv".to_string(), 1_440_000, true));
    assert_eq!(client_queue[1], ("ep02.mkv".to_string(), 1_500_000, false));

    // Host enables DJ lock -> both Host and Client emit HostLockChanged(true).
    host.send(PlayerCommand::ExecuteSlashCommand("/dj on".to_string()));
    assert_eq!(
        host.wait_for_event(Duration::from_secs(5), |ev| match ev {
            UiEvent::HostLockChanged(v) if *v => Some(*v),
            _ => None,
        }),
        Some(true),
        "host must emit HostLockChanged(true) on /dj on"
    );
    assert_eq!(
        client.wait_for_event(Duration::from_secs(5), |ev| match ev {
            UiEvent::HostLockChanged(v) if *v => Some(*v),
            _ => None,
        }),
        Some(true),
        "client must emit HostLockChanged(true) when Host locks controls"
    );

    // Host disables DJ lock -> both Host and Client emit HostLockChanged(false).
    host.send(PlayerCommand::ExecuteSlashCommand("/dj off".to_string()));
    assert_eq!(
        client.wait_for_event(Duration::from_secs(5), |ev| match ev {
            UiEvent::HostLockChanged(v) if !*v => Some(*v),
            _ => None,
        }),
        Some(false),
        "client must emit HostLockChanged(false) when Host unlocks controls"
    );
}

#[test]
fn test_encrypted_svrel1_relay_fallback_host_client_roundtrip() {
    let mut relay =
        RelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let relay_addr = relay.local_addr().unwrap();

    let room = "symmetric-nat-party";
    let token = room_token_from_room(room);
    let crypto = Arc::new(RoomCryptoSession::from_password(room, "top-secret-pw").unwrap());

    let mut host = HostServer::bind("127.0.0.1:0").unwrap();
    host.set_crypto(Some(Arc::clone(&crypto)));
    let host_mux = NatMux::from_socket(host.socket()).unwrap();
    host.set_datagram_interceptor(Some(Box::new(host_mux.interceptor())));
    host_mux.set_relay(Some((relay_addr, token)));
    host.set_relay(Some((relay_addr, token)));
    host_mux.send_relay_register().unwrap();

    // Point client at an unreachable direct port so ALL packets MUST traverse the SVREL1 relay.
    let unreachable_direct: SocketAddr = format!("127.0.0.1:{}", free_udp_port()).parse().unwrap();
    let mut client = ClientNode::bind_for_target(unreachable_direct, 42).unwrap();
    client.set_crypto(Some(Arc::clone(&crypto)));
    let client_mux = NatMux::from_socket(client.socket()).unwrap();
    client.set_datagram_interceptor(Some(Box::new(client_mux.interceptor())));
    client_mux.set_relay(Some((relay_addr, token)));
    client.set_relay(Some((relay_addr, token)));
    client.set_relay_active(true);
    client_mux.send_relay_register().unwrap();

    // Wait for both peers to register on the relay.
    let reg_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < reg_deadline && relay.peer_count(&token) < 2 {
        relay.poll_once().unwrap();
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(relay.peer_count(&token), 2);

    // Client joins and Host broadcasts a shared playlist (0x0F) entirely over E2EE SVREL1 relay.
    client.begin_join("Bob");
    let playlist = PlaylistStatePayload {
        version: 1,
        active_index: 0,
        items: vec![SharedPlaylistItem {
            title: "relayed_movie.mkv".to_string(),
            duration_ms: 5_400_000,
            media_hash: [0xAB; 32],
        }],
    };
    host.set_shared_playlist(Some(playlist.clone()));

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut requested_snapshot = false;
    let mut received_playlist = None;
    while Instant::now() < deadline {
        relay.poll_once().unwrap();
        while host.poll_and_process().unwrap().is_some() {}
        relay.poll_once().unwrap();
        while client.poll_and_process().unwrap().is_some() {}
        client.tick();
        if client.is_connected() && !requested_snapshot {
            requested_snapshot = true;
            client.request_sync_snapshot().unwrap();
        }
        if let Some(pl) = client.poll_playlist_states().into_iter().last() {
            received_playlist = Some(pl);
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }

    assert!(
        client.is_connected(),
        "client must complete encrypted handshake through SVREL1 relay fallback"
    );
    assert_eq!(
        received_playlist,
        Some(playlist),
        "client must receive late-joiner PlaylistState (0x0F) over encrypted SVREL1 relay"
    );
    assert!(
        relay.stats().forwarded_packets > 0,
        "relay must have forwarded opaque E2EE datagrams"
    );
}
