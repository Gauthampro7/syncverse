//! Deterministic security, relay isolation, moderation, and protocol hardening tests
//! for Syncverse v2.0.0 Wave 1 (`syncverse-sync`).

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use syncverse_sync::client::{ClientConnectionState, CloseReason, ResilienceConfig};
use syncverse_sync::crypto::RoomCryptoSession;
use syncverse_sync::invite::{InviteError, RoomInvite};
use syncverse_sync::lan_discovery::{
    LanBeaconPacket, LanRoomScanner, MAX_DISCOVERED_ROOMS_PER_IP,
};
use syncverse_sync::relay::{
    is_relay_virtual_addr, relay_sender_id_from_virtual_addr, room_token_from_room, RelayClient,
    RelayConfig, RelayServer, RelayV2Frame, RelayV2FrameKind, RELAY_DEST_BROADCAST,
    RELAY_V2_HEADER_LEN,
};
use syncverse_sync::upnp::{
    pcp_map_port_with_addr, NatPmpError, PcpError, PortMapConfig, PortMapError, UpnpError,
    UpnpMappingGuard, PCP_OPCODE_MAP, PCP_PACKET_LEN, PCP_PROTO_UDP, PCP_VERSION,
};
use syncverse_sync::wire::{
    ByeReason, HelloStatus, HostHandoffPayload, ModerationAction, PacketPayload,
    PeerControlAction, PlaylistStatePayload, SharedPlaylistItem, WirePacket,
    MAX_PLAYLIST_UDP_WIRE_BYTES,
};
use syncverse_sync::{ClientNode, HostServer};

const LO: &str = "127.0.0.1:0";

