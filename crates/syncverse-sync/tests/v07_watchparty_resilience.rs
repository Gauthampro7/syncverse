//! Integration tests for v0.7.0 watch-party synchronization enhancements:
//! 1. Backward-compatible `PeerStatusPayload` buffering & drift telemetry (`is_buffering`, `drift_ms`).
//! 2. `HostServer` per-peer buffering tracking (`any_peer_buffering`) and `barrier_countdown`.
//! 3. Deterministic host election (`elect_next_host`), `HostMigrationPlan`, and end-to-end host migration over UDP.

#![deny(warnings)]

use std::thread;
use std::time::Duration;

use syncverse_common::Crc32;
use syncverse_sync::wire::{PacketPayload, PacketType, FLAG_NONE, HEADER_LEN, WIRE_MAGIC};
use syncverse_sync::{
    elect_next_host, BarrierCountdown, ClientNode, HostCandidate, HostMigrationEvent,
    HostMigrationPlan, HostMigrationReason, HostServer, MigrationTimelineSnapshot, NatMapping,
    PeerStatusPayload, SyncError, WirePacket,
};

fn frame_raw_peer_status(payload: &[u8]) -> Vec<u8> {
    let crc = Crc32::digest(payload);
    let mut buf = Vec::with_capacity(HEADER_LEN + payload.len());
    buf.extend_from_slice(&WIRE_MAGIC);
    buf.push(PacketType::PeerStatus as u8);
    buf.push(FLAG_NONE);
    buf.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    buf.extend_from_slice(&crc.to_le_bytes());
    buf.extend_from_slice(payload);
    buf
}

