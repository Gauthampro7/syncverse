//! Deterministic integration & wire-protocol tests for v1.5 watch-party moderation & room lock.

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::time::{Duration, Instant};

use syncverse_sync::client::{ClientConnectionState, CloseReason};
use syncverse_sync::{
    ByeReason, ClientNode, HelloStatus, HostServer, ModerationAction, ModerationNoticePayload,
    PacketPayload, PacketType, RoomCryptoSession, SyncError, WirePacket,
    MAX_MODERATION_REASON_BYTES,
};

const POLL_DEADLINE: Duration = Duration::from_secs(3);

/// Drives a host and client until `pred` returns `true` or `POLL_DEADLINE` expires.
fn pump_until<F>(host: &mut HostServer, clients: &mut [&mut ClientNode], mut pred: F)
where
    F: FnMut(&HostServer, &[&mut ClientNode]) -> bool,
{
    let deadline = Instant::now() + POLL_DEADLINE;
    while !pred(host, clients) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for expected moderation state transition"
        );
        let _ = host.poll_and_process().expect("host poll should succeed");
        for client in clients.iter_mut() {
            let _ = client
                .poll_and_process()
                .expect("client poll should succeed");
        }
        std::thread::yield_now();
    }
}

#[test]
fn moderation_notice_wire_roundtrip_and_enum_discriminants() {
    // Preserve existing wire discriminants for backwards compatibility.
    assert_eq!(HelloStatus::Accepted as u8, 0);
    assert_eq!(HelloStatus::AuthFailed as u8, 1);
    assert_eq!(HelloStatus::HostFull as u8, 2);
    assert_eq!(HelloStatus::VersionUnsupported as u8, 3);
    assert_eq!(HelloStatus::Banned as u8, 4);
    assert_eq!(HelloStatus::RoomLocked as u8, 5);

    assert_eq!(ByeReason::Leave as u8, 0);
    assert_eq!(ByeReason::HostClosed as u8, 1);
    assert_eq!(ByeReason::NotJoined as u8, 2);
    assert_eq!(ByeReason::Timeout as u8, 3);
    assert_eq!(ByeReason::Kicked as u8, 4);
    assert_eq!(ByeReason::Banned as u8, 5);

    assert_eq!(PacketType::ModerationNotice as u8, 0x14);
    assert_eq!(PacketType::try_from(0x14), Ok(PacketType::ModerationNotice));

    let cases = [
        (ModerationAction::Kicked, 7, "AFK for 20m"),
        (ModerationAction::Banned, 42, "スパム行為 🚫"),
        (ModerationAction::RoomLocked, 0, ""),
        (ModerationAction::RoomUnlocked, 0, "doors open"),
    ];
    let crypto = RoomCryptoSession::from_password("mod-room", "pw-123").expect("crypto session");

    for (action, target_client_id, reason) in cases {
        let pkt = WirePacket::moderation_notice(action, target_client_id, reason);
        let bytes = pkt.try_to_bytes().expect("serialize ModerationNotice");
        assert_eq!(bytes[4], 0x14);
        let decoded = WirePacket::from_bytes(&bytes).expect("decode ModerationNotice");
        assert_eq!(decoded, pkt);

        let enc = pkt.to_encrypted_bytes(&crypto).expect("encrypt");
        let dec = WirePacket::from_encrypted_bytes(&enc, Some(&crypto)).expect("decrypt");
        assert_eq!(dec, pkt);
    }

    assert!(matches!(
        ModerationAction::try_from(0),
        Err(SyncError::UnknownEnumValue {
            field: "ModerationAction",
            value: 0
        })
    ));
    assert!(matches!(
        HelloStatus::try_from(99),
        Err(SyncError::UnknownEnumValue {
            field: "HelloStatus",
            value: 99
        })
    ));
    assert!(matches!(
        ByeReason::try_from(99),
        Err(SyncError::UnknownEnumValue {
            field: "ByeReason",
            value: 99
        })
    ));
}

