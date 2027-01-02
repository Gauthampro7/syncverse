//! Integration and loopback tests for v1.2.0 sync protocol additions:
//! 1. Synchronized shared playlist queue (`PacketType::PlaylistState = 0x0F`).
//! 2. Pure-Rust RFC 6887 PCP version 2 IPv4 + IPv6 `MAP` client & guard integration.
//! 3. Cross-platform dual-stack UDP bind helper (`bind_dual_stack_udp`).

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use syncverse_common::Crc32;
use syncverse_sync::crypto::RoomCryptoSession;
use syncverse_sync::error::SyncError;
use syncverse_sync::transport::{bind_dual_stack_udp, ClientNode, HostServer};
use syncverse_sync::upnp::{
    decode_pcp_map_response, encode_pcp_map_request, pcp_map_port, pcp_map_port_with_addr,
    PcpError, PortMapConfig, PortMapProtocol, UpnpMappingGuard, PCP_OPCODE_MAP, PCP_PACKET_LEN,
    PCP_PROTO_UDP, PCP_VERSION,
};
use syncverse_sync::wire::{
    PacketPayload, PacketType, PlaylistStatePayload, SharedPlaylistItem, WirePacket, HEADER_LEN,
    MAX_PLAYLIST_ITEMS, MAX_PLAYLIST_TITLE_BYTES,
};

fn sample_item(idx: usize) -> SharedPlaylistItem {
    let mut hash = [0u8; 32];
    hash[0] = (idx & 0xFF) as u8;
    hash[31] = ((idx.wrapping_mul(7)) & 0xFF) as u8;
    SharedPlaylistItem {
        title: format!("Episode {idx:02} — 🎬 テスト"),
        duration_ms: 1_440_000 + idx as u64 * 1000,
        media_hash: hash,
    }
}

#[test]
fn playlist_state_roundtrip_caps_and_utf8_truncation() {
    let playlist = PlaylistStatePayload {
        version: 42,
        active_index: 1,
        items: vec![sample_item(1), sample_item(2), sample_item(3)],
    };
    let pkt = WirePacket::playlist_state(playlist.clone());
    assert_eq!(pkt.packet_type, PacketType::PlaylistState);
    let bytes = pkt.try_to_bytes().expect("serialize playlist");
    assert_eq!(bytes[4], 0x0F);

    let decoded = WirePacket::from_bytes(&bytes).expect("decode playlist");
    assert_eq!(decoded.packet_type, PacketType::PlaylistState);
    assert_eq!(decoded.payload, PacketPayload::PlaylistState(playlist));

    // Empty playlist roundtrip.
    let empty = PlaylistStatePayload {
        version: 0,
        active_index: u32::MAX,
        items: Vec::new(),
    };
    let empty_bytes = WirePacket::playlist_state(empty.clone())
        .try_to_bytes()
        .unwrap();
    assert_eq!(empty_bytes.len(), HEADER_LEN + 14);
    assert_eq!(
        WirePacket::from_bytes(&empty_bytes).unwrap().payload,
        PacketPayload::PlaylistState(empty)
    );

    // Cap at MAX_PLAYLIST_ITEMS (256) entries during serialization.
    let many_items: Vec<SharedPlaylistItem> = (0..270)
        .map(|i| SharedPlaylistItem {
            title: format!("ep{i}"),
            duration_ms: i as u64,
            media_hash: [i as u8; 32],
        })
        .collect();
    let capped_pkt = WirePacket::playlist_state(PlaylistStatePayload {
        version: 7,
        active_index: 0,
        items: many_items,
    });
    let capped_bytes = capped_pkt.try_to_bytes().unwrap();
    match WirePacket::from_bytes(&capped_bytes).unwrap().payload {
        PacketPayload::PlaylistState(pl) => {
            assert_eq!(pl.items.len(), MAX_PLAYLIST_ITEMS);
            assert_eq!(pl.items[255].title, "ep255");
        }
        other => panic!("expected PlaylistState, got {other:?}"),
    }

    // UTF-8 char-boundary truncation of >256-byte CJK and emoji titles.
    let cjk_title = "あ".repeat(100); // 300 bytes -> truncates cleanly to 255 bytes (85 chars)
    let emoji_title = format!("a{}", "🍿".repeat(70)); // 281 bytes -> 1 + 63*4 = 253 bytes
    let long_title_pkt = WirePacket::playlist_state(PlaylistStatePayload {
        version: 9,
        active_index: 0,
        items: vec![
            SharedPlaylistItem {
                title: cjk_title,
                duration_ms: 100,
                media_hash: [1; 32],
            },
            SharedPlaylistItem {
                title: emoji_title,
                duration_ms: 200,
                media_hash: [2; 32],
            },
        ],
    });
    let long_bytes = long_title_pkt.try_to_bytes().unwrap();
    match WirePacket::from_bytes(&long_bytes).unwrap().payload {
        PacketPayload::PlaylistState(pl) => {
            assert!(pl.items[0].title.len() <= MAX_PLAYLIST_TITLE_BYTES);
            assert_eq!(pl.items[0].title.len(), 255);
            assert!(pl.items[1].title.len() <= MAX_PLAYLIST_TITLE_BYTES);
            assert_eq!(pl.items[1].title.len(), 253);
        }
        other => panic!("expected PlaylistState, got {other:?}"),
    }
}