#[test]
fn test_peer_status_telemetry_roundtrip_and_legacy_decoding() {
    // 1. Roundtrip with buffering=true and negative/positive/extreme drift values
    for &(buffering, drift) in &[
        (true, 0),
        (true, 245),
        (true, -180),
        (false, 42),
        (false, -15),
        (true, i32::MIN),
        (true, i32::MAX),
    ] {
        let status = PeerStatusPayload::with_hash(
            7,
            true,
            true,
            5_400_000,
            2_000_000_000,
            "Alice",
            "film.mkv",
            [0xAB; 32],
        )
        .with_sync_telemetry(buffering, drift);
        let pkt = WirePacket::from_peer_status(status.clone());
        let bytes = pkt.to_bytes();

        // Telemetry present -> base(26) + "Alice"(5) + "film.mkv"(8) + hash(32) + telemetry(5)
        assert_eq!(bytes.len(), HEADER_LEN + 26 + 5 + 8 + 32 + 5);

        let parsed = WirePacket::from_bytes(&bytes).expect("decode telemetry PeerStatus");
        assert_eq!(parsed, pkt);
        match parsed.payload {
            PacketPayload::PeerStatus(decoded) => {
                assert_eq!(decoded.is_buffering, buffering);
                assert_eq!(decoded.drift_ms, drift);
                assert_eq!(decoded.media_hash, [0xAB; 32]);
            }
            other => panic!("expected PeerStatus, got {:?}", other),
        }
    }

    // 2. Default telemetry (false, 0) stays compact (no 5-byte trailer) for v0.6 compatibility
    let compact = PeerStatusPayload::new(1, true, true, 1000, 2000, "Bob", "a.mp4");
    let compact_bytes = WirePacket::from_peer_status(compact.clone()).to_bytes();
    assert_eq!(compact_bytes.len(), HEADER_LEN + 26 + 3 + 5 + 32);
    let compact_parsed = WirePacket::from_bytes(&compact_bytes).expect("decode compact");
    assert_eq!(compact_parsed.payload, PacketPayload::PeerStatus(compact));

    // 3. Legacy peer omitting BOTH media_hash (32B) and telemetry (5B)
    let mut legacy_no_hash = Vec::new();
    legacy_no_hash.extend_from_slice(&3u32.to_le_bytes()); // client_id
    legacy_no_hash.extend_from_slice(&90_000u64.to_le_bytes()); // duration
    legacy_no_hash.extend_from_slice(&123_456u64.to_le_bytes()); // file_size
    legacy_no_hash.push(1); // is_ready
    legacy_no_hash.push(1); // has_media
    legacy_no_hash.extend_from_slice(&3u16.to_le_bytes());
    legacy_no_hash.extend_from_slice(b"Old");
    legacy_no_hash.extend_from_slice(&5u16.to_le_bytes());
    legacy_no_hash.extend_from_slice(b"x.mkv");
    let legacy_pkt =
        WirePacket::from_bytes(&frame_raw_peer_status(&legacy_no_hash)).expect("decode legacy");
    match legacy_pkt.payload {
        PacketPayload::PeerStatus(st) => {
            assert_eq!(st.client_id, 3);
            assert_eq!(st.username, "Old");
            assert_eq!(st.filename, "x.mkv");
            assert_eq!(st.media_hash, [0u8; 32]);
            assert!(!st.is_buffering);
            assert_eq!(st.drift_ms, 0);
        }
        other => panic!("expected PeerStatus, got {:?}", other),
    }

    // 4. Explicit zeroed 5-byte telemetry trailer still decodes cleanly
    let mut explicit_zero = legacy_no_hash.clone();
    explicit_zero.extend_from_slice(&[0x55u8; 32]); // media_hash
    explicit_zero.extend_from_slice(&[0u8, 0, 0, 0, 0]); // is_buffering=0, drift_ms=0
    let zero_pkt =
        WirePacket::from_bytes(&frame_raw_peer_status(&explicit_zero)).expect("decode zero tail");
    match zero_pkt.payload {
        PacketPayload::PeerStatus(st) => {
            assert!(!st.is_buffering);
            assert_eq!(st.drift_ms, 0);
            assert_eq!(st.media_hash, [0x55u8; 32]);
        }
        other => panic!("expected PeerStatus, got {:?}", other),
    }

    // 5. Partial/invalid trailing lengths rejected cleanly with MalformedPayload
    for bad_extra in [1usize, 2, 4, 6] {
        let mut bad = legacy_no_hash.clone();
        bad.extend_from_slice(&[0u8; 32]); // hash
        bad.extend(std::iter::repeat_n(0u8, bad_extra));
        let err = WirePacket::from_bytes(&frame_raw_peer_status(&bad)).unwrap_err();
        match err {
            SyncError::MalformedPayload(msg) => {
                assert!(msg.contains("declared payload length mismatch"));
            }
            other => panic!("expected MalformedPayload, got {:?}", other),
        }
    }
}