#[test]
fn moderation_notice_rejects_oversized_reason_truncated_and_bad_utf8() {
    // 1. Oversized reason_len (> 256 bytes) must be rejected cleanly by deserializer.
    let mut oversized = Vec::with_capacity(7 + MAX_MODERATION_REASON_BYTES + 1);
    oversized.push(ModerationAction::Banned as u8);
    oversized.extend_from_slice(&9u32.to_le_bytes());
    oversized.extend_from_slice(&((MAX_MODERATION_REASON_BYTES + 1) as u16).to_le_bytes());
    oversized.extend(std::iter::repeat_n(b'a', MAX_MODERATION_REASON_BYTES + 1));
    assert!(matches!(
        PacketPayload::deserialize(PacketType::ModerationNotice, &oversized),
        Err(SyncError::MalformedPayload(_))
    ));

    // 2. Serializer safely truncates multi-byte UTF-8 reasons at a char boundary.
    let long_utf8 = "あ".repeat(100); // 300 bytes
    let pkt = WirePacket::moderation_notice(ModerationAction::Kicked, 3, long_utf8);
    let encoded = pkt.try_to_bytes().expect("encode truncated notice");
    let decoded = WirePacket::from_bytes(&encoded).expect("decode truncated notice");
    match decoded.payload {
        PacketPayload::ModerationNotice(n) => {
            assert!(n.reason.len() <= MAX_MODERATION_REASON_BYTES);
            assert_eq!(n.reason.len(), 85 * 3);
        }
        other => panic!("expected ModerationNotice, got {other:?}"),
    }

    // 3. Truncated buffers fail cleanly.
    for len in [0usize, 1, 4, 6] {
        assert!(PacketPayload::deserialize(PacketType::ModerationNotice, &oversized[..len]).is_err());
    }
    let mut short_reason = Vec::new();
    short_reason.push(ModerationAction::Kicked as u8);
    short_reason.extend_from_slice(&1u32.to_le_bytes());
    short_reason.extend_from_slice(&10u16.to_le_bytes());
    short_reason.extend_from_slice(b"abc");
    assert!(PacketPayload::deserialize(PacketType::ModerationNotice, &short_reason).is_err());

    // 4. Trailing bytes fail cleanly.
    let mut trailing = Vec::new();
    trailing.push(ModerationAction::RoomLocked as u8);
    trailing.extend_from_slice(&0u32.to_le_bytes());
    trailing.extend_from_slice(&2u16.to_le_bytes());
    trailing.extend_from_slice(b"ok!");
    assert!(PacketPayload::deserialize(PacketType::ModerationNotice, &trailing).is_err());

    // 5. Invalid UTF-8 reason bytes fail cleanly.
    let mut bad_utf8 = Vec::new();
    bad_utf8.push(ModerationAction::Kicked as u8);
    bad_utf8.extend_from_slice(&5u32.to_le_bytes());
    bad_utf8.extend_from_slice(&2u16.to_le_bytes());
    bad_utf8.extend_from_slice(&[0xFF, 0xFE]);
    assert!(matches!(
        PacketPayload::deserialize(PacketType::ModerationNotice, &bad_utf8),
        Err(SyncError::InvalidUtf8 {
            field: "ModerationNotice.reason",
            ..
        })
    ));
}

#[test]
fn host_kick_peer_disconnects_and_allows_rejoin() {
    let mut host = HostServer::bind("127.0.0.1:0").expect("bind host");
    let host_addr = host.local_addr().expect("host addr");
    let mut alice = ClientNode::bind("127.0.0.1:0", host_addr, 0).expect("bind alice");

    alice.begin_join("Alice");
    pump_until(&mut host, &mut [&mut alice], |h, cs| {
        cs[0].is_connected() && h.clients().len() == 1
    });
    let alice_id = alice.client_id();

    let kicked = host.kick_peer("aLiCe", "take a break");
    assert_eq!(kicked, Some((alice_id, "Alice".to_string())));
    assert!(host.clients().is_empty());

    let mut notices: Vec<ModerationNoticePayload> = Vec::new();
    pump_until(&mut host, &mut [&mut alice], |_h, cs| {
        cs[0].connection_state() == ClientConnectionState::Closed(CloseReason::Kicked)
    });
    notices.extend(alice.poll_moderation_notices());
    assert!(
        notices.iter().any(|n| n.action == ModerationAction::Kicked
            && n.target_client_id == alice_id
            && n.reason == "take a break"),
        "expected Kicked moderation notice, got {notices:?}"
    );

    // Kicked peer can rejoin immediately.
    alice.begin_join("Alice");
    pump_until(&mut host, &mut [&mut alice], |h, cs| {
        cs[0].is_connected() && h.clients().len() == 1
    });

    // Kick by numeric client_id string also works.
    let id_str = alice.client_id().to_string();
    assert_eq!(
        host.kick_peer(&id_str, "numeric kick"),
        Some((alice.client_id(), "Alice".to_string()))
    );
    pump_until(&mut host, &mut [&mut alice], |_h, cs| {
        cs[0].connection_state() == ClientConnectionState::Closed(CloseReason::Kicked)
    });
}