#[test]
fn playlist_state_rejects_malformed_and_oversized_wire_inputs() {
    // Too short (< 14 bytes).
    assert!(matches!(
        PacketPayload::deserialize(PacketType::PlaylistState, &[0u8; 10]),
        Err(SyncError::MalformedPayload(_))
    ));

    // item_count > MAX_PLAYLIST_ITEMS (257).
    let mut bad_count = [0u8; 14];
    bad_count[12..14].copy_from_slice(&257u16.to_le_bytes());
    assert!(matches!(
        PacketPayload::deserialize(PacketType::PlaylistState, &bad_count),
        Err(SyncError::MalformedPayload(_))
    ));

    // title_len > MAX_PLAYLIST_TITLE_BYTES (257).
    let mut bad_title_len = Vec::new();
    bad_title_len.extend_from_slice(&1u64.to_le_bytes());
    bad_title_len.extend_from_slice(&0u32.to_le_bytes());
    bad_title_len.extend_from_slice(&1u16.to_le_bytes());
    bad_title_len.extend_from_slice(&257u16.to_le_bytes());
    bad_title_len.extend_from_slice(&vec![b'x'; 257 + 8 + 32]);
    assert!(matches!(
        PacketPayload::deserialize(PacketType::PlaylistState, &bad_title_len),
        Err(SyncError::MalformedPayload(_))
    ));

    // Invalid UTF-8 title.
    let mut bad_utf8 = Vec::new();
    bad_utf8.extend_from_slice(&1u64.to_le_bytes());
    bad_utf8.extend_from_slice(&0u32.to_le_bytes());
    bad_utf8.extend_from_slice(&1u16.to_le_bytes());
    bad_utf8.extend_from_slice(&2u16.to_le_bytes());
    bad_utf8.extend_from_slice(&[0xFF, 0xFE]);
    bad_utf8.extend_from_slice(&0u64.to_le_bytes());
    bad_utf8.extend_from_slice(&[0u8; 32]);
    assert!(matches!(
        PacketPayload::deserialize(PacketType::PlaylistState, &bad_utf8),
        Err(SyncError::InvalidUtf8 { .. })
    ));

    // Trailing bytes rejected.
    let mut trailing = WirePacket::playlist_state(PlaylistStatePayload {
        version: 1,
        active_index: 0,
        items: vec![sample_item(0)],
    })
    .try_to_bytes()
    .unwrap();
    let new_len = u16::from_le_bytes([trailing[6], trailing[7]]) + 1;
    trailing[6..8].copy_from_slice(&new_len.to_le_bytes());
    trailing.push(0xAA);
    let crc = Crc32::digest(&trailing[HEADER_LEN..]);
    trailing[8..12].copy_from_slice(&crc.to_le_bytes());
    assert!(matches!(
        WirePacket::from_bytes(&trailing),
        Err(SyncError::MalformedPayload(_))
    ));
}

