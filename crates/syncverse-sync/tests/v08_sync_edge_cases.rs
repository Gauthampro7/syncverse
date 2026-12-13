//! Integration tests for v0.8.0 zero-overhead sync and network protocol edge cases:
//! 1. No-media client `BarrierPrepare` refusal & `ClientNode::host_media_info()`
//! 2. System suspend/resume & clock-jump recovery over UDP
//! 3. Out-of-order delayed UDP `RoomState` / `Seek` fencing & clean reconnect reset
//! 4. NAT port-change / reconnect ghost-peer eviction without premature `HostFull`

use std::net::UdpSocket;
use std::thread;
use std::time::{Duration, Instant};

use syncverse_sync::client::{
    ClientConnectionState, ConnectFailReason, ResilienceConfig,
};
use syncverse_sync::wire::{ByeReason, PacketPayload, PeerStatusPayload, WirePacket};
use syncverse_sync::{ClientNode, HostMediaInfo, HostServer, UdpSyncTransport};

const LO: &str = "127.0.0.1:0";

fn pump_until<F>(
    host: &mut HostServer,
    clients: &mut [&mut ClientNode],
    timeout: Duration,
    mut cond: F,
) -> bool
where
    F: FnMut(&mut HostServer, &mut [&mut ClientNode]) -> bool,
{
    let end = Instant::now() + timeout;
    loop {
        while let Ok(Some(_)) = host.poll_and_process() {}
        let _ = host.flush_welcome_to_new_peers();
        for c in clients.iter_mut() {
            while let Ok(Some(_)) = c.poll_and_process() {}
        }
        if cond(host, clients) {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn test_no_media_client_refuses_barrier_prepare_and_commit_until_media_loaded() {
    let mut host = HostServer::bind(LO).unwrap();
    let host_addr = host.local_addr().unwrap();

    let mut client = ClientNode::bind(LO, host_addr, 10).unwrap();
    assert!(!client.local_has_media());

    // Client connects and announces it has NO media loaded yet.
    client
        .send_peer_status(false, false, 0, 0, "LateJoiner", "")
        .unwrap();
    assert!(!client.local_has_media());

    let registered = pump_until(&mut host, &mut [&mut client], Duration::from_secs(1), |h, _| {
        h.clients().len() == 1
    });
    assert!(registered);

    // Host initiates barrier prepare — no-media client MUST NOT reply BarrierReady or arm unpause.
    let target_ms = host.prepare_barrier_unpause(100).unwrap();
    pump_until(
        &mut host,
        &mut [&mut client],
        Duration::from_millis(80),
        |_, _| false,
    );
    assert!(
        !host.are_all_clients_ready(),
        "no-media client must not mark host barrier ready"
    );
    assert!(
        client.scheduled_unpause_local_ms().is_none(),
        "no-media client must not arm scheduled unpause on BarrierPrepare"
    );

    // Even if host forces a commit, no-media client MUST NOT arm or trigger unpause.
    host.commit_barrier_unpause(target_ms).unwrap();
    pump_until(
        &mut host,
        &mut [&mut client],
        Duration::from_millis(80),
        |_, _| false,
    );
    assert!(
        client.scheduled_unpause_local_ms().is_none(),
        "no-media client must not arm scheduled unpause on BarrierCommit"
    );
    assert!(!client.check_scheduled_unpause());
    assert!(!client.is_playing());

    // Once client loads matching media, local_has_media flips to true and barriers succeed.
    client
        .send_peer_status_with_hash(
            true,
            true,
            120_000,
            42_000_000,
            "LateJoiner",
            "episode01.mkv",
            [0xAB; 32],
        )
        .unwrap();
    assert!(client.local_has_media());

    host.reset_barrier();
    let target_ms_2 = host.prepare_barrier_unpause(100).unwrap();
    let ready = pump_until(&mut host, &mut [&mut client], Duration::from_secs(1), |h, c| {
        h.are_all_clients_ready() && c[0].scheduled_unpause_local_ms().is_some()
    });
    assert!(ready, "client with media loaded must complete barrier prepare");

    // Unloading media mid-barrier disarms any pending scheduled unpause immediately.
    client
        .send_peer_status(false, false, 0, 0, "LateJoiner", "")
        .unwrap();
    assert!(!client.local_has_media());
    assert!(client.scheduled_unpause_local_ms().is_none());

    // Subsequent commit for that old session is also ignored.
    host.commit_barrier_unpause(target_ms_2).unwrap();
    pump_until(
        &mut host,
        &mut [&mut client],
        Duration::from_millis(50),
        |_, _| false,
    );
    assert!(client.scheduled_unpause_local_ms().is_none());
}

#[test]
fn test_host_media_info_tracks_host_status_and_room_state() {
    let mut host = HostServer::bind(LO).unwrap();
    let host_addr = host.local_addr().unwrap();

    let mut client = ClientNode::bind(LO, host_addr, 5).unwrap();
    assert_eq!(client.host_media_info(), None);

    // Host has no media loaded initially -> host_media_info() stays None
    host.set_host_peer_status(PeerStatusPayload::with_hash(
        0,
        false,
        false,
        0,
        0,
        "HostAlice",
        "",
        [0u8; 32],
    ));
    host.set_media_state(0, 1.0, true);
    client.request_sync_snapshot().unwrap();
    let got_host_status = pump_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(1),
        |_, c| c[0].get_peer_status(0).is_some(),
    );
    assert!(got_host_status);
    assert_eq!(
        client.host_media_info(),
        None,
        "host_media_info must return None when host has no media loaded"
    );

    // Host loads a movie while paused at 34_500 ms
    let hash = [0x5Au8; 32];
    let loaded_status = PeerStatusPayload::with_hash(
        0,
        true,
        true,
        5_400_000,
        2_147_483_648,
        "HostAlice",
        "interstellar.mkv",
        hash,
    );
    host.set_host_peer_status(loaded_status.clone());
    host.set_media_state(34_500, 1.0, true);
    host.broadcast_peer_status(&loaded_status).unwrap();
    host.broadcast_room_state().unwrap();

    let updated = pump_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(1),
        |_, c| c[0].host_media_info().is_some_and(|info| info.tau_ref_media_ms == 34_500),
    );
    assert!(updated);
    assert_eq!(
        client.host_media_info(),
        Some(HostMediaInfo {
            filename: "interstellar.mkv".to_string(),
            duration_ms: 5_400_000,
            file_size_bytes: 2_147_483_648,
            media_hash: hash,
            is_paused: true,
            is_playing: false,
            tau_ref_media_ms: 34_500,
        })
    );

    // Host unpauses at 45_000 ms
    host.set_media_state(45_000, 1.0, false);
    host.broadcast_room_state().unwrap();
    let playing = pump_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(1),
        |_, c| c[0].host_media_info().is_some_and(|info| info.is_playing),
    );
    assert!(playing);
    let info = client.host_media_info().unwrap();
    assert!(!info.is_paused);
    assert!(info.is_playing);
    assert_eq!(info.tau_ref_media_ms, 45_000);
}