#[test]
fn host_ban_peer_blocks_reconnect_until_unbanned() {
    let mut host = HostServer::bind("127.0.0.1:0").expect("bind host");
    let host_addr = host.local_addr().expect("host addr");
    let mut mallory = ClientNode::bind("127.0.0.1:0", host_addr, 0).expect("bind mallory");
    let mut bystander = ClientNode::bind("127.0.0.1:0", host_addr, 0).expect("bind bystander");

    mallory.begin_join("Mallory");
    pump_until(&mut host, &mut [&mut mallory], |h, cs| {
        cs[0].is_connected() && h.clients().len() == 1
    });
    let mallory_id = mallory.client_id();

    let banned = host.ban_peer("mallory", "spamming chat");
    assert_eq!(banned, Some((mallory_id, "Mallory".to_string())));
    assert_eq!(host.banned_usernames(), vec!["mallory".to_string()]);
    assert!(host.clients().is_empty());

    pump_until(&mut host, &mut [&mut mallory], |_h, cs| {
        cs[0].connection_state() == ClientConnectionState::Closed(CloseReason::Banned)
    });
    let notices = mallory.poll_moderation_notices();
    assert!(
        notices.iter().any(|n| n.action == ModerationAction::Banned
            && n.target_client_id == mallory_id
            && n.reason == "spamming chat"),
        "expected Banned moderation notice, got {notices:?}"
    );

    // Reconnect attempt by banned peer must fail with HelloStatus::Banned.
    mallory.begin_join("Mallory");
    pump_until(&mut host, &mut [&mut mallory], |_h, cs| {
        cs[0].last_hello_reject_status() == Some(HelloStatus::Banned)
    });
    assert!(host.clients().is_empty());

    // Another socket from the same banned IP with a different name is also blocked.
    bystander.begin_join("DifferentName");
    pump_until(&mut host, &mut [&mut bystander], |_h, cs| {
        cs[0].last_hello_reject_status() == Some(HelloStatus::Banned)
    });
    assert!(host.clients().is_empty());

    // Non-Hello traffic from a banned IP must be ignored (no implicit session creation).
    let _ = bystander.send_chat_message(b"sneaky");
    let deadline = Instant::now() + Duration::from_millis(150);
    while Instant::now() < deadline {
        let _ = host.poll_and_process().expect("host poll");
        if !host.poll_chat_messages().is_empty() {
            panic!("banned IP chat message must not be processed");
        }
        std::thread::yield_now();
    }
    assert!(host.clients().is_empty());

    // Unbanning the username lifts the ban (including the linked IP on loopback).
    assert!(host.unban_peer("MALLORY"));
    assert!(host.banned_usernames().is_empty());

    mallory.begin_join("Mallory");
    pump_until(&mut host, &mut [&mut mallory], |h, cs| {
        cs[0].is_connected() && h.clients().len() == 1
    });

    // Offline username ban and explicit IP unban.
    assert!(host.ban_username("OfflineGhost"));
    assert_eq!(host.banned_usernames(), vec!["offlineghost".to_string()]);
    assert!(!host.ban_username("   "));
    assert!(host.unban_peer("offlineghost"));
    assert!(!host.unban_peer("offlineghost"));

    let _ = host.ban_peer("Mallory", "again");
    assert!(host.unban_peer("127.0.0.1"));
    assert!(host.unban_peer("mallory"));
}

#[test]
fn host_room_lock_keeps_existing_peers_and_rejects_new_joiners() {
    let mut host = HostServer::bind("127.0.0.1:0").expect("bind host");
    let host_addr = host.local_addr().expect("host addr");
    let mut existing = ClientNode::bind("127.0.0.1:0", host_addr, 0).expect("bind existing");
    let mut latecomer = ClientNode::bind("127.0.0.1:0", host_addr, 0).expect("bind latecomer");

    existing.begin_join("Existing");
    pump_until(&mut host, &mut [&mut existing], |h, cs| {
        cs[0].is_connected() && h.clients().len() == 1
    });

    host.set_room_locked(true);
    assert!(host.is_room_locked());

    pump_until(&mut host, &mut [&mut existing], |_h, cs| {
        cs[0].is_room_locked()
    });
    assert!(existing.is_connected());
    let lock_notices = existing.poll_moderation_notices();
    assert!(lock_notices
        .iter()
        .any(|n| n.action == ModerationAction::RoomLocked));

    // New peer is rejected with RoomLocked while existing peer remains registered.
    latecomer.begin_join("Latecomer");
    pump_until(&mut host, &mut [&mut existing, &mut latecomer], |_h, cs| {
        cs[1].last_hello_reject_status() == Some(HelloStatus::RoomLocked)
    });
    assert_eq!(host.clients().len(), 1);
    assert!(existing.is_connected());
    assert!(!latecomer.is_connected());

    // Unlocking notifies existing peers and allows latecomers to join.
    host.set_room_locked(false);
    assert!(!host.is_room_locked());

    pump_until(&mut host, &mut [&mut existing], |_h, cs| {
        !cs[0].is_room_locked()
    });
    let unlock_notices = existing.poll_moderation_notices();
    assert!(unlock_notices
        .iter()
        .any(|n| n.action == ModerationAction::RoomUnlocked));

    latecomer.begin_join("Latecomer");
    pump_until(&mut host, &mut [&mut existing, &mut latecomer], |h, cs| {
        cs[0].is_connected() && cs[1].is_connected() && h.clients().len() == 2
    });
}