fn free_udp_port() -> u16 {
    UdpSocket::bind(LO).unwrap().local_addr().unwrap().port()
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

#[test]
fn p0_6_relay_multi_peer_isolation_ban_safety_unicast_and_anti_spoof() {
    let mut relay =
        RelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let relay_addr = relay.local_addr().unwrap();
    let room = "v20-relay-isolation";
    let token = room_token_from_room(room);
    let crypto = Arc::new(RoomCryptoSession::from_password(room, "super-secret").unwrap());

    let mut host = HostServer::bind(LO)
        .unwrap()
        .with_crypto(Some(Arc::clone(&crypto)))
        .with_resilience(ResilienceConfig::fast());
    host.set_relay(Some((relay_addr, token)));
    host.send_relay_register().unwrap();

    // Unreachable direct host address forces 100% of client traffic through SVREL2.
    let unreachable: SocketAddr = format!("127.0.0.1:{}", free_udp_port()).parse().unwrap();

    let mut alice = ClientNode::bind(LO, unreachable, 0)
        .unwrap()
        .with_crypto(Some(Arc::clone(&crypto)))
        .with_resilience(ResilienceConfig::fast());
    alice.set_relay(Some((relay_addr, token)));
    alice.set_relay_active(true);
    alice.send_relay_register().unwrap();

    let mut bob = ClientNode::bind(LO, unreachable, 0)
        .unwrap()
        .with_crypto(Some(Arc::clone(&crypto)))
        .with_resilience(ResilienceConfig::fast());
    bob.set_relay(Some((relay_addr, token)));
    bob.set_relay_active(true);
    bob.send_relay_register().unwrap();

    // Wait for all 3 peers (host + alice + bob) to register on the relay.
    let reg_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < reg_deadline && relay.peer_count(&token) < 3 {
        relay.poll_once().unwrap();
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(relay.peer_count(&token), 3);

    alice.begin_join("Alice");
    bob.begin_join("Bob");
    assert!(
        pump_relayed_until(
            &mut relay,
            &mut host,
            &mut [&mut alice, &mut bob],
            Duration::from_secs(3),
            |h, cs| h.clients().len() == 2 && cs[0].is_connected() && cs[1].is_connected(),
        ),
        "both relayed clients must connect with distinct sessions"
    );

    // Every relayed peer must have a unique synthesized virtual SocketAddr (never relay_addr).
    let addrs: Vec<SocketAddr> = host.clients().keys().copied().collect();
    assert_eq!(addrs.len(), 2);
    assert_ne!(addrs[0], addrs[1]);
    assert_ne!(addrs[0].ip(), addrs[1].ip());
    for addr in &addrs {
        assert!(is_relay_virtual_addr(*addr));
        assert_ne!(addr.ip(), relay_addr.ip());
        assert!(relay_sender_id_from_virtual_addr(*addr).is_some());
    }

    // Banning Alice over the relay MUST NOT ban Bob or the relay server's IP.
    let banned = host.ban_peer("Alice", "relay test ban");
    assert!(banned.is_some());
    assert_eq!(host.clients().len(), 1);
    assert!(
        pump_relayed_until(
            &mut relay,
            &mut host,
            &mut [&mut alice, &mut bob],
            Duration::from_secs(2),
            |_h, cs| cs[0].connection_state() == ClientConnectionState::Closed(CloseReason::Banned),
        ),
        "Alice must receive unicast Bye(Banned)"
    );
    // Bob must still be connected and must NOT have received Alice's Bye(Banned) or ModerationNotice(Banned).
    assert!(bob.is_connected(), "banning Alice must never disconnect Bob");
    assert!(
        bob.poll_moderation_notices().is_empty(),
        "unicast ModerationNotice(Banned) for Alice must never leak to Bob"
    );

    // Host broadcasts a new RoomState: Bob must still receive it over the relay.
    host.set_media_state(42_000, 1.0, false);
    host.broadcast_room_state().unwrap();
    assert!(
        pump_relayed_until(
            &mut relay,
            &mut host,
            &mut [&mut bob],
            Duration::from_secs(2),
            |_h, cs| cs[0]
                .latest_room_state()
                .is_some_and(|r| r.tau_ref_media_ms == 42_000),
        ),
        "Bob must continue receiving host broadcasts after Alice is banned"
    );

    // A 3rd relayed peer (Charlie) can still join through the SAME relay IP!
    let mut charlie = ClientNode::bind(LO, unreachable, 0)
        .unwrap()
        .with_crypto(Some(Arc::clone(&crypto)))
        .with_resilience(ResilienceConfig::fast());
    charlie.set_relay(Some((relay_addr, token)));
    charlie.set_relay_active(true);
    charlie.send_relay_register().unwrap();
    charlie.begin_join("Charlie");
    assert!(
        pump_relayed_until(
            &mut relay,
            &mut host,
            &mut [&mut bob, &mut charlie],
            Duration::from_secs(3),
            |h, cs| h.clients().len() == 2 && cs[1].is_connected(),
        ),
        "Charlie must be able to join via the same relay after Alice was banned"
    );

    // Peer-to-peer host impersonation defense:
    // A malicious peer socket possessing the room encryption key sends spoofed host packets
    // (RoomStateBroadcast, BarrierPrepare, HostHandoff, ModerationNotice, Bye) through the relay.
    let attacker_sock = UdpSocket::bind(LO).unwrap();
    let attacker_relay = RelayClient::new(relay_addr, token);
    attacker_relay.send_register_v2(&attacker_sock).unwrap();
    relay.poll_once().unwrap();

    let forged_packets = [
        WirePacket::room_state(999, 999_999, 65536, 999_999, true),
        WirePacket::barrier_prepare(77, 999_999, 100, false),
        WirePacket::host_handoff(HostHandoffPayload {
            target_client_id: 99,
            target_addr: "127.0.0.1:9999".parse().unwrap(),
            ref_media_pts_ms: 0,
            target_speed_q16: 65536,
            is_paused: true,
            room_sequence: 1000,
            host_epoch: 123,
        }),
        WirePacket::moderation_notice(ModerationAction::RoomLocked, 0, "hijack"),
        WirePacket::bye(ByeReason::HostClosed, 0),
    ];
    for pkt in &forged_packets {
        let ct = pkt.to_encrypted_bytes(&crypto).unwrap();
        // Attacker even tries to forge sender_id = 1 in the raw SVREL2 header: RelayServer
        // MUST overwrite sender_id with the attacker's own peer_id!
        let spoof_frame = RelayV2Frame::new_data(token, 1, RELAY_DEST_BROADCAST, ct).encode();
        assert!(spoof_frame.len() >= RELAY_V2_HEADER_LEN);
        attacker_sock.send_to(&spoof_frame, relay_addr).unwrap();
    }

    // Pump so Bob and Charlie process all relayed datagrams.
    pump_relayed_until(
        &mut relay,
        &mut host,
        &mut [&mut bob, &mut charlie],
        Duration::from_millis(120),
        |_, _| false,
    );

    // Bob and Charlie must have rejected EVERY forged host packet!
    assert!(bob.is_connected(), "forged Bye(HostClosed) must be rejected");
    assert!(
        charlie.is_connected(),
        "forged Bye(HostClosed) must be rejected"
    );
    assert_eq!(
        bob.latest_room_state().map(|r| r.tau_ref_media_ms),
        Some(42_000),
        "forged RoomStateBroadcast must be ignored"
    );
    assert!(
        bob.scheduled_unpause_local_ms().is_none(),
        "forged BarrierPrepare must be ignored"
    );
    assert!(
        bob.poll_host_handoff().is_none(),
        "forged HostHandoff must be ignored"
    );
    assert!(
        !bob.is_room_locked(),
        "forged ModerationNotice(RoomLocked) must be ignored"
    );
    assert!(bob.poll_moderation_notices().is_empty());

    // Direct SVREL2 unicast routing verification: packet addressed to peer A never reaches peer B.
    let p_a = UdpSocket::bind(LO).unwrap();
    let p_b = UdpSocket::bind(LO).unwrap();
    let p_sender = UdpSocket::bind(LO).unwrap();
    p_a.set_read_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    p_b.set_read_timeout(Some(Duration::from_millis(80)))
        .unwrap();
    let u_token = room_token_from_room("unicast-verify-room");
    let rc = RelayClient::new(relay_addr, u_token);
    rc.send_register_v2(&p_a).unwrap();
    rc.send_register_v2(&p_b).unwrap();
    rc.send_register_v2(&p_sender).unwrap();
    let d = Instant::now() + Duration::from_secs(1);
    while Instant::now() < d && relay.peer_count(&u_token) < 3 {
        relay.poll_once().unwrap();
        thread::sleep(Duration::from_millis(1));
    }
    let mut buf = [0u8; 256];
    let (n_a, _) = p_a.recv_from(&mut buf).expect("p_a must get RegisterAck");
    let (kind_a, _, _, id_a, _) = RelayV2Frame::decode_slice(&buf[..n_a]).unwrap();
    assert_eq!(kind_a, RelayV2FrameKind::RegisterAck);
    assert_ne!(id_a, 0);
    let _ = p_b.recv_from(&mut buf).expect("p_b must get RegisterAck");

    rc.send_data_v2(&p_sender, id_a, b"private-for-a").unwrap();
    relay.poll_once().unwrap();
    let (n_recv, _) = p_a
        .recv_from(&mut buf)
        .expect("p_a must receive unicast data");
    assert_eq!(
        rc.unwrap_routed_data(&buf[..n_recv]).unwrap().map(|(_, dest, pl)| (dest, pl)),
        Some((id_a, b"private-for-a".as_slice()))
    );
    assert!(
        p_b.recv_from(&mut buf).is_err(),
        "unicast SVREL2 frame to peer A must never leak to peer B"
    );
}

#[test]
fn p0_7_implicit_join_blocked_when_room_locked_or_username_banned() {
    let mut host = HostServer::bind(LO).unwrap();
    let host_addr = host.local_addr().unwrap();

    // 1. Room locked: unjoined peer sending non-Hello packets gets Bye(NotJoined) and is never added.
    host.set_room_locked(true);
    let rogue = UdpSocket::bind(LO).unwrap();
    rogue
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();

    rogue
        .send_to(&WirePacket::ntp_request(1, 100).to_bytes(), host_addr)
        .unwrap();
    rogue
        .send_to(
            &WirePacket::chat_message(1, 1, 1, b"sneaky-locked".to_vec()).to_bytes(),
            host_addr,
        )
        .unwrap();
    rogue
        .send_to(
            &WirePacket::peer_status(99, true, true, 1000, 100, "Intruder", "f.mkv").to_bytes(),
            host_addr,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    while host.poll_and_process().unwrap().is_some() {}

    assert!(
        host.clients().is_empty(),
        "locked room must never implicitly register unjoined peers"
    );
    assert!(host.poll_chat_messages().is_empty());

    let mut buf = [0u8; 2048];
    let (n, _) = rogue
        .recv_from(&mut buf)
        .expect("host must answer rejected implicit join with Bye(NotJoined)");
    let reply = WirePacket::from_bytes(&buf[..n]).unwrap();
    assert!(matches!(
        reply.payload,
        PacketPayload::Bye(b) if b.reason == ByeReason::NotJoined
    ));
    // Drain any remaining NotJoined replies.
    rogue.set_nonblocking(true).unwrap();
    while rogue.recv_from(&mut buf).is_ok() {}
    rogue.set_nonblocking(false).unwrap();

    // 2. Room unlocked, but username banlist non-empty: implicit join still blocked!
    host.set_room_locked(false);
    assert!(host.ban_username("TrollUser"));

    rogue
        .send_to(
            &WirePacket::peer_status(55, true, true, 1000, 100, "TrollUser", "x.mkv").to_bytes(),
            host_addr,
        )
        .unwrap();
    rogue
        .send_to(
            &WirePacket::chat_message(2, 2, 2, b"banned-chat".to_vec()).to_bytes(),
            host_addr,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    while host.poll_and_process().unwrap().is_some() {}

    assert!(
        host.clients().is_empty(),
        "room with active username bans must never implicitly register unjoined peers"
    );
    assert!(host.poll_chat_messages().is_empty());

    let (n2, _) = rogue
        .recv_from(&mut buf)
        .expect("host must reply Bye(NotJoined) when username banlist is active");
    let reply2 = WirePacket::from_bytes(&buf[..n2]).unwrap();
    assert!(matches!(
        reply2.payload,
        PacketPayload::Bye(b) if b.reason == ByeReason::NotJoined
    ));
}

#[test]
fn p0_8_peer_status_cannot_hijack_dj_username_and_active_peer_cannot_be_ghost_kicked() {
    // Part A: PeerStatus cannot overwrite client.username after Hello to hijack DJ lock.
    let mut host = HostServer::bind(LO)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    let host_addr = host.local_addr().unwrap();

    let mut alice = ClientNode::bind(LO, host_addr, 0)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    let mut mallory = ClientNode::bind(LO, host_addr, 0)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    let alice_addr = alice.local_addr().unwrap();
    let mallory_addr = mallory.local_addr().unwrap();

    alice.begin_join("Alice");
    mallory.begin_join("Mallory");
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut alice, &mut mallory],
        Duration::from_secs(2),
        |h, cs| h.clients().len() == 2 && cs[0].is_connected() && cs[1].is_connected(),
    ));

    host.set_host_locked(true);
    host.allow_dj("alice");
    assert!(host.can_peer_control(alice_addr));
    assert!(!host.can_peer_control(mallory_addr));

    // Mallory sends PeerStatus attempting to rename herself to "Alice".
    let mallory_id = mallory.client_id();
    mallory
        .send_peer_status(true, true, 60_000, 1024, "Alice", "fake.mkv")
        .unwrap();
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut alice, &mut mallory],
        Duration::from_secs(1),
        |_, cs| cs[0].get_peer_status(mallory_id).is_some(),
    ));

    // Host must preserve Mallory's immutable Hello username and deny DJ control!
    assert_eq!(host.clients()[&mallory_addr].username, "Mallory");
    assert!(!host.can_peer_control(mallory_addr));
    assert_eq!(
        alice
            .get_peer_status(mallory.client_id())
            .unwrap()
            .username,
        "Mallory",
        "relayed PeerStatus must carry immutable host-authenticated username"
    );

    mallory
        .send_peer_control(PeerControlAction::Pause, 0, 1.0)
        .unwrap();
    pump_direct_until(
        &mut host,
        &mut [&mut alice, &mut mallory],
        Duration::from_millis(80),
        |_, _| false,
    );
    assert!(
        host.poll_peer_controls().is_empty(),
        "Mallory must not seize DJ privileges via PeerStatus username spoof"
    );

    // Part B: Active peer cannot be ghost-kicked by a Hello with the same username from a
    // different IP (tested deterministically via SVREL2 distinct virtual IPs).
    let mut relay =
        RelayServer::bind("127.0.0.1:0".parse().unwrap(), RelayConfig::default()).unwrap();
    let relay_addr = relay.local_addr().unwrap();
    let token = room_token_from_room("ghost-kick-defense");

    let mut r_host = HostServer::bind(LO)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    r_host.set_max_clients(1);
    r_host.set_host_locked(true);
    r_host.allow_dj("alice");
    r_host.set_relay(Some((relay_addr, token)));
    r_host.send_relay_register().unwrap();

    let unreachable: SocketAddr = format!("127.0.0.1:{}", free_udp_port()).parse().unwrap();
    let mut legit = ClientNode::bind(LO, unreachable, 0)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    legit.set_relay(Some((relay_addr, token)));
    legit.set_relay_active(true);
    legit.send_relay_register().unwrap();

    let mut attacker = ClientNode::bind(LO, unreachable, 0)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    attacker.set_relay(Some((relay_addr, token)));
    attacker.set_relay_active(true);
    attacker.send_relay_register().unwrap();

    let d = Instant::now() + Duration::from_secs(2);
    while Instant::now() < d && relay.peer_count(&token) < 3 {
        relay.poll_once().unwrap();
        thread::sleep(Duration::from_millis(1));
    }

    legit.begin_join("Alice");
    assert!(pump_relayed_until(
        &mut relay,
        &mut r_host,
        &mut [&mut legit],
        Duration::from_secs(2),
        |h, cs| h.clients().len() == 1 && cs[0].is_connected(),
    ));
    let legit_vaddr = *r_host.clients().keys().next().unwrap();

    // Attacker on a different IP sends Hello("aLiCe") while Alice is active (max_clients = 1).
    // Alice MUST NOT be evicted; attacker must get HostFull!
    attacker.begin_join("aLiCe");
    assert!(
        pump_relayed_until(
            &mut relay,
            &mut r_host,
            &mut [&mut legit, &mut attacker],
            Duration::from_secs(2),
            |_h, cs| matches!(cs[1].connection_state(), ClientConnectionState::Failed(_)),
        ),
        "attacker from different IP must fail with HostFull instead of ghost-kicking active Alice"
    );
    assert!(r_host.clients().contains_key(&legit_vaddr));
    assert!(r_host.drain_departed_peers().is_empty());

    // Even when max_clients = 2, attacker from different IP does NOT evict Alice and gets
    // a disambiguated username so attacker cannot hijack Alice's DJ permission!
    r_host.set_max_clients(2);
    attacker.begin_join("aLiCe");
    assert!(pump_relayed_until(
        &mut relay,
        &mut r_host,
        &mut [&mut legit, &mut attacker],
        Duration::from_secs(2),
        |h, cs| h.clients().len() == 2 && cs[1].is_connected(),
    ));
    assert!(r_host.clients().contains_key(&legit_vaddr));
    assert!(r_host.drain_departed_peers().is_empty());
    let attacker_vaddr = *r_host
        .clients()
        .keys()
        .find(|&&a| a != legit_vaddr)
        .unwrap();
    assert_ne!(
        r_host.clients()[&attacker_vaddr].username.to_lowercase(),
        "alice"
    );
    assert!(r_host.can_peer_control(legit_vaddr));
    assert!(!r_host.can_peer_control(attacker_vaddr));
}

