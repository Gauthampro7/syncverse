//! Deterministic verification tests for Syncverse v2.1.0 (`syncverse-sync`) hardening:
//! - P0-4: WAN barrier unpause self-cancellation race (`ROOM_STATE_FLAG_BARRIER_PREPARING`)
//! - P0-5: `RelayServer` cookie challenge, canonical IP caps, 1400B payload cap, secret room token
//! - P1-3: Chat replay dedup (`seq`/`wall_ms`), `Reaction` & `ChatMessage` anti-spoofing
//! - P1-4: Virtual relay IP stripping, 1280B MTU cap for playlist+poll, stream URL fingerprint
//! - U3: Zero-alloc AEAD scratch buffers, `0x0E` `ControlAck` retransmit under loss, `DirectRelayRacer`

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use syncverse_common::Crc32;
use syncverse_sync::barrier::BarrierPhase;
use syncverse_sync::client::ResilienceConfig;
use syncverse_sync::crypto::RoomCryptoSession;
use syncverse_sync::fingerprint::{MediaFingerprint, MediaMatchStatus};
use syncverse_sync::migration::{DirectRelayRacer, PathKind, PathState, RacerAction};
use syncverse_sync::relay::{
    is_relay_virtual_addr, room_token_from_room, room_token_from_room_with_secret, RelayClient,
    RelayConfig, RelayServer, RelayV2Frame, RelayV2FrameKind, MAX_RELAY_FORWARD_PAYLOAD,
};
use syncverse_sync::wire::{
    control_ack_id, ModerationAction, PacketPayload, PacketType, PollStatePayload, WirePacket,
    HEADER_LEN, MAX_PLAYLIST_UDP_WIRE_BYTES, ROOM_STATE_FLAG_BARRIER_PREPARING,
    ROOM_STATE_FLAG_HOST_LOCKED, ROOM_STATE_FLAG_PAUSED,
};
use syncverse_sync::{ClientNode, HostServer};

const LO: &str = "127.0.0.1:0";

fn free_udp_port() -> u16 {
    UdpSocket::bind(LO).unwrap().local_addr().unwrap().port()
}

fn pump_direct_until<F>(
    host: &mut HostServer,
    clients: &mut [&mut ClientNode],
    timeout: Duration,
    mut pred: F,
) -> bool
where
    F: FnMut(&HostServer, &[&mut ClientNode]) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        while host.poll_and_process().unwrap().is_some() {}
        let _ = host.flush_welcome_to_new_peers();
        for c in clients.iter_mut() {
            while c.poll_and_process().unwrap().is_some() {}
        }
        if pred(host, clients) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

fn pump_relayed_until<F>(
    relay: &mut RelayServer,
    host: &mut HostServer,
    clients: &mut [&mut ClientNode],
    timeout: Duration,
    mut pred: F,
) -> bool
where
    F: FnMut(&HostServer, &[&mut ClientNode]) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        let _ = relay.poll_once();
        while host.poll_and_process().unwrap().is_some() {}
        let _ = host.flush_welcome_to_new_peers();
        let _ = relay.poll_once();
        for c in clients.iter_mut() {
            while c.poll_and_process().unwrap().is_some() {}
        }
        if pred(host, clients) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