#[test]
fn playlist_state_encrypted_roundtrip() {
    let crypto = RoomCryptoSession::from_password("playlist-room", "secret-123").unwrap();
    let wrong_crypto = RoomCryptoSession::from_password("playlist-room", "wrong-pass").unwrap();
    let playlist = PlaylistStatePayload {
        version: 5,
        active_index: 0,
        items: vec![sample_item(4), sample_item(5)],
    };
    let pkt = WirePacket::playlist_state(playlist.clone());
    let enc = pkt.to_encrypted_bytes(&crypto).unwrap();
    let dec = WirePacket::from_encrypted_bytes(&enc, Some(&crypto)).unwrap();
    assert_eq!(dec.packet_type, PacketType::PlaylistState);
    assert_eq!(dec.payload, PacketPayload::PlaylistState(playlist));
    assert!(WirePacket::from_encrypted_bytes(&enc, Some(&wrong_crypto)).is_err());
    assert!(WirePacket::from_encrypted_bytes(&enc, None).is_err());
    let plain = pkt.try_to_bytes().unwrap();
    assert!(WirePacket::from_encrypted_bytes(&plain, Some(&crypto)).is_err());
}

fn wait_until<F: FnMut() -> bool>(deadline: Instant, mut f: F) {
    while Instant::now() < deadline {
        if f() {
            return;
        }
        thread::yield_now();
    }
    panic!("timed out waiting for expected network condition");
}

#[test]
fn playlist_state_broadcast_version_fencing_and_welcome_replay() {
    let mut host = HostServer::bind("127.0.0.1:0").unwrap();
    let host_addr = host.local_addr().unwrap();
    let mut c1 = ClientNode::bind("127.0.0.1:0", host_addr, 0).unwrap();

    c1.begin_join("Alice");
    let deadline = Instant::now() + Duration::from_secs(2);
    wait_until(deadline, || {
        let _ = host.poll_and_process().unwrap();
        let _ = c1.poll_and_process().unwrap();
        c1.is_connected()
    });
    assert!(host.shared_playlist().is_none());
    assert_eq!(host.broadcast_playlist_state().unwrap(), 0);

    // Host sets & broadcasts version 2.
    let v2 = PlaylistStatePayload {
        version: 2,
        active_index: 0,
        items: vec![sample_item(1), sample_item(2)],
    };
    host.set_shared_playlist(Some(v2.clone()));
    assert_eq!(host.shared_playlist(), Some(&v2));
    assert_eq!(host.broadcast_playlist_state().unwrap(), 1);
    wait_until(Instant::now() + Duration::from_secs(2), || {
        let _ = c1.poll_and_process().unwrap();
        c1.latest_shared_playlist().is_some()
    });
    assert_eq!(c1.latest_shared_playlist(), Some(&v2));
    assert_eq!(c1.poll_playlist_states(), vec![v2.clone()]);

    // Stale v1 and duplicate v2 must be dropped by monotonic version fencing.
    let v1 = PlaylistStatePayload {
        version: 1,
        active_index: 0,
        items: vec![sample_item(99)],
    };
    let c1_addr = c1.local_addr().unwrap();
    host.send_to_peer(c1_addr, &WirePacket::playlist_state(v1))
        .unwrap();
    host.send_to_peer(c1_addr, &WirePacket::playlist_state(v2.clone()))
        .unwrap();
    // Send v3 after them so we deterministically observe that v1 and v2 were skipped.
    let v3 = PlaylistStatePayload {
        version: 3,
        active_index: 1,
        items: vec![sample_item(10), sample_item(11), sample_item(12)],
    };
    host.set_shared_playlist(Some(v3.clone()));
    assert_eq!(host.broadcast_playlist_state().unwrap(), 1);
    wait_until(Instant::now() + Duration::from_secs(2), || {
        let _ = c1.poll_and_process().unwrap();
        c1.latest_shared_playlist().is_some_and(|p| p.version == 3)
    });
    assert_eq!(c1.poll_playlist_states(), vec![v3.clone()]);

    // Late joiner c2 receives v3 immediately via send_welcome_to_peer replay.
    let mut c2 = ClientNode::bind("127.0.0.1:0", host_addr, 0).unwrap();
    c2.begin_join("Bob");
    let deadline = Instant::now() + Duration::from_secs(2);
    wait_until(deadline, || {
        let _ = host.poll_and_process().unwrap();
        let _ = host.flush_welcome_to_new_peers().unwrap();
        let _ = c2.poll_and_process().unwrap();
        c2.latest_shared_playlist().is_some()
    });
    assert_eq!(c2.latest_shared_playlist(), Some(&v3));
    assert_eq!(c2.poll_playlist_states(), vec![v3]);
}