#[test]
fn p1_7_forged_hello_ack_ignored_and_reconnecting_terminates_on_locked_or_banned() {
    // Part A: Forged HelloAck(AuthFailed) with wrong nonce must be ignored.
    let fake_host = UdpSocket::bind(LO).unwrap();
    let fake_host_addr = fake_host.local_addr().unwrap();
    let mut client = ClientNode::bind(LO, fake_host_addr, 1)
        .unwrap()
        .with_resilience(ResilienceConfig::fast());
    let client_addr = client.local_addr().unwrap();

    client.begin_join("Alice");
    assert_eq!(client.connection_state(), ClientConnectionState::Connecting);

    // Send forged rejections with wrong nonces (0 and 0xBAD0_C0DE).
    fake_host
        .send_to(
            &WirePacket::hello_ack(0, HelloStatus::AuthFailed, 0, 1).to_bytes(),
            client_addr,
        )
        .unwrap();
    fake_host
        .send_to(
            &WirePacket::hello_ack(0xBAD0_C0DE, HelloStatus::Banned, 0, 1).to_bytes(),
            client_addr,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(20));
    while client.poll_and_process().unwrap().is_some() {}

    assert_eq!(
        client.connection_state(),
        ClientConnectionState::Connecting,
        "forged HelloAck rejections with mismatched nonce must be ignored"
    );
    assert_eq!(client.last_hello_reject_status(), None);

    // Part B: While Reconnecting, stray RoomStateBroadcast must NOT exit Reconnecting,
    // and HelloStatus::RoomLocked / HelloStatus::Banned must terminate immediately!
    for (lock_room, expected_status) in [
        (true, HelloStatus::RoomLocked),
        (false, HelloStatus::Banned),
    ] {
        let mut host = HostServer::bind(LO)
            .unwrap()
            .with_resilience(ResilienceConfig::fast());
        let host_addr = host.local_addr().unwrap();
        let mut peer = ClientNode::bind(LO, host_addr, 0)
            .unwrap()
            .with_resilience(ResilienceConfig::fast());

        peer.begin_join("RejoinPeer");
        assert!(pump_direct_until(
            &mut host,
            &mut [&mut peer],
            Duration::from_secs(2),
            |h, cs| h.clients().len() == 1 && cs[0].is_connected(),
        ));

        // Blackhole inbound traffic until client enters Reconnecting.
        let blackhole = Arc::new(AtomicBool::new(true));
        let bh = Arc::clone(&blackhole);
        peer.set_datagram_interceptor(Some(Box::new(move |_, _| bh.load(Ordering::Relaxed))));
        let d = Instant::now() + Duration::from_secs(2);
        while Instant::now() < d && !peer.is_link_stale() {
            let _ = peer.poll_and_process();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            matches!(
                peer.connection_state(),
                ClientConnectionState::Reconnecting { .. }
            ),
            "client must enter Reconnecting after silence timeout"
        );

        // Unblock only a stray RoomStateBroadcast: non-legacy client must STAY Reconnecting!
        blackhole.store(false, Ordering::Relaxed);
        host.set_media_state(7777, 1.0, false);
        host.broadcast_room_state().unwrap();
        thread::sleep(Duration::from_millis(20));
        while peer.poll_and_process().unwrap().is_some() {}
        assert!(
            matches!(
                peer.connection_state(),
                ClientConnectionState::Reconnecting { .. }
            ),
            "stray RoomStateBroadcast must not exit Reconnecting without HelloAck"
        );

        // Replace host on the same port with a fresh host that is either locked or bans the user.
        drop(host);
        let mut host2 = HostServer::bind(host_addr)
            .unwrap()
            .with_resilience(ResilienceConfig::fast());
        if lock_room {
            host2.set_room_locked(true);
        } else {
            host2.ban_username("RejoinPeer");
        }

        let start = Instant::now();
        let terminated = pump_direct_until(
            &mut host2,
            &mut [&mut peer],
            Duration::from_secs(2),
            |_h, cs| matches!(cs[0].connection_state(), ClientConnectionState::Failed(_)),
        );
        assert!(
            terminated,
            "Reconnecting client must fail immediately on {expected_status:?} (state={:?})",
            peer.connection_state()
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "must terminate immediately instead of retrying until reconnect_give_up_after"
        );
        assert_eq!(peer.last_hello_reject_status(), Some(expected_status));
    }
}