#[test]
fn test_out_of_order_room_state_and_seek_fencing_and_reconnect_reset() {
    // Use a raw UDP socket acting as the host so we can inject arbitrary out-of-order
    // `RoomStateBroadcast` and `SeekCommand` packets deterministically.
    let fake_host = UdpSyncTransport::bind(LO).unwrap();
    let fake_host_addr = fake_host.local_addr().unwrap();

    let mut client = ClientNode::bind(LO, fake_host_addr, 7).unwrap();
    let client_addr = client.local_addr().unwrap();

    // 1. Fresh RoomState: seq=10, server_wall_ms=50_000, media_pts=120_000
    let rs_new = WirePacket::room_state(10, 120_000, 65_536, 50_000, false);
    fake_host.send_packet(&rs_new, client_addr).unwrap();
    thread::sleep(Duration::from_millis(5));
    while client.poll_and_process().unwrap().is_some() {}

    assert_eq!(client.latest_room_state().unwrap().tau_ref_media_ms, 120_000);
    assert_eq!(client.latest_room_state().unwrap().seq, 10);
    assert_eq!(client.last_applied_room_state_server_ms(), 50_000);

    // 2. Delayed out-of-order RoomState with older server_wall_ms (40_000) and lower seq (9) -> DROPPED
    let rs_stale_low_seq = WirePacket::room_state(9, 80_000, 65_536, 40_000, false);
    fake_host.send_packet(&rs_stale_low_seq, client_addr).unwrap();
    // 3. Delayed out-of-order RoomState with older server_wall_ms (45_000) even with higher seq (11) -> DROPPED
    let rs_stale_high_seq = WirePacket::room_state(11, 90_000, 65_536, 45_000, false);
    fake_host.send_packet(&rs_stale_high_seq, client_addr).unwrap();
    thread::sleep(Duration::from_millis(5));
    while client.poll_and_process().unwrap().is_some() {}

    assert_eq!(
        client.latest_room_state().unwrap().tau_ref_media_ms,
        120_000,
        "stale delayed RoomState must not snap client backward"
    );
    assert_eq!(client.last_applied_room_state_server_ms(), 50_000);

    // 4. Same-millisecond newer seq (seq=12, server_wall_ms=50_000) -> ACCEPTED
    let rs_same_ms = WirePacket::room_state(12, 125_000, 65_536, 50_000, true);
    fake_host.send_packet(&rs_same_ms, client_addr).unwrap();
    thread::sleep(Duration::from_millis(5));
    while client.poll_and_process().unwrap().is_some() {}
    assert_eq!(client.latest_room_state().unwrap().tau_ref_media_ms, 125_000);
    assert_eq!(client.latest_room_state().unwrap().seq, 12);

    // 5. Out-of-order SeekCommand fencing: event_id 10 accepted, older event_id 8 dropped, newer 11 accepted
    fake_host
        .send_packet(&WirePacket::seek_command(10, 200_000), client_addr)
        .unwrap();
    fake_host
        .send_packet(&WirePacket::seek_command(8, 10_000), client_addr)
        .unwrap();
    thread::sleep(Duration::from_millis(5));
    while client.poll_and_process().unwrap().is_some() {}
    assert_eq!(client.local_pts_ms(), 200_000);

    fake_host
        .send_packet(&WirePacket::seek_command(11, 250_000), client_addr)
        .unwrap();
    thread::sleep(Duration::from_millis(5));
    while client.poll_and_process().unwrap().is_some() {}
    assert_eq!(client.local_pts_ms(), 250_000);

    // 6. Clean reset on host migration / reconnect: lower server_wall_ms (500ms) from new host is accepted!
    let new_host = UdpSyncTransport::bind(LO).unwrap();
    let new_host_addr = new_host.local_addr().unwrap();
    client.migrate_host(new_host_addr);
    assert_eq!(client.last_applied_room_state_server_ms(), 0);

    let rs_reconnected = WirePacket::room_state(1, 30_000, 65_536, 500, false);
    new_host.send_packet(&rs_reconnected, client_addr).unwrap();
    thread::sleep(Duration::from_millis(5));
    while client.poll_and_process().unwrap().is_some() {}
    assert_eq!(client.latest_room_state().unwrap().tau_ref_media_ms, 30_000);
    assert_eq!(client.last_applied_room_state_server_ms(), 500);
}

