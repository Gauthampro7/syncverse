//! Deterministic loopback tests for Syncverse v1.2.0 opaque-E2EE `SVREL1` UDP relay,
//! `?relay=` invite links, and [`NatMux`] relay demultiplexing.

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use syncverse_sync::invite::RoomInvite;
use syncverse_sync::nat::{keepalive_datagram, NatMux};
use syncverse_sync::relay::{
    looks_like_relay, room_token_from_room, RelayClient, RelayConfig, RelayError, RelayFrame,
    RelayFrameKind, RelayServer, RELAY_FLAG_DATA, RELAY_FLAG_REGISTER, RELAY_HEADER_LEN,
    RELAY_MAGIC,
};
use syncverse_sync::stun::{encode_binding_request, TransactionId};
use syncverse_sync::{RoomCryptoSession, WirePacket};

/// Helper: binds a loopback UDP socket with a generous timeout for deterministic tests.
fn bind_loopback_peer() -> UdpSocket {
    let sock = UdpSocket::bind("127.0.0.1:0").expect("loopback bind must succeed");
    sock.set_read_timeout(Some(Duration::from_millis(500)))
        .expect("set_read_timeout must succeed");
    sock
}

/// Polls `server.poll_once()` until `condition` returns true or `deadline` expires.
fn pump_server_until(
    server: &mut RelayServer,
    deadline: Instant,
    mut condition: impl FnMut(&RelayServer) -> bool,
) {
    while !condition(server) && Instant::now() < deadline {
        server.poll_once().expect("poll_once must succeed");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Receives a single datagram from `sock` while pumping `server` in lockstep.
fn recv_with_pump(
    server: &mut RelayServer,
    sock: &UdpSocket,
    timeout: Duration,
) -> Option<(Vec<u8>, SocketAddr)> {
    sock.set_nonblocking(true)
        .expect("set_nonblocking must succeed");
    let mut buf = [0u8; 2048];
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        server.poll_once().expect("poll_once must succeed");
        match sock.recv_from(&mut buf) {
            Ok((n, from)) => {
                sock.set_nonblocking(false)
                    .expect("restore blocking must succeed");
                return Some((buf[..n].to_vec(), from));
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("unexpected recv error: {e}"),
        }
    }
    sock.set_nonblocking(false)
        .expect("restore blocking must succeed");
    None
}

#[test]
fn test_svrel1_frame_roundtrip_and_client_helpers() {
    let token = room_token_from_room("syncverse-watch-room");
    let other_token = room_token_from_room("different-room");
    assert_ne!(token, other_token);
    assert_eq!(token, room_token_from_room("syncverse-watch-room"));

    // Verify exact 23-byte SVREL1 wire header layout
    let reg = RelayFrame::new_register(token);
    let reg_wire = reg.encode();
    assert_eq!(reg_wire.len(), RELAY_HEADER_LEN);
    assert_eq!(&reg_wire[..6], RELAY_MAGIC);
    assert_eq!(reg_wire[6], RELAY_FLAG_REGISTER);
    assert_eq!(&reg_wire[7..23], &token);
    assert!(looks_like_relay(&reg_wire));
    assert_eq!(RelayFrame::decode(&reg_wire).unwrap(), reg);

    let payload = b"opaque-chacha20-poly1305-bytes".to_vec();
    let data = RelayFrame::new_data(token, payload.clone());
    let data_wire = data.encode();
    assert_eq!(data_wire.len(), RELAY_HEADER_LEN + payload.len());
    assert_eq!(&data_wire[..6], RELAY_MAGIC);
    assert_eq!(data_wire[6], RELAY_FLAG_DATA);
    assert_eq!(&data_wire[7..23], &token);
    assert_eq!(&data_wire[23..], payload.as_slice());
    assert_eq!(RelayFrame::decode(&data_wire).unwrap(), data);

    // Verify RelayClient helpers
    let relay_addr: SocketAddr = "127.0.0.1:7778".parse().unwrap();
    let client = RelayClient::from_room_name(relay_addr, "syncverse-watch-room");
    assert_eq!(client.relay_addr(), relay_addr);
    assert_eq!(client.room_token(), token);

    let encoded_reg = client.encode_register();
    assert_eq!(client.unwrap_data(&encoded_reg).unwrap(), None);

    let encoded_data = client.encode_data(&payload);
    assert_eq!(
        client.unwrap_data(&encoded_data).unwrap(),
        Some(payload.as_slice())
    );

    let other_client = RelayClient::new(relay_addr, other_token);
    assert_eq!(other_client.unwrap_data(&encoded_data).unwrap(), None);

    // Invalid frames return typed RelayError variants
    assert!(matches!(
        RelayFrame::decode(&[0u8; 5]),
        Err(RelayError::TooShort { len: 5 })
    ));
    let mut wrong_magic = data_wire.clone();
    wrong_magic[0] = b'X';
    assert!(matches!(
        RelayFrame::decode(&wrong_magic),
        Err(RelayError::InvalidMagic)
    ));
    let mut wrong_flag = data_wire;
    wrong_flag[6] = 0xFF;
    assert!(matches!(
        RelayFrame::decode(&wrong_flag),
        Err(RelayError::InvalidFlags(0xFF))
    ));
}

#[test]
fn test_relay_two_peer_opaque_e2ee_forwarding() {
    let mut server =
        RelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let relay_addr = server.local_addr().unwrap();

    let peer_a = bind_loopback_peer();
    let peer_b = bind_loopback_peer();
    let room = "e2ee-movie-night";
    let client_a = RelayClient::from_room_name(relay_addr, room);
    let client_b = RelayClient::from_room_name(relay_addr, room);

    // Register both peers
    client_a.send_register(&peer_a).unwrap();
    client_b.send_register(&peer_b).unwrap();
    pump_server_until(&mut server, Instant::now() + Duration::from_secs(2), |s| {
        s.peer_count(&client_a.room_token()) == 2
    });
    assert_eq!(server.room_count(), 1);
    assert_eq!(server.peer_count(&client_a.room_token()), 2);

    // Encrypt a real Syncverse WirePacket with ChaCha20-Poly1305 AEAD
    let crypto_a = RoomCryptoSession::from_password(room, "top-secret-passphrase").unwrap();
    let crypto_b = RoomCryptoSession::from_password(room, "top-secret-passphrase").unwrap();
    let packet = WirePacket::ntp_request(7, 42_000);
    let ciphertext = packet.to_encrypted_bytes(&crypto_a).unwrap();

    // Send opaque ciphertext through the untrusted relay
    client_a.send_data(&peer_a, &ciphertext).unwrap();

    // Peer B must receive the exact ciphertext untouched and decrypt the WirePacket
    let (raw_b, from_b) = recv_with_pump(&mut server, &peer_b, Duration::from_secs(2))
        .expect("peer B must receive relayed packet");
    assert_eq!(from_b, relay_addr);
    let unwrapped = client_b
        .unwrap_data(&raw_b)
        .unwrap()
        .expect("must be Data frame for room");
    assert_eq!(unwrapped, ciphertext.as_slice());

    let decoded = WirePacket::from_encrypted_bytes(unwrapped, Some(&crypto_b)).unwrap();
    assert_eq!(decoded, packet);

    // Sender (Peer A) must NOT receive an echo of its own packet
    assert!(
        recv_with_pump(&mut server, &peer_a, Duration::from_millis(60)).is_none(),
        "relay must not echo data back to sender"
    );
    assert_eq!(server.stats().forwarded_packets, 1);
}

#[test]
fn test_relay_three_peer_fanout_with_run_until() {
    let mut server =
        RelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let relay_addr = server.local_addr().unwrap();

    let running = Arc::new(AtomicBool::new(true));
    let running_srv = Arc::clone(&running);
    let start_barrier = Arc::new(Barrier::new(2));
    let srv_barrier = Arc::clone(&start_barrier);

    let handle = thread::spawn(move || {
        srv_barrier.wait();
        server.run_until(&running_srv).unwrap();
        server.stats()
    });
    start_barrier.wait();

    let peer_a = bind_loopback_peer();
    let peer_b = bind_loopback_peer();
    let peer_c = bind_loopback_peer();
    let client = RelayClient::from_room_name(relay_addr, "trio-room");

    client.send_register(&peer_a).unwrap();
    client.send_register(&peer_b).unwrap();
    client.send_register(&peer_c).unwrap();

    // Wait until B & C are definitely registered by having A send probes until both B and C receive
    let payload_from_a = b"hello-from-peer-a";
    let mut got_b = false;
    let mut got_c = false;
    peer_b.set_nonblocking(true).unwrap();
    peer_c.set_nonblocking(true).unwrap();
    let mut buf = [0u8; 2048];
    let deadline = Instant::now() + Duration::from_secs(3);
    while !(got_b && got_c) && Instant::now() < deadline {
        client.send_data(&peer_a, payload_from_a).unwrap();
        thread::sleep(Duration::from_millis(10));
        if !got_b {
            if let Ok((n, from)) = peer_b.recv_from(&mut buf) {
                assert_eq!(from, relay_addr);
                if client.unwrap_data(&buf[..n]).unwrap() == Some(payload_from_a.as_slice()) {
                    got_b = true;
                }
            }
        }
        if !got_c {
            if let Ok((n, from)) = peer_c.recv_from(&mut buf) {
                assert_eq!(from, relay_addr);
                if client.unwrap_data(&buf[..n]).unwrap() == Some(payload_from_a.as_slice()) {
                    got_c = true;
                }
            }
        }
    }
    assert!(got_b && got_c, "both peer B and peer C must receive fanout from peer A");

    // Drain any duplicate probes, then verify B -> (A, C) fanout
    while peer_b.recv_from(&mut buf).is_ok() {}
    while peer_c.recv_from(&mut buf).is_ok() {}
    peer_a.set_nonblocking(true).unwrap();
    while peer_a.recv_from(&mut buf).is_ok() {}

    let payload_from_b = b"reply-from-peer-b";
    client.send_data(&peer_b, payload_from_b).unwrap();

    let mut a_got = false;
    let mut c_got = false;
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while !(a_got && c_got) && Instant::now() < deadline2 {
        if !a_got {
            if let Ok((n, _)) = peer_a.recv_from(&mut buf) {
                if client.unwrap_data(&buf[..n]).unwrap() == Some(payload_from_b.as_slice()) {
                    a_got = true;
                }
            }
        }
        if !c_got {
            if let Ok((n, _)) = peer_c.recv_from(&mut buf) {
                if client.unwrap_data(&buf[..n]).unwrap() == Some(payload_from_b.as_slice()) {
                    c_got = true;
                }
            }
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(a_got && c_got, "both peer A and peer C must receive fanout from peer B");

    // B must never receive its own message back
    thread::sleep(Duration::from_millis(30));
    assert!(peer_b.recv_from(&mut buf).is_err());

    running.store(false, Ordering::Release);
    let stats = handle.join().expect("relay thread must join cleanly");
    assert!(stats.forwarded_packets >= 4);
}

#[test]
fn test_relay_room_isolation() {
    let mut server =
        RelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let relay_addr = server.local_addr().unwrap();

    let a1 = bind_loopback_peer();
    let a2 = bind_loopback_peer();
    let b1 = bind_loopback_peer();
    let b2 = bind_loopback_peer();

    let room_a = RelayClient::from_room_name(relay_addr, "room-alpha");
    let room_b = RelayClient::from_room_name(relay_addr, "room-beta");

    room_a.send_register(&a1).unwrap();
    room_a.send_register(&a2).unwrap();
    room_b.send_register(&b1).unwrap();
    room_b.send_register(&b2).unwrap();
    pump_server_until(&mut server, Instant::now() + Duration::from_secs(2), |s| {
        s.room_count() == 2 && s.total_peer_count() == 4
    });

    room_a.send_data(&a1, b"alpha-secret").unwrap();
    let (raw, _) = recv_with_pump(&mut server, &a2, Duration::from_secs(2))
        .expect("a2 must receive room-alpha packet");
    assert_eq!(room_a.unwrap_data(&raw).unwrap(), Some(b"alpha-secret".as_slice()));

    // Room beta peers must NOT receive room alpha's packet
    assert!(recv_with_pump(&mut server, &b1, Duration::from_millis(50)).is_none());
    assert!(recv_with_pump(&mut server, &b2, Duration::from_millis(50)).is_none());

    room_b.send_data(&b2, b"beta-secret").unwrap();
    let (raw_b, _) = recv_with_pump(&mut server, &b1, Duration::from_secs(2))
        .expect("b1 must receive room-beta packet");
    assert_eq!(room_b.unwrap_data(&raw_b).unwrap(), Some(b"beta-secret".as_slice()));

    // Room alpha peers must NOT receive room beta's packet
    assert!(recv_with_pump(&mut server, &a1, Duration::from_millis(50)).is_none());
    assert!(recv_with_pump(&mut server, &a2, Duration::from_millis(50)).is_none());
}

#[test]
fn test_relay_idle_ttl_eviction() {
    let cfg = RelayConfig {
        max_rooms: 16,
        max_peers_per_room: 8,
        idle_ttl: Duration::from_secs(30),
        max_pps_per_peer: 200,
    };
    let mut server = RelayServer::bind("127.0.0.1:0".parse().unwrap(), cfg).unwrap();
    let relay_addr = server.local_addr().unwrap();

    let peer_a = bind_loopback_peer();
    let peer_b = bind_loopback_peer();
    let client = RelayClient::from_room_name(relay_addr, "ttl-room");

    client.send_register(&peer_a).unwrap();
    client.send_register(&peer_b).unwrap();
    pump_server_until(&mut server, Instant::now() + Duration::from_secs(2), |s| {
        s.peer_count(&client.room_token()) == 2
    });
    assert_eq!(server.room_count(), 1);

    // Before TTL elapses, nobody is evicted
    let now = Instant::now();
    assert_eq!(server.evict_idle_at(now + Duration::from_secs(10)), 0);
    assert_eq!(server.peer_count(&client.room_token()), 2);

    // Past TTL, both peers and the now-empty room are evicted deterministically
    let evicted = server.evict_idle_at(now + Duration::from_secs(31));
    assert_eq!(evicted, 2);
    assert_eq!(server.room_count(), 0);
    assert_eq!(server.peer_count(&client.room_token()), 0);
    assert_eq!(server.stats().evicted_peers, 2);

    // After eviction, sending from peer A alone does not forward to evicted peer B
    client.send_data(&peer_a, b"after-eviction").unwrap();
    assert!(recv_with_pump(&mut server, &peer_b, Duration::from_millis(50)).is_none());
}

#[test]
fn test_relay_rate_limit_and_capacity_caps() {
    let cfg = RelayConfig {
        max_rooms: 2,
        max_peers_per_room: 2,
        idle_ttl: Duration::from_secs(120),
        max_pps_per_peer: 5,
    };
    let mut server = RelayServer::bind("127.0.0.1:0".parse().unwrap(), cfg).unwrap();
    let relay_addr = server.local_addr().unwrap();

    let peer_a = bind_loopback_peer();
    let peer_b = bind_loopback_peer();
    let peer_c = bind_loopback_peer();
    let room1 = RelayClient::from_room_name(relay_addr, "cap-room-1");

    // Register A (consumes 1 of 5 tokens) and B
    room1.send_register(&peer_a).unwrap();
    room1.send_register(&peer_b).unwrap();
    pump_server_until(&mut server, Instant::now() + Duration::from_secs(2), |s| {
        s.peer_count(&room1.room_token()) == 2
    });

    // 3rd peer in same room must be rejected by max_peers_per_room = 2
    room1.send_register(&peer_c).unwrap();
    pump_server_until(&mut server, Instant::now() + Duration::from_secs(2), |s| {
        s.stats().dropped_capacity >= 1
    });
    assert_eq!(server.peer_count(&room1.room_token()), 2);

    // Open room 2 (allowed), then room 3 (rejected by max_rooms = 2)
    let room2 = RelayClient::from_room_name(relay_addr, "cap-room-2");
    let room3 = RelayClient::from_room_name(relay_addr, "cap-room-3");
    let peer_r2 = bind_loopback_peer();
    let peer_r3 = bind_loopback_peer();
    room2.send_register(&peer_r2).unwrap();
    pump_server_until(&mut server, Instant::now() + Duration::from_secs(2), |s| {
        s.room_count() == 2
    });
    let cap_drops_before = server.stats().dropped_capacity;
    room3.send_register(&peer_r3).unwrap();
    pump_server_until(&mut server, Instant::now() + Duration::from_secs(2), |s| {
        s.stats().dropped_capacity > cap_drops_before
    });
    assert_eq!(server.room_count(), 2);

    // Burst 20 data packets from peer A immediately: rate limit (5 pps) must drop most of them
    for i in 0u8..20 {
        room1.send_data(&peer_a, &[i]).unwrap();
    }
    pump_server_until(&mut server, Instant::now() + Duration::from_secs(2), |s| {
        s.stats().dropped_rate_limited >= 10
    });

    // Count how many reached peer B (must be <= 5 for a 5 pps bucket)
    peer_b.set_nonblocking(true).unwrap();
    let mut received = 0usize;
    let mut buf = [0u8; 256];
    let drain_deadline = Instant::now() + Duration::from_millis(60);
    while Instant::now() < drain_deadline {
        server.poll_once().unwrap();
        match peer_b.recv_from(&mut buf) {
            Ok(_) => received += 1,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("recv error: {e}"),
        }
    }
    assert!(
        (1..=5).contains(&received),
        "expected 1..=5 packets forwarded under 5 pps cap, got {received}"
    );
    assert!(
        server.stats().dropped_rate_limited >= 15,
        "expected >= 15 rate-limited drops, got {}",
        server.stats().dropped_rate_limited
    );
}

#[test]
fn test_nat_mux_relay_demux_and_direct_passthrough() {
    let mut server =
        RelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let relay_addr = server.local_addr().unwrap();

    let running = Arc::new(AtomicBool::new(true));
    let running_srv = Arc::clone(&running);
    let barrier = Arc::new(Barrier::new(2));
    let srv_barrier = Arc::clone(&barrier);
    let srv_handle = thread::spawn(move || {
        srv_barrier.wait();
        server.run_until(&running_srv).unwrap();
    });
    barrier.wait();

    let sock_a = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sock_b = UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr_b = sock_b.local_addr().unwrap();
    let mux_a = NatMux::from_socket(&sock_a).unwrap();
    let mux_b = NatMux::from_socket(&sock_b).unwrap();

    // Without relay configured, send_via_relay returns NotConfigured
    assert!(matches!(
        mux_a.send_via_relay(b"test"),
        Err(RelayError::NotConfigured)
    ));

    let token = room_token_from_room("natmux-relay-room");
    mux_a.set_relay(Some((relay_addr, token)));
    mux_b.set_relay(Some((relay_addr, token)));
    assert_eq!(mux_a.relay(), Some((relay_addr, token)));

    let app_rx_b = mux_b.subscribe_app_channel();
    let _reader_b = mux_b.spawn_reader().unwrap();

    // Register both peers via NatMux and transmit an opaque payload via relay
    mux_a.send_relay_register().unwrap();
    mux_b.send_relay_register().unwrap();

    let relayed_payload = b"SPNT\x01\x02relayed-e2ee-packet";
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut received_relayed = None;
    while Instant::now() < deadline {
        mux_a.send_via_relay(relayed_payload).unwrap();
        if let Ok(dgram) = app_rx_b.recv_timeout(Duration::from_millis(25)) {
            if dgram.via_relay {
                received_relayed = Some(dgram);
                break;
            }
        }
    }
    let relayed_dgram = received_relayed.expect("NatMux must unwrap SVREL1 payload into app channel");
    assert_eq!(relayed_dgram.payload, relayed_payload);
    assert_eq!(relayed_dgram.from, relay_addr);
    assert!(relayed_dgram.via_relay);

    // Direct SPNT packet bypasses SVREL1 and arrives with via_relay == false
    let direct_sender = bind_loopback_peer();
    let direct_addr = direct_sender.local_addr().unwrap();
    let direct_payload = b"SPNT\x01\x02direct-peer-packet";
    direct_sender.send_to(direct_payload, addr_b).unwrap();

    let mut received_direct = None;
    let deadline2 = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline2 {
        if let Ok(dgram) = app_rx_b.recv_timeout(Duration::from_millis(50)) {
            if !dgram.via_relay {
                received_direct = Some(dgram);
                break;
            }
        }
    }
    let direct_dgram = received_direct.expect("NatMux must pass direct SPNT packets through");
    assert_eq!(direct_dgram.payload, direct_payload);
    assert_eq!(direct_dgram.from, direct_addr);
    assert!(!direct_dgram.via_relay);

    // STUN, SVPUNCH1, and spoofed/wrong-token SVREL1 packets never leak into app channel
    let txid = TransactionId::random().unwrap();
    direct_sender
        .send_to(&encode_binding_request(&txid), addr_b)
        .unwrap();
    direct_sender
        .send_to(&keepalive_datagram(), addr_b)
        .unwrap();
    let spoofed_frame = RelayFrame::new_data(token, b"spoofed".to_vec()).encode();
    direct_sender.send_to(&spoofed_frame, addr_b).unwrap();
    let wrong_token_frame =
        RelayFrame::new_data(room_token_from_room("wrong"), b"bad-room".to_vec()).encode();
    assert!(mux_b.demux_datagram(&wrong_token_frame, relay_addr).is_none());
    assert!(mux_b.demux_datagram(&spoofed_frame, direct_addr).is_none());

    // Zero-copy demux_datagram verifies both direct and valid relayed paths
    let valid_frame = RelayFrame::new_data(token, b"zero-copy".to_vec()).encode();
    assert_eq!(
        mux_b.demux_datagram(&valid_frame, relay_addr),
        Some((b"zero-copy".as_slice(), relay_addr, true))
    );
    assert_eq!(
        mux_b.demux_datagram(direct_payload, direct_addr),
        Some((direct_payload.as_slice(), direct_addr, false))
    );
    assert_eq!(
        RelayFrame::decode(&valid_frame).unwrap().kind,
        RelayFrameKind::Data
    );

    // Drain any queued extra relayed copies from retry loop, then assert spoofed/STUN/PUNCH didn't leak
    let mut saw_spoofed = false;
    while let Ok(d) = app_rx_b.recv_timeout(Duration::from_millis(40)) {
        if d.payload == b"spoofed" {
            saw_spoofed = true;
        }
    }
    assert!(!saw_spoofed, "spoofed SVREL1 from non-relay source must be dropped");

    running.store(false, Ordering::Release);
    srv_handle.join().unwrap();
}

#[test]
fn test_invite_relay_query_param_roundtrip() {
    // 1. No relay -> backward-compatible output without ?relay=
    let plain = RoomInvite::new("203.0.113.10", 7777, "cinema", None);
    assert_eq!(plain.relay, None);
    assert_eq!(plain.encode(), "syncverse://203.0.113.10:7777/cinema");
    assert_eq!(RoomInvite::decode(&plain.encode()).unwrap(), plain);

    // 2. Relay only
    let relay_only = RoomInvite::new("203.0.113.10", 7777, "cinema", None)
        .with_relay(Some("  relay.syncverse.app:7778  ".to_string()));
    let uri = relay_only.encode();
    assert_eq!(
        uri,
        "syncverse://203.0.113.10:7777/cinema?relay=relay.syncverse.app:7778"
    );
    assert_eq!(RoomInvite::decode(&uri).unwrap(), relay_only);

    // 3. Both password and relay
    let both = RoomInvite::new(
        "203.0.113.10",
        7777,
        "movie night",
        Some("p@ss&w=rd".to_string()),
    )
    .with_relay(Some("198.51.100.9:7778".to_string()));
    let both_uri = both.encode();
    assert!(both_uri.contains("pw="));
    assert!(both_uri.contains("&relay=198.51.100.9:7778"));
    assert_eq!(RoomInvite::decode(&both_uri).unwrap(), both);

    // 4. Reverse query order and percent-encoded colon
    let reversed = RoomInvite::decode(
        "syncverse://203.0.113.10:7777/cinema?relay=198.51.100.9%3A7778&pw=secret",
    )
    .unwrap();
    assert_eq!(reversed.password.as_deref(), Some("secret"));
    assert_eq!(reversed.relay.as_deref(), Some("198.51.100.9:7778"));

    // 5. IPv6 relay endpoint round-trip
    let ipv6_relay = RoomInvite::new("2001:db8::1", 7777, "v6-room", None)
        .with_relay(Some("[2001:db8::9]:7778".to_string()));
    let ipv6_uri = ipv6_relay.encode();
    assert_eq!(RoomInvite::decode(&ipv6_uri).unwrap(), ipv6_relay);

    // 6. Empty relay parameter normalizes to None
    let empty_relay = RoomInvite::decode("syncverse://203.0.113.10:7777/cinema?relay=").unwrap();
    assert_eq!(empty_relay.relay, None);
}
