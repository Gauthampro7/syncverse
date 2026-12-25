//! Deterministic integration tests for the decoupled `syncverse-sync-worker` thread.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState};
use syncverse_core::sync_worker::{SyncWorkerCommand, SyncWorkerEvent, SyncWorkerHandle};

const EVENT_WAIT_DEADLINE: Duration = Duration::from_secs(5);

fn wait_for_event<F>(
    worker: &SyncWorkerHandle,
    timeout: Duration,
    mut predicate: F,
) -> Option<SyncWorkerEvent>
where
    F: FnMut(&SyncWorkerEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match worker.recv_event_timeout(remaining.min(Duration::from_millis(50))) {
            Ok(ev) => {
                if predicate(&ev) {
                    return Some(ev);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
    None
}

fn spawn_host_and_client() -> (SyncWorkerHandle, SyncWorkerHandle, SocketAddr) {
    let host_clock = Arc::new(MasterClock::new(1_000.0, 1.0, PlaybackState::Paused));
    let client_clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));

    let host = SyncWorkerHandle::spawn(host_clock).expect("spawn host worker");
    let client = SyncWorkerHandle::spawn(client_clock).expect("spawn client worker");

    host.send(SyncWorkerCommand::Host {
        bind_addr: "127.0.0.1:0".to_string(),
        room: "v12-test-room".to_string(),
        username: "HostAlice".to_string(),
        crypto: None,
        enable_upnp: false,
        media_pts_ms: 1_000,
        target_speed: 1.0,
        paused: true,
    })
    .expect("send Host command");

    let host_addr = match wait_for_event(&host, EVENT_WAIT_DEADLINE, |ev| {
        matches!(ev, SyncWorkerEvent::Connected { is_host: true, .. })
    }) {
        Some(SyncWorkerEvent::Connected { local_addr, .. }) => local_addr,
        other => panic!("expected host Connected event, got {other:?}"),
    };

    (host, client, host_addr)
}

#[test]
fn test_sync_worker_idle_spawn_and_clean_shutdown() {
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let mut worker = SyncWorkerHandle::spawn(clock).expect("spawn idle worker");
    assert!(!worker.is_active(), "idle solo worker must report inactive");

    // Disconnect while already solo must be a safe no-op.
    worker
        .send(SyncWorkerCommand::Disconnect)
        .expect("send idle Disconnect");

    let started = Instant::now();
    worker.shutdown();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "idle worker shutdown must return promptly without hanging"
    );
}

#[test]
fn test_sync_worker_nonblocking_resolve_and_connect_loopback() {
    let (mut host, mut client, host_addr) = spawn_host_and_client();

    let target = format!("localhost:{}", host_addr.port());
    client
        .send(SyncWorkerCommand::ResolveAndConnect {
            addr: target.clone(),
            room: "v12-test-room".to_string(),
            username: "ClientBob".to_string(),
            host_username: "HostAlice".to_string(),
            client_id: 42,
            crypto: None,
        })
        .expect("send ResolveAndConnect");

    let mut saw_dns = false;
    let mut saw_connected = false;
    let mut saw_room_state = false;
    let deadline = Instant::now() + EVENT_WAIT_DEADLINE;
    while Instant::now() < deadline && !(saw_dns && saw_connected && saw_room_state) {
        if let Ok(ev) = client.recv_event_timeout(Duration::from_millis(50)) {
            match ev {
                SyncWorkerEvent::DnsResolved { input, addr } => {
                    assert_eq!(input, target);
                    assert_eq!(addr.port(), host_addr.port());
                    saw_dns = true;
                }
                SyncWorkerEvent::Connected { is_host: false, .. } => {
                    saw_connected = true;
                }
                SyncWorkerEvent::RoomStateReceived {
                    ref_media_pts_ms,
                    is_paused,
                    ..
                } => {
                    assert_eq!(ref_media_pts_ms, 1_000);
                    assert!(is_paused);
                    saw_room_state = true;
                }
                _ => {}
            }
        }
    }

    assert!(saw_dns, "expected DnsResolved event");
    assert!(saw_connected, "expected client Connected event");
    assert!(saw_room_state, "expected initial RoomStateReceived event");
    assert!(client.is_active());

    client
        .send(SyncWorkerCommand::Disconnect)
        .expect("send Disconnect");
    let disconnected = wait_for_event(&client, EVENT_WAIT_DEADLINE, |ev| {
        matches!(ev, SyncWorkerEvent::Disconnected { .. })
    });
    assert!(disconnected.is_some(), "expected Disconnected event");
    assert!(!client.is_active(), "worker must return to idle after disconnect");

    client.shutdown();
    host.shutdown();
}