#[test]
fn test_nat_port_change_reconnect_evicts_ghost_peer_without_hitting_max_clients() {
    let mut host = HostServer::bind(LO)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    host.set_max_clients(2);
    let host_addr = host.local_addr().unwrap();

    // Two peers join, filling max_clients = 2 completely
    let mut alice_old = ClientNode::bind(LO, host_addr, 1)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    let mut bob = ClientNode::bind(LO, host_addr, 2)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());

    alice_old.begin_join("Alice");
    bob.begin_join("Bob");
    let both_joined = pump_until(
        &mut host,
        &mut [&mut alice_old, &mut bob],
        Duration::from_secs(2),
        |h, c| h.clients().len() == 2 && c[0].is_connected() && c[1].is_connected(),
    );
    assert!(both_joined);
    let old_alice_addr = alice_old.local_addr().unwrap();
    let old_alice_id = alice_old.client_id();

    // Bob learns about Alice's status
    alice_old
        .send_peer_status(true, true, 60_000, 1000, "Alice", "movie.mkv")
        .unwrap();
    let bob_saw_alice = pump_until(
        &mut host,
        &mut [&mut alice_old, &mut bob],
        Duration::from_secs(1),
        |_, c| c[1].get_peer_status(old_alice_id).is_some(),
    );
    assert!(bob_saw_alice);

    // Simulate Wi-Fi / NAT port change: Alice reconnects from a BRAND-NEW UDP SocketAddr
    // while her old SocketAddr is still sitting in host.clients() (not yet pruned!).
    let mut alice_new = ClientNode::bind(LO, host_addr, old_alice_id)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    let new_alice_addr = alice_new.local_addr().unwrap();
    assert_ne!(old_alice_addr, new_alice_addr);

    alice_new.begin_join("Alice");
    let reconnected = pump_until(
        &mut host,
        &mut [&mut alice_new, &mut bob],
        Duration::from_secs(2),
        |_, c| c[0].is_connected(),
    );
    assert!(
        reconnected,
        "reconnecting peer after NAT port change must evict ghost instead of hitting HostFull (state={:?})",
        alice_new.connection_state()
    );

    // Room must still have exactly 2 members (Alice at new addr + Bob), zero duplicate ghosts!
    assert_eq!(host.clients().len(), 2);
    assert!(!host.clients().contains_key(&old_alice_addr));
    assert!(host.clients().contains_key(&new_alice_addr));
    assert_eq!(host.clients()[&new_alice_addr].username, "Alice");

    // Host recorded the evicted ghost in departed peers with Timeout reason
    let departed = host.drain_departed_peers();
    assert_eq!(departed.len(), 1);
    assert_eq!(departed[0].addr, old_alice_addr);
    assert_eq!(departed[0].username, "Alice");
    assert_eq!(departed[0].reason, ByeReason::Timeout);

    // Stray delayed datagram from the old dead NAT mapping must NOT resurrect the ghost!
    let _ = alice_old.send_ntp_probe();
    pump_until(
        &mut host,
        &mut [&mut alice_new, &mut bob],
        Duration::from_millis(60),
        |_, _| false,
    );
    assert_eq!(
        host.clients().len(),
        2,
        "delayed packet from evicted NAT address must not resurrect ghost"
    );
    assert!(!host.clients().contains_key(&old_alice_addr));

    // A genuinely different 3rd peer ("Charlie") MUST still be rejected with HostFull!
    let mut charlie = ClientNode::bind(LO, host_addr, 3)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    charlie.begin_join("Charlie");
    let charlie_rejected = pump_until(
        &mut host,
        &mut [&mut alice_new, &mut bob, &mut charlie],
        Duration::from_secs(2),
        |_, c| matches!(c[2].connection_state(), ClientConnectionState::Failed(_)),
    );
    assert!(charlie_rejected);
    assert_eq!(
        charlie.connection_state(),
        ClientConnectionState::Failed(ConnectFailReason::HostFull)
    );
}