#[test]
fn p1_8_client_barrier_disarmed_on_host_pause_room_state_broadcast() {
    let mut host = HostServer::bind(LO).unwrap();
    let host_addr = host.local_addr().unwrap();
    let mut client = ClientNode::bind(LO, host_addr, 1).unwrap();

    client.begin_join("Alice");
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(2),
        |h, cs| h.clients().len() == 1 && cs[0].is_connected(),
    ));

    // Seed NTP clock offset so client accepts BarrierPrepare.
    client.send_ntp_probe().unwrap();
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(2),
        |_h, cs| cs[0].filtered_offset_nanos().is_some(),
    ));

    // Host initiates BarrierPrepare (far enough in the future that it won't fire during the test).
    host.set_media_state(15_000, 1.0, true);
    let _target = host.prepare_barrier_unpause(5_000).unwrap();
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(2),
        |_h, cs| cs[0].scheduled_unpause_local_ms().is_some(),
    ));

    // Host cancels barrier and broadcasts paused RoomStateBroadcast.
    host.reset_barrier();
    host.set_media_state(15_000, 1.0, true);
    host.broadcast_room_state().unwrap();
    assert!(
        pump_direct_until(
            &mut host,
            &mut [&mut client],
            Duration::from_secs(2),
            |_h, cs| cs[0].scheduled_unpause_local_ms().is_none(),
        ),
        "paused RoomStateBroadcast must disarm pending client barrier countdown immediately"
    );
    assert!(client.scheduled_unpause_local_ms().is_none());
}