#[test]
fn test_host_tracks_peer_buffering_and_relays_telemetry() {
    let mut host = HostServer::bind("127.0.0.1:0").expect("host bind");
    let host_addr = host.local_addr().unwrap();

    let mut c1 = ClientNode::bind("127.0.0.1:0", host_addr, 1).expect("c1 bind");
    let mut c2 = ClientNode::bind("127.0.0.1:0", host_addr, 2).expect("c2 bind");

    // Register clients in deterministic order: c1 gets client_id=1, c2 gets client_id=2
    c1.send_peer_status(true, true, 60_000, 1_000, "Alice", "movie.mkv")
        .unwrap();
    for _ in 0..40 {
        let _ = host.poll_and_process();
        if host.clients().len() == 1 {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    c2.send_peer_status(true, true, 60_000, 1_000, "Bob", "movie.mkv")
        .unwrap();
    for _ in 0..40 {
        let _ = host.poll_and_process();
        if host.clients().len() == 2 {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }

    assert_eq!(host.any_peer_buffering(), None);

    // Bob starts buffering with +280ms drift
    c2.send_buffering_telemetry(true, 280).unwrap();
    for _ in 0..40 {
        let _ = host.poll_and_process();
        if host.any_peer_buffering().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host.any_peer_buffering().as_deref(), Some("Bob"));

    // Verify Alice receives the relayed telemetry packet
    for _ in 0..40 {
        let _ = c1.poll_and_process();
        if c1
            .peer_statuses()
            .values()
            .any(|s| s.username == "Bob" && s.is_buffering)
        {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let bob_seen_by_alice = c1
        .peer_statuses()
        .values()
        .find(|s| s.username == "Bob")
        .expect("Alice should receive Bob's status");
    assert!(bob_seen_by_alice.is_buffering);
    assert_eq!(bob_seen_by_alice.drift_ms, 280);

    // Alice also starts buffering -> deterministic lowest client_id ("Alice") wins
    c1.send_buffering_telemetry(true, -50).unwrap();
    for _ in 0..40 {
        let _ = host.poll_and_process();
        if host.buffering_peers().len() == 2 {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host.any_peer_buffering().as_deref(), Some("Alice"));
    assert_eq!(host.buffering_peers().len(), 2);

    // Both finish buffering
    c1.send_buffering_telemetry(false, 5).unwrap();
    c2.send_buffering_telemetry(false, -3).unwrap();
    for _ in 0..60 {
        let _ = host.poll_and_process();
        if host.any_peer_buffering().is_none() {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host.any_peer_buffering(), None);
}

#[test]
fn test_host_barrier_countdown_tracks_eta_and_ready_counts() {
    let mut host = HostServer::bind("127.0.0.1:0").expect("host bind");
    let host_addr = host.local_addr().unwrap();

    // No barrier active -> None
    assert_eq!(host.barrier_countdown(host.current_server_wall_ms()), None);

    let mut c1 = ClientNode::bind("127.0.0.1:0", host_addr, 1).expect("c1 bind");
    let mut c2 = ClientNode::bind("127.0.0.1:0", host_addr, 2).expect("c2 bind");

    c1.send_ntp_probe().unwrap();
    c2.send_ntp_probe().unwrap();
    for _ in 0..40 {
        let _ = host.poll_and_process();
        if host.clients().len() == 2 {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    // Drain NTP replies on clients
    for _ in 0..20 {
        let _ = c1.poll_and_process();
        let _ = c2.poll_and_process();
        thread::sleep(Duration::from_millis(1));
    }

    let target_ms = host.prepare_barrier_unpause(200).expect("prepare barrier");
    let start_countdown = host
        .barrier_countdown(target_ms.saturating_sub(250))
        .expect("countdown active during prepare");
    assert_eq!(
        start_countdown,
        BarrierCountdown {
            eta_ms: 250,
            ready_count: 0,
            total_peers: 2,
        }
    );
    assert!(!start_countdown.all_ready());

    // Client 1 processes BarrierPrepare and auto-sends BarrierReady
    for _ in 0..40 {
        let _ = c1.poll_and_process();
        let _ = host.poll_and_process();
        if host
            .barrier_countdown(target_ms.saturating_sub(150))
            .is_some_and(|cd| cd.ready_count == 1)
        {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let mid_countdown = host
        .barrier_countdown(target_ms.saturating_sub(150))
        .expect("countdown active");
    assert_eq!(mid_countdown.eta_ms, 150);
    assert_eq!(mid_countdown.ready_count, 1);
    assert_eq!(mid_countdown.total_peers, 2);

    // Client 2 also responds with BarrierReady
    for _ in 0..40 {
        let _ = c2.poll_and_process();
        let _ = host.poll_and_process();
        if host.are_all_clients_ready() {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let ready_countdown = host
        .barrier_countdown(target_ms.saturating_sub(80))
        .expect("countdown active");
    assert_eq!(ready_countdown.eta_ms, 80);
    assert_eq!(ready_countdown.ready_count, 2);
    assert_eq!(ready_countdown.total_peers, 2);
    assert!(ready_countdown.all_ready());

    // Past target_ms -> eta_ms saturates cleanly at 0
    assert_eq!(
        host.barrier_countdown(target_ms + 50).unwrap().eta_ms,
        0
    );

    // Commit preserves countdown until reset_barrier / check_scheduled_unpause
    host.commit_barrier_unpause(target_ms).unwrap();
    assert!(host.barrier_countdown(target_ms.saturating_sub(10)).is_some());

    host.reset_barrier();
    assert_eq!(host.barrier_countdown(target_ms), None);
}

#[test]
fn test_graceful_host_migration_end_to_end_over_udp() {
    // 1. Original host with two peers
    let mut old_host = HostServer::bind("127.0.0.1:0").expect("old host bind");
    let old_host_addr = old_host.local_addr().unwrap();
    old_host.set_media_state(95_000, 1.25, false);

    let mut c2 = ClientNode::bind("127.0.0.1:0", old_host_addr, 2).expect("c2 bind");
    c2.begin_join("Bob");
    for _ in 0..50 {
        let _ = old_host.poll_and_process();
        let _ = c2.poll_and_process();
        if c2.is_connected() {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(c2.is_connected());
    let old_epoch = c2.host_epoch();

    // 2. Old host drops; surviving peers evaluate deterministic election
    old_host.close_room();

    let new_host_server = HostServer::bind("127.0.0.1:0").expect("new host bind");
    let new_host_addr = new_host_server.local_addr().unwrap();

    let timeline = MigrationTimelineSnapshot {
        ref_media_pts_ms: 95_000,
        target_speed: 1.25,
        is_paused: false,
        last_room_sequence: 50,
    };

    let candidates_peer1_view = vec![
        HostCandidate::new(
            1,
            "Alice",
            Some(new_host_addr),
            30,
            NatMapping::EndpointIndependent,
            true,
        ),
        HostCandidate::new(2, "Bob", None, 15, NatMapping::Symmetric, true),
    ];
    let candidates_peer2_view = vec![
        candidates_peer1_view[1].clone(),
        candidates_peer1_view[0].clone(),
    ];

    // Both views deterministically elect Peer 1 (non-symmetric NAT beats lower-RTT symmetric)
    assert_eq!(elect_next_host(&candidates_peer1_view), Some(1));
    assert_eq!(elect_next_host(&candidates_peer2_view), Some(1));

    let plan1 = HostMigrationPlan::new(
        old_epoch,
        HostMigrationReason::HostDropped,
        &candidates_peer1_view,
        timeline,
    );
    let plan2 = HostMigrationPlan::new(
        old_epoch,
        HostMigrationReason::HostDropped,
        &candidates_peer2_view,
        timeline,
    );

    // 3. Peer 1 promotes to host and seeds timeline state
    let mut promoted_host = new_host_server;
    match plan1.evaluate_for_local(1) {
        HostMigrationEvent::PromoteToHost {
            new_host_client_id,
            timeline: snap,
            ..
        } => {
            assert_eq!(new_host_client_id, 1);
            promoted_host.seed_from_migration(&snap);
        }
        other => panic!("expected PromoteToHost for peer 1, got {:?}", other),
    }

    // 4. Peer 2 migrates its ClientNode to the promoted host and completes handshake + sync
    match plan2.evaluate_for_local(2) {
        HostMigrationEvent::ReconnectToNewHost {
            new_host_client_id,
            new_host_addr: Some(addr),
            ..
        } => {
            assert_eq!(new_host_client_id, 1);
            c2.migrate_host(addr);
        }
        other => panic!("expected ReconnectToNewHost for peer 2, got {:?}", other),
    }

    for _ in 0..80 {
        let _ = promoted_host.poll_and_process();
        let _ = promoted_host.flush_welcome_to_new_peers();
        let _ = c2.poll_and_process();
        if c2.is_connected() && c2.latest_room_state().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }

    assert!(c2.is_connected(), "peer 2 should connect to promoted host");
    let state = c2
        .latest_room_state()
        .expect("peer 2 should receive migrated room state");
    assert_eq!(state.tau_ref_media_ms, 95_000);
    assert!((state.r_target - 1.25).abs() < 1e-3);
    assert!(!state.is_paused);
    assert!(state.seq > 50, "migrated room sequence must advance past old sequence");
}
