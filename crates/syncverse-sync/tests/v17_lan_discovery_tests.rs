//! Deterministic unit, fuzz, and loopback tests for `SVLAN1` LAN room discovery.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use syncverse_sync::lan_discovery::{
    DiscoveredLanRoom, LanBeaconPacket, LanDiscoveryError, LanRoomAnnouncer, LanRoomScanner,
    DEFAULT_ROOM_TTL, LAN_BEACON_PROTOCOL_VERSION, LAN_DISCOVERY_MAGIC, LAN_DISCOVERY_PORT,
    LAN_FLAG_HAS_PASSCODE, LAN_FLAG_HAS_RELAY, LAN_FLAG_ROOM_LOCKED, LAN_MULTICAST_V4,
    MAX_HOST_USERNAME_BYTES, MAX_LAN_BEACON_BYTES, MAX_MEDIA_TITLE_BYTES,
};

#[test]
fn beacon_constants_match_spec() {
    assert_eq!(LAN_DISCOVERY_MAGIC, b"SVLAN1");
    assert_eq!(LAN_DISCOVERY_PORT, 18244);
    assert_eq!(LAN_MULTICAST_V4, Ipv4Addr::new(239, 255, 18, 243));
    assert_eq!(MAX_LAN_BEACON_BYTES, 256);
    assert_eq!(DEFAULT_ROOM_TTL, Duration::from_secs(6));
}

#[test]
fn beacon_encode_decode_round_trip_and_flags() {
    let beacon = LanBeaconPacket::new(19001, 4, true, true, false, "alice", "Interstellar.mkv");
    assert_eq!(beacon.protocol_version, LAN_BEACON_PROTOCOL_VERSION);
    assert_eq!(beacon.flags, LAN_FLAG_ROOM_LOCKED | LAN_FLAG_HAS_PASSCODE);
    assert!(beacon.is_room_locked());
    assert!(beacon.has_passcode());
    assert!(!beacon.has_relay());

    let encoded = beacon.encode();
    assert!(encoded.len() <= MAX_LAN_BEACON_BYTES);
    assert_eq!(&encoded[..6], LAN_DISCOVERY_MAGIC);

    let decoded = LanBeaconPacket::decode(&encoded).expect("valid beacon should decode");
    assert_eq!(decoded, beacon);

    let relay_only = LanBeaconPacket::new(19002, 1, false, false, true, "bob", "Movie.mp4");
    assert_eq!(relay_only.flags, LAN_FLAG_HAS_RELAY);
    assert!(!relay_only.is_room_locked());
    assert!(!relay_only.has_passcode());
    assert!(relay_only.has_relay());
    assert_eq!(
        LanBeaconPacket::decode(&relay_only.encode()).unwrap(),
        relay_only
    );
}

#[test]
fn beacon_truncates_oversized_multibyte_utf8_on_char_boundary() {
    // 4-byte emoji repeated so truncation falls inside a code point boundary.
    let long_user = "🎬".repeat(30); // 120 bytes > 48 bytes
    let long_title = "日本語映画".repeat(15); // 225 bytes > 96 bytes
    let beacon = LanBeaconPacket::new(19100, 2, false, false, false, long_user, long_title);

    let encoded = beacon.encode();
    assert!(encoded.len() <= MAX_LAN_BEACON_BYTES);

    let decoded = LanBeaconPacket::decode(&encoded).expect("truncated UTF-8 must stay valid");
    assert!(decoded.host_username.len() <= MAX_HOST_USERNAME_BYTES);
    assert_eq!(decoded.host_username.len(), 48); // 12 emojis * 4 bytes
    assert!(decoded.media_title.len() <= MAX_MEDIA_TITLE_BYTES);
    assert_eq!(decoded.media_title.len(), 96); // 32 CJK chars * 3 bytes
    assert_eq!(decoded.host_port, 19100);
    assert_eq!(decoded.peer_count, 2);

    // Offset by 1 ASCII byte so the final emoji/CJK char must be dropped cleanly.
    let offset_user = format!("a{}", "🎬".repeat(20));
    let offset_title = format!("x{}", "日".repeat(40));
    let offset_beacon =
        LanBeaconPacket::new(19101, 3, true, false, true, offset_user, offset_title);
    let offset_decoded =
        LanBeaconPacket::decode(&offset_beacon.encode()).expect("offset UTF-8 must stay valid");
    assert_eq!(offset_decoded.host_username.len(), 45); // 1 + 11 * 4
    assert_eq!(offset_decoded.media_title.len(), 94); // 1 + 31 * 3
}