#[test]
fn p1_9_invite_fragment_pass_alias_relay_validation_and_ipv6_zone() {
    // `#fragment` stripped + `?pass=` alias accepted + valid relay validated.
    let inv = RoomInvite::decode(
        "syncverse://203.0.113.5:7777/cinema?pass=s3cr3t&relay=relay.example.com:7778#watch-now",
    )
    .expect("valid invite with ?pass= and #fragment");
    assert_eq!(inv.host, "203.0.113.5");
    assert_eq!(inv.port, 7777);
    assert_eq!(inv.room, "cinema");
    assert_eq!(inv.password.as_deref(), Some("s3cr3t"));
    assert_eq!(inv.relay.as_deref(), Some("relay.example.com:7778"));

    // `#fragment` directly on path without query.
    let inv_frag = RoomInvite::decode("syncverse://203.0.113.5:7777/movie-room#intro").unwrap();
    assert_eq!(inv_frag.room, "movie-room");
    assert_eq!(inv_frag.password, None);

    // Percent-encoded IPv6 zone ID (RFC 6874) decode + encode roundtrip.
    let inv_zone = RoomInvite::decode("syncverse://[fe80::1%25eth0]:7777/lan-room#top").unwrap();
    assert_eq!(inv_zone.host, "fe80::1%eth0");
    assert_eq!(inv_zone.port, 7777);
    assert_eq!(inv_zone.room, "lan-room");
    let reencoded = inv_zone.encode();
    assert_eq!(reencoded, "syncverse://[fe80::1%25eth0]:7777/lan-room");
    assert_eq!(RoomInvite::decode(&reencoded).unwrap(), inv_zone);

    // Invalid relay endpoints must be rejected.
    for bad in [
        "syncverse://203.0.113.5:7777/room?relay=no-port",
        "syncverse://203.0.113.5:7777/room?relay=relay.example.com:0",
        "syncverse://203.0.113.5:7777/room?relay=%5B2001:db8::1",
        "syncverse://203.0.113.5:7777/room?relay=evil/path:7778",
    ] {
        assert!(
            matches!(
                RoomInvite::decode(bad),
                Err(InviteError::InvalidHost | InviteError::InvalidPort)
            ),
            "expected invalid relay error for {bad}"
        );
    }
}