#[test]
fn test_client_ntp_clock_step_jump_recovers_over_udp() {
    // Raw socket simulating a host whose clock jumps forward by +25 seconds (suspend/resume)
    let raw_host = UdpSocket::bind(LO).unwrap();
    raw_host.set_nonblocking(true).unwrap();
    let host_addr = raw_host.local_addr().unwrap();

    let mut client = ClientNode::bind(LO, host_addr, 9).unwrap();

    // Helper: send 1 probe from client and answer with server_offset_ns relative to t1
    let exchange_probe = |client: &mut ClientNode, server_offset_ns: i64| {
        client.send_ntp_probe().unwrap();
        let mut buf = [0u8; 512];
        let mut answered = false;
        for _ in 0..50 {
            if let Ok((n, from)) = raw_host.recv_from(&mut buf) {
                if let Ok(pkt) = WirePacket::from_bytes(&buf[..n]) {
                    if let PacketPayload::NtpProbeRequest(req) = pkt.payload {
                        let t2 = (req.t1_client_send_ns as i64 + server_offset_ns).max(0) as u64;
                        let t3 = t2;
                        let resp =
                            WirePacket::ntp_response(req.probe_id, req.t1_client_send_ns, t2, t3);
                        raw_host.send_to(&resp.to_bytes(), from).unwrap();
                        answered = true;
                        break;
                    }
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(answered);
        for _ in 0..50 {
            if client.poll_and_process().unwrap().is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
    };

    // Establish stable 8-sample window at ~+50ms offset
    for _ in 0..8 {
        exchange_probe(&mut client, 50_000_000);
    }
    assert_eq!(client.ntp_accepted_count(), 8);
    let pre_offset_ms = client.filtered_offset_nanos().unwrap() / 1_000_000.0;
    assert!(
        (pre_offset_ms - 50.0).abs() < 20.0,
        "pre-jump offset should be ~50ms, got {pre_offset_ms}"
    );

    // Simulate +25_000 ms suspend/resume clock step: recovers in exactly 2 probes!
    exchange_probe(&mut client, 25_050_000_000);
    assert_eq!(
        client.ntp_accepted_count(),
        8,
        "first step-jump probe awaits confirmation"
    );
    exchange_probe(&mut client, 25_050_000_000);
    assert_eq!(
        client.ntp_accepted_count(),
        9,
        "second consecutive step-jump probe must cleanly reset and accept"
    );

    let post_offset_ms = client.filtered_offset_nanos().unwrap() / 1_000_000.0;
    assert!(
        (post_offset_ms - 25_050.0).abs() < 20.0,
        "post-jump offset should track ~25050ms immediately, got {post_offset_ms}"
    );
}