#[test]
fn beacon_decode_rejects_malformed_inputs() {
    let valid = LanBeaconPacket::new(19000, 2, false, true, false, "host", "film.mkv").encode();

    // Too large
    let oversized = vec![0u8; MAX_LAN_BEACON_BYTES + 1];
    assert!(matches!(
        LanBeaconPacket::decode(&oversized),
        Err(LanDiscoveryError::TooLarge { .. })
    ));

    // Too short / truncated header
    assert!(matches!(
        LanBeaconPacket::decode(&valid[..5]),
        Err(LanDiscoveryError::Truncated { .. })
    ));

    // Bad magic
    let mut bad_magic = valid.clone();
    bad_magic[0] = b'X';
    assert!(matches!(
        LanBeaconPacket::decode(&bad_magic),
        Err(LanDiscoveryError::InvalidMagic)
    ));

    // Bad protocol version
    let mut bad_version = valid.clone();
    bad_version[6] = 2;
    assert!(matches!(
        LanBeaconPacket::decode(&bad_version),
        Err(LanDiscoveryError::UnsupportedVersion(2))
    ));

    // Truncated body
    assert!(matches!(
        LanBeaconPacket::decode(&valid[..valid.len() - 1]),
        Err(LanDiscoveryError::Truncated { .. })
    ));

    // Trailing bytes
    let mut trailing = valid.clone();
    trailing.push(0x42);
    assert!(matches!(
        LanBeaconPacket::decode(&trailing),
        Err(LanDiscoveryError::TrailingBytes(1))
    ));

    // Field length exceeding protocol cap
    let mut field_too_long = valid.clone();
    field_too_long[12] = (MAX_HOST_USERNAME_BYTES as u8) + 1;
    assert!(matches!(
        LanBeaconPacket::decode(&field_too_long),
        Err(LanDiscoveryError::FieldTooLong {
            field: "host_username",
            ..
        })
    ));

    // Invalid UTF-8 in media title
    let mut bad_utf8 = LanBeaconPacket::new(19000, 1, false, false, false, "ok", "abcd").encode();
    let title_start = 12 + 1 + 2 + 1;
    bad_utf8[title_start] = 0xFF;
    assert!(matches!(
        LanBeaconPacket::decode(&bad_utf8),
        Err(LanDiscoveryError::InvalidUtf8 {
            field: "media_title",
            ..
        })
    ));
}

#[test]
fn beacon_decode_fuzz_2000_iters_never_panics() {
    let mut state: u64 = 0x5EED_CAFE_1234_5678;
    let mut next_u64 = || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        state
    };

    for iter in 0..2_000usize {
        let len = (next_u64() as usize) % (MAX_LAN_BEACON_BYTES + 32);
        let mut buf = Vec::with_capacity(len);
        // Mix valid headers into random noise to exercise deeper parser branches.
        if iter % 3 == 0 && len >= 7 {
            buf.extend_from_slice(LAN_DISCOVERY_MAGIC);
            buf.push(LAN_BEACON_PROTOCOL_VERSION);
        }
        while buf.len() < len {
            buf.push((next_u64() >> 32) as u8);
        }
        if let Ok(decoded) = LanBeaconPacket::decode(&buf) {
            let reencoded = decoded.encode();
            assert!(reencoded.len() <= MAX_LAN_BEACON_BYTES);
            assert_eq!(LanBeaconPacket::decode(&reencoded).unwrap(), decoded);
        }
    }
}

fn poll_until_room_count(
    scanner: &mut LanRoomScanner,
    expected: usize,
    now: Instant,
) -> Vec<DiscoveredLanRoom> {
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        scanner.poll(now);
        if scanner.room_count() >= expected || Instant::now() >= deadline {
            return scanner.rooms();
        }
        std::thread::yield_now();
    }
}