#[test]
fn p1_9_lan_scanner_caps_rooms_per_ip() {
    let mut scanner = LanRoomScanner::bind_addr(
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        Duration::from_secs(30),
    )
    .unwrap();
    let scanner_addr = scanner.local_addr().unwrap();
    let sender = UdpSocket::bind(LO).unwrap();
    let now = Instant::now();

    // Flood 20 distinct host ports from the same source IP (127.0.0.1).
    for port in 19001u16..=19020 {
        let beacon = LanBeaconPacket::new(
            port,
            1,
            false,
            false,
            false,
            format!("host-{port}"),
            "film.mkv",
        );
        sender.send_to(&beacon.encode(), scanner_addr).unwrap();
    }
    thread::sleep(Duration::from_millis(20));
    scanner.poll(now);

    assert_eq!(
        scanner.room_count(),
        MAX_DISCOVERED_ROOMS_PER_IP,
        "LanRoomScanner must enforce MAX_DISCOVERED_ROOMS_PER_IP ({MAX_DISCOVERED_ROOMS_PER_IP})"
    );

    // Refreshing an existing room within the cap still succeeds.
    let existing_port = scanner.rooms()[0].host_port;
    let updated = LanBeaconPacket::new(existing_port, 9, true, false, false, "updated", "new.mkv");
    sender.send_to(&updated.encode(), scanner_addr).unwrap();
    thread::sleep(Duration::from_millis(15));
    scanner.poll(now + Duration::from_secs(1));
    assert_eq!(scanner.room_count(), MAX_DISCOVERED_ROOMS_PER_IP);
    assert!(scanner
        .rooms()
        .iter()
        .any(|r| r.host_port == existing_port && r.peer_count == 9));
}

#[test]
fn p1_9_snapshot_rate_limit_unsolicited_ntp_playlist_cap_and_crypto_lru() {
    // 1. RequestSyncSnapshot per-peer rate limit (500ms cooldown) & unsolicited NTP rejection.
    let mut host = HostServer::bind(LO).unwrap();
    let host_addr = host.local_addr().unwrap();
    let mut client = ClientNode::bind(LO, host_addr, 1).unwrap();

    client.begin_join("Alice");
    assert!(pump_direct_until(
        &mut host,
        &mut [&mut client],
        Duration::from_secs(2),
        |h, cs| h.clients().len() == 1 && cs[0].is_connected(),
    ));
    // Populate 5 chat replay items on host so each welcome sends >= 6 packets.
    for i in 0..5 {
        let _ = host.broadcast_chat_message(format!("msg-{i}").as_bytes());
    }
    // Drain initial broadcasts from client.
    thread::sleep(Duration::from_millis(20));
    while client.poll_and_process().unwrap().is_some() {}
    let _ = client.poll_chat_messages();

    // Send 8 rapid RequestSyncSnapshot packets within < 20ms.
    for _ in 0..8 {
        client.request_sync_snapshot().unwrap();
    }
    thread::sleep(Duration::from_millis(30));
    while host.poll_and_process().unwrap().is_some() {}
    thread::sleep(Duration::from_millis(30));
    while client.poll_and_process().unwrap().is_some() {}

    // Only ONE welcome burst (5 replayed chat messages) must have been sent, not 8 * 5 = 40!
    let replayed = client.poll_chat_messages();
    assert_eq!(
        replayed.len(),
        5,
        "RequestSyncSnapshot flood must be throttled to 1 welcome burst per cooldown (got {} msgs)",
        replayed.len()
    );

    // 2. Unsolicited NtpProbeResponse (unknown probe_id) must be dropped by ClientNode.
    let fake_host = UdpSocket::bind(LO).unwrap();
    let mut ntp_client = ClientNode::bind(LO, fake_host.local_addr().unwrap(), 2).unwrap();
    let ntp_client_addr = ntp_client.local_addr().unwrap();
    fake_host
        .send_to(
            &WirePacket::ntp_response(99_999, 1_000_000, 2_000_000, 2_000_100).to_bytes(),
            ntp_client_addr,
        )
        .unwrap();
    thread::sleep(Duration::from_millis(15));
    while ntp_client.poll_and_process().unwrap().is_some() {}
    assert_eq!(
        ntp_client.ntp_accepted_count(),
        0,
        "unsolicited NtpProbeResponse with unknown probe_id must never be accepted"
    );
    assert!(ntp_client.filtered_offset_nanos().is_none());

    // 3. Oversized PlaylistState truncates cleanly under MAX_PLAYLIST_UDP_WIRE_BYTES and
    // transfers over real UDP without silent truncation/drop.
    let big_items: Vec<SharedPlaylistItem> = (0..180)
        .map(|i| SharedPlaylistItem {
            title: format!("Episode_{i:03}_{}", "X".repeat(80)),
            duration_ms: 1_800_000,
            media_hash: [i as u8; 32],
        })
        .collect();
    let big_playlist = PlaylistStatePayload {
        version: 42,
        active_index: 150,
        items: big_items,
    };
    assert!(big_playlist.encoded_wire_len() > 20_000);
    let truncated = big_playlist.truncated_to_wire_budget(MAX_PLAYLIST_UDP_WIRE_BYTES);
    assert!(truncated.encoded_wire_len() <= MAX_PLAYLIST_UDP_WIRE_BYTES);
    assert!(!truncated.items.is_empty());
    assert!((truncated.active_index as usize) < truncated.items.len());

    host.set_shared_playlist(Some(big_playlist));
    host.broadcast_playlist_state().unwrap();
    assert!(
        pump_direct_until(
            &mut host,
            &mut [&mut client],
            Duration::from_secs(2),
            |_h, cs| cs[0]
                .latest_shared_playlist()
                .is_some_and(|p| p.version == 42),
        ),
        "oversized PlaylistState must truncate cleanly and arrive intact over UDP"
    );
    let received_pl = client.latest_shared_playlist().unwrap();
    assert!(received_pl.encoded_wire_len() <= MAX_PLAYLIST_UDP_WIRE_BYTES);
}