#[allow(clippy::too_many_arguments)]
fn build_pcp_response(
    result_code: u8,
    lifetime_secs: u32,
    epoch_secs: u32,
    nonce: [u8; 12],
    protocol: u8,
    internal_port: u16,
    external_port: u16,
    external_ip: IpAddr,
) -> [u8; PCP_PACKET_LEN] {
    let mut resp = [0u8; PCP_PACKET_LEN];
    resp[0] = PCP_VERSION;
    resp[1] = 0x80 | PCP_OPCODE_MAP;
    resp[3] = result_code;
    resp[4..8].copy_from_slice(&lifetime_secs.to_be_bytes());
    resp[8..12].copy_from_slice(&epoch_secs.to_be_bytes());
    resp[24..36].copy_from_slice(&nonce);
    resp[36] = protocol;
    resp[40..42].copy_from_slice(&internal_port.to_be_bytes());
    resp[42..44].copy_from_slice(&external_port.to_be_bytes());
    let ip_bytes = match external_ip {
        IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
        IpAddr::V6(v6) => v6.octets(),
    };
    resp[44..60].copy_from_slice(&ip_bytes);
    resp
}

#[test]
fn pcp_v2_map_encode_decode_and_validation() {
    let nonce = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC];
    let v4_client = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
    let req_v4 = encode_pcp_map_request(v4_client, 18242, 18242, 3600, nonce);
    assert_eq!(req_v4.len(), PCP_PACKET_LEN);
    assert_eq!(req_v4[0], PCP_VERSION);
    assert_eq!(req_v4[1], PCP_OPCODE_MAP);
    assert_eq!(u32::from_be_bytes(req_v4[4..8].try_into().unwrap()), 3600);
    // IPv4 encoded as ::ffff:192.168.1.50
    assert_eq!(
        &req_v4[8..24],
        &Ipv4Addr::new(192, 168, 1, 50).to_ipv6_mapped().octets()
    );
    assert_eq!(&req_v4[24..36], &nonce);
    assert_eq!(req_v4[36], PCP_PROTO_UDP);
    assert_eq!(u16::from_be_bytes([req_v4[40], req_v4[41]]), 18242);
    assert_eq!(u16::from_be_bytes([req_v4[42], req_v4[43]]), 18242);

    // Native IPv6 request encoding.
    let v6_client = IpAddr::V6("2001:db8::99".parse().unwrap());
    let req_v6 = encode_pcp_map_request(v6_client, 19000, 0, 1200, nonce);
    assert_eq!(&req_v6[8..24], &Ipv6Addr::from([0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x99]).octets());
    assert_eq!(&req_v6[44..60], &[0u8; 16]);

    // Valid IPv4 response.
    let ok_v4 = build_pcp_response(
        0,
        3600,
        999,
        nonce,
        PCP_PROTO_UDP,
        18242,
        28242,
        IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)),
    );
    let parsed = decode_pcp_map_response(&ok_v4, &nonce, 18242, true).unwrap();
    assert_eq!(parsed.external_ip, IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)));
    assert_eq!(parsed.external_port, 28242);
    assert_eq!(parsed.internal_port, 18242);
    assert_eq!(parsed.lifetime_secs, 3600);
    assert_eq!(parsed.epoch_secs, 999);
    assert_eq!(parsed.nonce, nonce);

    // Nonce mismatch.
    let wrong_nonce = [0xFF; 12];
    assert_eq!(
        decode_pcp_map_response(&ok_v4, &wrong_nonce, 18242, true),
        Err(PcpError::NonceMismatch)
    );

    // Non-zero result code.
    let refused = build_pcp_response(
        2,
        0,
        10,
        nonce,
        PCP_PROTO_UDP,
        18242,
        0,
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    );
    assert_eq!(
        decode_pcp_map_response(&refused, &nonce, 18242, true),
        Err(PcpError::ResultCode(2))
    );

    // Wrong version and wrong opcode.
    let mut bad_ver = ok_v4;
    bad_ver[0] = 0; // NAT-PMP version
    assert!(matches!(
        decode_pcp_map_response(&bad_ver, &nonce, 18242, true),
        Err(PcpError::BadResponse(_))
    ));
    let mut bad_op = ok_v4;
    bad_op[1] = PCP_OPCODE_MAP; // missing R bit
    assert!(matches!(
        decode_pcp_map_response(&bad_op, &nonce, 18242, true),
        Err(PcpError::BadResponse(_))
    ));
    // Wrong internal port.
    assert!(matches!(
        decode_pcp_map_response(&ok_v4, &nonce, 9999, true),
        Err(PcpError::BadResponse(_))
    ));

    // CGNAT, RFC 1918, IPv6 ULA, and link-local rejected when lifetime > 0.
    for bad_ip in [
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V6("fd00::1".parse().unwrap()),
        IpAddr::V6("fe80::1".parse().unwrap()),
    ] {
        let resp = build_pcp_response(0, 600, 1, nonce, PCP_PROTO_UDP, 18242, 18242, bad_ip);
        assert!(
            matches!(
                decode_pcp_map_response(&resp, &nonce, 18242, true),
                Err(PcpError::NonRoutableExternalIp { .. })
            ),
            "expected NonRoutableExternalIp for {bad_ip}"
        );
    }

    // Deletion response (lifetime == 0) allows unspecified external IP.
    let del_resp = build_pcp_response(
        0,
        0,
        10,
        nonce,
        PCP_PROTO_UDP,
        18242,
        0,
        IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    );
    assert!(decode_pcp_map_response(&del_resp, &nonce, 18242, true).is_ok());

    // Confirm public signature of pcp_map_port compiles cleanly.
    let _fn_ptr: fn(IpAddr, u16, u16, u32, IpAddr) -> Result<_, PcpError> = pcp_map_port;
}