/// Builds a valid `0xAA55` framed `ChatRecord` payload matching `syncverse-chat`'s wire layout.
fn build_framed_chat_record(sender_id: [u8; 16], sender_name: &str, text: &str) -> Vec<u8> {
    let name_bytes = sender_name.as_bytes();
    let payload_bytes = text.as_bytes();
    let mut body = Vec::with_capacity(35 + name_bytes.len() + 4 + payload_bytes.len());
    body.push(1); // RECORD_TYPE_TEXT
    body.push(0); // flags
    body.extend_from_slice(&1_700_000_000_000u64.to_le_bytes());
    body.extend_from_slice(&12_345u64.to_le_bytes());
    body.extend_from_slice(&sender_id);
    body.push(name_bytes.len() as u8);
    body.extend_from_slice(name_bytes);
    body.extend_from_slice(&(payload_bytes.len() as u32).to_le_bytes());
    body.extend_from_slice(payload_bytes);

    let crc = Crc32::digest(&body);
    let total_len = (2 + 4 + body.len() + 4) as u32;
    let mut out = Vec::with_capacity(total_len as usize);
    out.extend_from_slice(&[0xAA, 0x55]);
    out.extend_from_slice(&total_len.to_le_bytes());
    out.extend_from_slice(&body);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

#[test]
fn p0_4_wan_barrier_prepare_not_cancelled_by_paused_room_state() {
    // 1. Wire bit-packing adds 0 extra bytes and preserves legacy flag semantics.
    let pkt = WirePacket::room_state_with_flags(9, 50_000, 65_536, 1234, true, true, true);
    let wire = pkt.to_bytes();
    assert_eq!(wire.len(), HEADER_LEN + 29);
    let decoded = WirePacket::from_bytes(&wire).unwrap();
    let PacketPayload::RoomStateBroadcast(rs) = decoded.payload else {
        panic!("expected RoomStateBroadcast");
    };
    assert_eq!(
        rs.paused,
        ROOM_STATE_FLAG_PAUSED | ROOM_STATE_FLAG_HOST_LOCKED | ROOM_STATE_FLAG_BARRIER_PREPARING
    );
    assert!(rs.is_paused());
    assert!(rs.host_locked());
    assert!(rs.barrier_preparing());

    // 2. Active Ready barrier on ClientNode is NOT disarmed by paused+barrier_preparing RoomState.
    let mut host = HostServer::bind(LO)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    let host_addr = host.local_addr().unwrap();
    let mut client = ClientNode::bind(LO, host_addr, 0)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    client.set_local_has_media(true);
    client.begin_join("Alice");
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(2),
        |h, cs| h.clients().len() == 1 && cs[0].is_connected(),
    ));

    // Calibrate NTP offset on client so BarrierPrepare arms cleanly.
    for _ in 0..3 {
        client.send_ntp_probe().unwrap();
        let _ = pump_direct_until(
            &mut host,
            &mut [&mut client],
            Duration::from_millis(500),
            |_h, cs| cs[0].filtered_offset_nanos().is_some(),
        );
        if client.filtered_offset_nanos().is_some() {
            break;
        }
    }
    assert!(client.filtered_offset_nanos().is_some());

    host.set_media_state(10_000, 1.0, true);
    let _target = host.prepare_barrier_unpause(200).unwrap();

    // Wait for client to enter Ready phase (do NOT commit on host yet).
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(2),
        |_h, cs| matches!(cs[0].barrier_phase(), BarrierPhase::Ready { .. }),
    ));

    // Host broadcasts RoomState while paused + barrier_preparing is active.
    host.broadcast_room_state().unwrap();
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(2),
        |_h, cs| cs[0].latest_room_state().is_some_and(|r| r.seq >= 2),
    ));
    assert!(
        matches!(client.barrier_phase(), BarrierPhase::Ready { .. }),
        "paused+barrier_preparing RoomState must NOT self-cancel an active barrier"
    );

    // Host commits -> client transitions cleanly to Committed (session ID was NOT poisoned).
    host.commit_barrier_unpause(100).unwrap();
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(2),
        |_h, cs| matches!(cs[0].barrier_phase(), BarrierPhase::Committed { .. }),
    ));

    // 3. Contrast: genuine host pause (is_paused && !barrier_preparing) MUST disarm immediately.
    host.set_media_state(10_500, 1.0, true);
    host.broadcast_room_state().unwrap();
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(2),
        |_h, cs| matches!(cs[0].barrier_phase(), BarrierPhase::Idle),
    ));
}