#[test]
fn p1_9_upnp_http_cap_ssdp_location_validation_and_pcp_nonce_cgnat() {
    // 1. SSDP LOCATION pointing to a public non-responder IP must be rejected (anti-SSRF).
    {
        let ssdp = UdpSocket::bind(LO).unwrap();
        ssdp.set_nonblocking(true).unwrap();
        let ssdp_addr = ssdp.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(Barrier::new(2));
        let (sp, r) = (Arc::clone(&stop), Arc::clone(&ready));
        let handle = thread::spawn(move || {
            r.wait();
            let mut buf = [0u8; 1024];
            while !sp.load(Ordering::Acquire) {
                let mut drained = false;
                loop {
                    match ssdp.recv_from(&mut buf) {
                        Ok((_, from)) => {
                            drained = true;
                            let reply =
                                "HTTP/1.1 200 OK\r\nLOCATION: http://203.0.113.99:80/root.xml\r\n\r\n";
                            let _ = ssdp.send_to(reply.as_bytes(), from);
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
                if !drained {
                    thread::sleep(Duration::from_millis(2));
                }
            }
        });
        ready.wait();

        let cfg = PortMapConfig {
            ssdp_addr: ssdp_addr.to_string(),
            discovery_timeout: Duration::from_millis(250),
            http_timeout: Duration::from_millis(250),
            try_natpmp: false,
            ..PortMapConfig::default()
        };
        let err = UpnpMappingGuard::try_map_port(7201, &cfg)
            .err()
            .expect("external SSDP LOCATION must be rejected");
        stop.store(true, Ordering::Release);
        let _ = handle.join();
        assert!(
            matches!(err, PortMapError::Upnp(UpnpError::InvalidResponse(_))),
            "expected InvalidResponse for external SSDP LOCATION, got {err:?}"
        );
    }

    // 2. Oversized HTTP response (> 256 KiB) from fake IGD is bounded and rejected cleanly.
    {
        let listener = TcpListener::bind(LO).unwrap();
        listener.set_nonblocking(true).unwrap();
        let http_addr = listener.local_addr().unwrap();
        let ssdp = UdpSocket::bind(LO).unwrap();
        ssdp.set_nonblocking(true).unwrap();
        let ssdp_addr = ssdp.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(Barrier::new(3));

        let (sp_http, r_http) = (Arc::clone(&stop), Arc::clone(&ready));
        let http_handle = thread::spawn(move || {
            r_http.wait();
            let big_body = vec![b'A'; 320 * 1024];
            while !sp_http.load(Ordering::Acquire) {
                if let Ok((mut s, _)) = listener.accept() {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                    let mut req = [0u8; 512];
                    let _ = s.read(&mut req);
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                    let _ = s.write_all(&big_body);
                } else {
                    thread::sleep(Duration::from_millis(2));
                }
            }
        });
        let (sp_ssdp, r_ssdp) = (Arc::clone(&stop), Arc::clone(&ready));
        let ssdp_handle = thread::spawn(move || {
            r_ssdp.wait();
            let mut buf = [0u8; 1024];
            while !sp_ssdp.load(Ordering::Acquire) {
                let mut drained = false;
                loop {
                    match ssdp.recv_from(&mut buf) {
                        Ok((_, from)) => {
                            drained = true;
                            let reply = format!(
                                "HTTP/1.1 200 OK\r\nLOCATION: http://{http_addr}/root.xml\r\n\r\n"
                            );
                            let _ = ssdp.send_to(reply.as_bytes(), from);
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
                if !drained {
                    thread::sleep(Duration::from_millis(2));
                }
            }
        });
        ready.wait();

        let cfg = PortMapConfig {
            ssdp_addr: ssdp_addr.to_string(),
            discovery_timeout: Duration::from_millis(300),
            http_timeout: Duration::from_millis(500),
            try_natpmp: false,
            ..PortMapConfig::default()
        };
        let err = UpnpMappingGuard::try_map_port(7202, &cfg)
            .err()
            .expect("oversized HTTP response must fail cleanly");
        stop.store(true, Ordering::Release);
        let _ = http_handle.join();
        let _ = ssdp_handle.join();
        assert!(
            matches!(err, PortMapError::Upnp(UpnpError::InvalidResponse(_))),
            "expected InvalidResponse for >256 KiB IGD response, got {err:?}"
        );
    }

    // 3. PCP nonce-mismatch retry loop + CGNAT NonRoutableExternalIp preserved by try_map_port.
    {
        let pcp = UdpSocket::bind(LO).unwrap();
        pcp.set_nonblocking(true).unwrap();
        let pcp_addr = pcp.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(Barrier::new(2));
        let (sp, r) = (Arc::clone(&stop), Arc::clone(&ready));

        let handle = thread::spawn(move || {
            r.wait();
            let mut buf = [0u8; 128];
            while !sp.load(Ordering::Acquire) {
                let mut drained = false;
                loop {
                    let (n, from) = match pcp.recv_from(&mut buf) {
                        Ok(pair) => {
                            drained = true;
                            pair
                        }
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    };
                    if n < PCP_PACKET_LEN || buf[0] != PCP_VERSION || buf[1] != PCP_OPCODE_MAP {
                        continue;
                    }
                    let req_nonce = &buf[24..36];
                    let internal_port = &buf[40..42];

                    // First send a stale/wrong-nonce PCP response to verify client loops on mismatch!
                    let mut wrong = [0u8; PCP_PACKET_LEN];
                    wrong[0] = PCP_VERSION;
                    wrong[1] = 0x80 | PCP_OPCODE_MAP;
                    wrong[4..8].copy_from_slice(&3600u32.to_be_bytes());
                    wrong[24..36].copy_from_slice(&[0xFF; 12]);
                    wrong[36] = PCP_PROTO_UDP;
                    wrong[40..42].copy_from_slice(internal_port);
                    wrong[42..44].copy_from_slice(internal_port);
                    wrong[44..60]
                        .copy_from_slice(&Ipv4Addr::new(100, 64, 10, 1).to_ipv6_mapped().octets());
                    let _ = pcp.send_to(&wrong, from);

                    // Immediately follow with the real matching-nonce CGNAT response (100.64.10.1).
                    let mut good = wrong;
                    good[24..36].copy_from_slice(req_nonce);
                    let _ = pcp.send_to(&good, from);
                }
                if !drained {
                    thread::sleep(Duration::from_millis(2));
                }
            }
        });
        ready.wait();

        let nonce = [0x11; 12];
        let pcp_err = pcp_map_port_with_addr(
            pcp_addr,
            7203,
            7203,
            3600,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            nonce,
            Duration::from_millis(200),
            2,
        )
        .unwrap_err();
        assert!(
            matches!(pcp_err, PcpError::NonRoutableExternalIp { .. }),
            "pcp_map_port_with_addr must ignore wrong-nonce datagram and return CGNAT error, got {pcp_err:?}"
        );

        // UpnpMappingGuard::try_map_port must preserve the PCP CGNAT error instead of masking it!
        let silent_ssdp = UdpSocket::bind(LO).unwrap();
        let cfg = PortMapConfig {
            ssdp_addr: silent_ssdp.local_addr().unwrap().to_string(),
            discovery_timeout: Duration::from_millis(80),
            natpmp_gateway: Some(pcp_addr),
            natpmp_initial_timeout: Duration::from_millis(120),
            natpmp_attempts: 2,
            try_natpmp: true,
            ..PortMapConfig::default()
        };
        let guard_err = UpnpMappingGuard::try_map_port(7203, &cfg)
            .err()
            .expect("CGNAT PCP response must not succeed");
        stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
        assert!(
            matches!(
                guard_err,
                PortMapError::Both {
                    natpmp: NatPmpError::NonRoutableExternalIp { .. },
                    ..
                }
            ),
            "try_map_port must preserve PCP NonRoutableExternalIp (CGNAT), got {guard_err:?}"
        );
    }
}

#[test]
fn p1_9_nat_mux_keepalive_maps_ipv4_target_on_dual_stack_socket() {
    let receiver = UdpSocket::bind(LO).unwrap();
    receiver
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let recv_addr = receiver.local_addr().unwrap();

    let dual = syncverse_sync::bind_dual_stack_udp(0).unwrap();
    let dual_port = dual.local_addr().unwrap().port();
    let mux = syncverse_sync::nat::NatMux::new(Arc::new(dual));
    let _ka = mux.start_keepalive(recv_addr, Duration::from_millis(20));

    let mut buf = [0u8; 64];
    let (n, _) = receiver
        .recv_from(&mut buf)
        .expect("IPv4 peer must receive SVPUNCH1 keepalive from dual-stack socket");
    assert!(
        syncverse_sync::nat::looks_like_punch(&buf[..n]),
        "received datagram must be SVPUNCH1 keepalive"
    );

    // Also verify bidirectional hole-punching between a dual-stack socket and an IPv4 peer.
    let _dual_reader = mux.spawn_reader().unwrap();
    let ipv4_peer = UdpSocket::bind(LO).unwrap();
    let ipv4_addr = ipv4_peer.local_addr().unwrap();
    let peer_mux = syncverse_sync::nat::NatMux::new(Arc::new(ipv4_peer));
    let _peer_reader = peer_mux.spawn_reader().unwrap();
    let dual_as_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), dual_port);
    let punch_cfg = syncverse_sync::PunchConfig {
        interval: Duration::from_millis(25),
        timeout: Duration::from_secs(2),
    };
    let mux_a = mux.clone();
    let t_a = thread::spawn(move || mux_a.punch(ipv4_addr, &punch_cfg));
    let mux_b = peer_mux.clone();
    let t_b = thread::spawn(move || mux_b.punch(dual_as_v4, &punch_cfg));
    assert_eq!(
        t_a.join().unwrap(),
        syncverse_sync::PunchOutcome::Established(ipv4_addr)
    );
    assert_eq!(
        t_b.join().unwrap(),
        syncverse_sync::PunchOutcome::Established(dual_as_v4)
    );
}