#[test]
fn test_sync_worker_ntp_chat_and_barrier_round_trip() {
    let (mut host, mut client, host_addr) = spawn_host_and_client();

    client
        .send(SyncWorkerCommand::Connect {
            server_addr: host_addr,
            room: "v12-test-room".to_string(),
            username: "ClientBob".to_string(),
            host_username: "HostAlice".to_string(),
            client_id: 77,
            crypto: None,
        })
        .expect("send Connect");

    let connected = wait_for_event(&client, EVENT_WAIT_DEADLINE, |ev| {
        matches!(ev, SyncWorkerEvent::Connected { is_host: false, .. })
    });
    assert!(connected.is_some(), "client failed to connect to host");

    // 1. Verify NTP RTT convergence on the client worker.
    let ntp = wait_for_event(&client, EVENT_WAIT_DEADLINE, |ev| {
        matches!(
            ev,
            SyncWorkerEvent::NtpUpdated { accepted_count, .. } if *accepted_count >= 1
        )
    });
    match ntp {
        Some(SyncWorkerEvent::NtpUpdated {
            rtt_ms,
            accepted_count,
            ..
        }) => {
            assert!(accepted_count >= 1);
            assert!(rtt_ms < 500, "loopback RTT should be well under 500ms, got {rtt_ms}ms");
        }
        other => panic!("expected NtpUpdated event on client, got {other:?}"),
    }

    // 2. Verify bidirectional chat round-trip.
    let client_msg = b"hello from client worker".to_vec();
    client
        .send(SyncWorkerCommand::SendChat {
            payload: client_msg.clone(),
            media_pts_ms: 1_234,
        })
        .expect("send client chat");

    let host_chat = wait_for_event(&host, EVENT_WAIT_DEADLINE, |ev| {
        matches!(ev, SyncWorkerEvent::ChatReceived { payload, .. } if payload == &client_msg)
    });
    assert!(host_chat.is_some(), "host did not receive client chat");

    let host_msg = b"hello from host worker".to_vec();
    host.send(SyncWorkerCommand::SendChat {
        payload: host_msg.clone(),
        media_pts_ms: 1_500,
    })
    .expect("send host chat");

    let client_chat = wait_for_event(&client, EVENT_WAIT_DEADLINE, |ev| {
        matches!(ev, SyncWorkerEvent::ChatReceived { payload, .. } if payload == &host_msg)
    });
    assert!(client_chat.is_some(), "client did not receive host chat");

    // 3. Verify two-phase barrier commit across both decoupled workers.
    host.send(SyncWorkerCommand::InitiateBarrier {
        preroll_budget_ms: 120,
    })
    .expect("send InitiateBarrier");

    let host_barrier = wait_for_event(&host, EVENT_WAIT_DEADLINE, |ev| {
        matches!(ev, SyncWorkerEvent::BarrierCommitReady { is_host: true, .. })
    });
    assert!(host_barrier.is_some(), "host did not emit BarrierCommitReady");

    let client_barrier = wait_for_event(&client, EVENT_WAIT_DEADLINE, |ev| {
        matches!(ev, SyncWorkerEvent::BarrierCommitReady { is_host: false, .. })
    });
    assert!(client_barrier.is_some(), "client did not emit BarrierCommitReady");

    client.shutdown();
    host.shutdown();
}

#[test]
fn test_sync_worker_invalid_dns_emits_connect_failed() {
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let mut worker = SyncWorkerHandle::spawn(clock).expect("spawn worker");

    worker
        .send(SyncWorkerCommand::ResolveAndConnect {
            addr: "nonexistent.syncverse.invalid:18243".to_string(),
            room: "bad-dns".to_string(),
            username: "Tester".to_string(),
            host_username: "Host".to_string(),
            client_id: 99,
            crypto: None,
        })
        .expect("send invalid ResolveAndConnect");

    let failed = wait_for_event(&worker, EVENT_WAIT_DEADLINE, |ev| {
        matches!(ev, SyncWorkerEvent::ConnectFailed { .. })
    });
    assert!(failed.is_some(), "expected ConnectFailed for .invalid domain");
    assert!(!worker.is_active(), "worker should remain inactive after DNS failure");

    worker.shutdown();
}