struct FakePcpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    unmaps: Arc<AtomicU32>,
    reply_ip: Arc<Mutex<IpAddr>>,
    result_code: Arc<Mutex<u8>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakePcpServer {
    fn start(bind_addr: &str, reply_ip: IpAddr) -> Option<Self> {
        let sock = UdpSocket::bind(bind_addr).ok()?;
        sock.set_nonblocking(true).ok()?;
        let addr = sock.local_addr().ok()?;
        let stop = Arc::new(AtomicBool::new(false));
        let unmaps = Arc::new(AtomicU32::new(0));
        let reply_ip = Arc::new(Mutex::new(reply_ip));
        let result_code = Arc::new(Mutex::new(0u8));
        let ready = Arc::new(Barrier::new(2));

        let stop_t = Arc::clone(&stop);
        let unmaps_t = Arc::clone(&unmaps);
        let reply_ip_t = Arc::clone(&reply_ip);
        let result_code_t = Arc::clone(&result_code);
        let ready_t = Arc::clone(&ready);

        let handle = thread::spawn(move || {
            ready_t.wait();
            let mut buf = [0u8; 256];
            while !stop_t.load(Ordering::Acquire) {
                let mut drained = false;
                loop {
                    let (n, from) = match sock.recv_from(&mut buf) {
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
                    let lifetime = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    let mut nonce = [0u8; 12];
                    nonce.copy_from_slice(&buf[24..36]);
                    let proto = buf[36];
                    let internal_port = u16::from_be_bytes([buf[40], buf[41]]);
                    let suggested_ext = u16::from_be_bytes([buf[42], buf[43]]);
                    let ext_port = if lifetime == 0 {
                        unmaps_t.fetch_add(1, Ordering::Release);
                        0
                    } else if suggested_ext == 0 {
                        internal_port
                    } else {
                        suggested_ext
                    };
                    let rc = *result_code_t.lock().unwrap();
                    let ext_ip = *reply_ip_t.lock().unwrap();
                    let resp = build_pcp_response(
                        rc,
                        lifetime,
                        42,
                        nonce,
                        proto,
                        internal_port,
                        ext_port,
                        ext_ip,
                    );
                    let _ = sock.send_to(&resp, from);
                }
                if !drained {
                    thread::sleep(Duration::from_millis(2));
                }
            }
        });
        ready.wait();
        Some(Self {
            addr,
            stop,
            unmaps,
            reply_ip,
            result_code,
            handle: Some(handle),
        })
    }
}

impl Drop for FakePcpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn pcp_loopback_fake_server_ipv4_ipv6_cgnat_and_guard() {
    let srv_v4 =
        FakePcpServer::start("127.0.0.1:0", IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42))).unwrap();
    let nonce = [0x42; 12];

    // IPv4 mapping success.
    let m = pcp_map_port_with_addr(
        srv_v4.addr,
        18242,
        18242,
        3600,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        nonce,
        Duration::from_millis(50),
        2,
    )
    .unwrap();
    assert_eq!(m.external_ip, IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42)));
    assert_eq!(m.external_port, 18242);
    assert_eq!(m.lifetime_secs, 3600);

    // CGNAT rejection over loopback.
    *srv_v4.reply_ip.lock().unwrap() = IpAddr::V4(Ipv4Addr::new(100, 64, 10, 1));
    assert!(matches!(
        pcp_map_port_with_addr(
            srv_v4.addr,
            18242,
            18242,
            3600,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            nonce,
            Duration::from_millis(50),
            2,
        ),
        Err(PcpError::NonRoutableExternalIp { .. })
    ));

    // Result code error over loopback.
    *srv_v4.reply_ip.lock().unwrap() = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 42));
    *srv_v4.result_code.lock().unwrap() = 7; // NETWORK_FAILURE
    assert_eq!(
        pcp_map_port_with_addr(
            srv_v4.addr,
            18242,
            18242,
            3600,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            nonce,
            Duration::from_millis(50),
            2,
        ),
        Err(PcpError::ResultCode(7))
    );
    *srv_v4.result_code.lock().unwrap() = 0;

    // UpnpMappingGuard::try_map_port selects PCP before NAT-PMP and unmaps on drop.
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    let cfg = PortMapConfig {
        ssdp_addr: silent.local_addr().unwrap().to_string(),
        discovery_timeout: Duration::from_millis(100),
        natpmp_gateway: Some(srv_v4.addr),
        natpmp_initial_timeout: Duration::from_millis(50),
        lease_secs: 600,
        renew_after: Duration::from_secs(300),
        ..PortMapConfig::default()
    };
    let guard = UpnpMappingGuard::try_map_port(18243, &cfg).unwrap();
    assert_eq!(guard.protocol(), PortMapProtocol::Pcp);
    assert_eq!(guard.external_ip(), Some("203.0.113.42"));
    assert_eq!(guard.port(), 18243);
    assert!(guard.verified());
    assert!(guard.status_text().contains("PCP active"));
    drop(guard);
    assert!(srv_v4.unmaps.load(Ordering::Acquire) >= 1);

    // Native IPv6 pinhole over loopback if IPv6 loopback is available.
    if let Some(srv_v6) =
        FakePcpServer::start("[::1]:0", IpAddr::V6("2001:db8::42".parse().unwrap()))
    {
        let mv6 = pcp_map_port_with_addr(
            srv_v6.addr,
            18244,
            18244,
            1800,
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            [0xAB; 12],
            Duration::from_millis(50),
            2,
        )
        .unwrap();
        assert_eq!(mv6.external_ip, IpAddr::V6("2001:db8::42".parse().unwrap()));
        assert_eq!(mv6.external_port, 18244);
    }
}

#[test]
fn bind_dual_stack_udp_binds_and_receives_loopback() {
    let sock = bind_dual_stack_udp(0).expect("bind_dual_stack_udp(0) must succeed");
    let local = sock.local_addr().unwrap();
    assert_ne!(local.port(), 0);
    sock.set_read_timeout(Some(Duration::from_secs(1))).unwrap();

    let target = if local.is_ipv6() {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), local.port())
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local.port())
    };
    let sender = if target.is_ipv6() {
        UdpSocket::bind("[::1]:0").unwrap()
    } else {
        UdpSocket::bind("127.0.0.1:0").unwrap()
    };
    sender.send_to(b"dual-stack-ok", target).unwrap();
    let mut buf = [0u8; 32];
    let (n, _) = sock.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"dual-stack-ok");
}