#[test]
fn announcer_and_scanner_loopback_upsert_rate_limit_and_ttl() {
    let ttl = Duration::from_secs(6);
    let interval = Duration::from_millis(1500);
    let loopback_scanner_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

    let mut scanner = LanRoomScanner::bind_addr(loopback_scanner_addr, ttl).unwrap();
    let scanner_addr = scanner.local_addr().unwrap();

    let mut announcer = LanRoomAnnouncer::with_targets(vec![scanner_addr]).unwrap();

    let t0 = Instant::now();
    let room_a = LanBeaconPacket::new(19200, 1, false, true, false, "zoe", "Episode01.mkv");

    // Rate-limiting: first announcement sends, immediate repeat is skipped, interval elapse sends.
    assert!(announcer.announce_if_due(&room_a, t0, interval));
    assert!(!announcer.announce_if_due(&room_a, t0 + Duration::from_millis(500), interval));
    assert!(!announcer.announce_if_due(&room_a, t0 + Duration::from_millis(1499), interval));

    let rooms = poll_until_room_count(&mut scanner, 1, t0);
    assert_eq!(rooms.len(), 1);
    assert_eq!(rooms[0].host_ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
    assert_eq!(rooms[0].host_port, 19200);
    assert_eq!(
        rooms[0].connect_addr,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 19200)
    );
    assert_eq!(rooms[0].host_username, "zoe");
    assert_eq!(rooms[0].media_title, "Episode01.mkv");
    assert_eq!(rooms[0].peer_count, 1);
    assert!(!rooms[0].room_locked);
    assert!(rooms[0].has_passcode);
    assert_eq!(rooms[0].last_seen, t0);

    // Update same room (upsert) with higher peer count and room_locked = true.
    let room_a_updated = LanBeaconPacket::new(19200, 5, true, true, true, "zoe", "Episode02.mkv");
    let t1 = t0 + interval;
    assert!(announcer.announce_if_due(&room_a_updated, t1, interval));

    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        scanner.poll(t1);
        let rooms = scanner.rooms();
        if rooms.len() == 1 && rooms[0].peer_count == 5 {
            assert_eq!(rooms[0].media_title, "Episode02.mkv");
            assert!(rooms[0].room_locked);
            assert!(rooms[0].has_passcode);
            assert_eq!(rooms[0].last_seen, t1);
            break;
        }
        assert!(Instant::now() < deadline, "timed out waiting for room upsert");
        std::thread::yield_now();
    }

    // Second room with lexicographically earlier username sorts first; port 0 & junk are ignored.
    let raw_sender = UdpSocket::bind("127.0.0.1:0").unwrap();
    let junk = b"NOT_A_BEACON";
    let _ = raw_sender.send_to(junk, scanner_addr);
    let port_zero = LanBeaconPacket::new(0, 9, false, false, false, "ghost", "ignored.mp4");
    let _ = raw_sender.send_to(&port_zero.encode(), scanner_addr);
    let oversized = vec![b'A'; MAX_LAN_BEACON_BYTES + 8];
    let _ = raw_sender.send_to(&oversized, scanner_addr);
    let room_b = LanBeaconPacket::new(19201, 2, false, false, false, "alex", "Dune.mp4");
    let _ = raw_sender.send_to(&room_b.encode(), scanner_addr);

    let t2 = t1 + Duration::from_secs(2);
    let rooms = poll_until_room_count(&mut scanner, 2, t2);
    assert_eq!(rooms.len(), 2);
    assert_eq!(rooms[0].host_username, "alex");
    assert_eq!(rooms[0].host_port, 19201);
    assert_eq!(rooms[1].host_username, "zoe");
    assert_eq!(rooms[1].host_port, 19200);

    // At t1 + ttl, room_a ("zoe") is exactly at TTL boundary so still retained.
    assert_eq!(scanner.poll(t1 + ttl), 0);
    assert_eq!(scanner.room_count(), 2);

    // Just past t1 + ttl, room_a expires while room_b (seen at t2) remains alive.
    scanner.poll(t1 + ttl + Duration::from_millis(1));
    let remaining = scanner.rooms();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].host_username, "alex");

    // Past t2 + ttl, all rooms are pruned.
    scanner.poll(t2 + ttl + Duration::from_millis(1));
    assert_eq!(scanner.room_count(), 0);
    assert!(scanner.rooms().is_empty());
}