#[test]
fn p0_5_relay_cookie_ip_caps_payload_cap_and_secret_token() {
    // 1. Secret-mixed room token falls back cleanly when None or empty.
    let base = room_token_from_room("movie-night");
    assert_eq!(room_token_from_room_with_secret("movie-night", None), base);
    assert_eq!(
        room_token_from_room_with_secret("movie-night", Some("")),
        base
    );
    let secret = room_token_from_room_with_secret("movie-night", Some("hunter2"));
    assert_ne!(secret, base);
    assert_eq!(
        secret,
        room_token_from_room_with_secret("movie-night", Some("hunter2"))
    );

    // 2. Stateless 32-bit cookie handshake blocks unverified Register/Data allocations.
    let mut relay = RelayServer::bind(LO.parse().unwrap(), RelayConfig::default())
        .unwrap()
        .with_require_register_cookie(true)
        .with_max_peers_per_ip(3);
    let relay_addr = relay.local_addr().unwrap();
    let client_sock = UdpSocket::bind(LO).unwrap();
    client_sock.set_nonblocking(true).unwrap();
    let rc = RelayClient::new(relay_addr, secret);

    // Unverified Data must be dropped without registering.
    rc.send_data_v2(&client_sock, 0, b"unauth-data").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && relay.stats().dropped_malformed == 0 {
        relay.poll_once().unwrap();
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(relay.peer_count(&secret), 0);
    assert!(relay.stats().dropped_malformed >= 1);

    // Unverified Register returns CookieChallenge and does NOT allocate membership.
    rc.send_register_v2(&client_sock).unwrap();
    let mut buf = [0u8; 256];
    let mut cookie = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && cookie.is_none() {
        relay.poll_once().unwrap();
        if let Ok((n, _)) = client_sock.recv_from(&mut buf) {
            if let Ok(frame) = RelayV2Frame::decode(&buf[..n]) {
                if frame.kind == RelayV2FrameKind::CookieChallenge && frame.payload.len() == 4 {
                    cookie = Some(u32::from_be_bytes([
                        frame.payload[0],
                        frame.payload[1],
                        frame.payload[2],
                        frame.payload[3],
                    ]));
                }
            }
        }
        thread::sleep(Duration::from_millis(2));
    }
    let cookie = cookie.expect("relay must issue CookieChallenge");
    assert_eq!(relay.peer_count(&secret), 0);

    // Wrong cookie must still be rejected.
    rc.send_register_v2_with_cookie(&client_sock, cookie ^ 0xFFFF_FFFF)
        .unwrap();
    let _ = relay.poll_once();
    assert_eq!(relay.peer_count(&secret), 0);

    // Valid echoed cookie registers peer and emits RegisterAck.
    rc.send_register_v2_with_cookie(&client_sock, cookie)
        .unwrap();
    let mut got_ack = false;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && !got_ack {
        relay.poll_once().unwrap();
        if let Ok((n, _)) = client_sock.recv_from(&mut buf) {
            if let Ok(frame) = RelayV2Frame::decode(&buf[..n]) {
                if frame.kind == RelayV2FrameKind::RegisterAck && frame.dest_id != 0 {
                    got_ack = true;
                }
            }
        }
        thread::sleep(Duration::from_millis(2));
    }
    assert!(got_ack, "valid cookie echo must yield RegisterAck");
    assert_eq!(relay.peer_count(&secret), 1);

    // 3. MTU-safe 1400B payload cap rejects 1401-byte Data frames.
    let before_malformed = relay.stats().dropped_malformed;
    rc.send_data_v2(&client_sock, 0, &vec![0xAA; MAX_RELAY_FORWARD_PAYLOAD + 1])
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && relay.stats().dropped_malformed == before_malformed {
        relay.poll_once().unwrap();
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(relay.stats().dropped_malformed, before_malformed + 1);

    // 4. UdpSyncTransport auto-completes cookie challenge seamlessly, and max_peers_per_ip=3 caps port cycling.
    let crypto = Arc::new(RoomCryptoSession::from_password("cookie-room", "pw").unwrap());
    let mut host = HostServer::bind(LO)
        .unwrap()
        .with_crypto(Some(Arc::clone(&crypto)))
        .with_resilience(ResilienceConfig::fast());
    host.set_relay(Some((relay_addr, secret)));
    host.send_relay_register().unwrap();

    let unreachable: SocketAddr = format!("127.0.0.1:{}", free_udp_port()).parse().unwrap();
    let mut alice = ClientNode::bind(LO, unreachable, 0)
        .unwrap()
        .with_crypto(Some(Arc::clone(&crypto)))
        .with_resilience(ResilienceConfig::fast());
    alice.set_relay(Some((relay_addr, secret)));
    alice.set_relay_active(true);
    alice.send_relay_register().unwrap();

    let mut bob = ClientNode::bind(LO, unreachable, 0)
        .unwrap()
        .with_crypto(Some(Arc::clone(&crypto)))
        .with_resilience(ResilienceConfig::fast());
    bob.set_relay(Some((relay_addr, secret)));
    bob.set_relay_active(true);
    bob.send_relay_register().unwrap();

    // Pump so host + alice echo their cookies (client_sock occupies slot 1, host=2, alice=3, bob rejected by max_peers_per_ip=3).
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline
        && !(relay.total_peer_count() == 3 && relay.stats().dropped_capacity >= 1)
    {
        let _ = relay.poll_once();
        while host.poll_and_process().unwrap().is_some() {}
        while alice.poll_and_process().unwrap().is_some() {}
        while bob.poll_and_process().unwrap().is_some() {}
        let _ = relay.poll_once();
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(relay.total_peer_count(), 3);
    assert!(
        relay.stats().dropped_capacity >= 1,
        "4th registration from same canonical IP must be capped"
    );
}

#[test]
fn p1_3_chat_replay_dedup_reaction_and_chat_anti_spoof() {
    let mut host = HostServer::bind(LO)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    let host_addr = host.local_addr().unwrap();

    let mut alice = ClientNode::bind(LO, host_addr, 0)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    let mut bob = ClientNode::bind(LO, host_addr, 0)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    alice.begin_join("Alice");
    bob.begin_join("Bob");
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut alice, &mut bob],
        Duration::from_secs(2),
        |h, cs| h.clients().len() == 2 && cs[0].is_connected() && cs[1].is_connected(),
    ));
    let alice_id = alice.client_id();

    // 1. Reaction spoofing client_id/username must be stamped with Alice's authoritative identity.
    let spoof_reaction = WirePacket::reaction(999, 5_000, "🔥", "Admin");
    alice.socket().send_to(&spoof_reaction.to_bytes(), host_addr).unwrap();
    let mut bob_reactions = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && bob_reactions.is_empty() {
        while host.poll_and_process().unwrap().is_some() {}
        while alice.poll_and_process().unwrap().is_some() {}
        while bob.poll_and_process().unwrap().is_some() {}
        bob_reactions.extend(bob.poll_reactions());
        thread::sleep(Duration::from_millis(2));
    }
    let host_reactions = host.poll_reactions();
    assert_eq!(host_reactions.len(), 1);
    assert_eq!(host_reactions[0].client_id, alice_id);
    assert_eq!(host_reactions[0].username, "Alice");
    assert_eq!(bob_reactions.len(), 1);
    assert_eq!(bob_reactions[0].client_id, alice_id);
    assert_eq!(bob_reactions[0].username, "Alice");

    // 2. Spoofed 0xAA55 ChatMessage with SYSTEM_SENDER_ID ([0; 16]) must be rejected.
    let sys_spoof = build_framed_chat_record([0u8; 16], "System", "Fake server notice");
    let _ = alice.send_chat_message_with_pts(&sys_spoof, 1_000);
    // 3. Spoofed 0xAA55 ChatMessage with wrong username ("Bob") must be rejected.
    let name_spoof = build_framed_chat_record([7u8; 16], "Bob", "Impersonated Bob");
    let _ = alice.send_chat_message_with_pts(&name_spoof, 2_000);
    // 4. Legitimate 0xAA55 ChatMessage from Alice must be accepted and replayed with original seq/wall_ms.
    let legit = build_framed_chat_record([9u8; 16], "Alice", "Real message");
    let legit_seq = alice.send_chat_message_with_pts(&legit, 3_333).unwrap();

    let mut bob_msgs = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && bob_msgs.is_empty() {
        while host.poll_and_process().unwrap().is_some() {}
        while alice.poll_and_process().unwrap().is_some() {}
        while bob.poll_and_process().unwrap().is_some() {}
        bob_msgs.extend(bob.poll_chat_messages());
        thread::sleep(Duration::from_millis(2));
    }
    let host_msgs = host.poll_chat_messages();
    assert_eq!(host_msgs.len(), 1, "both spoofed chat frames must be dropped");
    assert_eq!(host_msgs[0].payload, legit);
    let expected_wall = host_msgs[0].wall_timestamp_ms;
    assert_eq!(host_msgs[0].sequence, legit_seq);
    assert_eq!(bob_msgs.len(), 1, "Bob must only receive the legitimate chat message");

    // Late joiner Carol must receive exact original seq & wall_ms on replay (no duplicate on dedup!).
    let mut carol = ClientNode::bind(LO, host_addr, 0)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    carol.begin_join("Carol");
    let mut carol_msgs = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && carol_msgs.is_empty() {
        while host.poll_and_process().unwrap().is_some() {}
        let _ = host.flush_welcome_to_new_peers();
        while carol.poll_and_process().unwrap().is_some() {}
        carol_msgs.extend(carol.poll_chat_messages());
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(carol_msgs.len(), 1);
    assert_eq!(carol_msgs[0].sequence, legit_seq);
    assert_eq!(carol_msgs[0].wall_timestamp_ms, expected_wall);
    assert_eq!(carol_msgs[0].media_timestamp_ms, 3_333);
}

#[test]
fn p1_4_virtual_relay_ip_stripped_mtu_1280_and_stream_url_fingerprint() {
    // 1. Virtual relay IP stripped in HostServer::peer_statuses() and send_welcome_to_peer().
    let mut relay = RelayServer::bind(LO.parse().unwrap(), RelayConfig::default()).unwrap();
    let relay_addr = relay.local_addr().unwrap();
    let token = room_token_from_room("v21-strip-ip");
    let crypto = Arc::new(RoomCryptoSession::from_password("v21-strip-ip", "secret").unwrap());

    let mut host = HostServer::bind(LO)
        .unwrap()
        .with_crypto(Some(Arc::clone(&crypto)))
        .with_resilience(ResilienceConfig::fast());
    host.set_relay(Some((relay_addr, token)));
    host.send_relay_register().unwrap();

    let unreachable: SocketAddr = format!("127.0.0.1:{}", free_udp_port()).parse().unwrap();
    let mut alice = ClientNode::bind(LO, unreachable, 0)
        .unwrap()
        .with_crypto(Some(Arc::clone(&crypto)))
        .with_resilience(ResilienceConfig::fast());
    alice.set_relay(Some((relay_addr, token)));
    alice.set_relay_active(true);
    alice.send_relay_register().unwrap();
    alice.begin_join("Alice");

    assert!(pump_relayed_until(
        &mut relay,
        &mut host,
        &mut [&mut alice],
        Duration::from_secs(3),
        |h, cs| h.clients().len() == 1 && cs[0].is_connected(),
    ));
    let host_statuses = host.peer_statuses();
    assert_eq!(host_statuses.len(), 1);
    assert!(
        host_statuses[0].observed_addr.is_none(),
        "virtual relay IP must never leak from HostServer::peer_statuses()"
    );
    assert!(host
        .clients()
        .keys()
        .all(|addr| is_relay_virtual_addr(*addr)));

    // Late joiner Bob receives Alice's PeerStatus in welcome burst with observed_addr == None.
    let alice_id = alice.client_id();
    let mut bob = ClientNode::bind(LO, unreachable, 0)
        .unwrap()
        .with_crypto(Some(Arc::clone(&crypto)))
        .with_resilience(ResilienceConfig::fast());
    bob.set_relay(Some((relay_addr, token)));
    bob.set_relay_active(true);
    bob.send_relay_register().unwrap();
    bob.begin_join("Bob");
    assert!(pump_relayed_until(
        &mut relay,
        &mut host,
        &mut [&mut alice, &mut bob],
        Duration::from_secs(3),
        |_h, cs| cs[1].peer_statuses().contains_key(&alice_id),
    ));
    let alice_seen_by_bob = bob.peer_statuses().get(&alice_id).unwrap();
    assert!(
        alice_seen_by_bob.observed_addr.is_none(),
        "virtual relay IP must never leak in send_welcome_to_peer()"
    );

    // 2. MTU-safe 1280-byte cap enforced on PollStatePayload inside serialize_for_udp.
    assert_eq!(MAX_PLAYLIST_UDP_WIRE_BYTES, 1280);
    let big_poll = PollStatePayload {
        poll_id: 77,
        question: format!("Poll {}?", "Q".repeat(200)),
        options: (0..40)
            .map(|i| format!("Option_{i:02}_{}", "O".repeat(60)))
            .collect(),
        votes: (0..40).collect(),
        is_closed: false,
    };
    assert!(big_poll.encoded_wire_len() > 2_500);
    let trunc_poll = big_poll.truncated_to_wire_budget(MAX_PLAYLIST_UDP_WIRE_BYTES);
    assert!(trunc_poll.encoded_wire_len() <= MAX_PLAYLIST_UDP_WIRE_BYTES);
    assert_eq!(trunc_poll.options.len(), trunc_poll.votes.len());
    assert!(!trunc_poll.options.is_empty());

    host.broadcast_poll_state(big_poll).unwrap();
    let mut got_poll = None;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && got_poll.is_none() {
        let _ = relay.poll_once();
        while host.poll_and_process().unwrap().is_some() {}
        while alice.poll_and_process().unwrap().is_some() {}
        if let Some(p) = alice.poll_poll_states().into_iter().next() {
            got_poll = Some(p);
        }
        thread::sleep(Duration::from_millis(2));
    }
    let received_poll = got_poll.expect("truncated PollState must arrive intact over relay");
    assert!(received_poll.encoded_wire_len() <= MAX_PLAYLIST_UDP_WIRE_BYTES);
    assert_eq!(received_poll.options.len(), received_poll.votes.len());

    // 3. Stream URL fingerprint matches identically (ExactMatch), empty returns NoMedia.
    let s1 = MediaFingerprint::from_stream_url("https://example.com/stream.m3u8", 0);
    let s2 = MediaFingerprint::from_stream_url("  https://example.com/stream.m3u8  ", 120_000);
    let s3 = MediaFingerprint::from_stream_url("https://example.com/other.m3u8", 0);
    let empty = MediaFingerprint::from_stream_url("   ", 0);
    assert_eq!(s1.compare(&s2), MediaMatchStatus::ExactMatch);
    assert_ne!(s1.compare(&s3), MediaMatchStatus::ExactMatch);
    assert_eq!(s1.compare(&empty), MediaMatchStatus::NoMedia);
    assert_eq!(empty.compare(&empty), MediaMatchStatus::NoMedia);
}

#[test]
fn u3_zero_alloc_aead_control_ack_and_direct_relay_racer() {
    // 1. Zero-alloc AEAD scratch buffers reuse capacity without reallocating.
    let crypto = RoomCryptoSession::from_password("scratch-room", "pw").unwrap();
    let mut ct_scratch = Vec::with_capacity(256);
    let mut pt_scratch = Vec::with_capacity(256);
    let cap_ct = ct_scratch.capacity();
    let cap_pt = pt_scratch.capacity();
    let aad = b"SPNT\x08\x02";
    for i in 0..100u32 {
        let msg = format!("msg-{i:04}");
        let ctr = crypto
            .encrypt_into(msg.as_bytes(), aad, &mut ct_scratch)
            .unwrap();
        let len = crypto
            .decrypt_into(ctr, &ct_scratch, aad, &mut pt_scratch)
            .unwrap();
        assert_eq!(&pt_scratch[..len], msg.as_bytes());
        assert_eq!(ct_scratch.capacity(), cap_ct);
        assert_eq!(pt_scratch.capacity(), cap_pt);
    }

    // 2. ControlAck wire layout is compact 8 bytes exact, and covers critical control types only.
    let ack_pkt = WirePacket::control_ack(PacketType::ChatMessage as u8, 42);
    let ack_bytes = ack_pkt.to_bytes();
    assert_eq!(ack_bytes.len(), HEADER_LEN + 8);
    assert_eq!(WirePacket::from_bytes(&ack_bytes).unwrap(), ack_pkt);
    assert!(control_ack_id(&WirePacket::heartbeat(1, false).payload).is_none());
    assert!(control_ack_id(&WirePacket::room_state(1, 0, 65536, 1, false).payload).is_none());
    assert!(
        control_ack_id(&WirePacket::moderation_notice(ModerationAction::RoomLocked, 0, "").payload)
            .is_some()
    );

    // 3. ControlAck delivery & backoff retransmit under simulated 30% packet loss (deterministic proxy).
    let mut host = HostServer::bind(LO)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    let host_addr = host.local_addr().unwrap();
    let mut client = ClientNode::bind(LO, host_addr, 0)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    client.begin_join("Alice");
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(2),
        |h, cs| h.clients().len() == 1 && cs[0].is_connected(),
    ));

    // Send a critical ChatMessage from host and verify pending ACK clears after client ACKs.
    host.broadcast_chat_message(b"critical-msg-1").unwrap();
    assert_eq!(host.pending_control_acks(), 1);
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(2),
        |h, _cs| h.pending_control_acks() == 0,
    ));
    let got = client.poll_chat_messages();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].payload, b"critical-msg-1");

    // Verify 3-retry (100/200/400ms) eviction when target never ACKs.
    let mut silent_host = HostServer::bind(LO).unwrap();
    let mut silent_client = ClientNode::bind(LO, silent_host.local_addr().unwrap(), 0).unwrap();
    silent_client.begin_join("Silent");
    let _ = pump_direct_until(
        &mut silent_host,
        &mut [&mut silent_client],
        Duration::from_secs(1),
        |h, _| h.clients().len() == 1,
    );
    silent_host.broadcast_chat_message(b"unacked").unwrap();
    assert_eq!(silent_host.pending_control_acks(), 1);
    let t0 = Instant::now();
    silent_host.tick_control_retransmits_at(t0 + Duration::from_millis(101));
    assert_eq!(silent_host.pending_control_acks(), 1);
    silent_host.tick_control_retransmits_at(t0 + Duration::from_millis(302));
    assert_eq!(silent_host.pending_control_acks(), 1);
    silent_host.tick_control_retransmits_at(t0 + Duration::from_millis(703));
    assert_eq!(
        silent_host.pending_control_acks(),
        0,
        "entry must expire after 3rd retry (100+200+400ms)"
    );

    // Real deterministic 30% packet-loss UDP forwarder test (non-blocking + Barrier per AGENTS.md §4.7):
    // Drops 3 out of every 10 ChatMessage frames (first attempt dropped, retransmit succeeds).
    {
        let mut lossy_host = HostServer::bind(LO)
            .unwrap()
            .with_resilience(ResilienceConfig::fast());
        let lossy_host_addr = lossy_host.local_addr().unwrap();
        let proxy_sock = UdpSocket::bind(LO).unwrap();
        proxy_sock.set_nonblocking(true).unwrap();
        let proxy_addr = proxy_sock.local_addr().unwrap();
        let mut lossy_client = ClientNode::bind(LO, proxy_addr, 0)
            .unwrap()
            .with_resilience(ResilienceConfig::fast());
        let client_addr = lossy_client.local_addr().unwrap();

        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready = Arc::new(std::sync::Barrier::new(2));
        let stop_t = Arc::clone(&stop);
        let ready_t = Arc::clone(&ready);
        let proxy_thread = thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let mut host_chat_seen = 0u64;
            ready_t.wait();
            while !stop_t.load(std::sync::atomic::Ordering::Acquire) {
                loop {
                    match proxy_sock.recv_from(&mut buf) {
                        Ok((n, from)) => {
                            if from == client_addr {
                                let _ = proxy_sock.send_to(&buf[..n], lossy_host_addr);
                            } else if from == lossy_host_addr {
                                // Drop first packet of every 3-out-of-10 ChatMessage schedule (30% loss).
                                let is_chat = n >= HEADER_LEN && buf[4] == PacketType::ChatMessage as u8;
                                if is_chat {
                                    let slot = host_chat_seen % 10;
                                    host_chat_seen += 1;
                                    if matches!(slot, 0 | 3 | 6) {
                                        continue;
                                    }
                                }
                                let _ = proxy_sock.send_to(&buf[..n], client_addr);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
        });
        ready.wait();

        lossy_client.begin_join("Lossy");
        assert!(pump_direct_until(
            &mut lossy_host,
            &mut [&mut lossy_client],
            Duration::from_secs(2),
            |h, cs| h.clients().len() == 1 && cs[0].is_connected(),
        ));

        // Broadcast 6 messages across the 30%-loss proxy: slots 0 and 3 drop initially and recover via ControlAck retransmit!
        for i in 0..6u8 {
            lossy_host.broadcast_chat_message(&[b'm', i]).unwrap();
        }
        let mut received_set = std::collections::HashSet::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline
            && (received_set.len() < 6 || lossy_host.pending_control_acks() > 0)
        {
            while lossy_host.poll_and_process().unwrap().is_some() {}
            while lossy_client.poll_and_process().unwrap().is_some() {}
            for msg in lossy_client.poll_chat_messages() {
                received_set.insert(msg.payload);
            }
            thread::sleep(Duration::from_millis(5));
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        proxy_thread.join().unwrap();

        assert_eq!(
            received_set.len(),
            6,
            "all 6 critical chat messages must arrive despite 30% packet loss"
        );
        assert_eq!(lossy_host.pending_control_acks(), 0);
    }

    // 4. DirectRelayRacer fallback on timeout/misses, 30s direct re-probe, and seamless upgrade.
    let v6: SocketAddr = "[::1]:7777".parse().unwrap();
    let v4: SocketAddr = "127.0.0.1:7777".parse().unwrap();
    let rel: SocketAddr = "127.0.0.1:7778".parse().unwrap();
    let mut racer = DirectRelayRacer::new(Some(v6), Some(v4), Some(rel))
        .with_direct_probe_timeout(Duration::from_millis(1500))
        .with_relay_reprobe_interval(Duration::from_secs(30))
        .with_miss_threshold(3);
    assert_eq!(racer.active_path(), PathState::Direct(PathKind::DirectV6));
    assert_eq!(racer.active_addr(), Some(v6));

    // Timeout before any direct pong -> FallbackToRelay.
    let start = Instant::now();
    assert_eq!(racer.tick(start), RacerAction::None);
    assert_eq!(
        racer.tick(start + Duration::from_millis(1500)),
        RacerAction::FallbackToRelay
    );
    assert_eq!(racer.active_path(), PathState::Relayed);
    assert_eq!(racer.active_addr(), Some(rel));

    // No re-probe before 30s.
    assert_eq!(
        racer.tick(start + Duration::from_secs(20)),
        RacerAction::None
    );
    // At 30s after fallback -> ProbeDirect.
    assert_eq!(
        racer.tick(start + Duration::from_millis(1500) + Duration::from_secs(30)),
        RacerAction::ProbeDirect {
            include_v6: true,
            include_v4: true,
        }
    );
    // DirectV4 pong upgrades seamlessly.
    assert_eq!(
        racer.record_rtt(PathKind::DirectV4, 28, start + Duration::from_secs(32)),
        RacerAction::UseDirect {
            kind: PathKind::DirectV4,
            addr: v4,
        }
    );
    assert_eq!(racer.active_path(), PathState::Direct(PathKind::DirectV4));
    assert_eq!(racer.best_direct_rtt_ms(), Some(28));

    // DirectV6 pong upgrades over DirectV4.
    assert_eq!(
        racer.record_rtt(PathKind::DirectV6, 22, start + Duration::from_secs(33)),
        RacerAction::UseDirect {
            kind: PathKind::DirectV6,
            addr: v6,
        }
    );
    assert_eq!(racer.active_path(), PathState::Direct(PathKind::DirectV6));

    // 3 consecutive misses on DirectV6 fail over to healthy DirectV4 first.
    racer.record_miss(PathKind::DirectV6);
    racer.record_miss(PathKind::DirectV6);
    racer.record_miss(PathKind::DirectV6);
    assert_eq!(
        racer.tick(start + Duration::from_secs(34)),
        RacerAction::UseDirect {
            kind: PathKind::DirectV4,
            addr: v4,
        }
    );
}
