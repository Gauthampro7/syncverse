//! Real-time non-blocking UDP watch-party network transport.
//!
//! Provides the low-level `UdpSyncTransport` wrapper as well as the high-level
//! `HostServer` and `ClientNode` orchestration engines for synchronized watch parties.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::barrier::{
    compute_target_unpause_server, BarrierCountdown, BarrierPhase, BarrierStateMachine,
    BARRIER_RETRANSMIT_INTERVAL_MS, BARRIER_TRANSMISSION_ATTEMPTS,
};
use crate::client::{
    ClientConnectionState, ConnectionEvent, DepartedPeer, LinkAction, LinkMachine,
    ResilienceConfig,
};
use crate::crypto::{random_u32, RoomCryptoSession};
use crate::error::SyncError;
use crate::migration::MigrationTimelineSnapshot;
use crate::ntp::{ProbeSample, Rfc5905Filter};
use crate::pll::{PllCorrection, PllSpeedController, PllZone};
use crate::relay::{
    is_relay_virtual_addr, looks_like_relay, relay_sender_id_from_virtual_addr, relay_virtual_addr,
    RelayClient, RelayFrame, RelayFrameKind, RelayV2Frame, RelayV2FrameKind, RELAY_DEST_BROADCAST,
};
use crate::stun::{map_target_for_local, normalize_mapped_addr};
use crate::timeline::RoomState;
use crate::wire::{
    control_ack_id, ByeReason, ChatMessagePayload, HelloPayload, HelloStatus, HostHandoffPayload,
    ModerationAction, ModerationNoticePayload, PacketPayload, PacketType, PeerControlAction,
    PeerControlPayload, PeerStatusPayload, PlaylistStatePayload, PollStatePayload, ReactionPayload,
    WirePacket, FLAG_BARRIER_COMMIT, FLAG_ENCRYPTED, HEADER_LEN, MAX_PLAYLIST_UDP_WIRE_BYTES,
};

/// 2-byte sync word identifying framed `0xAA55` chat records inside `ChatMessage::payload`.
const CHAT_SYNC_WORD: [u8; 2] = [0xAA, 0x55];

/// Reserved system sender UUID (`[0u8; 16]`) matching `syncverse_chat::SYSTEM_SENDER_ID`.
const SYSTEM_SENDER_ID: [u8; 16] = [0u8; 16];

/// Bounded capacity of the unacked critical control packet retransmit ring.
const CONTROL_ACK_RING_CAPACITY: usize = 16;

/// Exponential retry backoff delays in milliseconds for unacked critical control packets.
const CONTROL_ACK_BACKOFF_MS: [u64; 3] = [100, 200, 400];

/// Truncates `s` to at most `max_bytes` on a valid UTF-8 character boundary.
#[inline]
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    let mut end = s.len().min(max_bytes);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Validates that a client-originated `0xAA55` framed `ChatMessage` payload does not spoof the
/// reserved `SYSTEM_SENDER_ID` (`[0u8; 16]`) or impersonate a different username than the host's
/// authoritative session username.
///
/// Raw unframed plaintext payloads (used by legacy tests) pass unchanged.
fn validate_relayed_chat_sender(payload: &[u8], expected_username: &str) -> bool {
    let record = if payload.len() >= 48 && payload[0..2] == CHAT_SYNC_WORD {
        payload
    } else if payload.len() >= 52 && payload[4..6] == CHAT_SYNC_WORD {
        &payload[4..]
    } else {
        return true;
    };

    let total_len = u32::from_le_bytes([record[2], record[3], record[4], record[5]]) as usize;
    if total_len < 48 || total_len > record.len() {
        return false;
    }
    let body = &record[6..total_len - 4];
    if body.len() < 39 {
        return false;
    }
    if body[18..34] == SYSTEM_SENDER_ID {
        return false;
    }
    let name_len = body[34] as usize;
    if 35 + name_len + 4 > body.len() {
        return false;
    }
    let Ok(sender_name) = std::str::from_utf8(&body[35..35 + name_len]) else {
        return false;
    };
    if !expected_username.is_empty() {
        let expected_truncated = truncate_utf8(expected_username, 64);
        if sender_name != expected_truncated {
            return false;
        }
    }
    true
}

#[derive(Debug, Clone)]
struct PendingControlPacket {
    target: SocketAddr,
    acked_type: u8,
    sequence: u32,
    packet: WirePacket,
    retries_done: u8,
    next_retry_at: Instant,
}

/// Bounded 16-slot unacked retransmit ring (`100/200/400ms` backoff, max 3 retries) for critical
/// control packets (`ChatMessage`, `PollState`, `PlaylistState`, `ModerationNotice`).
#[derive(Debug)]
struct ControlRetransmitRing {
    entries: VecDeque<PendingControlPacket>,
}

impl Default for ControlRetransmitRing {
    fn default() -> Self {
        Self {
            entries: VecDeque::with_capacity(CONTROL_ACK_RING_CAPACITY),
        }
    }
}

impl ControlRetransmitRing {
    fn track(&mut self, target: SocketAddr, packet: WirePacket, now: Instant) {
        let Some((acked_type, sequence)) = control_ack_id(&packet.payload) else {
            return;
        };
        // Deduplicate if the same (target, acked_type, sequence) is already tracked.
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.target == target && e.acked_type == acked_type && e.sequence == sequence)
        {
            existing.packet = packet;
            existing.retries_done = 0;
            existing.next_retry_at = now + Duration::from_millis(CONTROL_ACK_BACKOFF_MS[0]);
            return;
        }
        if self.entries.len() >= CONTROL_ACK_RING_CAPACITY {
            self.entries.pop_front();
        }
        self.entries.push_back(PendingControlPacket {
            target,
            acked_type,
            sequence,
            packet,
            retries_done: 0,
            next_retry_at: now + Duration::from_millis(CONTROL_ACK_BACKOFF_MS[0]),
        });
    }

    fn ack(&mut self, from: SocketAddr, acked_type: u8, sequence: u32) -> bool {
        let from_norm = normalize_mapped_addr(from);
        let before = self.entries.len();
        self.entries.retain(|e| {
            !(normalize_mapped_addr(e.target) == from_norm
                && e.acked_type == acked_type
                && e.sequence == sequence)
        });
        self.entries.len() != before
    }

    fn ack_any_target(&mut self, acked_type: u8, sequence: u32) -> bool {
        let before = self.entries.len();
        self.entries
            .retain(|e| !(e.acked_type == acked_type && e.sequence == sequence));
        self.entries.len() != before
    }

    fn remove_target(&mut self, addr: SocketAddr) {
        let norm = normalize_mapped_addr(addr);
        self.entries
            .retain(|e| normalize_mapped_addr(e.target) != norm);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn collect_due(&mut self, now: Instant) -> Vec<(SocketAddr, WirePacket)> {
        let mut due = Vec::new();
        let mut i = 0;
        while i < self.entries.len() {
            if now >= self.entries[i].next_retry_at {
                let target = self.entries[i].target;
                let packet = self.entries[i].packet.clone();
                let next_retry_idx = self.entries[i].retries_done as usize + 1;
                due.push((target, packet));
                if next_retry_idx >= CONTROL_ACK_BACKOFF_MS.len() {
                    self.entries.remove(i);
                    continue;
                } else {
                    self.entries[i].retries_done = next_retry_idx as u8;
                    self.entries[i].next_retry_at =
                        now + Duration::from_millis(CONTROL_ACK_BACKOFF_MS[next_retry_idx]);
                }
            }
            i += 1;
        }
        due
    }
}

/// How long a peer that said `Bye` is ignored by implicit (v0.4-style) registration, so
/// in-flight datagrams cannot resurrect a session that was just closed.
const BYE_TOMBSTONE: Duration = Duration::from_secs(1);

/// Minimum spacing of plaintext auth-failure replies to one address.
const REJECT_COOLDOWN: Duration = Duration::from_millis(250);

/// Minimum spacing between `RequestSyncSnapshot` welcome bursts served to the same peer
/// (prevents UDP amplification from rapid snapshot request floods).
const SNAPSHOT_REQUEST_COOLDOWN: Duration = Duration::from_millis(500);

/// Silence age threshold after which a peer on a different IP with the same username may be
/// evicted as a stale ghost session during `Hello`.
const GHOST_EVICT_STALE_AFTER: Duration = Duration::from_secs(10);

/// Maximum number of virtual relay peer mappings retained per [`UdpSyncTransport`].
const MAX_TRACKED_RELAY_PEERS: usize = 512;

/// Maximum number of tracked source addresses in `reject_cooldown`.
const MAX_REJECT_COOLDOWN_ENTRIES: usize = 256;

/// Maximum number of tracked recently-departed peer tombstones.
const MAX_TOMBSTONE_ENTRIES: usize = 256;

/// Sliding window size for host-side per-client RTT smoothing.
const HOST_RTT_WINDOW_SIZE: usize = 8;

/// Exponential moving average smoothing factor for host-side per-client RTT.
const HOST_RTT_EMA_ALPHA: f64 = 0.25;

/// Spacing between spaced retransmissions of barrier control packets.
const BARRIER_RETRANSMIT_INTERVAL: Duration = Duration::from_millis(BARRIER_RETRANSMIT_INTERVAL_MS);

/// Default cap on simultaneously registered peers.
const DEFAULT_MAX_CLIENTS: usize = 64;

fn lock_ignore_poison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Callback invoked for every raw inbound datagram *before* wire parsing.
///
/// Returning `true` means the datagram was consumed (for example a STUN response or a
/// hole-punch probe) and must not be parsed as a Syncverse packet.
pub type DatagramInterceptor = Box<dyn FnMut(&[u8], SocketAddr) -> bool + Send>;

/// Upper bound of datagrams drained by a single [`UdpSyncTransport::poll_packet`] call, so a
/// garbage flood cannot monopolise the caller's tick.
const MAX_DATAGRAMS_PER_POLL: usize = 4096;

/// Upper bound of remembered auth-failed Hello senders awaiting a reject reply.
const MAX_PENDING_REJECTS: usize = 64;

/// Binds a true dual-stack UDP socket on `[::]:port` (`IPV6_V6ONLY = false` on every OS,
/// including Windows where Winsock defaults to `IPV6_V6ONLY = true` and Linux hosts with
/// `net.ipv6.bindv6only = 1`), falling back cleanly to `0.0.0.0:port` on IPv4-only systems.
pub fn bind_dual_stack_udp(port: u16) -> std::io::Result<UdpSocket> {
    if let Ok(sock) = socket2::Socket::new(
        socket2::Domain::IPV6,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    ) {
        if sock.set_only_v6(false).is_ok() {
            let v6_addr = SocketAddr::from((Ipv6Addr::UNSPECIFIED, port));
            if sock.bind(&socket2::SockAddr::from(v6_addr)).is_ok() {
                return Ok(UdpSocket::from(sock));
            }
        }
    }
    UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
}

/// Optional `SVREL1` UDP relay route attached to a [`UdpSyncTransport`].
#[derive(Debug, Clone, Copy)]
struct RelayRoute {
    relay_addr: SocketAddr,
    room_token: [u8; 16],
    active: bool,
}

/// Non-blocking UDP transport wrapper for watch-party synchronization.
pub struct UdpSyncTransport {
    socket: UdpSocket,
    crypto: Option<Arc<RoomCryptoSession>>,
    interceptor: Mutex<Option<DatagramInterceptor>>,
    relay: Mutex<Option<RelayRoute>>,
    /// Reverse mapping from synthesized virtual relay peer `SocketAddr` -> `SVREL2` `sender_id`.
    relay_peers: Mutex<HashMap<SocketAddr, u32>>,
    /// Optional default `SVREL2` destination peer ID (used by a client once it authenticates its host).
    relay_default_dest: Mutex<Option<u32>>,
    dropped_datagrams: AtomicU64,
    intercepted_datagrams: AtomicU64,
    auth_failed_datagrams: AtomicU64,
    pending_auth_rejects: Mutex<Vec<(SocketAddr, u32)>>,
    last_decode_error: Mutex<Option<SyncError>>,
    tx_buf: Mutex<Vec<u8>>,
    tx_scratch: Mutex<Vec<u8>>,
    rx_buf: Mutex<Vec<u8>>,
    rx_scratch: Mutex<Vec<u8>>,
}

impl UdpSyncTransport {
    /// Binds a UDP socket to the specified address in non-blocking mode.
    pub fn bind<A: ToSocketAddrs>(addr: A) -> Result<Self, SyncError> {
        let socket = UdpSocket::bind(addr)?;
        Self::from_socket(socket)
    }

    /// Wraps an already-bound `UdpSocket`, configuring it in non-blocking mode.
    pub fn from_socket(socket: UdpSocket) -> Result<Self, SyncError> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            crypto: None,
            interceptor: Mutex::new(None),
            relay: Mutex::new(None),
            relay_peers: Mutex::new(HashMap::new()),
            relay_default_dest: Mutex::new(None),
            dropped_datagrams: AtomicU64::new(0),
            intercepted_datagrams: AtomicU64::new(0),
            auth_failed_datagrams: AtomicU64::new(0),
            pending_auth_rejects: Mutex::new(Vec::new()),
            last_decode_error: Mutex::new(None),
            tx_buf: Mutex::new(Vec::with_capacity(2048)),
            tx_scratch: Mutex::new(Vec::with_capacity(2048)),
            rx_buf: Mutex::new(vec![0u8; 4096]),
            rx_scratch: Mutex::new(Vec::with_capacity(2048)),
        })
    }

    /// Configures or clears the optional `SVREL2`/`SVREL1` UDP relay fallback endpoint and 16-byte room token.
    pub fn set_relay(&self, relay: Option<(SocketAddr, [u8; 16])>) {
        let mut guard = lock_ignore_poison(&self.relay);
        let unchanged = match (&*guard, &relay) {
            (Some(prev), Some((addr, tok))) => {
                prev.relay_addr == *addr && prev.room_token == *tok
            }
            (None, None) => true,
            _ => false,
        };
        *guard = relay.map(|(relay_addr, room_token)| {
            let preserve_active = guard
                .as_ref()
                .is_some_and(|prev| prev.relay_addr == relay_addr && prev.room_token == room_token && prev.active);
            RelayRoute {
                relay_addr,
                room_token,
                active: preserve_active,
            }
        });
        drop(guard);
        if !unchanged {
            lock_ignore_poison(&self.relay_peers).clear();
            *lock_ignore_poison(&self.relay_default_dest) = None;
        }
    }

    /// Sets or clears the default `SVREL2` destination peer ID used when routing outbound packets
    /// to the host over the relay.
    pub(crate) fn set_relay_default_dest(&self, dest_id: Option<u32>) {
        *lock_ignore_poison(&self.relay_default_dest) = dest_id;
    }

    /// Sends an `SVREL2` registration / keep-alive datagram to the configured relay server.
    pub fn send_relay_register(&self) -> Result<usize, SyncError> {
        let Some(route) = *lock_ignore_poison(&self.relay) else {
            return Err(SyncError::MalformedPayload(
                "no UDP relay endpoint is configured".to_string(),
            ));
        };
        let relay_target = self.map_target(route.relay_addr);
        let client = RelayClient::new(relay_target, route.room_token);
        let frame = client.encode_register_v2();
        Ok(self.socket.send_to(&frame, relay_target)?)
    }

    /// Enables or disables sending outbound packets encapsulated through the configured `SVREL2` relay.
    pub fn set_relay_active(&self, active: bool) {
        if let Some(route) = lock_ignore_poison(&self.relay).as_mut() {
            route.active = active;
        }
    }

    /// Returns `true` when outbound packets are currently routed through the configured relay.
    pub fn is_relay_active(&self) -> bool {
        lock_ignore_poison(&self.relay)
            .as_ref()
            .is_some_and(|r| r.active)
    }

    /// Returns the currently configured relay server UDP address, if any.
    pub fn relay_addr(&self) -> Option<SocketAddr> {
        lock_ignore_poison(&self.relay).map(|r| r.relay_addr)
    }

    fn map_target(&self, target: SocketAddr) -> SocketAddr {
        self.socket
            .local_addr()
            .ok()
            .and_then(|local| map_target_for_local(target, &local))
            .unwrap_or(target)
    }

    fn send_raw_or_relay(&self, bytes: &[u8], target: SocketAddr) -> Result<usize, SyncError> {
        let route = *lock_ignore_poison(&self.relay);
        if let Some(r) = route {
            // Check whether `target` is a synthesized per-peer virtual relay address so
            // HostServer unicasts strictly to that single peer (`dest_id = sender_id`).
            let unicast_dest = lock_ignore_poison(&self.relay_peers)
                .get(&target)
                .copied()
                .or_else(|| relay_sender_id_from_virtual_addr(target));
            let target_is_relay =
                normalize_mapped_addr(target) == normalize_mapped_addr(r.relay_addr);
            if let Some(dest_id) = unicast_dest {
                let relay_target = self.map_target(r.relay_addr);
                let client = RelayClient::new(relay_target, r.room_token);
                let frame = client.encode_data_v2(dest_id, bytes);
                return Ok(self.socket.send_to(&frame, relay_target)?);
            }
            if r.active || target_is_relay {
                let relay_target = self.map_target(r.relay_addr);
                let client = RelayClient::new(relay_target, r.room_token);
                let dest_id =
                    lock_ignore_poison(&self.relay_default_dest).unwrap_or(RELAY_DEST_BROADCAST);
                let frame = client.encode_data_v2(dest_id, bytes);
                return Ok(self.socket.send_to(&frame, relay_target)?);
            }
        }
        let mapped = self.map_target(target);
        match self.socket.send_to(bytes, mapped) {
            Ok(n) => Ok(n),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::AddrNotAvailable
                        | std::io::ErrorKind::HostUnreachable
                        | std::io::ErrorKind::NetworkUnreachable
                        | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                if let Some(r) = route {
                    let relay_target = self.map_target(r.relay_addr);
                    let client = RelayClient::new(relay_target, r.room_token);
                    let dest_id = lock_ignore_poison(&self.relay_default_dest)
                        .unwrap_or(RELAY_DEST_BROADCAST);
                    let frame = client.encode_data_v2(dest_id, bytes);
                    Ok(self.socket.send_to(&frame, relay_target)?)
                } else {
                    Err(SyncError::from(err))
                }
            }
            Err(err) => Err(SyncError::from(err)),
        }
    }

    /// Configures or clears the room encryption session for this transport.
    pub fn set_crypto(&mut self, crypto: Option<Arc<RoomCryptoSession>>) {
        self.crypto = crypto;
    }

    /// Builder-style helper to attach an optional room encryption session.
    pub fn with_crypto(mut self, crypto: Option<Arc<RoomCryptoSession>>) -> Self {
        self.crypto = crypto;
        self
    }

    /// Returns `true` if packet encryption is enabled on this transport.
    pub fn is_encrypted(&self) -> bool {
        self.crypto.is_some()
    }

    /// Installs (or clears with `None`) the pre-parse datagram interceptor.
    ///
    /// The interceptor sees every inbound datagram first; `true` = consumed.
    pub fn set_datagram_interceptor(&self, interceptor: Option<DatagramInterceptor>) {
        *lock_ignore_poison(&self.interceptor) = interceptor;
    }

    /// Number of inbound datagrams discarded because they were not decodable Syncverse packets.
    pub fn dropped_datagrams(&self) -> u64 {
        self.dropped_datagrams.load(Ordering::Relaxed)
    }

    /// Number of inbound datagrams consumed by the datagram interceptor.
    pub fn intercepted_datagrams(&self) -> u64 {
        self.intercepted_datagrams.load(Ordering::Relaxed)
    }

    /// Number of inbound datagrams that failed AEAD/encryption-mode validation.
    pub fn auth_failed_datagrams(&self) -> u64 {
        self.auth_failed_datagrams.load(Ordering::Relaxed)
    }

    /// Drains the senders (and echo tokens) of `Hello` packets that failed encryption validation.
    pub fn take_pending_auth_rejects(&self) -> Vec<(SocketAddr, u32)> {
        std::mem::take(&mut *lock_ignore_poison(&self.pending_auth_rejects))
    }

    /// Returns the local socket address.
    pub fn local_addr(&self) -> Result<SocketAddr, SyncError> {
        Ok(self.socket.local_addr()?)
    }

    fn serialize_for_udp_into(
        &self,
        packet: &WirePacket,
        encrypted: bool,
        out: &mut Vec<u8>,
        scratch: &mut Vec<u8>,
    ) -> Result<(), SyncError> {
        // Ensure oversized PlaylistState / PollState payloads are truncated cleanly to fit inside
        // a single MTU-safe UDP datagram even with SPNT + AEAD + SVREL2 framing overhead.
        let bounded = match &packet.payload {
            PacketPayload::PlaylistState(pl)
                if pl.encoded_wire_len() > MAX_PLAYLIST_UDP_WIRE_BYTES =>
            {
                Some(WirePacket::playlist_state(
                    pl.truncated_to_wire_budget(MAX_PLAYLIST_UDP_WIRE_BYTES),
                ))
            }
            PacketPayload::PollState(poll)
                if poll.encoded_wire_len() > MAX_PLAYLIST_UDP_WIRE_BYTES =>
            {
                Some(WirePacket::poll_state(
                    poll.truncated_to_wire_budget(MAX_PLAYLIST_UDP_WIRE_BYTES),
                ))
            }
            _ => None,
        };
        let effective = bounded.as_ref().unwrap_or(packet);
        if encrypted {
            if let Some(crypto) = &self.crypto {
                return effective.to_bytes_encrypted_into(crypto, out, scratch);
            }
        }
        effective.try_to_bytes_into(out)
    }

    /// Sends a wire packet to the specified remote target address using reusable scratch buffers.
    pub fn send_packet(&self, packet: &WirePacket, target: SocketAddr) -> Result<usize, SyncError> {
        let mut tx_buf = lock_ignore_poison(&self.tx_buf);
        let mut tx_scratch = lock_ignore_poison(&self.tx_scratch);
        self.serialize_for_udp_into(packet, true, &mut tx_buf, &mut tx_scratch)?;
        self.send_raw_or_relay(&tx_buf, target)
    }

    /// Sends a wire packet and returns `(bytes_sent, encrypted_wire_crc)` so an encrypted
    /// client sending `Hello` can match a host's plaintext `AuthFailed` reply token.
    pub(crate) fn send_packet_with_wire_crc(
        &self,
        packet: &WirePacket,
        target: SocketAddr,
    ) -> Result<(usize, Option<u32>), SyncError> {
        let mut tx_buf = lock_ignore_poison(&self.tx_buf);
        let mut tx_scratch = lock_ignore_poison(&self.tx_scratch);
        self.serialize_for_udp_into(packet, true, &mut tx_buf, &mut tx_scratch)?;
        let wire_crc = if self.crypto.is_some() && tx_buf.len() >= HEADER_LEN {
            Some(u32::from_le_bytes([
                tx_buf[8], tx_buf[9], tx_buf[10], tx_buf[11],
            ]))
        } else {
            None
        };
        let sent = self.send_raw_or_relay(&tx_buf, target)?;
        Ok((sent, wire_crc))
    }

    /// Sends a wire packet in plaintext even on an encrypted transport.
    ///
    /// Reserved for unauthenticated rejection notices (`HelloAck` with a failure status).
    pub fn send_packet_plain(
        &self,
        packet: &WirePacket,
        target: SocketAddr,
    ) -> Result<usize, SyncError> {
        let mut tx_buf = lock_ignore_poison(&self.tx_buf);
        let mut tx_scratch = lock_ignore_poison(&self.tx_scratch);
        self.serialize_for_udp_into(packet, false, &mut tx_buf, &mut tx_scratch)?;
        self.send_raw_or_relay(&tx_buf, target)
    }

    fn intercept(&self, data: &[u8], addr: SocketAddr) -> bool {
        let mut guard = lock_ignore_poison(&self.interceptor);
        match guard.as_mut() {
            Some(f) => f(data, addr),
            None => false,
        }
    }

    /// Takes the typed decode error of the most recently discarded datagram, if any.
    ///
    /// Undecodable datagrams no longer abort `poll_packet`; this keeps their diagnostics.
    pub fn take_last_decode_error(&self) -> Option<SyncError> {
        lock_ignore_poison(&self.last_decode_error).take()
    }

    fn note_undecodable(&self, data: &[u8], addr: SocketAddr, err: &SyncError) {
        self.dropped_datagrams.fetch_add(1, Ordering::Relaxed);
        *lock_ignore_poison(&self.last_decode_error) = Some(err.clone());
        if matches!(err, SyncError::Crypto(_)) {
            self.auth_failed_datagrams.fetch_add(1, Ordering::Relaxed);
            // The packet type byte is visible in the clear header; remember failed Hellos along
            // with an unguessable echo token (either the plaintext `hello.nonce` or the verified
            // encrypted datagram's header CRC32) so the host can send a nonce-bound rejection.
            if data.len() >= HEADER_LEN
                && data[..4] == crate::wire::WIRE_MAGIC
                && data[4] == PacketType::Hello as u8
            {
                let reject_token = if (data[5] & FLAG_ENCRYPTED) == 0 {
                    match WirePacket::from_bytes(data) {
                        Ok(WirePacket {
                            payload: PacketPayload::Hello(hello),
                            ..
                        }) => Some(hello.nonce),
                        _ => None,
                    }
                } else {
                    let body_len = u16::from_le_bytes([data[6], data[7]]) as usize;
                    if data.len() >= HEADER_LEN + body_len {
                        let expected_crc =
                            u32::from_le_bytes([data[8], data[9], data[10], data[11]]);
                        let actual_crc =
                            syncverse_common::Crc32::digest(&data[HEADER_LEN..HEADER_LEN + body_len]);
                        (actual_crc == expected_crc).then_some(expected_crc)
                    } else {
                        None
                    }
                };
                if let Some(token) = reject_token {
                    let mut pending = lock_ignore_poison(&self.pending_auth_rejects);
                    if let Some((_, existing_tok)) =
                        pending.iter_mut().find(|(a, _)| *a == addr)
                    {
                        *existing_tok = token;
                    } else if pending.len() < MAX_PENDING_REJECTS {
                        pending.push((addr, token));
                    }
                }
            }
        }
    }

    /// Polls for an incoming wire packet without blocking.
    ///
    /// Datagrams that are consumed by the interceptor, or that are not decodable Syncverse
    /// packets (garbage, STUN, wrong password), are skipped and counted while the receive
    /// queue keeps draining, so one stray datagram never ends a caller's drain loop.
    ///
    /// Returns `Ok(Some((packet, addr)))` if a valid packet arrived, `Ok(None)` if the queue
    /// is empty, or `Err(...)` on a genuine socket failure.
    pub fn poll_packet(&self) -> Result<Option<(WirePacket, SocketAddr)>, SyncError> {
        let mut rx_buf = lock_ignore_poison(&self.rx_buf);
        let mut rx_scratch = lock_ignore_poison(&self.rx_scratch);
        for _ in 0..MAX_DATAGRAMS_PER_POLL {
            match self.socket.recv_from(&mut rx_buf) {
                Ok((n, addr)) => {
                    let raw = &rx_buf[..n];
                    let mut effective_data = raw;
                    let mut effective_addr = addr;

                    // When a relay route is configured on this transport, unwrap matching
                    // SVREL2 (per-peer virtual SocketAddr) or legacy SVREL1 Data frames zero-copy.
                    let mut unwrapped_relay = false;
                    if looks_like_relay(raw) {
                        if let Some(route) = *lock_ignore_poison(&self.relay) {
                            if normalize_mapped_addr(addr) == normalize_mapped_addr(route.relay_addr)
                            {
                                if let Ok((kind, token, sender_id, _dest_id, payload)) =
                                    RelayV2Frame::decode_slice(raw)
                                {
                                    if kind == RelayV2FrameKind::CookieChallenge
                                        && token == route.room_token
                                        && payload.len() == crate::relay::RELAY_COOKIE_LEN
                                    {
                                        let cookie = u32::from_be_bytes([
                                            payload[0], payload[1], payload[2], payload[3],
                                        ]);
                                        let relay_target = self.map_target(route.relay_addr);
                                        let client =
                                            RelayClient::new(relay_target, route.room_token);
                                        let _ = client.send_register_v2_with_cookie(
                                            &self.socket,
                                            cookie,
                                        );
                                        continue;
                                    }
                                    if kind == RelayV2FrameKind::Data
                                        && token == route.room_token
                                        && sender_id != 0
                                    {
                                        let vaddr = relay_virtual_addr(sender_id);
                                        let mut peers = lock_ignore_poison(&self.relay_peers);
                                        if !peers.contains_key(&vaddr)
                                            && peers.len() >= MAX_TRACKED_RELAY_PEERS
                                        {
                                            if let Some(&evict) = peers.keys().next() {
                                                peers.remove(&evict);
                                            }
                                        }
                                        peers.insert(vaddr, sender_id);
                                        drop(peers);
                                        effective_data = payload;
                                        effective_addr = vaddr;
                                        unwrapped_relay = true;
                                    }
                                } else if let Ok((kind, token, payload)) =
                                    RelayFrame::decode_slice(raw)
                                {
                                    if kind == RelayFrameKind::Data && token == route.room_token {
                                        effective_data = payload;
                                        effective_addr = route.relay_addr;
                                        unwrapped_relay = true;
                                    }
                                }
                            }
                            if !unwrapped_relay {
                                // Drop malformed, RegisterAck, or wrong-room relay frames cleanly.
                                continue;
                            }
                        }
                    }

                    if !unwrapped_relay && self.intercept(effective_data, effective_addr) {
                        self.intercepted_datagrams.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    match WirePacket::from_encrypted_bytes_with_scratch(
                        effective_data,
                        self.crypto.as_deref(),
                        &mut rx_scratch,
                    ) {
                        Ok(packet) => return Ok(Some((packet, effective_addr))),
                        Err(err) => {
                            // A plaintext rejection (HelloAck with failure status) is the only
                            // unauthenticated packet accepted on an encrypted transport.
                            if self.crypto.is_some() {
                                if let Ok(plain) = WirePacket::from_bytes(effective_data) {
                                    if plain.is_hello_rejection() {
                                        return Ok(Some((plain, effective_addr)));
                                    }
                                }
                            }
                            self.note_undecodable(effective_data, effective_addr, &err);
                        }
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
                Err(ref e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    continue
                }
                Err(e) => return Err(SyncError::from(e)),
            }
        }
        Ok(None)
    }

    /// Returns an immutable reference to the underlying `UdpSocket`.
    pub fn socket(&self) -> &UdpSocket {
        &self.socket
    }
}

/// Tracked client connection state on the host server.
#[derive(Debug, Clone)]
pub struct ClientSession {
    /// Assigned client identifier.
    pub client_id: u32,
    /// Remote socket address.
    pub addr: SocketAddr,
    /// Measured round-trip time in milliseconds.
    pub rtt_ms: u64,
    /// Last received instant.
    pub last_seen: Instant,
    /// Whether client completed pre-roll decode and reported ready for current barrier session.
    pub barrier_preroll_ready: bool,
    /// Persistent readiness state of the peer ("Ready to Watch" checkbox).
    pub is_user_ready: bool,
    /// Whether peer currently has media loaded.
    pub has_media: bool,
    /// Loaded media file basename.
    pub filename: String,
    /// Media container duration in milliseconds.
    pub duration_ms: u64,
    /// Media file size on disk in bytes.
    pub file_size_bytes: u64,
    /// Peer username.
    pub username: String,
    /// SHA-256 fingerprint hash of the loaded media.
    pub media_hash: [u8; 32],
    /// Nonce of the `Hello` this session was last (re)joined with (`0` = implicit join).
    pub hello_nonce: u32,
    /// Whether the peer currently reports a buffering / decoder-stall condition.
    pub is_buffering: bool,
    /// Last reported sync phase drift in milliseconds (positive = behind, negative = ahead).
    pub drift_ms: i32,
    /// Classified NAT election tier (`0` = Open, `1` = EndpointIndependent, `2` = Unknown, `3` = Symmetric).
    pub nat_tier: u8,
    /// Sliding window of recent RTT probe samples in milliseconds for jitter smoothing.
    rtt_samples: VecDeque<u64>,
    /// Exponential moving average of recent RTT probe samples in milliseconds.
    rtt_ema_ms: f64,
    /// Last instant a `RequestSyncSnapshot` welcome burst was sent to this peer (cooldown guard).
    last_snapshot_sent: Option<Instant>,
}

impl ClientSession {
    fn new(addr: SocketAddr, client_id: u32, rtt_ms: u64) -> Self {
        let mut rtt_samples = VecDeque::with_capacity(HOST_RTT_WINDOW_SIZE);
        if rtt_ms > 0 {
            rtt_samples.push_back(rtt_ms);
        }
        Self {
            client_id,
            addr,
            rtt_ms,
            last_seen: Instant::now(),
            barrier_preroll_ready: false,
            is_user_ready: false,
            has_media: false,
            filename: String::new(),
            duration_ms: 0,
            file_size_bytes: 0,
            username: String::new(),
            media_hash: [0u8; 32],
            hello_nonce: 0,
            is_buffering: false,
            drift_ms: 0,
            nat_tier: 2,
            rtt_samples,
            rtt_ema_ms: rtt_ms as f64,
            last_snapshot_sent: None,
        }
    }

    /// Incorporates a new measured RTT sample into the per-client EMA and sliding window,
    /// updating `self.rtt_ms` to a jitter-resilient conservative estimate so `max_rtt_ms()`
    /// neither collapses on a momentary low sample nor latches forever onto a single outlier.
    fn record_rtt_sample(&mut self, sample_ms: u64) {
        if self.rtt_samples.len() >= HOST_RTT_WINDOW_SIZE {
            self.rtt_samples.pop_front();
        }
        self.rtt_samples.push_back(sample_ms);

        if self.rtt_samples.len() == 1 {
            self.rtt_ema_ms = sample_ms as f64;
        } else {
            self.rtt_ema_ms = HOST_RTT_EMA_ALPHA * (sample_ms as f64)
                + (1.0 - HOST_RTT_EMA_ALPHA) * self.rtt_ema_ms;
        }

        let mut sorted = [0u64; HOST_RTT_WINDOW_SIZE];
        let n = self.rtt_samples.len();
        for (idx, &val) in self.rtt_samples.iter().enumerate() {
            sorted[idx] = val;
        }
        sorted[..n].sort_unstable();
        // Trimmed windowed max: when >= 4 samples are available, discard the single highest
        // extreme outlier while preserving the true upper jitter envelope for barrier budgeting.
        let windowed_conservative = if n >= 4 { sorted[n - 2] } else { sorted[n - 1] };
        let ema_rounded = self.rtt_ema_ms.round().max(0.0) as u64;
        self.rtt_ms = windowed_conservative.max(ema_rounded);
    }
}

/// Maximum number of recent chat messages retained by [`HostServer`] for late-joiner welcome replay.
const CHAT_REPLAY_BUFFER_CAPACITY: usize = 32;

/// Maximum age of an unanswered NTP probe before it is evicted from `pending_probes` (10 seconds).
const PENDING_PROBE_TTL_NS: u64 = 10_000_000_000;

/// Upper bound on queued internal event vectors to prevent unbounded memory growth.
const MAX_PENDING_EVENTS: usize = 1024;

/// Pushes an item onto a queue `Vec`, evicting the oldest entry if `max` is reached.
#[inline]
fn push_bounded<T>(vec: &mut Vec<T>, item: T, max: usize) {
    if vec.len() >= max {
        vec.remove(0);
    }
    vec.push(item);
}

/// Cold-path host moderation & room-lock state, boxed inside [`HostServer`] to keep the
/// host struct compact (preventing enum-variant bloat in downstream role enums).
#[derive(Debug, Default)]
struct ModerationState {
    room_locked: bool,
    banned_ips: HashSet<IpAddr>,
    banned_usernames: HashSet<String>,
    banned_peer_ips: HashMap<String, IpAddr>,
}

/// Host watch-party server managing UDP transport, NTP timekeeping, and barrier synchronization.
pub struct HostServer {
    transport: UdpSyncTransport,
    start_instant: Instant,
    clients: HashMap<SocketAddr, ClientSession>,
    newly_joined_peers: Vec<SocketAddr>,
    host_peer_status: Option<PeerStatusPayload>,
    pending_peer_controls: Vec<(SocketAddr, PeerControlPayload)>,
    room_sequence: u64,
    ref_media_pts_ms: u64,
    target_speed: f64,
    is_paused: bool,
    host_locked: bool,
    moderation: Box<ModerationState>,
    dj_allowlist: HashSet<String>,
    active_poll: Option<PollStatePayload>,
    shared_playlist: Option<PlaylistStatePayload>,
    barrier: BarrierStateMachine,
    barrier_session_id: u32,
    barrier_prepare_started_at: Option<Instant>,
    barrier_prepare_retransmits_left: u8,
    barrier_prepare_next_retransmit: Option<Instant>,
    barrier_commit_retransmits_left: u8,
    barrier_commit_next_retransmit: Option<Instant>,
    scheduled_unpause_server_ms: Option<u64>,
    chat_messages: Vec<ChatMessagePayload>,
    chat_replay_buffer: VecDeque<(u32, u64, u64, Vec<u8>)>,
    next_chat_seq: u32,
    control_retransmit: ControlRetransmitRing,
    reactions: Vec<ReactionPayload>,
    pending_probes: HashMap<u32, (SocketAddr, u64)>,
    next_probe_id: u32,
    barrier_preroll_budget_ms: u32,
    resilience: ResilienceConfig,
    host_epoch: u32,
    next_client_id: u32,
    max_clients: usize,
    departed: Vec<DepartedPeer>,
    tombstones: HashMap<SocketAddr, Instant>,
    reject_cooldown: HashMap<SocketAddr, Instant>,
}

impl HostServer {
    /// Binds a new `HostServer` to the specified local socket address.
    pub fn bind<A: ToSocketAddrs>(addr: A) -> Result<Self, SyncError> {
        let transport = UdpSyncTransport::bind(addr)?;
        Self::from_transport(transport)
    }

    /// Initializes a new `HostServer` from an already-bound `UdpSocket`.
    pub fn from_socket(socket: UdpSocket) -> Result<Self, SyncError> {
        let transport = UdpSyncTransport::from_socket(socket)?;
        Self::from_transport(transport)
    }

    /// Binds a dual-stack UDP socket on `port` via [`bind_dual_stack_udp`] and initializes a
    /// new `HostServer` accepting both IPv4 and IPv6 peers where supported by the OS.
    pub fn bind_dual_stack(port: u16) -> Result<Self, SyncError> {
        let socket = bind_dual_stack_udp(port)?;
        Self::from_socket(socket)
    }

    fn from_transport(transport: UdpSyncTransport) -> Result<Self, SyncError> {
        let host_epoch = random_u32()?;
        Ok(Self {
            transport,
            start_instant: Instant::now(),
            clients: HashMap::new(),
            newly_joined_peers: Vec::new(),
            host_peer_status: None,
            pending_peer_controls: Vec::new(),
            room_sequence: 1,
            ref_media_pts_ms: 0,
            target_speed: 1.0,
            is_paused: true,
            host_locked: false,
            moderation: Box::default(),
            dj_allowlist: HashSet::new(),
            active_poll: None,
            shared_playlist: None,
            barrier: BarrierStateMachine::default(),
            barrier_session_id: 0,
            barrier_prepare_started_at: None,
            barrier_prepare_retransmits_left: 0,
            barrier_prepare_next_retransmit: None,
            barrier_commit_retransmits_left: 0,
            barrier_commit_next_retransmit: None,
            scheduled_unpause_server_ms: None,
            chat_messages: Vec::new(),
            chat_replay_buffer: VecDeque::with_capacity(CHAT_REPLAY_BUFFER_CAPACITY),
            next_chat_seq: 1,
            control_retransmit: ControlRetransmitRing::default(),
            reactions: Vec::new(),
            pending_probes: HashMap::new(),
            next_probe_id: 1,
            barrier_preroll_budget_ms: 0,
            resilience: ResilienceConfig::default(),
            host_epoch,
            next_client_id: 1,
            max_clients: DEFAULT_MAX_CLIENTS,
            departed: Vec::new(),
            tombstones: HashMap::new(),
            reject_cooldown: HashMap::new(),
        })
    }

    /// Replaces the resilience timeouts (only `host_prune_timeout` is used host-side).
    pub fn set_resilience(&mut self, cfg: ResilienceConfig) {
        self.resilience = cfg;
    }

    /// Builder-style variant of [`HostServer::set_resilience`].
    pub fn with_resilience(mut self, cfg: ResilienceConfig) -> Self {
        self.resilience = cfg;
        self
    }

    /// Returns the active resilience configuration.
    pub fn resilience(&self) -> &ResilienceConfig {
        &self.resilience
    }

    /// Caps the number of simultaneously registered peers (further `Hello`s get `HostFull`).
    pub fn set_max_clients(&mut self, max_clients: usize) {
        self.max_clients = max_clients;
    }

    /// Random identifier of this host run, announced in every `HelloAck`.
    pub fn host_epoch(&self) -> u32 {
        self.host_epoch
    }

    /// Allocates a client id: the requested one if free, otherwise the next unused value of a
    /// strictly monotonic counter (never `len() + 1`, which collides after a prune).
    fn alloc_client_id(&mut self, requested: u32) -> u32 {
        if requested != 0 && !self.clients.values().any(|c| c.client_id == requested) {
            return requested;
        }
        loop {
            let id = self.next_client_id;
            self.next_client_id = self.next_client_id.wrapping_add(1).max(1);
            if !self.clients.values().any(|c| c.client_id == id) {
                return id;
            }
        }
    }

    /// Configures or clears the room encryption session on the host transport.
    pub fn set_crypto(&mut self, crypto: Option<Arc<RoomCryptoSession>>) {
        self.transport.set_crypto(crypto);
    }

    /// Builder-style helper to attach an optional room encryption session.
    pub fn with_crypto(mut self, crypto: Option<Arc<RoomCryptoSession>>) -> Self {
        self.transport.set_crypto(crypto);
        self
    }

    /// Returns `true` if packet encryption is enabled on this host server.
    pub fn is_encrypted(&self) -> bool {
        self.transport.is_encrypted()
    }

    /// Returns the local bound socket address.
    pub fn local_addr(&self) -> Result<SocketAddr, SyncError> {
        self.transport.local_addr()
    }

    /// Returns the underlying room UDP socket (non-blocking), so NAT traversal can share the
    /// exact same local port and therefore the same NAT mapping as the room traffic.
    pub fn socket(&self) -> &UdpSocket {
        self.transport.socket()
    }

    /// Installs (or clears with `None`) a pre-parse datagram interceptor.
    ///
    /// The callback sees every inbound datagram before wire decoding; returning `true`
    /// consumes it (STUN responses, hole-punch probes). It is never called re-entrantly.
    pub fn set_datagram_interceptor(&self, interceptor: Option<DatagramInterceptor>) {
        self.transport.set_datagram_interceptor(interceptor);
    }

    /// Configures or clears the optional `SVREL2`/`SVREL1` UDP relay fallback endpoint and 16-byte room token.
    pub fn set_relay(&self, relay: Option<(SocketAddr, [u8; 16])>) {
        self.transport.set_relay(relay);
    }

    /// Sends an `SVREL2` registration / keep-alive datagram to the configured relay server.
    pub fn send_relay_register(&self) -> Result<usize, SyncError> {
        self.transport.send_relay_register()
    }

    /// Enables or disables sending outbound packets encapsulated through the configured `SVREL1` relay.
    pub fn set_relay_active(&self, active: bool) {
        self.transport.set_relay_active(active);
    }

    /// Returns `true` when outbound packets are currently routed through the configured `SVREL1` relay.
    pub fn is_relay_active(&self) -> bool {
        self.transport.is_relay_active()
    }

    /// Number of inbound datagrams discarded as undecodable (garbage, wrong key, stray protocols).
    pub fn dropped_datagrams(&self) -> u64 {
        self.transport.dropped_datagrams()
    }

    /// Number of inbound datagrams consumed by the interceptor.
    pub fn intercepted_datagrams(&self) -> u64 {
        self.transport.intercepted_datagrams()
    }

    /// Takes the typed decode error of the most recently discarded datagram, if any.
    pub fn take_last_decode_error(&self) -> Option<SyncError> {
        self.transport.take_last_decode_error()
    }

    /// Returns the current monotonic server time in nanoseconds.
    #[inline]
    pub fn current_server_nanos(&self) -> u64 {
        self.start_instant.elapsed().as_nanos() as u64
    }

    /// Returns the current monotonic server wall time in milliseconds.
    #[inline]
    pub fn current_server_wall_ms(&self) -> u64 {
        self.start_instant.elapsed().as_millis() as u64
    }

    /// Registers or updates a client connection with known RTT.
    pub fn register_client(&mut self, addr: SocketAddr, client_id: u32, rtt_ms: u64) {
        self.clients
            .insert(addr, ClientSession::new(addr, client_id, rtt_ms));
    }

    /// Updates the measured RTT for a connected client address using EMA and sliding-window smoothing.
    pub fn update_client_rtt(&mut self, addr: SocketAddr, rtt_ms: u64) {
        if let Some(client) = self.clients.get_mut(&addr) {
            client.record_rtt_sample(rtt_ms);
            client.last_seen = Instant::now();
        }
    }

    /// Sends an NTP probe request to a specific client address to measure round-trip time.
    pub fn send_ntp_probe_to(&mut self, target: SocketAddr) -> Result<u32, SyncError> {
        let probe_id = self.next_probe_id;
        self.next_probe_id = self.next_probe_id.wrapping_add(1);
        let t1 = self.current_server_nanos();
        // Expire unanswered probes older than 10 seconds
        self.pending_probes
            .retain(|_, (_, sent_ns)| t1.saturating_sub(*sent_ns) <= PENDING_PROBE_TTL_NS);
        self.pending_probes.insert(probe_id, (target, t1));
        let packet = WirePacket::ntp_request(probe_id, t1);
        self.transport.send_packet(&packet, target)?;
        Ok(probe_id)
    }

    /// Sends an NTP RTT probe to every connected client so `client.rtt_ms` stays populated.
    ///
    /// Returns the number of probes successfully transmitted.
    pub fn probe_all_clients_rtt(&mut self) -> usize {
        let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
        let mut sent = 0;
        for addr in targets {
            if self.send_ntp_probe_to(addr).is_ok() {
                sent += 1;
            }
        }
        sent
    }

    /// Returns the maximum RTT across all connected clients: $\max_i(\text{RTT}_i)$.
    pub fn max_rtt_ms(&self) -> u64 {
        self.clients.values().map(|c| c.rtt_ms).max().unwrap_or(0)
    }

    /// Returns an immutable reference to the map of tracked clients.
    pub fn clients(&self) -> &HashMap<SocketAddr, ClientSession> {
        &self.clients
    }

    /// Updates the media playback state and reference presentation position.
    pub fn set_media_state(&mut self, ref_media_pts_ms: u64, target_speed: f64, paused: bool) {
        self.ref_media_pts_ms = ref_media_pts_ms;
        self.target_speed = target_speed;
        self.is_paused = paused;
    }

    /// Seeds a newly promoted [`HostServer`] from a [`MigrationTimelineSnapshot`].
    ///
    /// Restores presentation position, target speed, and pause state while advancing
    /// `room_sequence` strictly past `snapshot.last_room_sequence` so migrating peers accept
    /// the new host's room state immediately.
    pub fn seed_from_migration(&mut self, snapshot: &MigrationTimelineSnapshot) {
        self.ref_media_pts_ms = snapshot.ref_media_pts_ms;
        self.target_speed = if snapshot.target_speed.is_finite() {
            snapshot.target_speed.clamp(0.1, 8.0)
        } else {
            1.0
        };
        self.is_paused = snapshot.is_paused;
        self.room_sequence = self
            .room_sequence
            .max(snapshot.last_room_sequence.saturating_add(1));
    }

    /// Returns whether media playback is currently paused on the host.
    pub fn is_paused(&self) -> bool {
        self.is_paused
    }

    /// Enables or disables DJ / host-only playback control locking.
    pub fn set_host_locked(&mut self, locked: bool) {
        self.host_locked = locked;
    }

    /// Returns `true` when DJ / host-only playback control lock is active.
    pub fn is_host_locked(&self) -> bool {
        self.host_locked
    }

    fn canonical_ip(ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            v4 => v4,
        }
    }

    fn normalize_username(username: &str) -> String {
        username.trim().to_lowercase()
    }

    fn is_banned(&self, ip: IpAddr, username: &str) -> bool {
        if self.moderation.banned_ips.contains(&Self::canonical_ip(ip)) {
            return true;
        }
        let normalized = Self::normalize_username(username);
        !normalized.is_empty() && self.moderation.banned_usernames.contains(&normalized)
    }

    fn find_peer_for_moderation(&self, target_username_or_id: &str) -> Option<(SocketAddr, u32, String)> {
        let trimmed = target_username_or_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        let target_lower = trimmed.to_lowercase();
        if let Some((&addr, client)) = self
            .clients
            .iter()
            .find(|(_, c)| !c.username.is_empty() && c.username.trim().to_lowercase() == target_lower)
        {
            return Some((addr, client.client_id, client.username.clone()));
        }
        if let Ok(target_id) = trimmed.parse::<u32>() {
            if let Some((&addr, client)) = self.clients.iter().find(|(_, c)| c.client_id == target_id)
            {
                return Some((addr, client.client_id, client.username.clone()));
            }
        }
        None
    }

    /// Locks or unlocks the room against new joiners, broadcasting a [`ModerationNoticePayload`]
    /// (`RoomLocked` / `RoomUnlocked`) to all connected peers when the state changes.
    pub fn set_room_locked(&mut self, locked: bool) {
        if self.moderation.room_locked == locked {
            return;
        }
        self.moderation.room_locked = locked;
        let action = if locked {
            ModerationAction::RoomLocked
        } else {
            ModerationAction::RoomUnlocked
        };
        let packet = WirePacket::moderation_notice(action, 0, "");
        let now = Instant::now();
        let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for addr in targets {
            let _ = self.transport.send_packet(&packet, addr);
            self.control_retransmit.track(addr, packet.clone(), now);
        }
    }

    /// Returns `true` when the room is locked against new joiners.
    pub fn is_room_locked(&self) -> bool {
        self.moderation.room_locked
    }

    /// Kicks a connected peer matched by username (case-insensitive) or numeric `client_id`.
    ///
    /// Sends `ModerationNotice(Kicked)` followed by `Bye(Kicked)` to the peer, removes its active
    /// session, and returns `Some((client_id, username))`. Kicked peers may rejoin afterward.
    pub fn kick_peer(&mut self, target_username_or_id: &str, reason: &str) -> Option<(u32, String)> {
        let (addr, client_id, username) = self.find_peer_for_moderation(target_username_or_id)?;
        let notice = WirePacket::moderation_notice(ModerationAction::Kicked, client_id, reason);
        let bye = WirePacket::bye(ByeReason::Kicked, client_id);
        let _ = self.transport.send_packet(&notice, addr);
        let _ = self.transport.send_packet(&bye, addr);
        self.remove_client(addr, ByeReason::Kicked);
        Some((client_id, username))
    }

    /// Bans a connected peer matched by username (case-insensitive) or numeric `client_id`.
    ///
    /// Adds both the peer's IP address and normalized lowercase username to the banlist, sends
    /// `ModerationNotice(Banned)` followed by `Bye(Banned)`, removes its active session, and
    /// returns `Some((client_id, username))`.
    pub fn ban_peer(&mut self, target_username_or_id: &str, reason: &str) -> Option<(u32, String)> {
        let (addr, client_id, username) = self.find_peer_for_moderation(target_username_or_id)?;
        let ip = Self::canonical_ip(addr.ip());
        // Never ban the relay server's own IP address (relayed SVREL2 peers carry unique
        // per-sender virtual IPs, and legacy SVREL1 fallback must never lock out other peers).
        let is_relay_server_ip = self
            .transport
            .relay_addr()
            .is_some_and(|r| Self::canonical_ip(r.ip()) == ip);
        if !is_relay_server_ip {
            self.moderation.banned_ips.insert(ip);
        }
        let normalized = Self::normalize_username(&username);
        if !normalized.is_empty() {
            self.moderation.banned_usernames.insert(normalized.clone());
            if !is_relay_server_ip {
                self.moderation.banned_peer_ips.insert(normalized, ip);
            }
        }
        let notice = WirePacket::moderation_notice(ModerationAction::Banned, client_id, reason);
        let bye = WirePacket::bye(ByeReason::Banned, client_id);
        let _ = self.transport.send_packet(&notice, addr);
        let _ = self.transport.send_packet(&bye, addr);
        self.remove_client(addr, ByeReason::Banned);
        Some((client_id, username))
    }

    /// Bans a username even if that peer is not currently connected.
    ///
    /// Returns `true` if the username was newly inserted into the banlist.
    pub fn ban_username(&mut self, username: &str) -> bool {
        let normalized = Self::normalize_username(username);
        if normalized.is_empty() {
            return false;
        }
        self.moderation.banned_usernames.insert(normalized)
    }

    /// Removes a matching lowercase username (and its recorded IP if no other banned username
    /// shares it) or parsed [`IpAddr`] from the banlist.
    ///
    /// Returns `true` if any ban entry was removed.
    pub fn unban_peer(&mut self, target: &str) -> bool {
        let trimmed = target.trim();
        if trimmed.is_empty() {
            return false;
        }
        let mut removed = false;
        if let Ok(ip) = trimmed.parse::<IpAddr>() {
            let canon = Self::canonical_ip(ip);
            if self.moderation.banned_ips.remove(&canon) {
                removed = true;
            }
            self.moderation.banned_peer_ips.retain(|_, &mut mapped| mapped != canon);
        }
        let normalized = Self::normalize_username(trimmed);
        if self.moderation.banned_usernames.remove(&normalized) {
            removed = true;
            if let Some(ip) = self.moderation.banned_peer_ips.remove(&normalized) {
                if !self.moderation.banned_peer_ips.values().any(|&other| other == ip) {
                    self.moderation.banned_ips.remove(&ip);
                }
            }
        }
        removed
    }

    /// Returns a sorted snapshot of all banned (lowercased) usernames.
    pub fn banned_usernames(&self) -> Vec<String> {
        let mut list: Vec<String> = self.moderation.banned_usernames.iter().cloned().collect();
        list.sort();
        list
    }

    /// Grants playback control permission to `username` while [`Self::is_host_locked`] is active.
    pub fn allow_dj(&mut self, username: &str) {
        let normalized = username.trim().to_lowercase();
        if !normalized.is_empty() {
            self.dj_allowlist.insert(normalized);
        }
    }

    /// Revokes playback control permission from `username`.
    pub fn deny_dj(&mut self, username: &str) {
        let normalized = username.trim().to_lowercase();
        self.dj_allowlist.remove(&normalized);
    }

    /// Returns the normalized (trimmed, lowercased) set of usernames permitted to control playback.
    pub fn dj_allowlist(&self) -> &HashSet<String> {
        &self.dj_allowlist
    }

    /// Returns `true` if the peer at `addr` is permitted to issue playback controls
    /// (`Play`, `Pause`, `Seek`, `SetSpeed`).
    ///
    /// Always returns `true` when [`Self::is_host_locked`] is `false`. When locked, only
    /// peers whose non-empty username is present in [`Self::dj_allowlist`] are permitted.
    pub fn can_peer_control(&self, addr: SocketAddr) -> bool {
        if !self.host_locked {
            return true;
        }
        let Some(client) = self.clients.get(&addr) else {
            return false;
        };
        let normalized = client.username.trim().to_lowercase();
        !normalized.is_empty() && self.dj_allowlist.contains(&normalized)
    }

    /// Returns the authoritative active room poll, if any.
    pub fn active_poll(&self) -> Option<&PollStatePayload> {
        self.active_poll.as_ref()
    }

    /// Sets or clears the authoritative active room poll stored for late-joiner welcome replay.
    pub fn set_active_poll(&mut self, poll: Option<PollStatePayload>) {
        self.active_poll = poll;
    }

    /// Returns the authoritative shared playlist queue stored for late-joiner welcome replay, if any.
    pub fn shared_playlist(&self) -> Option<&PlaylistStatePayload> {
        self.shared_playlist.as_ref()
    }

    /// Sets or clears the authoritative shared playlist queue stored for late-joiner welcome replay.
    pub fn set_shared_playlist(&mut self, playlist: Option<PlaylistStatePayload>) {
        self.shared_playlist = playlist;
    }

    /// Broadcasts the currently stored shared playlist queue (`PlaylistState`, `0x0F`) to all
    /// connected peers. Returns `Ok(0)` if no shared playlist is currently set.
    pub fn broadcast_playlist_state(&mut self) -> Result<usize, SyncError> {
        let Some(playlist) = self.shared_playlist.clone() else {
            return Ok(0);
        };
        let packet = WirePacket::playlist_state(playlist);
        let now = Instant::now();
        let mut sent_count = 0;
        let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for addr in targets {
            if self.transport.send_packet(&packet, addr).is_ok() {
                self.control_retransmit.track(addr, packet.clone(), now);
                sent_count += 1;
            }
        }
        Ok(sent_count)
    }

    /// Stores `poll` as the authoritative active room poll and broadcasts a `PollState` (`0x0B`)
    /// packet to all connected peers.
    pub fn broadcast_poll_state(&mut self, poll: PollStatePayload) -> Result<usize, SyncError> {
        self.active_poll = Some(poll.clone());
        let packet = WirePacket::poll_state(poll);
        let now = Instant::now();
        let mut sent_count = 0;
        let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for addr in targets {
            if self.transport.send_packet(&packet, addr).is_ok() {
                self.control_retransmit.track(addr, packet.clone(), now);
                sent_count += 1;
            }
        }
        Ok(sent_count)
    }

    /// Drives scheduled exponential-backoff retransmissions (`100/200/400ms`, max 3 retries) for
    /// unacknowledged critical control packets (`ChatMessage`, `PollState`, `PlaylistState`,
    /// `ModerationNotice`). Called automatically from [`Self::poll_and_process`].
    pub fn tick_control_retransmits(&mut self) {
        self.tick_control_retransmits_at(Instant::now());
    }

    /// Advances unacked control packet retransmissions against explicit timestamp `now`.
    pub fn tick_control_retransmits_at(&mut self, now: Instant) {
        for (target, packet) in self.control_retransmit.collect_due(now) {
            let _ = self.transport.send_packet(&packet, target);
        }
    }

    /// Returns the number of unacknowledged critical control packets currently queued.
    pub fn pending_control_acks(&self) -> usize {
        self.control_retransmit.len()
    }

    /// Broadcasts a voluntary `HostHandoff` (`0x0C`) packet twice to every connected peer for
    /// UDP loss tolerance, transferring timeline authority and target endpoint details.
    pub fn broadcast_host_handoff(
        &mut self,
        target_client_id: u32,
        target_addr: SocketAddr,
    ) -> Result<usize, SyncError> {
        let clamped_speed = if self.target_speed.is_finite() {
            self.target_speed.clamp(0.1, 8.0)
        } else {
            1.0
        };
        let target_speed_q16 = (clamped_speed * 65536.0).round() as u32;
        let packet = WirePacket::host_handoff(HostHandoffPayload {
            target_client_id,
            target_addr,
            ref_media_pts_ms: self.ref_media_pts_ms,
            target_speed_q16,
            is_paused: self.is_paused,
            room_sequence: self.room_sequence,
            host_epoch: self.host_epoch,
        });
        let mut sent_count = 0;
        let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for addr in targets {
            let first = self.transport.send_packet(&packet, addr).is_ok();
            let second = self.transport.send_packet(&packet, addr).is_ok();
            if first || second {
                sent_count += 1;
            }
        }
        Ok(sent_count)
    }

    /// Returns the reference media presentation position in milliseconds.
    pub fn ref_media_pts_ms(&self) -> u64 {
        self.ref_media_pts_ms
    }

    /// Polls for incoming UDP datagrams, automatically handling NTP probes, barrier acks, and seeks.
    pub fn poll_and_process(&mut self) -> Result<Option<(WirePacket, SocketAddr)>, SyncError> {
        self.tick_barrier();
        self.tick_control_retransmits();
        let res = self.transport.poll_packet()?;
        self.flush_auth_rejects();
        if let Some((ref packet, addr)) = res {
            let now = Instant::now();

            // Enforce IP banlist before any session-creating or relay logic.
            // `Hello` still enters `handle_hello` so banned peers receive `HelloStatus::Banned`.
            if self.moderation.banned_ips.contains(&Self::canonical_ip(addr.ip())) {
                if let PacketPayload::Hello(hello) = &packet.payload {
                    self.handle_hello(addr, hello);
                }
                return Ok(None);
            }

            // Session-control packets never create a session implicitly.
            match &packet.payload {
                PacketPayload::Hello(hello) => {
                    self.handle_hello(addr, hello);
                    return Ok(res);
                }
                PacketPayload::ControlAck(ack) => {
                    if let Some(client) = self.clients.get_mut(&addr) {
                        client.last_seen = now;
                    }
                    self.control_retransmit
                        .ack(addr, ack.acked_type, ack.sequence);
                    return Ok(res);
                }
                PacketPayload::Heartbeat(hb) => {
                    if let Some(client) = self.clients.get_mut(&addr) {
                        client.last_seen = now;
                        if !hb.is_reply {
                            let _ = self
                                .transport
                                .send_packet(&WirePacket::heartbeat(hb.seq, true), addr);
                        }
                    } else if !hb.is_reply {
                        // Unknown (restarted host / pruned peer): tell it to rejoin.
                        let _ = self
                            .transport
                            .send_packet(&WirePacket::bye(ByeReason::NotJoined, 0), addr);
                    }
                    return Ok(res);
                }
                PacketPayload::Bye(bye) => {
                    if bye.reason == ByeReason::Leave {
                        self.remove_client(addr, ByeReason::Leave);
                    }
                    return Ok(res);
                }
                PacketPayload::HelloAck(_) => return Ok(res),
                _ => {}
            }

            if self
                .tombstones
                .get(&addr)
                .is_some_and(|t| t.elapsed() < BYE_TOMBSTONE)
            {
                return Ok(res);
            }
            let is_new_client = !self.clients.contains_key(&addr);
            if is_new_client {
                // P0-7: Never allow implicit session creation via non-Hello packets when
                // room lock or username banlist governance is active.
                if self.moderation.room_locked || !self.moderation.banned_usernames.is_empty() {
                    let _ = self
                        .transport
                        .send_packet(&WirePacket::bye(ByeReason::NotJoined, 0), addr);
                    return Ok(None);
                }
                if self.clients.len() >= self.max_clients {
                    return Ok(res);
                }
                let id = self.alloc_client_id(0);
                self.clients.insert(addr, ClientSession::new(addr, id, 0));
                push_bounded(&mut self.newly_joined_peers, addr, MAX_PENDING_EVENTS);
            } else if let Some(c) = self.clients.get_mut(&addr) {
                c.last_seen = now;
            }

            match &packet.payload {
                PacketPayload::NtpProbeRequest(req) => {
                    let t2 = self.current_server_nanos();
                    let t3 = self.current_server_nanos();
                    let resp = WirePacket::ntp_response(req.probe_id, req.t1_client_send_ns, t2, t3);
                    self.transport.send_packet(&resp, addr)?;
                }
                PacketPayload::NtpProbeResponse(resp) => {
                    let t4 = self.current_server_nanos();
                    self.pending_probes
                        .retain(|_, (_, sent_ns)| t4.saturating_sub(*sent_ns) <= PENDING_PROBE_TTL_NS);
                    if let Some((target, t1)) = self.pending_probes.remove(&resp.probe_id) {
                        if target == addr && t4 >= t1 {
                            let server_delay = t4 - t1;
                            let client_proc =
                                resp.t3_server_send_ns.saturating_sub(resp.t2_server_recv_ns);
                            if server_delay >= client_proc {
                                let rtt_ns = server_delay - client_proc;
                                let rtt_ms = (rtt_ns + 500_000) / 1_000_000;
                                self.update_client_rtt(addr, rtt_ms);
                            }
                        }
                    }
                }
                PacketPayload::BarrierReady(ready) => {
                    if ready.session_id == self.barrier_session_id {
                        if let Some(client) = self.clients.get_mut(&addr) {
                            client.barrier_preroll_ready = true;
                        }
                    }
                }
                PacketPayload::SeekCommand(seek) => {
                    if self.can_peer_control(addr) {
                        self.ref_media_pts_ms = seek.target_pts_ms;
                        let peer_id = self.clients.get(&addr).map(|c| c.client_id).unwrap_or(0);
                        let rate_q16 = (self.target_speed.clamp(0.1, 8.0) * 65536.0).round() as u32;
                        push_bounded(
                            &mut self.pending_peer_controls,
                            (
                                addr,
                                PeerControlPayload {
                                    peer_id,
                                    action: PeerControlAction::Seek,
                                    media_pts_ms: seek.target_pts_ms,
                                    rate_q16,
                                },
                            ),
                            MAX_PENDING_EVENTS,
                        );
                        self.broadcast_room_state()?;
                    }
                }
                PacketPayload::PeerControl(ctrl) => {
                    if ctrl.action == PeerControlAction::RequestSyncSnapshot {
                        let allowed = self
                            .clients
                            .get(&addr)
                            .and_then(|c| c.last_snapshot_sent)
                            .is_none_or(|prev| {
                                now.saturating_duration_since(prev) >= SNAPSHOT_REQUEST_COOLDOWN
                            });
                        if allowed {
                            if let Some(c) = self.clients.get_mut(&addr) {
                                c.last_snapshot_sent = Some(now);
                            }
                            self.newly_joined_peers.retain(|&a| a != addr);
                            self.send_welcome_to_peer(addr)?;
                        }
                    } else if self.can_peer_control(addr) {
                        push_bounded(&mut self.pending_peer_controls, (addr, *ctrl), MAX_PENDING_EVENTS);
                    }
                }
                PacketPayload::ChatMessage(chat) => {
                    let sender_username = self
                        .clients
                        .get(&addr)
                        .map(|c| c.username.as_str())
                        .unwrap_or("");
                    if !validate_relayed_chat_sender(&chat.payload, sender_username) {
                        return Ok(None);
                    }
                    // Acknowledge receipt to the sending peer immediately (0x0E ControlAck).
                    let ack = WirePacket::control_ack(PacketType::ChatMessage as u8, chat.sequence);
                    let _ = self.transport.send_packet(&ack, addr);

                    push_bounded(&mut self.chat_messages, chat.clone(), MAX_PENDING_EVENTS);
                    self.record_chat_replay(
                        chat.sequence,
                        chat.wall_timestamp_ms,
                        chat.media_timestamp_ms,
                        chat.payload.clone(),
                    );
                    // Relay chat message to all other connected peers except sender
                    let targets: Vec<SocketAddr> = self
                        .clients
                        .keys()
                        .filter(|&&c_addr| c_addr != addr)
                        .copied()
                        .collect();
                    for target in targets {
                        let _ = self.transport.send_packet(packet, target);
                        self.control_retransmit.track(target, packet.clone(), now);
                    }
                }
                PacketPayload::PeerStatus(status) => {
                    // Pre-check whether a legacy v0.4 implicit session (hello_nonce == 0) may
                    // adopt an initial username from its first PeerStatus without bypassing
                    // bans or DJ allowlist locks.
                    let can_adopt_legacy_name = self.clients.get(&addr).is_some_and(|c| {
                        c.hello_nonce == 0
                            && c.username.is_empty()
                            && !status.username.trim().is_empty()
                    }) && !self.is_banned(addr.ip(), &status.username)
                        && !(self.host_locked
                            && self
                                .dj_allowlist
                                .contains(&Self::normalize_username(&status.username)));
                    let Some(client) = self.clients.get_mut(&addr) else {
                        return Ok(res);
                    };
                    // Do NOT overwrite host-assigned client.client_id from peer-supplied status.
                    // P0-8: Treat `client.username` as immutable after `Hello` so a peer cannot
                    // rename itself via `PeerStatus` to hijack `dj_allowlist` privileges or evade bans.
                    if can_adopt_legacy_name {
                        client.username = status.username.clone();
                    }
                    client.has_media = status.has_media;
                    client.is_user_ready = status.is_ready;
                    client.duration_ms = status.duration_ms;
                    client.file_size_bytes = status.file_size_bytes;
                    client.filename = status.filename.clone();
                    client.media_hash = status.media_hash;
                    client.is_buffering = status.is_buffering;
                    client.drift_ms = status.drift_ms;
                    if status.observed_addr.is_some()
                        || status.rtt_ms != 0
                        || status.nat_tier != 0
                    {
                        client.nat_tier = status.nat_tier;
                    }
                    // Always relay the authoritative host-assigned `client.client_id` and
                    // immutable `client.username` (never untrusted peer-supplied identity fields).
                    let relayed_status = PeerStatusPayload {
                        client_id: client.client_id,
                        has_media: client.has_media,
                        is_ready: client.is_user_ready,
                        duration_ms: client.duration_ms,
                        file_size_bytes: client.file_size_bytes,
                        username: client.username.clone(),
                        filename: client.filename.clone(),
                        media_hash: client.media_hash,
                        is_buffering: client.is_buffering,
                        drift_ms: client.drift_ms,
                        observed_addr: (!is_relay_virtual_addr(addr)).then_some(addr),
                        rtt_ms: client.rtt_ms.min(u16::MAX as u64) as u16,
                        nat_tier: client.nat_tier,
                    };
                    let relayed_pkt = WirePacket::from_peer_status(relayed_status);
                    // Relay PeerStatus packet to all other connected peers except sender
                    let targets: Vec<SocketAddr> = self
                        .clients
                        .keys()
                        .filter(|&&c_addr| c_addr != addr)
                        .copied()
                        .collect();
                    for target in targets {
                        let _ = self.transport.send_packet(&relayed_pkt, target);
                    }
                }
                PacketPayload::Reaction(reaction) => {
                    let Some(client) = self.clients.get(&addr) else {
                        return Ok(res);
                    };
                    // Stamp authoritative host-assigned client_id and immutable username so peers
                    // cannot impersonate another participant via Reaction frames.
                    let stamped = ReactionPayload::new(
                        client.client_id,
                        reaction.media_pts_ms,
                        reaction.emoji.clone(),
                        client.username.clone(),
                    );
                    push_bounded(&mut self.reactions, stamped.clone(), MAX_PENDING_EVENTS);
                    let relayed_pkt = WirePacket::reaction(
                        stamped.client_id,
                        stamped.media_pts_ms,
                        stamped.emoji,
                        stamped.username,
                    );
                    // Relay reaction to all other connected peers except sender
                    let targets: Vec<SocketAddr> = self
                        .clients
                        .keys()
                        .filter(|&&c_addr| c_addr != addr)
                        .copied()
                        .collect();
                    for target in targets {
                        let _ = self.transport.send_packet(&relayed_pkt, target);
                    }
                }
                _ => {}
            }
        }
        Ok(res)
    }

    /// Inserts a timestamp into a bounded map, first pruning expired entries and then evicting
    /// only the single oldest entry if still at capacity (preventing flood-induced resets).
    fn insert_bounded_timestamp(
        map: &mut HashMap<SocketAddr, Instant>,
        addr: SocketAddr,
        now: Instant,
        ttl: Duration,
        max_entries: usize,
    ) {
        if !map.contains_key(&addr) && map.len() >= max_entries {
            map.retain(|_, ts| now.saturating_duration_since(*ts) < ttl);
            if map.len() >= max_entries {
                if let Some(oldest) = map.iter().min_by_key(|(_, ts)| *ts).map(|(a, _)| *a) {
                    map.remove(&oldest);
                }
            }
        }
        map.insert(addr, now);
    }

    /// Sends plaintext `AuthFailed` rejections to peers whose `Hello` failed encryption checks.
    fn flush_auth_rejects(&mut self) {
        let now = Instant::now();
        for (addr, reject_nonce) in self.transport.take_pending_auth_rejects() {
            if self
                .moderation
                .banned_ips
                .contains(&Self::canonical_ip(addr.ip()))
            {
                continue;
            }
            let recently = self
                .reject_cooldown
                .get(&addr)
                .is_some_and(|t| now.saturating_duration_since(*t) < REJECT_COOLDOWN);
            if recently {
                continue;
            }
            Self::insert_bounded_timestamp(
                &mut self.reject_cooldown,
                addr,
                now,
                REJECT_COOLDOWN,
                MAX_REJECT_COOLDOWN_ENTRIES,
            );
            let reject =
                WirePacket::hello_ack(reject_nonce, HelloStatus::AuthFailed, 0, self.host_epoch);
            let _ = self.transport.send_packet_plain(&reject, addr);
        }
    }

    /// Processes a join handshake (new peer or a rejoin of a known one).
    fn handle_hello(&mut self, addr: SocketAddr, hello: &HelloPayload) {
        let now = Instant::now();
        if self.is_banned(addr.ip(), &hello.username) {
            let reject =
                WirePacket::hello_ack(hello.nonce, HelloStatus::Banned, 0, self.host_epoch);
            let _ = self.transport.send_packet(&reject, addr);
            return;
        }
        if hello.version == 0 {
            let reject = WirePacket::hello_ack(
                hello.nonce,
                HelloStatus::VersionUnsupported,
                0,
                self.host_epoch,
            );
            let _ = self.transport.send_packet(&reject, addr);
            return;
        }
        if !self.clients.contains_key(&addr) && self.moderation.room_locked {
            let reject =
                WirePacket::hello_ack(hello.nonce, HelloStatus::RoomLocked, 0, self.host_epoch);
            let _ = self.transport.send_packet(&reject, addr);
            return;
        }
        self.tombstones.remove(&addr);
        let client_id = if let Some(client) = self.clients.get_mut(&addr) {
            client.last_seen = now;
            if client.hello_nonce != hello.nonce {
                // Genuine rejoin: stale barrier readiness is void, and the peer needs a welcome.
                client.hello_nonce = hello.nonce;
                client.barrier_preroll_ready = false;
                if client.username.is_empty() {
                    client.username = hello.username.clone();
                }
                if !self.newly_joined_peers.contains(&addr) {
                    self.newly_joined_peers.push(addr);
                }
            }
            client.client_id
        } else {
            // NAT port-change / reconnect ghost-peer eviction (P0-8 hardened):
            // Only evict an existing session with the same normalized username if the reconnecting
            // `Hello` comes from the SAME canonical IP address OR the existing session has been
            // silent longer than `GHOST_EVICT_STALE_AFTER` (10s). This prevents an attacker from a
            // different IP (or different relayed peer) from ghost-kicking an active user.
            let normalized_hello = Self::normalize_username(&hello.username);
            let mut active_duplicate_name = false;
            if !normalized_hello.is_empty() {
                let incoming_ip = Self::canonical_ip(addr.ip());
                let existing_match = self
                    .clients
                    .iter()
                    .find(|(&existing_addr, c)| {
                        existing_addr != addr
                            && Self::normalize_username(&c.username) == normalized_hello
                    })
                    .map(|(&existing_addr, c)| {
                        let same_ip = Self::canonical_ip(existing_addr.ip()) == incoming_ip;
                        let is_stale =
                            now.saturating_duration_since(c.last_seen) > GHOST_EVICT_STALE_AFTER;
                        (existing_addr, same_ip || is_stale)
                    });
                if let Some((old_addr, can_evict)) = existing_match {
                    if can_evict {
                        let _ = self.remove_client(old_addr, ByeReason::Timeout);
                        Self::insert_bounded_timestamp(
                            &mut self.tombstones,
                            old_addr,
                            now,
                            BYE_TOMBSTONE,
                            MAX_TOMBSTONE_ENTRIES,
                        );
                    } else {
                        active_duplicate_name = true;
                    }
                }
            }
            if self.clients.len() >= self.max_clients {
                let reject =
                    WirePacket::hello_ack(hello.nonce, HelloStatus::HostFull, 0, self.host_epoch);
                let _ = self.transport.send_packet(&reject, addr);
                return;
            }
            let id = self.alloc_client_id(hello.requested_client_id);
            let mut session = ClientSession::new(addr, id, 0);
            session.hello_nonce = hello.nonce;
            // Disambiguate if another active peer from a different IP already holds this
            // normalized username, preventing DJ allowlist impersonation.
            session.username = if active_duplicate_name {
                format!("{}#{}", hello.username.trim(), id)
            } else {
                hello.username.clone()
            };
            self.clients.insert(addr, session);
            self.newly_joined_peers.push(addr);
            id
        };
        let ack = WirePacket::hello_ack(
            hello.nonce,
            HelloStatus::Accepted,
            client_id,
            self.host_epoch,
        );
        let _ = self.transport.send_packet(&ack, addr);
        self.resend_barrier_prepare_to(addr);
    }

    /// If a barrier is mid-Prepare, (re)sends the Prepare to one peer so a rejoining client can
    /// answer `BarrierReady` instead of stalling the unpause.
    fn resend_barrier_prepare_to(&self, addr: SocketAddr) {
        if self.barrier_prepare_started_at.is_some() {
            if let Some(target) = self.scheduled_unpause_server_ms {
                let packet = WirePacket::barrier_prepare(
                    self.barrier_session_id,
                    target,
                    self.barrier_preroll_budget_ms,
                    false,
                );
                let _ = self.transport.send_packet(&packet, addr);
            }
        }
    }

    /// Removes a peer, records it as departed and tells the remaining peers it left.
    fn remove_client(&mut self, addr: SocketAddr, reason: ByeReason) -> Option<u32> {
        let client = self.clients.remove(&addr)?;
        self.newly_joined_peers.retain(|a| *a != addr);
        self.pending_probes.retain(|_, (a, _)| *a != addr);
        self.control_retransmit.remove_target(addr);
        if matches!(
            reason,
            ByeReason::Leave | ByeReason::Kicked | ByeReason::Banned
        ) {
            Self::insert_bounded_timestamp(
                &mut self.tombstones,
                addr,
                Instant::now(),
                BYE_TOMBSTONE,
                MAX_TOMBSTONE_ENTRIES,
            );
        }
        let notice = WirePacket::bye(ByeReason::Leave, client.client_id);
        let others: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for other in others {
            let _ = self.transport.send_packet(&notice, other);
        }
        let id = client.client_id;
        self.departed.push(DepartedPeer {
            client_id: id,
            addr,
            username: client.username,
            reason,
        });
        Some(id)
    }

    /// Drains peers that left (`Bye`) or were pruned since the last call.
    pub fn drain_departed_peers(&mut self) -> Vec<DepartedPeer> {
        std::mem::take(&mut self.departed)
    }

    /// Announces that the room is closing (`Bye(HostClosed)`, sent twice against loss) and
    /// forgets all peers. Call on host shutdown; dropping a `HostServer` sends nothing.
    pub fn close_room(&mut self) {
        let bye = WirePacket::bye(ByeReason::HostClosed, 0);
        let addrs: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for addr in &addrs {
            let _ = self.transport.send_packet(&bye, *addr);
            let _ = self.transport.send_packet(&bye, *addr);
        }
        self.clients.clear();
        self.newly_joined_peers.clear();
        self.pending_probes.clear();
        self.control_retransmit.clear();
    }

    /// Prunes peers silent for longer than `resilience().host_prune_timeout`.
    pub fn prune_stale(&mut self) -> Vec<u32> {
        let timeout = self.resilience.host_prune_timeout;
        self.prune_stale_clients(timeout)
    }

    /// Drains and returns all pending received reactions from connected peers.
    pub fn poll_reactions(&mut self) -> Vec<ReactionPayload> {
        std::mem::take(&mut self.reactions)
    }

    /// Broadcasts a floating reaction from the host to all registered client peers.
    pub fn broadcast_reaction(
        &mut self,
        emoji: &str,
        media_pts_ms: u64,
        username: &str,
    ) -> Result<usize, SyncError> {
        let packet = WirePacket::reaction(0, media_pts_ms, emoji, username);
        let mut sent_count = 0;
        let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for addr in targets {
            if self.transport.send_packet(&packet, addr).is_ok() {
                sent_count += 1;
            }
        }
        Ok(sent_count)
    }

    /// Prunes stale client sessions that have not communicated within the specified timeout.
    ///
    /// Returns the client IDs of pruned peers.
    pub fn prune_stale_clients(&mut self, timeout: std::time::Duration) -> Vec<u32> {
        let stale: Vec<SocketAddr> = self
            .clients
            .iter()
            .filter(|(_, c)| c.last_seen.elapsed() > timeout)
            .map(|(a, _)| *a)
            .collect();
        let mut pruned = Vec::new();
        for addr in stale {
            // Tell the peer it was dropped so a peer that merely blipped rejoins immediately.
            let _ = self
                .transport
                .send_packet(&WirePacket::bye(ByeReason::Timeout, 0), addr);
            if let Some(id) = self.remove_client(addr, ByeReason::Timeout) {
                pruned.push(id);
            }
        }
        pruned
    }

    /// Drains and returns the socket addresses of peers newly discovered since the last drain.
    pub fn drain_newly_joined_peers(&mut self) -> Vec<SocketAddr> {
        std::mem::take(&mut self.newly_joined_peers)
    }

    /// Sends an arbitrary `WirePacket` directly to a single peer socket address.
    pub fn send_to_peer(&self, addr: SocketAddr, packet: &WirePacket) -> Result<(), SyncError> {
        self.transport.send_packet(packet, addr).map(|_| ())
    }

    /// Caches the host's own `PeerStatusPayload` so newly joining peers receive it immediately.
    pub fn set_host_peer_status(&mut self, status: PeerStatusPayload) {
        self.host_peer_status = Some(status);
    }

    /// Drains and returns all pending client playback control commands (`Pause`, `Play`, `Seek`, `SetSpeed`).
    pub fn poll_peer_controls(&mut self) -> Vec<(SocketAddr, PeerControlPayload)> {
        std::mem::take(&mut self.pending_peer_controls)
    }

    fn build_room_state_packet(&self) -> WirePacket {
        let wall_ms = self.current_server_wall_ms();
        let clamped_speed = if self.target_speed.is_finite() {
            self.target_speed.clamp(0.1, 8.0)
        } else {
            1.0
        };
        let speed_q16 = (clamped_speed * 65536.0).round() as u32;
        let barrier_preparing = self.barrier_prepare_started_at.is_some()
            && !matches!(self.barrier.phase(), BarrierPhase::Committed { .. });
        WirePacket::room_state_with_flags(
            self.room_sequence,
            self.ref_media_pts_ms,
            speed_q16,
            wall_ms,
            self.is_paused,
            self.host_locked,
            barrier_preparing,
        )
    }

    fn record_chat_replay(
        &mut self,
        sequence: u32,
        wall_timestamp_ms: u64,
        media_timestamp_ms: u64,
        payload: Vec<u8>,
    ) {
        if self.chat_replay_buffer.len() >= CHAT_REPLAY_BUFFER_CAPACITY {
            self.chat_replay_buffer.pop_front();
        }
        self.chat_replay_buffer
            .push_back((sequence, wall_timestamp_ms, media_timestamp_ms, payload));
    }

    /// Returns the number of recent chat messages currently buffered for welcome replay.
    pub fn chat_replay_len(&self) -> usize {
        self.chat_replay_buffer.len()
    }

    fn send_welcome_to_peer(&self, peer_addr: SocketAddr) -> Result<usize, SyncError> {
        let mut sent_packets = 0;

        if let Some(ref status) = self.host_peer_status {
            let host_pkt = WirePacket::from_peer_status(status.clone());
            self.transport.send_packet(&host_pkt, peer_addr)?;
            sent_packets += 1;
        }

        for client in self.clients.values() {
            if client.addr == peer_addr {
                continue;
            }
            let peer_pkt = WirePacket::from_peer_status(PeerStatusPayload {
                client_id: client.client_id,
                has_media: client.has_media,
                is_ready: client.is_user_ready,
                duration_ms: client.duration_ms,
                file_size_bytes: client.file_size_bytes,
                username: client.username.clone(),
                filename: client.filename.clone(),
                media_hash: client.media_hash,
                is_buffering: client.is_buffering,
                drift_ms: client.drift_ms,
                observed_addr: (!is_relay_virtual_addr(client.addr)).then_some(client.addr),
                rtt_ms: client.rtt_ms.min(u16::MAX as u64) as u16,
                nat_tier: client.nat_tier,
            });
            self.transport.send_packet(&peer_pkt, peer_addr)?;
            sent_packets += 1;
        }

        let room_pkt = self.build_room_state_packet();
        self.transport.send_packet(&room_pkt, peer_addr)?;
        sent_packets += 1;
        if let Some(ref poll) = self.active_poll {
            let poll_pkt = WirePacket::poll_state(poll.clone());
            self.transport.send_packet(&poll_pkt, peer_addr)?;
            sent_packets += 1;
        }
        if let Some(ref playlist) = self.shared_playlist {
            let playlist_pkt = WirePacket::playlist_state(playlist.clone());
            self.transport.send_packet(&playlist_pkt, peer_addr)?;
            sent_packets += 1;
        }
        self.resend_barrier_prepare_to(peer_addr);

        for (seq, wall_ms, media_ms, payload) in self.chat_replay_buffer.iter() {
            let replay_pkt =
                WirePacket::chat_message(*seq, *wall_ms, *media_ms, payload.clone());
            self.transport.send_packet(&replay_pkt, peer_addr)?;
            sent_packets += 1;
        }

        Ok(sent_packets)
    }

    /// Drains `newly_joined_peers` and unicasts the host status (if cached), existing peer
    /// statuses, and the current `RoomStateBroadcast` immediately to each new peer.
    ///
    /// Returns the number of newly joined peers welcomed.
    pub fn flush_welcome_to_new_peers(&mut self) -> Result<usize, SyncError> {
        let new_peers = std::mem::take(&mut self.newly_joined_peers);
        let mut welcomed = 0;
        for addr in new_peers {
            if self.clients.contains_key(&addr) {
                self.send_welcome_to_peer(addr)?;
                welcomed += 1;
            }
        }
        Ok(welcomed)
    }

    /// Drains and returns all pending received chat messages from connected peers.
    pub fn poll_chat_messages(&mut self) -> Vec<ChatMessagePayload> {
        std::mem::take(&mut self.chat_messages)
    }

    /// Broadcasts a chat message from the host to all registered client peers.
    ///
    /// Returns the number of peers to which the packet was successfully sent.
    pub fn broadcast_chat_message(&mut self, payload: &[u8]) -> Result<usize, SyncError> {
        let seq = self.next_chat_seq;
        self.next_chat_seq = self.next_chat_seq.wrapping_add(1);
        let wall_ms = self.current_server_wall_ms();
        let media_ms = self.ref_media_pts_ms;
        self.record_chat_replay(seq, wall_ms, media_ms, payload.to_vec());

        let packet = WirePacket::chat_message(seq, wall_ms, media_ms, payload.to_vec());
        let now = Instant::now();
        let mut sent_count = 0;
        let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for addr in targets {
            if self.transport.send_packet(&packet, addr).is_ok() {
                self.control_retransmit.track(addr, packet.clone(), now);
                sent_count += 1;
            }
        }
        Ok(sent_count)
    }

    /// Broadcasts authoritative `RoomState` updates to all registered clients.
    pub fn broadcast_room_state(&mut self) -> Result<usize, SyncError> {
        self.room_sequence = self.room_sequence.wrapping_add(1);
        let packet = self.build_room_state_packet();

        let mut sent_count = 0;
        let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for addr in targets {
            if self.transport.send_packet(&packet, addr).is_ok() {
                sent_count += 1;
            }
        }
        Ok(sent_count)
    }

    /// Initiates a two-phase barrier unpause sequence.
    ///
    /// Schedules:
    /// `T_target_server = t_server_now + 1.5 * max_i(RTT_i) + t_preroll_budget + 100ms`
    ///
    /// Transmits `BarrierPrepare` immediately and arms spaced retransmissions (up to
    /// [`BARRIER_TRANSMISSION_ATTEMPTS`] total attempts) driven by [`HostServer::tick_barrier`] /
    /// [`HostServer::poll_and_process`] so UDP packet loss cannot stall the barrier.
    pub fn prepare_barrier_unpause(&mut self, preroll_budget_ms: u32) -> Result<u64, SyncError> {
        let max_rtt = self.max_rtt_ms();
        let now_ms = self.current_server_wall_ms();
        let target_unpause_server_ms =
            compute_target_unpause_server(now_ms, max_rtt, preroll_budget_ms as u64);

        let now = Instant::now();
        self.barrier_session_id = self.barrier_session_id.wrapping_add(1);
        self.barrier_preroll_budget_ms = preroll_budget_ms;
        self.barrier_prepare_started_at = Some(now);
        self.scheduled_unpause_server_ms = Some(target_unpause_server_ms);
        self.barrier_prepare_retransmits_left = BARRIER_TRANSMISSION_ATTEMPTS.saturating_sub(1);
        self.barrier_prepare_next_retransmit = if self.barrier_prepare_retransmits_left > 0 {
            Some(now + BARRIER_RETRANSMIT_INTERVAL)
        } else {
            None
        };
        self.barrier_commit_retransmits_left = 0;
        self.barrier_commit_next_retransmit = None;

        // Reset barrier preroll readiness on all clients
        for client in self.clients.values_mut() {
            client.barrier_preroll_ready = false;
        }

        self.barrier.prepare_unpause(now_ms, max_rtt, self.ref_media_pts_ms);

        // Broadcast BarrierPrepare with flags = FLAG_NONE
        let packet = WirePacket::barrier_prepare(
            self.barrier_session_id,
            target_unpause_server_ms,
            preroll_budget_ms,
            false,
        );

        let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for addr in targets {
            let _ = self.transport.send_packet(&packet, addr);
        }

        Ok(target_unpause_server_ms)
    }

    /// Drives scheduled spaced retransmissions of `BarrierPrepare` (to still-unready clients)
    /// and `BarrierCommit` (to all clients before the target unpause deadline).
    ///
    /// Called automatically by [`HostServer::poll_and_process`].
    pub fn tick_barrier(&mut self) {
        let now = Instant::now();

        if self.barrier_prepare_retransmits_left > 0
            && self
                .barrier_prepare_next_retransmit
                .is_some_and(|next| now >= next)
        {
            if self.are_all_clients_ready() || self.scheduled_unpause_server_ms.is_none() {
                self.barrier_prepare_retransmits_left = 0;
                self.barrier_prepare_next_retransmit = None;
            } else if let Some(target_ms) = self.scheduled_unpause_server_ms {
                let packet = WirePacket::barrier_prepare(
                    self.barrier_session_id,
                    target_ms,
                    self.barrier_preroll_budget_ms,
                    false,
                );
                let unready_targets: Vec<SocketAddr> = self
                    .clients
                    .iter()
                    .filter(|(_, c)| !c.barrier_preroll_ready)
                    .map(|(a, _)| *a)
                    .collect();
                for addr in unready_targets {
                    let _ = self.transport.send_packet(&packet, addr);
                }
                self.barrier_prepare_retransmits_left -= 1;
                self.barrier_prepare_next_retransmit = if self.barrier_prepare_retransmits_left > 0
                {
                    Some(now + BARRIER_RETRANSMIT_INTERVAL)
                } else {
                    None
                };
            }
        }

        if self.barrier_commit_retransmits_left > 0
            && self
                .barrier_commit_next_retransmit
                .is_some_and(|next| now >= next)
        {
            if let Some(target_ms) = self.scheduled_unpause_server_ms {
                if self.current_server_wall_ms() < target_ms {
                    let packet =
                        WirePacket::barrier_prepare(self.barrier_session_id, target_ms, 0, true);
                    let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
                    for addr in targets {
                        let _ = self.transport.send_packet(&packet, addr);
                    }
                    self.barrier_commit_retransmits_left -= 1;
                    self.barrier_commit_next_retransmit =
                        if self.barrier_commit_retransmits_left > 0 {
                            Some(now + BARRIER_RETRANSMIT_INTERVAL)
                        } else {
                            None
                        };
                } else {
                    self.barrier_commit_retransmits_left = 0;
                    self.barrier_commit_next_retransmit = None;
                }
            } else {
                self.barrier_commit_retransmits_left = 0;
                self.barrier_commit_next_retransmit = None;
            }
        }
    }

    /// Returns true if all registered clients have reported readiness for the current barrier session.
    pub fn are_all_clients_ready(&self) -> bool {
        if self.clients.is_empty() {
            return true;
        }
        self.clients.values().all(|c| c.barrier_preroll_ready)
    }

    /// Returns true if all registered clients have media loaded and have marked themselves ready.
    pub fn are_all_users_ready(&self) -> bool {
        if self.clients.is_empty() {
            return true;
        }
        self.clients.values().all(|c| c.is_user_ready && c.has_media)
    }

    /// Returns a list of unready client IDs and usernames (clients without media or marked not ready).
    pub fn get_unready_clients(&self) -> Vec<(u32, String)> {
        self.clients
            .values()
            .filter(|c| !c.is_user_ready || !c.has_media)
            .map(|c| (c.client_id, c.username.clone()))
            .collect()
    }

    /// Returns a snapshot of all connected clients' peer statuses.
    pub fn peer_statuses(&self) -> Vec<PeerStatusPayload> {
        self.clients
            .values()
            .map(|c| PeerStatusPayload {
                client_id: c.client_id,
                has_media: c.has_media,
                is_ready: c.is_user_ready,
                duration_ms: c.duration_ms,
                file_size_bytes: c.file_size_bytes,
                username: c.username.clone(),
                filename: c.filename.clone(),
                media_hash: c.media_hash,
                is_buffering: c.is_buffering,
                drift_ms: c.drift_ms,
                observed_addr: (!is_relay_virtual_addr(c.addr)).then_some(c.addr),
                rtt_ms: c.rtt_ms.min(u16::MAX as u64) as u16,
                nat_tier: c.nat_tier,
            })
            .collect()
    }

    /// Returns the display name of a peer that is currently buffering, if any.
    ///
    /// When multiple peers are buffering simultaneously, selection is deterministic
    /// (lowest `client_id` wins). Falls back to `"Peer #<id>"` if the peer has not
    /// yet announced a non-empty username.
    pub fn any_peer_buffering(&self) -> Option<String> {
        self.clients
            .values()
            .filter(|c| c.is_buffering)
            .min_by_key(|c| c.client_id)
            .map(|c| {
                if c.username.is_empty() {
                    format!("Peer #{}", c.client_id)
                } else {
                    c.username.clone()
                }
            })
    }

    /// Returns all currently buffering peers sorted deterministically by `client_id`.
    pub fn buffering_peers(&self) -> Vec<(u32, String)> {
        let mut peers: Vec<(u32, String)> = self
            .clients
            .values()
            .filter(|c| c.is_buffering)
            .map(|c| {
                let name = if c.username.is_empty() {
                    format!("Peer #{}", c.client_id)
                } else {
                    c.username.clone()
                };
                (c.client_id, name)
            })
            .collect();
        peers.sort_by_key(|(id, _)| *id);
        peers
    }

    /// Updates a connected client's buffering state directly (useful for local state transitions and tests).
    pub fn set_client_buffering(&mut self, addr: SocketAddr, is_buffering: bool) {
        if let Some(client) = self.clients.get_mut(&addr) {
            client.is_buffering = is_buffering;
        }
    }

    /// Returns a live countdown snapshot if a scheduled barrier unpause is currently armed.
    ///
    /// `now_ms` is the current server wall-clock timestamp in milliseconds
    /// (typically [`HostServer::current_server_wall_ms`]). Returns `None` when no barrier
    /// is pending.
    pub fn barrier_countdown(&self, now_ms: u64) -> Option<BarrierCountdown> {
        let target_ms = self.scheduled_unpause_server_ms?;
        let total_peers = self.clients.len();
        let ready_count = self
            .clients
            .values()
            .filter(|c| c.barrier_preroll_ready)
            .count();
        Some(BarrierCountdown {
            eta_ms: target_ms.saturating_sub(now_ms),
            ready_count,
            total_peers,
        })
    }

    /// Broadcasts a `PeerStatus` packet to all registered clients.
    pub fn broadcast_peer_status(
        &mut self,
        status: &PeerStatusPayload,
    ) -> Result<usize, SyncError> {
        let packet = WirePacket::from_peer_status(status.clone());
        let mut sent_count = 0;
        let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for addr in targets {
            if self.transport.send_packet(&packet, addr).is_ok() {
                sent_count += 1;
            }
        }
        Ok(sent_count)
    }

    /// Commits the unpause barrier sequence, broadcasting commit confirmation to all peers
    /// and arming spaced retransmissions against UDP loss.
    pub fn commit_barrier_unpause(
        &mut self,
        target_unpause_server_ms: u64,
    ) -> Result<usize, SyncError> {
        let packet = WirePacket::barrier_prepare(
            self.barrier_session_id,
            target_unpause_server_ms,
            0,
            true, // is_commit
        );

        let mut sent_count = 0;
        let targets: Vec<SocketAddr> = self.clients.keys().copied().collect();
        for addr in targets {
            if self.transport.send_packet(&packet, addr).is_ok() {
                sent_count += 1;
            }
        }

        let now = Instant::now();
        self.is_paused = false;
        self.barrier_prepare_started_at = None;
        self.barrier_prepare_retransmits_left = 0;
        self.barrier_prepare_next_retransmit = None;
        self.barrier_commit_retransmits_left = BARRIER_TRANSMISSION_ATTEMPTS.saturating_sub(1);
        self.barrier_commit_next_retransmit = if self.barrier_commit_retransmits_left > 0 {
            Some(now + BARRIER_RETRANSMIT_INTERVAL)
        } else {
            None
        };
        self.scheduled_unpause_server_ms = Some(target_unpause_server_ms);
        self.barrier.commit(target_unpause_server_ms);

        Ok(sent_count)
    }

    /// Resets any active barrier prepare/commit state so dead or cancelled unpauses do not linger.
    pub fn reset_barrier(&mut self) {
        self.barrier_prepare_started_at = None;
        self.barrier_prepare_retransmits_left = 0;
        self.barrier_prepare_next_retransmit = None;
        self.barrier_commit_retransmits_left = 0;
        self.barrier_commit_next_retransmit = None;
        self.scheduled_unpause_server_ms = None;
        self.barrier = BarrierStateMachine::default();
        for client in self.clients.values_mut() {
            client.barrier_preroll_ready = false;
        }
    }

    /// Returns `true` if a barrier prepare phase has been waiting longer than `timeout`.
    pub fn is_barrier_prepare_timed_out(&self, timeout: Duration) -> bool {
        self.barrier_prepare_started_at
            .is_some_and(|started| started.elapsed() >= timeout)
    }

    /// Checks if the scheduled barrier unpause time has arrived on the server.
    pub fn check_scheduled_unpause(&mut self) -> bool {
        if let Some(target_ms) = self.scheduled_unpause_server_ms {
            if self.current_server_wall_ms() >= target_ms {
                self.scheduled_unpause_server_ms = None;
                self.barrier_prepare_retransmits_left = 0;
                self.barrier_prepare_next_retransmit = None;
                self.barrier_commit_retransmits_left = 0;
                self.barrier_commit_next_retransmit = None;
                self.is_paused = false;
                return true;
            }
        }
        false
    }

    /// Returns current barrier phase.
    pub fn barrier_phase(&self) -> BarrierPhase {
        self.barrier.phase()
    }
}

/// Snapshot of the host's currently loaded media and playback timeline state.
///
/// Returned by [`ClientNode::host_media_info`] once the host (`client_id == 0`) has
/// announced a loaded media file (`has_media == true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostMediaInfo {
    /// Loaded media filename (basename) announced by the host.
    pub filename: String,
    /// Media container duration in milliseconds.
    pub duration_ms: u64,
    /// Media file size on disk in bytes.
    pub file_size_bytes: u64,
    /// SHA-256 fingerprint hash of the host's loaded media.
    pub media_hash: [u8; 32],
    /// Whether the host's playback is currently paused (`true` if paused or no room state yet).
    pub is_paused: bool,
    /// Whether the host is currently actively playing (`!is_paused`).
    pub is_playing: bool,
    /// Host's latest reference media presentation timestamp in milliseconds.
    pub tau_ref_media_ms: u64,
}

/// Client watch-party node communicating with the host server.
pub struct ClientNode {
    transport: UdpSyncTransport,
    host_addr: SocketAddr,
    client_id: u32,
    start_instant: Instant,
    synthetic_offset_ns: i64,
    filter: Rfc5905Filter,
    pll: PllSpeedController,
    barrier: BarrierStateMachine,
    barrier_session_id: Option<u32>,
    last_completed_barrier_session_id: Option<u32>,
    barrier_ready_retransmits_left: u8,
    barrier_ready_next_retransmit: Option<Instant>,
    barrier_ready_preroll_ms: u32,
    pending_probes: HashMap<u32, u64>,
    next_probe_id: u32,
    latest_room_state: Option<RoomState>,
    host_locked: bool,
    room_locked: bool,
    moderation_notices: Vec<ModerationNoticePayload>,
    last_hello_reject_status: Option<HelloStatus>,
    last_applied_room_state_server_ms: u64,
    last_applied_seek_event_id: Option<u32>,
    local_pts_ms: u64,
    scheduled_unpause_local_ms: Option<u64>,
    is_playing: bool,
    local_has_media: bool,
    local_media_announced: bool,
    chat_messages: Vec<ChatMessagePayload>,
    next_chat_seq: u32,
    reactions: Vec<ReactionPayload>,
    pending_poll_states: Vec<PollStatePayload>,
    latest_shared_playlist: Option<PlaylistStatePayload>,
    pending_playlist_states: Vec<PlaylistStatePayload>,
    pending_host_handoff: Option<HostHandoffPayload>,
    peer_statuses: HashMap<u32, PeerStatusPayload>,
    pending_peer_statuses: Vec<PeerStatusPayload>,
    probes_sent: usize,
    ntp_accepted_count: usize,
    link: LinkMachine,
    join_username: String,
    cached_status: Option<CachedPeerStatus>,
    departed_peers: Vec<u32>,
    /// Authenticated `SVREL2` `sender_id` of the room host, recorded on `HelloAck(Accepted)`.
    /// Relayed packets from any other `sender_id` are rejected to prevent peer-to-peer host spoofing.
    relayed_host_sender_id: Option<u32>,
    control_retransmit: ControlRetransmitRing,
}

/// Last locally announced peer status, replayed to the host after a rejoin.
#[derive(Debug, Clone)]
struct CachedPeerStatus {
    has_media: bool,
    is_ready: bool,
    duration_ms: u64,
    file_size_bytes: u64,
    username: String,
    filename: String,
    media_hash: [u8; 32],
    is_buffering: bool,
    drift_ms: i32,
}

impl ClientNode {
    /// Binds a new `ClientNode` with the specified local address, target host address, and client ID.
    ///
    /// If `host_addr` is IPv6 and `bind_addr` resolves to `0.0.0.0:0`, transparently binds `[::]:0`.
    pub fn bind<A: ToSocketAddrs>(
        bind_addr: A,
        host_addr: SocketAddr,
        client_id: u32,
    ) -> Result<Self, SyncError> {
        let transport = if host_addr.is_ipv6() {
            let is_v4_unspecified = bind_addr
                .to_socket_addrs()
                .ok()
                .and_then(|mut it| it.next())
                .is_some_and(|a| {
                    matches!(a, SocketAddr::V4(v4) if v4.ip().is_unspecified() && v4.port() == 0)
                });
            if is_v4_unspecified {
                UdpSyncTransport::bind("[::]:0")?
            } else {
                UdpSyncTransport::bind(bind_addr)?
            }
        } else {
            UdpSyncTransport::bind(bind_addr)?
        };
        Ok(Self {
            transport,
            host_addr,
            client_id,
            start_instant: Instant::now(),
            synthetic_offset_ns: 0,
            filter: Rfc5905Filter::default(),
            pll: PllSpeedController::new(),
            barrier: BarrierStateMachine::default(),
            barrier_session_id: None,
            last_completed_barrier_session_id: None,
            barrier_ready_retransmits_left: 0,
            barrier_ready_next_retransmit: None,
            barrier_ready_preroll_ms: 0,
            pending_probes: HashMap::new(),
            next_probe_id: 1,
            latest_room_state: None,
            host_locked: false,
            room_locked: false,
            moderation_notices: Vec::new(),
            last_hello_reject_status: None,
            last_applied_room_state_server_ms: 0,
            last_applied_seek_event_id: None,
            local_pts_ms: 0,
            scheduled_unpause_local_ms: None,
            is_playing: false,
            local_has_media: false,
            local_media_announced: false,
            chat_messages: Vec::new(),
            next_chat_seq: 1,
            reactions: Vec::new(),
            pending_poll_states: Vec::new(),
            latest_shared_playlist: None,
            pending_playlist_states: Vec::new(),
            pending_host_handoff: None,
            peer_statuses: HashMap::new(),
            pending_peer_statuses: Vec::new(),
            probes_sent: 0,
            ntp_accepted_count: 0,
            link: LinkMachine::new(ResilienceConfig::default(), Instant::now()),
            join_username: String::new(),
            cached_status: None,
            departed_peers: Vec::new(),
            relayed_host_sender_id: None,
            control_retransmit: ControlRetransmitRing::default(),
        })
    }

    /// Replaces the resilience timeouts (handshake, heartbeat, silence, back-off).
    pub fn set_resilience(&mut self, cfg: ResilienceConfig) {
        self.link.set_config(cfg);
    }

    /// Builder-style variant of [`ClientNode::set_resilience`].
    pub fn with_resilience(mut self, cfg: ResilienceConfig) -> Self {
        self.link.set_config(cfg);
        self
    }

    /// Returns the active resilience configuration.
    pub fn resilience(&self) -> &ResilienceConfig {
        self.link.config()
    }

    /// Starts the join handshake: sends `Hello` and moves to `Connecting`.
    ///
    /// The state becomes `Connected` only after a `HelloAck`; drive it by calling
    /// [`ClientNode::poll_and_process`] regularly. Calling it again restarts the attempt
    /// (manual retry after `Failed`).
    pub fn begin_join(&mut self, username: &str) {
        self.join_username = username.to_string();
        self.last_hello_reject_status = None;
        if !self.is_connected() {
            self.last_applied_room_state_server_ms = 0;
            self.last_applied_seek_event_id = None;
            self.relayed_host_sender_id = None;
            self.transport.set_relay_default_dest(None);
        }
        let actions = self.link.begin_join(Instant::now());
        self.run_link_actions(actions);
    }

    /// Returns the current link state.
    pub fn connection_state(&self) -> ClientConnectionState {
        self.link.state()
    }

    /// `true` once the host acknowledged the join and the link is healthy.
    pub fn is_connected(&self) -> bool {
        self.link.state() == ClientConnectionState::Connected
    }

    /// `true` while the host reference is stale (`Reconnecting`): PLL steering and snap-seeks
    /// must be suspended and local playback simply continues at the nominal rate.
    pub fn is_link_stale(&self) -> bool {
        matches!(
            self.link.state(),
            ClientConnectionState::Reconnecting { .. }
        )
    }

    /// `true` if the host is a v0.4 peer without handshake (implicit-join fallback).
    pub fn is_legacy_host(&self) -> bool {
        self.link.is_legacy()
    }

    /// Time until the next reconnect attempt while `Reconnecting`.
    pub fn reconnect_retry_in(&self) -> Option<Duration> {
        self.link.retry_in(Instant::now())
    }

    /// Random identifier of the host run learnt from the last `HelloAck`.
    pub fn host_epoch(&self) -> Option<u32> {
        self.link.host_epoch()
    }

    /// Drains connection events (state changes, legacy fallback notice, rejoin notices).
    pub fn poll_connection_events(&mut self) -> Vec<ConnectionEvent> {
        self.link.drain_events()
    }

    /// Drains ids of room peers the host reported as departed.
    pub fn poll_departed_peers(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.departed_peers)
    }

    /// Leaves the room explicitly: sends `Bye` (twice, against loss) and moves to `Closed`.
    pub fn leave(&mut self) {
        if matches!(
            self.link.state(),
            ClientConnectionState::Failed(_) | ClientConnectionState::Closed(_)
        ) {
            return;
        }
        let bye = WirePacket::bye(ByeReason::Leave, self.client_id);
        let _ = self.transport.send_packet(&bye, self.host_addr);
        let _ = self.transport.send_packet(&bye, self.host_addr);
        self.link.leave();
    }

    /// Advances connection timers (heartbeat, retransmit, silence, back-off) and spaced
    /// `BarrierReady` retransmissions.
    ///
    /// Called automatically at the end of every [`ClientNode::poll_and_process`].
    pub fn tick(&mut self) {
        let now = Instant::now();
        let actions = self.link.tick(now);
        self.run_link_actions(actions);
        self.tick_barrier_ready(now);
        self.tick_control_retransmits_at(now);
    }

    /// Advances unacked control packet retransmissions against explicit timestamp `now`.
    pub fn tick_control_retransmits_at(&mut self, now: Instant) {
        for (target, packet) in self.control_retransmit.collect_due(now) {
            let _ = self.transport.send_packet(&packet, target);
        }
    }

    /// Returns the number of unacknowledged critical control packets currently queued.
    pub fn pending_control_acks(&self) -> usize {
        self.control_retransmit.len()
    }

    fn tick_barrier_ready(&mut self, now: Instant) {
        if self.barrier_ready_retransmits_left == 0 {
            return;
        }
        if !matches!(self.barrier.phase(), BarrierPhase::Ready { .. })
            || self.is_barrier_blocked_by_no_media()
        {
            self.barrier_ready_retransmits_left = 0;
            self.barrier_ready_next_retransmit = None;
            return;
        }
        if self
            .barrier_ready_next_retransmit
            .is_some_and(|next| now >= next)
        {
            if let Some(session_id) = self.barrier_session_id {
                let ready_pkt = WirePacket::barrier_ready(
                    session_id,
                    self.client_id,
                    self.barrier_ready_preroll_ms,
                );
                let _ = self.transport.send_packet(&ready_pkt, self.host_addr);
                self.barrier_ready_retransmits_left -= 1;
                self.barrier_ready_next_retransmit = if self.barrier_ready_retransmits_left > 0 {
                    Some(now + BARRIER_RETRANSMIT_INTERVAL)
                } else {
                    None
                };
            } else {
                self.barrier_ready_retransmits_left = 0;
                self.barrier_ready_next_retransmit = None;
            }
        }
    }

    fn run_link_actions(&mut self, actions: Vec<LinkAction>) {
        for action in actions {
            match action {
                LinkAction::Hello { nonce } => {
                    if !self.is_connected() {
                        // Broadcast Hello over the relay so a new or restarted host receives it
                        // even if its relay peer ID changed.
                        self.transport.set_relay_default_dest(None);
                    }
                    let pkt = WirePacket::hello(nonce, self.client_id, self.join_username.clone());
                    if let Ok((_, Some(wire_crc))) =
                        self.transport.send_packet_with_wire_crc(&pkt, self.host_addr)
                    {
                        self.link.note_hello_wire_crc(wire_crc);
                    }
                }
                LinkAction::Heartbeat(seq) => {
                    let _ = self
                        .transport
                        .send_packet(&WirePacket::heartbeat(seq, false), self.host_addr);
                }
                LinkAction::HeartbeatReply(seq) => {
                    let _ = self
                        .transport
                        .send_packet(&WirePacket::heartbeat(seq, true), self.host_addr);
                }
                LinkAction::LegacyProbe => {
                    let _ = self.send_ntp_probe();
                }
                LinkAction::AdoptClientId(id) => {
                    if id != 0 {
                        self.client_id = id;
                    }
                }
                LinkAction::Rejoin { host_restarted } => self.restore_after_rejoin(host_restarted),
            }
        }
    }

    /// Resets reference state that is invalid after an outage and replays local state.
    fn restore_after_rejoin(&mut self, host_restarted: bool) {
        // A restarted host restarts its room sequence and clock: stale values must not
        // out-vote the fresh snapshot.
        self.latest_room_state = None;
        self.last_applied_room_state_server_ms = 0;
        self.last_applied_seek_event_id = None;
        self.pll.reset();
        self.barrier = BarrierStateMachine::default();
        self.barrier_session_id = None;
        self.last_completed_barrier_session_id = None;
        self.barrier_ready_retransmits_left = 0;
        self.barrier_ready_next_retransmit = None;
        self.scheduled_unpause_local_ms = None;
        self.pending_probes.clear();
        self.peer_statuses.clear();
        if host_restarted {
            self.host_locked = false;
            self.room_locked = false;
            self.pending_host_handoff = None;
            self.latest_shared_playlist = None;
            self.pending_playlist_states.clear();
            self.filter = Rfc5905Filter::default();
            self.ntp_accepted_count = 0;
            self.probes_sent = 0;
        }
        if let Some(st) = self.cached_status.clone() {
            let packet = WirePacket::from_peer_status(PeerStatusPayload {
                client_id: self.client_id,
                has_media: st.has_media,
                is_ready: st.is_ready,
                duration_ms: st.duration_ms,
                file_size_bytes: st.file_size_bytes,
                username: st.username,
                filename: st.filename,
                media_hash: st.media_hash,
                is_buffering: st.is_buffering,
                drift_ms: st.drift_ms,
                observed_addr: None,
                rtt_ms: 0,
                nat_tier: 0,
            });
            let _ = self.transport.send_packet(&packet, self.host_addr);
        }
        let _ = self.send_ntp_probe();
        let _ = self.request_sync_snapshot();
    }

    /// Binds a new `ClientNode` using the address family matching `server_addr` (`[::]:0` vs `0.0.0.0:0`).
    pub fn bind_for_target(server_addr: SocketAddr, peer_id: u32) -> Result<Self, SyncError> {
        let bind_addr = if server_addr.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        Self::bind(bind_addr, server_addr, peer_id)
    }

    /// Configures or clears the room encryption session on this client transport.
    pub fn set_crypto(&mut self, crypto: Option<Arc<RoomCryptoSession>>) {
        self.transport.set_crypto(crypto);
    }

    /// Builder-style helper to attach an optional room encryption session.
    pub fn with_crypto(mut self, crypto: Option<Arc<RoomCryptoSession>>) -> Self {
        self.transport.set_crypto(crypto);
        self
    }

    /// Returns `true` if packet encryption is enabled on this client node.
    pub fn is_encrypted(&self) -> bool {
        self.transport.is_encrypted()
    }

    /// Configures an artificial clock offset for testing and simulation.
    pub fn with_clock_offset(mut self, offset_ns: i64) -> Self {
        self.synthetic_offset_ns = offset_ns;
        self
    }

    /// Returns the local bound socket address.
    pub fn local_addr(&self) -> Result<SocketAddr, SyncError> {
        self.transport.local_addr()
    }

    /// Returns the underlying room UDP socket (non-blocking), so NAT traversal can share the
    /// exact same local port and therefore the same NAT mapping as the room traffic.
    pub fn socket(&self) -> &UdpSocket {
        self.transport.socket()
    }

    /// Installs (or clears with `None`) a pre-parse datagram interceptor.
    ///
    /// The callback sees every inbound datagram before wire decoding; returning `true`
    /// consumes it (STUN responses, hole-punch probes). It is never called re-entrantly.
    pub fn set_datagram_interceptor(&self, interceptor: Option<DatagramInterceptor>) {
        self.transport.set_datagram_interceptor(interceptor);
    }

    /// Configures or clears the optional `SVREL2`/`SVREL1` UDP relay fallback endpoint and 16-byte room token.
    pub fn set_relay(&self, relay: Option<(SocketAddr, [u8; 16])>) {
        self.transport.set_relay(relay);
    }

    /// Sends an `SVREL2` registration / keep-alive datagram to the configured relay server.
    pub fn send_relay_register(&self) -> Result<usize, SyncError> {
        self.transport.send_relay_register()
    }

    /// Enables or disables sending outbound packets encapsulated through the configured `SVREL1` relay.
    pub fn set_relay_active(&self, active: bool) {
        self.transport.set_relay_active(active);
    }

    /// Returns `true` when outbound packets are currently routed through the configured `SVREL1` relay.
    pub fn is_relay_active(&self) -> bool {
        self.transport.is_relay_active()
    }

    /// Number of inbound datagrams discarded as undecodable (garbage, wrong key, stray protocols).
    pub fn dropped_datagrams(&self) -> u64 {
        self.transport.dropped_datagrams()
    }

    /// Number of inbound datagrams consumed by the interceptor.
    pub fn intercepted_datagrams(&self) -> u64 {
        self.transport.intercepted_datagrams()
    }

    /// Takes the typed decode error of the most recently discarded datagram, if any.
    pub fn take_last_decode_error(&self) -> Option<SyncError> {
        self.transport.take_last_decode_error()
    }

    /// Returns the configured host server address.
    pub fn host_addr(&self) -> SocketAddr {
        self.host_addr
    }

    /// Redirects this client to a newly elected host during graceful host migration.
    ///
    /// Resets transient NTP, PLL, barrier, and room-state caches from the previous host
    /// and initiates a fresh `Hello` join handshake towards `new_host_addr`.
    pub fn migrate_host(&mut self, new_host_addr: SocketAddr) {
        self.host_addr = new_host_addr;
        self.latest_room_state = None;
        self.host_locked = false;
        self.room_locked = false;
        self.last_hello_reject_status = None;
        self.pending_host_handoff = None;
        self.latest_shared_playlist = None;
        self.pending_playlist_states.clear();
        self.last_applied_room_state_server_ms = 0;
        self.last_applied_seek_event_id = None;
        self.filter = Rfc5905Filter::default();
        self.ntp_accepted_count = 0;
        self.probes_sent = 0;
        self.pll.reset();
        self.barrier = BarrierStateMachine::default();
        self.barrier_session_id = None;
        self.last_completed_barrier_session_id = None;
        self.barrier_ready_retransmits_left = 0;
        self.barrier_ready_next_retransmit = None;
        self.scheduled_unpause_local_ms = None;
        self.pending_probes.clear();
        self.peer_statuses.clear();
        self.relayed_host_sender_id = None;
        self.transport.set_relay_default_dest(None);
        let actions = self.link.begin_join(Instant::now());
        self.run_link_actions(actions);
    }

    /// Returns the assigned client identifier.
    pub fn client_id(&self) -> u32 {
        self.client_id
    }

    /// Returns current monotonic client time in nanoseconds, including synthetic offset.
    pub fn current_local_nanos(&self) -> u64 {
        let base_ns = self.start_instant.elapsed().as_nanos() as i64;
        let effective_ns = base_ns.saturating_add(self.synthetic_offset_ns);
        if effective_ns < 0 {
            0
        } else {
            effective_ns as u64
        }
    }

    /// Returns current monotonic client wall time in milliseconds.
    pub fn current_local_wall_ms(&self) -> u64 {
        self.current_local_nanos() / 1_000_000
    }

    /// Sends an NTP probe request (`0x01`) to the host server.
    pub fn send_ntp_probe(&mut self) -> Result<u32, SyncError> {
        let probe_id = self.next_probe_id;
        self.next_probe_id = self.next_probe_id.wrapping_add(1);

        let t1 = self.current_local_nanos();
        // Expire unanswered probes older than 10 seconds
        self.pending_probes
            .retain(|_, sent_ns| t1.saturating_sub(*sent_ns) <= PENDING_PROBE_TTL_NS);
        self.pending_probes.insert(probe_id, t1);

        let packet = WirePacket::ntp_request(probe_id, t1);
        self.transport.send_packet(&packet, self.host_addr)?;
        self.probes_sent = self.probes_sent.saturating_add(1);

        Ok(probe_id)
    }

    /// Returns the count of accepted NTP probe samples recorded by this client's filter.
    pub fn ntp_accepted_count(&self) -> usize {
        self.ntp_accepted_count
    }

    /// Returns the recommended interval between NTP probes (`75ms` during initial startup burst,
    /// transitioning to `1000ms` steady-state once 6 samples are accepted or 12 probes sent).
    pub fn recommended_ntp_probe_interval(&self) -> Duration {
        if self.ntp_accepted_count < 6 && self.probes_sent < 12 {
            Duration::from_millis(75)
        } else {
            Duration::from_millis(1000)
        }
    }

    /// Returns `true` when playback position should snap immediately rather than slew via PI PLL.
    pub fn should_snap_immediately(
        &self,
        drift_ms: u64,
        is_playing: bool,
        initial_sync_locked: bool,
    ) -> bool {
        !self.is_link_stale()
            && ((!initial_sync_locked && drift_ms > 40)
                || (!is_playing && drift_ms > 40)
                || drift_ms > 1500)
    }

    /// Returns the estimated filtered clock offset $\hat{\theta}$ in nanoseconds from the RFC 5905 filter.
    pub fn filtered_offset_nanos(&self) -> Option<f64> {
        self.filter.get_filtered_offset()
    }

    /// Returns the median RTT in nanoseconds from the RFC 5905 filter window.
    pub fn median_rtt_nanos(&self) -> f64 {
        self.filter.get_median_rtt()
    }

    /// Returns the median RTT in milliseconds.
    pub fn median_rtt_ms(&self) -> u64 {
        (self.filter.get_median_rtt() / 1_000_000.0) as u64
    }

    /// Returns the current local media presentation position in milliseconds.
    pub fn local_pts_ms(&self) -> u64 {
        self.local_pts_ms
    }

    /// Updates the local media presentation position.
    pub fn set_local_pts_ms(&mut self, pts_ms: u64) {
        self.local_pts_ms = pts_ms;
    }

    /// Advances the local presentation position by the given speed ratio and elapsed time.
    pub fn advance_playback(&mut self, speed: f64, dt_secs: f64) {
        let advanced_ms = (speed * dt_secs * 1000.0) as u64;
        self.local_pts_ms = self.local_pts_ms.saturating_add(advanced_ms);
    }

    /// Returns true if the client is currently in active playback mode.
    pub fn is_playing(&self) -> bool {
        self.is_playing
    }

    /// Sets playback active/paused state.
    pub fn set_playing(&mut self, playing: bool) {
        self.is_playing = playing;
    }

    /// Returns the latest received room state, if any.
    pub fn latest_room_state(&self) -> Option<&RoomState> {
        self.latest_room_state.as_ref()
    }

    /// Returns the highest server wall-clock timestamp (in milliseconds) of any
    /// applied `RoomStateBroadcast`, used to drop delayed out-of-order UDP packets in O(1).
    #[inline]
    pub fn last_applied_room_state_server_ms(&self) -> u64 {
        self.last_applied_room_state_server_ms
    }

    /// Returns whether this client has local media loaded (defaults to `false`, updated
    /// automatically whenever `send_peer_status*` or [`ClientNode::set_local_has_media`] is called).
    #[inline]
    pub fn local_has_media(&self) -> bool {
        self.local_has_media
    }

    /// Explicitly sets whether this client has local media loaded.
    ///
    /// When set to `false`, incoming `BarrierPrepare` packets will be refused (no `BarrierReady`
    /// sent and no scheduled unpause armed) and any previously armed unpause is disarmed.
    pub fn set_local_has_media(&mut self, has_media: bool) {
        self.local_has_media = has_media;
        self.local_media_announced = true;
        if !has_media {
            self.scheduled_unpause_local_ms = None;
            self.barrier_session_id = None;
            self.barrier_ready_retransmits_left = 0;
            self.barrier_ready_next_retransmit = None;
            self.barrier = BarrierStateMachine::default();
        }
    }

    /// Returns `true` when this client has explicitly reported having no media loaded and
    /// therefore must not participate in barrier unpause readiness or scheduling.
    #[inline]
    fn is_barrier_blocked_by_no_media(&self) -> bool {
        self.local_media_announced && !self.local_has_media
    }

    /// Returns a snapshot of the host's currently loaded media and playback state, if the host
    /// (`client_id == 0`) has announced a loaded media file (`has_media == true`).
    pub fn host_media_info(&self) -> Option<HostMediaInfo> {
        let host_status = self.peer_statuses.get(&0)?;
        if !host_status.has_media {
            return None;
        }
        let (is_paused, tau_ref_media_ms) = match self.latest_room_state.as_ref() {
            Some(room) => (room.is_paused, room.tau_ref_media_ms),
            None => (true, 0),
        };
        Some(HostMediaInfo {
            filename: host_status.filename.clone(),
            duration_ms: host_status.duration_ms,
            file_size_bytes: host_status.file_size_bytes,
            media_hash: host_status.media_hash,
            is_paused,
            is_playing: !is_paused,
            tau_ref_media_ms,
        })
    }

    /// Disarms any pending barrier unpause state and countdown timers cleanly.
    ///
    /// When `record_cancelled_session` is `true`, remembers the cancelled session ID so a late
    /// UDP retransmission of the superseded `BarrierPrepare` cannot re-arm the countdown.
    fn disarm_barrier(&mut self, record_cancelled_session: bool) {
        self.scheduled_unpause_local_ms = None;
        if record_cancelled_session {
            if let Some(sid) = self.barrier_session_id.take() {
                self.last_completed_barrier_session_id = Some(sid);
            }
        } else {
            self.barrier_session_id = None;
        }
        self.barrier_ready_retransmits_left = 0;
        self.barrier_ready_next_retransmit = None;
        self.barrier = BarrierStateMachine::default();
    }

    /// Polls for incoming datagrams and dispatches them according to protocol logic.
    pub fn poll_and_process(&mut self) -> Result<Option<WirePacket>, SyncError> {
        let res = self.transport.poll_packet()?;
        if let Some((ref packet, addr)) = res {
            let from_host = normalize_mapped_addr(addr) == normalize_mapped_addr(self.host_addr);
            let relayed_sender_id = relay_sender_id_from_virtual_addr(addr);
            let from_relay_legacy = self
                .transport
                .relay_addr()
                .is_some_and(|r| normalize_mapped_addr(addr) == normalize_mapped_addr(r));

            let ack_nonce_matched = match &packet.payload {
                PacketPayload::HelloAck(ack) => self.link.matches_hello_ack_nonce(ack),
                _ => false,
            };

            // P0-6: Authenticate relayed packets against the Host's verified SVREL2 `sender_id`
            // so a malicious peer on the same relay room cannot spoof `RoomStateBroadcast`,
            // `BarrierPrepare`, `HostHandoff`, `ModerationNotice`, or `Bye` packets.
            let is_authorized_source = if let Some(sid) = relayed_sender_id {
                match self.relayed_host_sender_id {
                    Some(host_sid) if host_sid == sid => true,
                    Some(_) => {
                        // Allow a restarted host on a new relay socket only when it answers our
                        // fresh Reconnecting `Hello` nonce with `HelloAck(Accepted)`.
                        if matches!(self.link.state(), ClientConnectionState::Reconnecting { .. })
                            && matches!(
                                &packet.payload,
                                PacketPayload::HelloAck(ack)
                                    if ack.status == HelloStatus::Accepted && ack_nonce_matched
                            )
                        {
                            self.relayed_host_sender_id = Some(sid);
                            self.transport.set_relay_default_dest(Some(sid));
                            true
                        } else {
                            false
                        }
                    }
                    None => match &packet.payload {
                        PacketPayload::HelloAck(ack) if ack_nonce_matched => {
                            if ack.status == HelloStatus::Accepted {
                                self.relayed_host_sender_id = Some(sid);
                                self.transport.set_relay_default_dest(Some(sid));
                            }
                            true
                        }
                        _ if self.link.state() == ClientConnectionState::Idle => true,
                        _ => false,
                    },
                }
            } else if from_host {
                true
            } else {
                from_relay_legacy && self.relayed_host_sender_id.is_none()
            };

            if is_authorized_source {
                let actions = self.link.on_host_packet(Instant::now(), packet);
                self.run_link_actions(actions);
                match &packet.payload {
                    PacketPayload::NtpProbeResponse(resp) => {
                        // Require probe_id to exist in pending_probes so unsolicited or replayed
                        // NTP responses cannot poison the RFC 5905 clock offset filter.
                        let Some(t1) = self.pending_probes.remove(&resp.probe_id) else {
                            self.tick();
                            return Ok(res.map(|(p, _)| p));
                        };
                        let t4 = self.current_local_nanos();
                        let sample =
                            ProbeSample::new(t1, resp.t2_server_recv_ns, resp.t3_server_send_ns, t4);
                        let prev_step_jumps = self.filter.step_jump_reset_count();
                        if self.filter.process_sample(sample) {
                            self.ntp_accepted_count = self.ntp_accepted_count.saturating_add(1);
                            if self.filter.step_jump_reset_count() != prev_step_jumps {
                                // Clock step-jump (suspend/resume or OS NTP step): clear PLL
                                // integral windup immediately.
                                self.pll.reset_integrator();
                            }
                        }
                    }
                    PacketPayload::RoomStateBroadcast(room_payload) => {
                        let target_speed = (room_payload.target_speed_q16 as f64) / 65536.0;
                        let server_time_not_older = room_payload.ref_server_wall_ms
                            >= self.last_applied_room_state_server_ms;
                        let is_newer_seq = self
                            .latest_room_state
                            .as_ref()
                            .is_none_or(|curr| room_payload.sequence > curr.seq);

                        if server_time_not_older && is_newer_seq {
                            let room = RoomState {
                                t_ref_server_nanos: room_payload.ref_server_wall_ms * 1_000_000,
                                tau_ref_media_ms: room_payload.ref_media_pts_ms,
                                r_target: target_speed,
                                is_paused: room_payload.is_paused(),
                                seq: room_payload.sequence,
                            };
                            self.host_locked = room_payload.host_locked();
                            self.last_applied_room_state_server_ms =
                                room_payload.ref_server_wall_ms;
                            self.latest_room_state = Some(room);
                            // P1-8 + P0-4: Disarm any pending barrier countdown when the host
                            // genuinely pauses or supersedes an uncommitted barrier with a newer
                            // room sequence. Do NOT self-cancel an active Preparing/Ready barrier
                            // when the host explicitly flags `barrier_preparing = true` while
                            // still waiting for peer commits.
                            let active_barrier_preparing = room_payload.is_paused()
                                && room_payload.barrier_preparing()
                                && matches!(
                                    self.barrier.phase(),
                                    BarrierPhase::Preparing { .. } | BarrierPhase::Ready { .. }
                                );
                            if !active_barrier_preparing
                                && (room_payload.is_paused()
                                    || !matches!(
                                        self.barrier.phase(),
                                        BarrierPhase::Committed { .. }
                                    ))
                            {
                                self.disarm_barrier(true);
                            }
                        }
                    }
                    PacketPayload::BarrierPrepare(prep) => {
                        if self.is_barrier_blocked_by_no_media() {
                            // No-media client barrier guard: refuse to send BarrierReady and
                            // never arm or commit a scheduled unpause without loaded media.
                        } else if self.last_completed_barrier_session_id == Some(prep.session_id) {
                            // Idempotent duplicate handling: ignore late retransmissions of an
                            // already-completed barrier session so playback cannot re-arm.
                        } else if (packet.flags & FLAG_BARRIER_COMMIT) != 0 {
                            // Phase 3: Server commit confirmation (must match active barrier session if armed)
                            let session_matches = self
                                .barrier_session_id
                                .is_none_or(|sid| sid == prep.session_id);
                            if session_matches {
                                // Idempotent duplicate BarrierCommit: preserve existing armed schedule.
                                if self.barrier_session_id == Some(prep.session_id)
                                    && matches!(self.barrier.phase(), BarrierPhase::Committed { .. })
                                {
                                    self.barrier_ready_retransmits_left = 0;
                                    self.barrier_ready_next_retransmit = None;
                                } else {
                                    if self.scheduled_unpause_local_ms.is_none() {
                                        // Cold-start clock guard: never unwrap a missing NTP offset to 0.0.
                                        if let Some(theta_hat_ns) = self.filter.get_filtered_offset() {
                                            let theta_hat_ms = theta_hat_ns / 1_000_000.0;
                                            let target_local_ms = ((prep.target_unpause_server_ms
                                                as f64)
                                                - theta_hat_ms)
                                                .max(0.0)
                                                as u64;
                                            self.scheduled_unpause_local_ms = Some(target_local_ms);
                                        } else {
                                            let _ = self.send_ntp_probe();
                                        }
                                    }
                                    if self.scheduled_unpause_local_ms.is_some() {
                                        self.barrier_session_id = Some(prep.session_id);
                                        self.barrier_ready_retransmits_left = 0;
                                        self.barrier_ready_next_retransmit = None;
                                        self.barrier.commit(prep.target_unpause_server_ms);
                                    }
                                }
                            }
                        } else {
                            // Phase 1: Server prepare broadcast
                            // Cold-start clock guard: require a valid filtered NTP offset before
                            // translating target server time to local wall time (`T_local = T_target - theta_hat`).
                            let Some(theta_hat_ns) = self.filter.get_filtered_offset() else {
                                let _ = self.send_ntp_probe();
                                self.tick();
                                return Ok(res.map(|(p, _)| p));
                            };

                            if self.barrier_session_id == Some(prep.session_id) {
                                // Idempotent duplicate BarrierPrepare for the active session:
                                // if already Committed, ignore; if still Ready, preserve target
                                // timestamp and re-acknowledge in case the host missed BarrierReady.
                                if !matches!(self.barrier.phase(), BarrierPhase::Committed { .. }) {
                                    let ready_pkt = WirePacket::barrier_ready(
                                        prep.session_id,
                                        self.client_id,
                                        self.barrier_ready_preroll_ms,
                                    );
                                    let _ = self.transport.send_packet(&ready_pkt, self.host_addr);
                                }
                            } else {
                                let theta_hat_ms = theta_hat_ns / 1_000_000.0;
                                let target_local_ms =
                                    ((prep.target_unpause_server_ms as f64) - theta_hat_ms)
                                        .max(0.0) as u64;
                                let preroll_ms = prep.preroll_budget_ms.min(200);

                                self.barrier_session_id = Some(prep.session_id);
                                self.scheduled_unpause_local_ms = Some(target_local_ms);
                                self.barrier_ready_preroll_ms = preroll_ms;
                                self.barrier.client_ready(self.client_id as u64);

                                // Send BarrierReady (Phase 2) immediately and schedule spaced retransmits.
                                let ready_pkt = WirePacket::barrier_ready(
                                    prep.session_id,
                                    self.client_id,
                                    preroll_ms,
                                );
                                let _ = self.transport.send_packet(&ready_pkt, self.host_addr);
                                let now = Instant::now();
                                self.barrier_ready_retransmits_left =
                                    BARRIER_TRANSMISSION_ATTEMPTS.saturating_sub(1);
                                self.barrier_ready_next_retransmit =
                                    if self.barrier_ready_retransmits_left > 0 {
                                        Some(now + BARRIER_RETRANSMIT_INTERVAL)
                                    } else {
                                        None
                                    };
                            }
                        }
                    }
                    PacketPayload::SeekCommand(seek) => {
                        let is_newer_seek = seek.event_id == 0
                            || self
                                .last_applied_seek_event_id
                                .is_none_or(|prev| seek.event_id > prev);
                        if is_newer_seek {
                            if seek.event_id != 0 {
                                self.last_applied_seek_event_id = Some(seek.event_id);
                            }
                            self.local_pts_ms = seek.target_pts_ms;
                            self.pll.reset();
                        }
                    }
                    PacketPayload::ControlAck(ack) => {
                        let _ = addr;
                        self.control_retransmit
                            .ack_any_target(ack.acked_type, ack.sequence);
                    }
                    PacketPayload::ChatMessage(chat) => {
                        let ack = WirePacket::control_ack(PacketType::ChatMessage as u8, chat.sequence);
                        let _ = self.transport.send_packet(&ack, self.host_addr);
                        push_bounded(&mut self.chat_messages, chat.clone(), MAX_PENDING_EVENTS);
                    }
                    PacketPayload::PeerStatus(status) => {
                        self.peer_statuses.insert(status.client_id, status.clone());
                        push_bounded(
                            &mut self.pending_peer_statuses,
                            status.clone(),
                            MAX_PENDING_EVENTS,
                        );
                    }
                    PacketPayload::NtpProbeRequest(req) => {
                        let t2 = self.current_local_nanos();
                        let t3 = self.current_local_nanos();
                        let resp =
                            WirePacket::ntp_response(req.probe_id, req.t1_client_send_ns, t2, t3);
                        let _ = self.transport.send_packet(&resp, self.host_addr);
                    }
                    PacketPayload::Reaction(reaction) => {
                        push_bounded(&mut self.reactions, reaction.clone(), MAX_PENDING_EVENTS);
                    }
                    PacketPayload::PollState(poll) => {
                        let ack = WirePacket::control_ack(PacketType::PollState as u8, poll.poll_id);
                        let _ = self.transport.send_packet(&ack, self.host_addr);
                        push_bounded(
                            &mut self.pending_poll_states,
                            poll.clone(),
                            MAX_PENDING_EVENTS,
                        );
                    }
                    PacketPayload::PlaylistState(playlist) => {
                        let ack = WirePacket::control_ack(
                            PacketType::PlaylistState as u8,
                            playlist.version as u32,
                        );
                        let _ = self.transport.send_packet(&ack, self.host_addr);
                        let is_newer = self
                            .latest_shared_playlist
                            .as_ref()
                            .is_none_or(|curr| playlist.version > curr.version);
                        if is_newer {
                            self.latest_shared_playlist = Some(playlist.clone());
                            push_bounded(
                                &mut self.pending_playlist_states,
                                playlist.clone(),
                                MAX_PENDING_EVENTS,
                            );
                        }
                    }
                    PacketPayload::HostHandoff(handoff) => {
                        self.pending_host_handoff = Some(*handoff);
                    }
                    PacketPayload::HelloAck(ack) => {
                        if ack_nonce_matched {
                            if ack.status == HelloStatus::Accepted {
                                self.last_hello_reject_status = None;
                            } else {
                                self.last_hello_reject_status = Some(ack.status);
                            }
                        }
                    }
                    PacketPayload::ModerationNotice(notice) => {
                        if let Some((acked_type, seq)) = control_ack_id(&packet.payload) {
                            let ack = WirePacket::control_ack(acked_type, seq);
                            let _ = self.transport.send_packet(&ack, self.host_addr);
                        }
                        match notice.action {
                            ModerationAction::RoomLocked => self.room_locked = true,
                            ModerationAction::RoomUnlocked => self.room_locked = false,
                            ModerationAction::Kicked | ModerationAction::Banned => {}
                        }
                        push_bounded(
                            &mut self.moderation_notices,
                            notice.clone(),
                            MAX_PENDING_EVENTS,
                        );
                    }
                    PacketPayload::Bye(bye)
                        if bye.reason == ByeReason::Leave && bye.client_id != self.client_id =>
                    {
                        // Host relays "peer X left" so room lists drop departed peers.
                        self.peer_statuses.remove(&bye.client_id);
                        push_bounded(&mut self.departed_peers, bye.client_id, MAX_PENDING_EVENTS);
                    }
                    _ => {}
                }
            }
        }
        self.tick();
        Ok(res.map(|(p, _)| p))
    }

    /// Returns whether the host currently enforces DJ / host-only playback control lock.
    pub fn is_host_locked(&self) -> bool {
        self.host_locked
    }

    /// Returns whether the host currently has the room locked against new joiners.
    pub fn is_room_locked(&self) -> bool {
        self.room_locked
    }

    /// Returns the most recent non-`Accepted` [`HelloStatus`] returned by the host during join,
    /// or `None` if no refusal occurred since the latest [`ClientNode::begin_join`].
    pub fn last_hello_reject_status(&self) -> Option<HelloStatus> {
        self.last_hello_reject_status
    }

    /// Drains and returns all pending [`ModerationNoticePayload`] (`0x14`) events from the host.
    pub fn poll_moderation_notices(&mut self) -> Vec<ModerationNoticePayload> {
        std::mem::take(&mut self.moderation_notices)
    }

    /// Drains and returns all pending authoritative `PollState` (`0x0B`) updates from the host.
    pub fn poll_poll_states(&mut self) -> Vec<PollStatePayload> {
        std::mem::take(&mut self.pending_poll_states)
    }

    /// Returns the highest-version shared playlist queue received from the host, if any.
    pub fn latest_shared_playlist(&self) -> Option<&PlaylistStatePayload> {
        self.latest_shared_playlist.as_ref()
    }

    /// Drains and returns all pending monotonic `PlaylistState` (`0x0F`) updates from the host.
    pub fn poll_playlist_states(&mut self) -> Vec<PlaylistStatePayload> {
        std::mem::take(&mut self.pending_playlist_states)
    }

    /// Takes the pending voluntary `HostHandoff` (`0x0C`) payload from the host, if received.
    pub fn poll_host_handoff(&mut self) -> Option<HostHandoffPayload> {
        self.pending_host_handoff.take()
    }

    /// Drains and returns all pending received reactions from the host server.
    pub fn poll_reactions(&mut self) -> Vec<ReactionPayload> {
        std::mem::take(&mut self.reactions)
    }

    /// Sends a floating reaction from this client to the host server.
    pub fn send_reaction(
        &mut self,
        emoji: &str,
        media_pts_ms: u64,
        username: &str,
    ) -> Result<(), SyncError> {
        let packet = WirePacket::reaction(self.client_id, media_pts_ms, emoji, username);
        self.transport.send_packet(&packet, self.host_addr)?;
        Ok(())
    }

    /// Broadcasts local peer media metadata, user readiness, and media hash fingerprint to the host.
    #[allow(clippy::too_many_arguments)]
    pub fn send_peer_status_with_hash(
        &mut self,
        has_media: bool,
        is_ready: bool,
        duration_ms: u64,
        file_size_bytes: u64,
        username: &str,
        filename: &str,
        media_hash: [u8; 32],
    ) -> Result<(), SyncError> {
        let clean_filename = std::path::Path::new(filename)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(filename);

        self.set_local_has_media(has_media);

        let prev_buffering = self.cached_status.as_ref().is_some_and(|c| c.is_buffering);
        let prev_drift = self.cached_status.as_ref().map_or(0, |c| c.drift_ms);
        self.cached_status = Some(CachedPeerStatus {
            has_media,
            is_ready,
            duration_ms,
            file_size_bytes,
            username: username.to_string(),
            filename: clean_filename.to_string(),
            media_hash,
            is_buffering: prev_buffering,
            drift_ms: prev_drift,
        });
        let packet = WirePacket::from_peer_status(
            PeerStatusPayload::with_hash(
                self.client_id,
                has_media,
                is_ready,
                duration_ms,
                file_size_bytes,
                username,
                clean_filename,
                media_hash,
            )
            .with_sync_telemetry(prev_buffering, prev_drift),
        );
        self.transport.send_packet(&packet, self.host_addr)?;
        Ok(())
    }

    /// Broadcasts a complete [`PeerStatusPayload`] (including `is_buffering` and `drift_ms`)
    /// to the host server, sanitizing the filename to its basename and caching it for rejoin.
    pub fn send_peer_status_payload(
        &mut self,
        status: &PeerStatusPayload,
    ) -> Result<(), SyncError> {
        let clean_filename = std::path::Path::new(&status.filename)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&status.filename);

        self.set_local_has_media(status.has_media);

        let sanitized = PeerStatusPayload {
            client_id: self.client_id,
            has_media: status.has_media,
            is_ready: status.is_ready,
            duration_ms: status.duration_ms,
            file_size_bytes: status.file_size_bytes,
            username: status.username.clone(),
            filename: clean_filename.to_string(),
            media_hash: status.media_hash,
            is_buffering: status.is_buffering,
            drift_ms: status.drift_ms,
            observed_addr: status.observed_addr,
            rtt_ms: status.rtt_ms,
            nat_tier: status.nat_tier,
        };
        self.cached_status = Some(CachedPeerStatus {
            has_media: sanitized.has_media,
            is_ready: sanitized.is_ready,
            duration_ms: sanitized.duration_ms,
            file_size_bytes: sanitized.file_size_bytes,
            username: sanitized.username.clone(),
            filename: sanitized.filename.clone(),
            media_hash: sanitized.media_hash,
            is_buffering: sanitized.is_buffering,
            drift_ms: sanitized.drift_ms,
        });
        let packet = WirePacket::from_peer_status(sanitized);
        self.transport.send_packet(&packet, self.host_addr)?;
        Ok(())
    }

    /// Updates this client's buffering flag and sync phase drift (`drift_ms`) and transmits
    /// an updated `PeerStatus` packet to the host while preserving previously announced media metadata.
    pub fn send_buffering_telemetry(
        &mut self,
        is_buffering: bool,
        drift_ms: i32,
    ) -> Result<(), SyncError> {
        let payload = if let Some(ref mut cached) = self.cached_status {
            cached.is_buffering = is_buffering;
            cached.drift_ms = drift_ms;
            PeerStatusPayload {
                client_id: self.client_id,
                has_media: cached.has_media,
                is_ready: cached.is_ready,
                duration_ms: cached.duration_ms,
                file_size_bytes: cached.file_size_bytes,
                username: cached.username.clone(),
                filename: cached.filename.clone(),
                media_hash: cached.media_hash,
                is_buffering,
                drift_ms,
                observed_addr: None,
                rtt_ms: 0,
                nat_tier: 0,
            }
        } else {
            let username = self.join_username.clone();
            self.cached_status = Some(CachedPeerStatus {
                has_media: false,
                is_ready: false,
                duration_ms: 0,
                file_size_bytes: 0,
                username: username.clone(),
                filename: String::new(),
                media_hash: [0u8; 32],
                is_buffering,
                drift_ms,
            });
            PeerStatusPayload::new(self.client_id, false, false, 0, 0, username, "")
                .with_sync_telemetry(is_buffering, drift_ms)
        };
        let packet = WirePacket::from_peer_status(payload);
        self.transport.send_packet(&packet, self.host_addr)?;
        Ok(())
    }

    /// Drains and returns all pending received chat messages from the host server.
    pub fn poll_chat_messages(&mut self) -> Vec<ChatMessagePayload> {
        std::mem::take(&mut self.chat_messages)
    }

    /// Drains and returns all pending received peer status updates.
    pub fn poll_peer_statuses(&mut self) -> Vec<PeerStatusPayload> {
        std::mem::take(&mut self.pending_peer_statuses)
    }

    /// Returns a reference to all received peer status records indexed by client ID.
    pub fn peer_statuses(&self) -> &HashMap<u32, PeerStatusPayload> {
        &self.peer_statuses
    }

    /// Returns the cached status for a specific client ID, if known.
    pub fn get_peer_status(&self, client_id: u32) -> Option<&PeerStatusPayload> {
        self.peer_statuses.get(&client_id)
    }

    /// Broadcasts local peer media metadata and user readiness to the host server.
    ///
    /// Sanitizes the filename to its basename to avoid leaking local filesystem paths.
    pub fn send_peer_status(
        &mut self,
        has_media: bool,
        is_ready: bool,
        duration_ms: u64,
        file_size_bytes: u64,
        username: &str,
        filename: &str,
    ) -> Result<(), SyncError> {
        let clean_filename = std::path::Path::new(filename)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(filename);

        self.set_local_has_media(has_media);

        let prev_buffering = self.cached_status.as_ref().is_some_and(|c| c.is_buffering);
        let prev_drift = self.cached_status.as_ref().map_or(0, |c| c.drift_ms);
        self.cached_status = Some(CachedPeerStatus {
            has_media,
            is_ready,
            duration_ms,
            file_size_bytes,
            username: username.to_string(),
            filename: clean_filename.to_string(),
            media_hash: [0u8; 32],
            is_buffering: prev_buffering,
            drift_ms: prev_drift,
        });
        let packet = WirePacket::from_peer_status(
            PeerStatusPayload::new(
                self.client_id,
                has_media,
                is_ready,
                duration_ms,
                file_size_bytes,
                username,
                clean_filename,
            )
            .with_sync_telemetry(prev_buffering, prev_drift),
        );
        self.transport.send_packet(&packet, self.host_addr)?;
        Ok(())
    }

    /// Sends an in-band chat message payload to the host server.
    ///
    /// Returns the transmitted chat sequence number.
    pub fn send_chat_message(&mut self, payload: &[u8]) -> Result<u32, SyncError> {
        let seq = self.next_chat_seq;
        self.next_chat_seq = self.next_chat_seq.wrapping_add(1);
        let wall_ms = self.current_local_wall_ms();
        let media_ms = self.local_pts_ms;

        let packet = WirePacket::chat_message(seq, wall_ms, media_ms, payload.to_vec());
        self.transport.send_packet(&packet, self.host_addr)?;
        self.control_retransmit
            .track(self.host_addr, packet, Instant::now());
        Ok(seq)
    }

    /// Sends an in-band chat message with an explicit media presentation timestamp.
    pub fn send_chat_message_with_pts(
        &mut self,
        payload: &[u8],
        media_pts_ms: u64,
    ) -> Result<u32, SyncError> {
        let seq = self.next_chat_seq;
        self.next_chat_seq = self.next_chat_seq.wrapping_add(1);
        let wall_ms = self.current_local_wall_ms();

        let packet = WirePacket::chat_message(seq, wall_ms, media_pts_ms, payload.to_vec());
        self.transport.send_packet(&packet, self.host_addr)?;
        self.control_retransmit
            .track(self.host_addr, packet, Instant::now());
        Ok(seq)
    }

    /// Sends an in-band seek command event to the host server.
    pub fn send_seek(&mut self, target_pts_ms: u64) -> Result<(), SyncError> {
        let event_id = self.next_probe_id;
        self.next_probe_id = self.next_probe_id.wrapping_add(1);
        let packet = WirePacket::seek_command(event_id, target_pts_ms);
        self.transport.send_packet(&packet, self.host_addr)?;
        Ok(())
    }

    /// Sends a bidirectional `PeerControl` command to the host server.
    pub fn send_peer_control(
        &mut self,
        action: PeerControlAction,
        media_pts_ms: u64,
        rate: f64,
    ) -> Result<(), SyncError> {
        let seq = self.next_probe_id;
        self.next_probe_id = self.next_probe_id.wrapping_add(1);
        let packet = WirePacket::peer_control(seq, self.client_id, action, media_pts_ms, rate);
        self.transport.send_packet(&packet, self.host_addr)?;
        Ok(())
    }

    /// Requests an immediate sync snapshot (`RoomStateBroadcast` + `PeerStatus`es) from the host.
    pub fn request_sync_snapshot(&mut self) -> Result<(), SyncError> {
        self.send_peer_control(
            PeerControlAction::RequestSyncSnapshot,
            self.local_pts_ms,
            1.0,
        )
    }

    /// Evaluates the discrete PI PLL speed controller against the reference timeline.
    ///
    /// Modulates playback rate within $r \in [0.96, 1.04]$ to converge phase error into
    /// the $|e| < 15\text{ms}$ Zone 1 deadband.
    pub fn update_pll(&mut self, dt_secs: f64) -> Option<PllCorrection> {
        let room = self.latest_room_state.as_ref()?;
        if room.is_paused {
            return None;
        }
        if self.is_link_stale() {
            // Stale reference: never steer or seek against it; hold the nominal rate.
            return Some(PllCorrection {
                speed_multiplier: room.r_target,
                hard_seek_target: None,
                phase_error_ms: 0.0,
                zone: PllZone::Deadband,
            });
        }

        // Cold-start clock guard: do not steer or hard-seek until an NTP offset is available.
        let theta_hat = self.filter.get_filtered_offset()?;
        let now_nanos = self.current_local_nanos();
        let target_pts = room.compute_target_media_pts(now_nanos, theta_hat);

        let corr = self
            .pll
            .update_with_target_rate(target_pts, self.local_pts_ms, dt_secs, room.r_target);
        if corr.zone == PllZone::HardSeek {
            if let Some(target) = corr.hard_seek_target {
                self.local_pts_ms = target;
            }
        }

        Some(corr)
    }

    /// Returns the client's current two-phase barrier synchronization phase.
    pub fn barrier_phase(&self) -> BarrierPhase {
        self.barrier.phase()
    }

    /// Returns the scheduled unpause local timestamp in milliseconds, if armed.
    pub fn scheduled_unpause_local_ms(&self) -> Option<u64> {
        self.scheduled_unpause_local_ms
    }

    /// Checks if the scheduled local unpause instant has arrived and the barrier is committed.
    pub fn check_scheduled_unpause(&mut self) -> bool {
        if !matches!(self.barrier.phase(), BarrierPhase::Committed { .. }) {
            return false;
        }
        if let Some(target_ms) = self.scheduled_unpause_local_ms {
            if self.current_local_wall_ms() >= target_ms {
                self.scheduled_unpause_local_ms = None;
                self.last_completed_barrier_session_id = self.barrier_session_id.take();
                self.barrier_ready_retransmits_left = 0;
                self.barrier_ready_next_retransmit = None;
                self.barrier = BarrierStateMachine::default();
                self.is_playing = true;
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seam_exposes_room_socket_and_interceptor_consumes_datagrams() {
        let host = HostServer::bind("127.0.0.1:0").unwrap();
        let host_addr = host.local_addr().unwrap();
        assert_eq!(host.socket().local_addr().unwrap(), host_addr);
        let seen = Arc::new(AtomicU64::new(0));
        let seen2 = Arc::clone(&seen);
        host.set_datagram_interceptor(Some(Box::new(move |data, _| {
            if data.starts_with(b"SVPUNCH1") {
                seen2.fetch_add(1, Ordering::Relaxed);
                true
            } else {
                false
            }
        })));
        let mut host = host;
        let rogue = UdpSocket::bind("127.0.0.1:0").unwrap();
        rogue.send_to(b"SVPUNCH1xxxx", host_addr).unwrap();
        rogue.send_to(&[0xFFu8; 40], host_addr).unwrap();
        rogue.send_to(b"X", host_addr).unwrap();
        let client = ClientNode::bind("127.0.0.1:0", host_addr, 1).unwrap();
        let mut client = client;
        client.send_ntp_probe().unwrap();
        let mut got = None;
        for _ in 0..100 {
            if let Some(r) = host.poll_and_process().unwrap() {
                got = Some(r);
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        // Garbage and consumed datagrams were skipped within the same poll call.
        assert!(got.is_some(), "valid probe must survive preceding garbage");
        assert_eq!(seen.load(Ordering::Relaxed), 1);
        assert_eq!(host.intercepted_datagrams(), 1);
        assert_eq!(host.dropped_datagrams(), 2);
        assert!(host.clients().len() == 1, "only the real client registers");
    }

    #[test]
    fn test_udp_transport_loopback() {
        let t1 = UdpSyncTransport::bind("127.0.0.1:0").expect("bind t1");
        let t2 = UdpSyncTransport::bind("127.0.0.1:0").expect("bind t2");

        let addr1 = t1.local_addr().unwrap();
        let addr2 = t2.local_addr().unwrap();

        let req = WirePacket::ntp_request(100, 500_000_000);
        t1.send_packet(&req, addr2).expect("send");

        // Small spin-poll
        let mut received = None;
        for _ in 0..50 {
            if let Ok(Some((pkt, sender))) = t2.poll_packet() {
                assert_eq!(sender, addr1);
                received = Some(pkt);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        assert_eq!(received, Some(req));
    }

    #[test]
    fn test_host_server_ntp_response() {
        let mut host = HostServer::bind("127.0.0.1:0").expect("host bind");
        let host_addr = host.local_addr().unwrap();

        let mut client =
            ClientNode::bind("127.0.0.1:0", host_addr, 1).expect("client bind");

        // Client sends NTP probe
        let probe_id = client.send_ntp_probe().expect("send probe");
        assert_eq!(probe_id, 1);

        // Host processes request and responds
        let mut host_processed = false;
        for _ in 0..50 {
            if host.poll_and_process().unwrap().is_some() {
                host_processed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(host_processed, "Host should have processed NTP request");

        // Client processes response
        let mut client_processed = false;
        for _ in 0..50 {
            if client.poll_and_process().unwrap().is_some() {
                client_processed = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(client_processed, "Client should have processed NTP response");
        assert!(client.filtered_offset_nanos().is_some());
    }

    #[test]
    fn test_host_and_client_chat_messaging_and_relay() {
        let mut host = HostServer::bind("127.0.0.1:0").expect("host bind");
        let host_addr = host.local_addr().unwrap();

        let mut client1 = ClientNode::bind("127.0.0.1:0", host_addr, 1).expect("client1 bind");
        let mut client2 = ClientNode::bind("127.0.0.1:0", host_addr, 2).expect("client2 bind");

        // Send NTP probe from both to register them on the host
        let _ = client1.send_ntp_probe().expect("send probe 1");
        let _ = client2.send_ntp_probe().expect("send probe 2");

        // Host processes both probes
        for _ in 0..50 {
            let _ = host.poll_and_process();
            if host.clients().len() >= 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(host.clients().len(), 2, "Both clients should be registered");

        // 1. Client 1 sends a chat message
        let payload1 = b"Hello from Client 1!".to_vec();
        let seq = client1.send_chat_message(&payload1).expect("client1 send");
        assert_eq!(seq, 1);

        // Host processes message: stores it and relays to Client 2 (not back to Client 1)
        let mut host_got_chat = false;
        for _ in 0..50 {
            if let Ok(Some((pkt, _))) = host.poll_and_process() {
                if matches!(pkt.payload, PacketPayload::ChatMessage(_)) {
                    host_got_chat = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(host_got_chat, "Host should have received chat packet");

        let host_msgs = host.poll_chat_messages();
        assert_eq!(host_msgs.len(), 1);
        assert_eq!(host_msgs[0].payload, payload1);

        // Client 2 receives the relayed chat packet
        let mut client2_got_chat = false;
        for _ in 0..50 {
            if let Ok(Some(pkt)) = client2.poll_and_process() {
                if matches!(pkt.payload, PacketPayload::ChatMessage(_)) {
                    client2_got_chat = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert!(client2_got_chat, "Client 2 should have received relayed chat packet");
        let client2_msgs = client2.poll_chat_messages();
        assert_eq!(client2_msgs.len(), 1);
        assert_eq!(client2_msgs[0].payload, payload1);

        // Client 1 should NOT have received an echo
        let _ = client1.poll_and_process();
        assert!(client1.poll_chat_messages().is_empty(), "Client 1 must not receive echo");

        // 2. Host broadcasts a chat message
        let host_payload = b"Host announcement: welcome!".to_vec();
        let sent_count = host.broadcast_chat_message(&host_payload).expect("host broadcast");
        assert_eq!(sent_count, 2);

        // Both clients receive host broadcast
        for _ in 0..50 {
            let _ = client1.poll_and_process();
            let _ = client2.poll_and_process();
            if !client1.chat_messages.is_empty() && !client2.chat_messages.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }

        let c1_msgs = client1.poll_chat_messages();
        let c2_msgs = client2.poll_chat_messages();
        assert_eq!(c1_msgs.len(), 1);
        assert_eq!(c1_msgs[0].payload, host_payload);
        assert_eq!(c2_msgs.len(), 1);
        assert_eq!(c2_msgs[0].payload, host_payload);
    }

    #[test]
    fn test_encrypted_host_client_roundtrip_and_plaintext_rejection() {
        let crypto = std::sync::Arc::new(
            RoomCryptoSession::from_password("enc-room", "hunter2").unwrap(),
        );
        let mut host = HostServer::bind("127.0.0.1:0")
            .unwrap()
            .with_crypto(Some(crypto.clone()));
        assert!(host.is_encrypted());
        let host_addr = host.local_addr().unwrap();

        let mut client = ClientNode::bind_for_target(host_addr, 7)
            .unwrap()
            .with_crypto(Some(crypto));
        assert!(client.is_encrypted());

        // Encrypted NTP roundtrip
        client.send_ntp_probe().unwrap();
        let mut got_probe = false;
        for _ in 0..50 {
            if host.poll_and_process().unwrap().is_some() {
                got_probe = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(got_probe);

        let mut got_resp = false;
        for _ in 0..50 {
            if client.poll_and_process().unwrap().is_some() {
                got_resp = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(got_resp);
        assert_eq!(client.ntp_accepted_count(), 1);

        // Unencrypted attacker packet sent to encrypted host must be rejected with SyncError::Crypto
        let rogue = UdpSyncTransport::bind("127.0.0.1:0").unwrap();
        let spoof = WirePacket::peer_control(1, 99, PeerControlAction::Pause, 0, 1.0);
        rogue.send_packet(&spoof, host_addr).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let before = host.clients().len();
        let res = host.poll_and_process().unwrap();
        assert!(res.is_none(), "plaintext spoof must be ignored, got {:?}", res);
        assert_eq!(host.dropped_datagrams(), 1);
        assert_eq!(host.transport.auth_failed_datagrams(), 1);
        assert_eq!(host.clients().len(), before, "spoof must not register a peer");
    }

    #[test]
    fn test_ipv6_loopback_and_transparent_v4_unspecified_bind() {
        let mut host = match HostServer::bind("[::1]:0") {
            Ok(h) => h,
            Err(_) => return, // Skip gracefully on environments without IPv6 loopback
        };
        let host_addr = host.local_addr().unwrap();
        assert!(host_addr.is_ipv6());

        // Both bind_for_target and bind("0.0.0.0:0", v6_addr, ..) must succeed
        let mut c1 = ClientNode::bind_for_target(host_addr, 1).unwrap();
        assert!(c1.local_addr().unwrap().is_ipv6());

        let mut c2 = ClientNode::bind("0.0.0.0:0", host_addr, 2).unwrap();
        assert!(c2.local_addr().unwrap().is_ipv6());

        c1.send_ntp_probe().unwrap();
        c2.send_ntp_probe().unwrap();
        for _ in 0..50 {
            let _ = host.poll_and_process();
            if host.clients().len() == 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(host.clients().len(), 2);

        for _ in 0..50 {
            let _ = c1.poll_and_process();
            let _ = c2.poll_and_process();
            if c1.ntp_accepted_count() == 1 && c2.ntp_accepted_count() == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(c1.ntp_accepted_count(), 1);
        assert_eq!(c2.ntp_accepted_count(), 1);
    }

    #[test]
    fn test_peer_join_welcome_request_snapshot_and_peer_controls() {
        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let host_addr = host.local_addr().unwrap();

        host.set_media_state(12_345, 1.25, false);
        host.set_host_peer_status(PeerStatusPayload::with_hash(
            0,
            true,
            true,
            120_000,
            5_000_000,
            "HostUser",
            "movie.mkv",
            [0x11; 32],
        ));

        // 1. Client 1 joins via NTP probe: Host must NOT auto-emit extra packets on NtpProbeRequest
        let mut c1 = ClientNode::bind_for_target(host_addr, 10).unwrap();
        c1.send_ntp_probe().unwrap();
        std::thread::sleep(Duration::from_millis(5));
        assert!(host.poll_and_process().unwrap().is_some());

        // Exactly 1 packet (NtpProbeResponse) is queued for c1
        let pkt1 = c1.poll_and_process().unwrap().unwrap();
        assert_eq!(pkt1.packet_type, crate::wire::PacketType::NtpProbeResponse);
        assert!(c1.poll_and_process().unwrap().is_none());

        // Explicit flush_welcome_to_new_peers sends host PeerStatus + RoomStateBroadcast
        assert_eq!(host.flush_welcome_to_new_peers().unwrap(), 1);
        assert!(host.drain_newly_joined_peers().is_empty());
        std::thread::sleep(Duration::from_millis(5));
        while c1.poll_and_process().unwrap().is_some() {}
        assert_eq!(c1.latest_room_state().unwrap().tau_ref_media_ms, 12_345);
        assert_eq!(c1.get_peer_status(0).unwrap().username, "HostUser");

        // c1 sends its own PeerStatus
        c1.send_peer_status(true, true, 120_000, 5_000_000, "Alice", "movie.mkv")
            .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let _ = host.poll_and_process().unwrap();

        // 2. Client 2 joins and immediately requests sync snapshot
        let mut c2 = ClientNode::bind_for_target(host_addr, 20).unwrap();
        c2.request_sync_snapshot().unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let _ = host.poll_and_process().unwrap();

        // RequestSyncSnapshot cleared c2 from newly_joined_peers and sent welcome immediately
        assert!(host.drain_newly_joined_peers().is_empty());
        std::thread::sleep(Duration::from_millis(5));
        while c2.poll_and_process().unwrap().is_some() {}
        assert_eq!(c2.latest_room_state().unwrap().tau_ref_media_ms, 12_345);
        assert_eq!(c2.get_peer_status(0).unwrap().username, "HostUser");
        // Host preserves its assigned client_id (1) rather than letting PeerStatus overwrite it with 10
        assert_eq!(c2.get_peer_status(1).unwrap().username, "Alice");

        // 3. PeerControl & SeekCommand queuing on Host
        c2.send_peer_control(PeerControlAction::Pause, 12_500, 1.0)
            .unwrap();
        c2.send_peer_control(PeerControlAction::SetSpeed, 12_500, 1.5)
            .unwrap();
        c2.send_seek(55_000).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        while host.poll_and_process().unwrap().is_some() {}

        let controls = host.poll_peer_controls();
        assert_eq!(controls.len(), 3);
        assert_eq!(controls[0].1.action, PeerControlAction::Pause);
        assert_eq!(controls[1].1.action, PeerControlAction::SetSpeed);
        assert!((controls[1].1.rate_f64() - 1.5).abs() < 1e-4);
        assert_eq!(controls[2].1.action, PeerControlAction::Seek);
        assert_eq!(controls[2].1.media_pts_ms, 55_000);
        assert!(host.poll_peer_controls().is_empty());
    }

    #[test]
    fn test_fast_ntp_warmup_interval_and_should_snap_immediately() {
        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let host_addr = host.local_addr().unwrap();
        let mut client = ClientNode::bind_for_target(host_addr, 1).unwrap();

        assert_eq!(
            client.recommended_ntp_probe_interval(),
            Duration::from_millis(75)
        );
        assert_eq!(client.ntp_accepted_count(), 0);

        for _ in 0..6 {
            client.send_ntp_probe().unwrap();
            std::thread::sleep(Duration::from_millis(2));
            let _ = host.poll_and_process().unwrap();
            std::thread::sleep(Duration::from_millis(2));
            let _ = client.poll_and_process().unwrap();
        }
        assert_eq!(client.ntp_accepted_count(), 6);
        assert_eq!(
            client.recommended_ntp_probe_interval(),
            Duration::from_millis(1000)
        );

        // Also check should_snap_immediately rules
        assert!(client.should_snap_immediately(41, true, false));
        assert!(!client.should_snap_immediately(40, true, false));
        assert!(client.should_snap_immediately(41, false, true));
        assert!(!client.should_snap_immediately(40, false, true));
        assert!(!client.should_snap_immediately(500, true, true));
        assert!(client.should_snap_immediately(1501, true, true));
    }

    #[test]
    fn test_barrier_prepare_timeout_and_stale_client_pruning() {
        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let peer_addr: SocketAddr = "127.0.0.1:45678".parse().unwrap();
        host.register_client(peer_addr, 42, 20);

        assert!(!host.is_barrier_prepare_timed_out(Duration::from_millis(10)));
        let target_ms = host.prepare_barrier_unpause(100).unwrap();
        assert!(!host.are_all_clients_ready());

        std::thread::sleep(Duration::from_millis(15));
        assert!(host.is_barrier_prepare_timed_out(Duration::from_millis(10)));

        // Commit clears timeout
        host.commit_barrier_unpause(target_ms).unwrap();
        assert!(!host.is_barrier_prepare_timed_out(Duration::from_millis(10)));

        // Reset also clears timeout
        host.prepare_barrier_unpause(100).unwrap();
        std::thread::sleep(Duration::from_millis(15));
        assert!(host.is_barrier_prepare_timed_out(Duration::from_millis(10)));
        host.reset_barrier();
        assert!(!host.is_barrier_prepare_timed_out(Duration::from_millis(10)));

        // Stale client pruning removes idle dead peer
        std::thread::sleep(Duration::from_millis(20));
        let pruned = host.prune_stale_clients(Duration::from_millis(10));
        assert_eq!(pruned, vec![42]);
        assert!(host.clients().is_empty());
        assert!(host.are_all_clients_ready());
    }

    #[test]
    fn test_host_relays_peer_status_with_observed_endpoint_for_migration() {
        use crate::migration::{elect_next_host, HostCandidate};

        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let host_addr = host.local_addr().unwrap();

        let mut c1 = ClientNode::bind("127.0.0.1:0", host_addr, 1).unwrap();
        let mut c2 = ClientNode::bind("127.0.0.1:0", host_addr, 2).unwrap();
        let c1_addr = c1.local_addr().unwrap();
        let c2_addr = c2.local_addr().unwrap();

        host.register_client(c1_addr, 1, 25);
        host.register_client(c2_addr, 2, 80);

        // Client 1 announces its PeerStatus with nat_tier = 1 (EndpointIndependent)
        let st1 = PeerStatusPayload::new(1, true, true, 60_000, 1024, "Alice", "ep1.mkv")
            .with_migration_endpoint(None, 0, 1);
        c1.send_peer_status_payload(&st1).unwrap();

        // Poll host until it processes c1's PeerStatus and relays it to c2
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut relayed = None;
        while Instant::now() < deadline && relayed.is_none() {
            let _ = host.poll_and_process();
            let _ = c2.poll_and_process();
            for st in c2.poll_peer_statuses() {
                if st.client_id == 1 {
                    relayed = Some(st);
                    break;
                }
            }
            if relayed.is_none() {
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let relayed = relayed.expect("c2 should receive relayed PeerStatus for c1");
        assert_eq!(relayed.observed_addr, Some(c1_addr));
        assert_eq!(relayed.rtt_ms, 25);
        assert_eq!(relayed.nat_tier, 1);

        let cand = HostCandidate::from_peer_status(&relayed);
        assert_eq!(cand.addr, Some(c1_addr));
        assert_eq!(cand.rtt_ms, 25);
        assert_eq!(elect_next_host(&[cand]), Some(1));
    }

    #[test]
    fn test_host_chat_replay_buffer_caps_at_32_and_replays_on_welcome() {
        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let host_addr = host.local_addr().unwrap();

        // Broadcast 40 chat messages before the late joiner arrives
        for i in 0..40u32 {
            host.set_media_state(u64::from(i) * 1000, 1.0, false);
            host.broadcast_chat_message(format!("msg-{}", i).as_bytes())
                .unwrap();
        }
        assert_eq!(host.chat_replay_len(), CHAT_REPLAY_BUFFER_CAPACITY);

        // Late-joining client requests sync snapshot (triggers send_welcome_to_peer)
        let mut late_client = ClientNode::bind("127.0.0.1:0", host_addr, 9).unwrap();
        late_client.request_sync_snapshot().unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        let mut received = Vec::new();
        while Instant::now() < deadline && received.len() < CHAT_REPLAY_BUFFER_CAPACITY {
            let _ = host.poll_and_process();
            let _ = late_client.poll_and_process();
            received.extend(late_client.poll_chat_messages());
            if received.len() < CHAT_REPLAY_BUFFER_CAPACITY {
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        assert_eq!(received.len(), CHAT_REPLAY_BUFFER_CAPACITY);
        assert_eq!(received[0].payload, b"msg-8");
        assert_eq!(received[0].media_timestamp_ms, 8_000);
        assert_eq!(received[31].payload, b"msg-39");
        assert_eq!(received[31].media_timestamp_ms, 39_000);
    }

    #[test]
    fn test_cold_start_clock_guard_gates_pll_and_barrier() {
        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let host_addr = host.local_addr().unwrap();
        let mut client = ClientNode::bind("127.0.0.1:0", host_addr, 7).unwrap();
        let client_addr = client.local_addr().unwrap();
        host.register_client(client_addr, 7, 20);

        // Broadcast playing room state BEFORE client has any NTP offset.
        host.set_media_state(30_000, 1.0, false);
        host.broadcast_room_state().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline && client.latest_room_state().is_none() {
            let _ = client.poll_and_process();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(client.latest_room_state().is_some());
        assert!(client.filtered_offset_nanos().is_none());

        // Cold-start guard: update_pll MUST return None when NTP offset is missing.
        assert_eq!(client.update_pll(0.2), None);

        // Cold-start guard: BarrierPrepare without NTP offset MUST NOT arm scheduled_unpause_local_ms.
        let target_ms = host.prepare_barrier_unpause(100).unwrap();
        let mut saw_prepare = false;
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline && !saw_prepare {
            if let Ok(Some(pkt)) = client.poll_and_process() {
                if pkt.packet_type == PacketType::BarrierPrepare {
                    saw_prepare = true;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(saw_prepare);
        assert!(
            client.scheduled_unpause_local_ms().is_none(),
            "BarrierPrepare must not arm unpause with a 0.0 fallback offset"
        );

        // Even a direct BarrierCommit without NTP offset must not arm scheduled_unpause_local_ms.
        host.commit_barrier_unpause(target_ms).unwrap();
        let mut saw_commit = false;
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline && !saw_commit {
            if let Ok(Some(pkt)) = client.poll_and_process() {
                if pkt.packet_type == PacketType::BarrierPrepare
                    && (pkt.flags & FLAG_BARRIER_COMMIT) != 0
                {
                    saw_commit = true;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(saw_commit);
        assert!(
            client.scheduled_unpause_local_ms().is_none(),
            "BarrierCommit must not arm unpause without an NTP offset"
        );

        // Once an NTP probe succeeds, both update_pll and barrier work normally.
        client.send_ntp_probe().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline && client.filtered_offset_nanos().is_none() {
            let _ = host.poll_and_process();
            let _ = client.poll_and_process();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(client.filtered_offset_nanos().is_some());
        assert!(client.update_pll(0.2).is_some());
    }

    #[test]
    fn test_barrier_resilient_to_udp_loss_and_idempotent_duplicates() {
        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let host_addr = host.local_addr().unwrap();
        let mut client = ClientNode::bind("127.0.0.1:0", host_addr, 11).unwrap();
        let client_addr = client.local_addr().unwrap();
        host.register_client(client_addr, 11, 40);

        // Establish NTP offset first.
        client.send_ntp_probe().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline && client.filtered_offset_nanos().is_none() {
            let _ = host.poll_and_process();
            let _ = client.poll_and_process();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(client.filtered_offset_nanos().is_some());
        // Keep RTT budget comfortable so retransmissions finish well ahead of T_target.
        host.register_client(client_addr, 11, 200);

        // Deterministically drop the FIRST BarrierPrepare, FIRST BarrierReady, and FIRST BarrierCommit.
        let prep_drops = Arc::new(AtomicU64::new(0));
        let commit_drops = Arc::new(AtomicU64::new(0));
        let ready_drops = Arc::new(AtomicU64::new(0));

        {
            let pd = Arc::clone(&prep_drops);
            let cd = Arc::clone(&commit_drops);
            client.set_datagram_interceptor(Some(Box::new(move |data, _| {
                if data.len() >= 6 && data[0..4] == crate::wire::WIRE_MAGIC {
                    let pkt_type = data[4];
                    let flags = data[5];
                    if pkt_type == PacketType::BarrierPrepare as u8 {
                        if (flags & FLAG_BARRIER_COMMIT) == 0 {
                            if pd.fetch_add(1, Ordering::SeqCst) == 0 {
                                return true; // Drop 1st BarrierPrepare
                            }
                        } else if cd.fetch_add(1, Ordering::SeqCst) == 0 {
                            return true; // Drop 1st BarrierCommit
                        }
                    }
                }
                false
            })));
        }
        {
            let rd = Arc::clone(&ready_drops);
            host.set_datagram_interceptor(Some(Box::new(move |data, _| {
                if data.len() >= 5
                    && data[0..4] == crate::wire::WIRE_MAGIC
                    && data[4] == PacketType::BarrierReady as u8
                    && rd.fetch_add(1, Ordering::SeqCst) == 0
                {
                    return true; // Drop 1st BarrierReady
                }
                false
            })));
        }

        let target_ms = host.prepare_barrier_unpause(150).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !host.are_all_clients_ready() {
            let _ = host.poll_and_process();
            let _ = client.poll_and_process();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            host.are_all_clients_ready(),
            "spaced retransmissions must recover dropped BarrierPrepare and BarrierReady"
        );
        assert!(prep_drops.load(Ordering::SeqCst) >= 2);
        assert!(ready_drops.load(Ordering::SeqCst) >= 2);

        let armed_before_commit = client
            .scheduled_unpause_local_ms()
            .expect("client armed after BarrierPrepare");

        host.commit_barrier_unpause(target_ms).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline
            && !matches!(client.barrier.phase(), BarrierPhase::Committed { .. })
        {
            let _ = host.poll_and_process();
            let _ = client.poll_and_process();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            matches!(client.barrier.phase(), BarrierPhase::Committed { .. }),
            "spaced retransmission must recover dropped BarrierCommit"
        );
        assert!(commit_drops.load(Ordering::SeqCst) >= 2);
        assert_eq!(client.scheduled_unpause_local_ms(), Some(armed_before_commit));

        // Wait for scheduled unpause to fire, then inject a late duplicate BarrierCommit
        // for the same session_id and verify it does NOT re-arm the barrier.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut fired = false;
        while Instant::now() < deadline && !fired {
            let _ = host.poll_and_process();
            let _ = client.poll_and_process();
            if client.check_scheduled_unpause() {
                fired = true;
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(fired, "scheduled unpause must fire");
        assert!(client.scheduled_unpause_local_ms().is_none());

        // Inject duplicate commit packet for the already-completed session
        let dup_commit = WirePacket::barrier_prepare(host.barrier_session_id, target_ms, 0, true);
        host.send_to_peer(client_addr, &dup_commit).unwrap();
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            if let Ok(Some(pkt)) = client.poll_and_process() {
                if pkt.packet_type == PacketType::BarrierPrepare {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            client.scheduled_unpause_local_ms().is_none(),
            "late duplicate BarrierCommit for completed session must be ignored"
        );
    }

    #[test]
    fn test_host_rtt_smoothing_under_jitter_and_outlier() {
        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let addr: SocketAddr = "127.0.0.1:41234".parse().unwrap();
        host.register_client(addr, 1, 0);

        // Feed jittery WAN samples: [200, 260, 210, 270, 200, 255]
        for rtt in [200, 260, 210, 270, 200, 255] {
            host.update_client_rtt(addr, rtt);
        }
        // Must preserve high-jitter envelope (~260ms), not collapse on a single low sample.
        let smoothed_jitter = host.max_rtt_ms();
        assert!(
            (250..=270).contains(&smoothed_jitter),
            "smoothed RTT under 200-270ms jitter should be near upper envelope, got {smoothed_jitter}"
        );

        // A single low sample must not collapse max_rtt_ms() to 50ms.
        host.update_client_rtt(addr, 50);
        assert!(
            host.max_rtt_ms() >= 200,
            "single low RTT sample must not collapse max_rtt_ms(), got {}",
            host.max_rtt_ms()
        );

        // A single isolated 1500ms outlier spike must be trimmed by windowed smoothing.
        host.update_client_rtt(addr, 1500);
        assert!(
            host.max_rtt_ms() < 600,
            "single isolated 1500ms spike must not dominate max_rtt_ms(), got {}",
            host.max_rtt_ms()
        );
    }

    #[test]
    fn test_peer_status_relay_prevents_host_impersonation() {
        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let host_addr = host.local_addr().unwrap();

        let mut victim = ClientNode::bind("127.0.0.1:0", host_addr, 2).unwrap();
        let victim_addr = victim.local_addr().unwrap();
        let rogue_sock = UdpSyncTransport::bind("127.0.0.1:0").unwrap();
        let rogue_addr = rogue_sock.local_addr().unwrap();

        host.register_client(victim_addr, 2, 10);
        host.register_client(rogue_addr, 9, 10);

        // Rogue client crafts a PeerStatus spoofing client_id = 0 (the host ID!).
        let spoofed = PeerStatusPayload::new(
            0,
            true,
            true,
            999_999,
            123_456,
            "FakeHost",
            "hijack.mkv",
        );
        rogue_sock
            .send_packet(&WirePacket::from_peer_status(spoofed), host_addr)
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline && victim.peer_statuses().is_empty() {
            let _ = host.poll_and_process();
            let _ = victim.poll_and_process();
            std::thread::sleep(Duration::from_millis(2));
        }

        // Victim must NOT see client_id 0 or hijacked host_media_info().
        assert!(
            victim.get_peer_status(0).is_none(),
            "rogue peer must never be relayed with spoofed host client_id = 0"
        );
        assert!(victim.host_media_info().is_none());

        // Victim MUST see the relayed status under the host-assigned client_id (9).
        let relayed = victim
            .get_peer_status(9)
            .expect("status must be relayed under authoritative host-assigned client_id 9");
        assert_eq!(relayed.client_id, 9);
        assert_eq!(relayed.username, "FakeHost");
    }

    #[test]
    fn test_reject_cooldown_bounded_oldest_eviction_under_spoofed_flood() {
        let mut map: HashMap<SocketAddr, Instant> = HashMap::new();
        let base = Instant::now();
        let ttl = Duration::from_secs(60);

        // Insert MAX_REJECT_COOLDOWN_ENTRIES + 50 unique spoofed addresses in ascending timestamp order.
        let total = MAX_REJECT_COOLDOWN_ENTRIES + 50;
        for i in 0..total {
            let addr = SocketAddr::from(([198, 51, (i / 256) as u8, (i % 256) as u8], 10_000));
            let ts = base + Duration::from_micros(i as u64);
            HostServer::insert_bounded_timestamp(
                &mut map,
                addr,
                ts,
                ttl,
                MAX_REJECT_COOLDOWN_ENTRIES,
            );
            assert!(
                map.len() <= MAX_REJECT_COOLDOWN_ENTRIES,
                "cooldown table must stay strictly bounded at {MAX_REJECT_COOLDOWN_ENTRIES}"
            );
        }

        assert_eq!(map.len(), MAX_REJECT_COOLDOWN_ENTRIES);
        // The oldest 50 entries were evicted; the newest 256 entries remain rate-limited!
        let oldest = SocketAddr::from(([198, 51, 0, 0], 10_000));
        let newest = SocketAddr::from((
            [198, 51, ((total - 1) / 256) as u8, ((total - 1) % 256) as u8],
            10_000,
        ));
        let recent_mid = SocketAddr::from((
            [198, 51, ((total - 100) / 256) as u8, ((total - 100) % 256) as u8],
            10_000,
        ));
        assert!(!map.contains_key(&oldest), "oldest entry must be evicted");
        assert!(
            map.contains_key(&newest) && map.contains_key(&recent_mid),
            "flood must never clear active rate-limit entries"
        );
    }

    fn pump_until<F: FnMut() -> bool>(mut cond: F, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        cond()
    }

    #[test]
    fn test_dj_lock_gates_peer_controls_and_syncs_flag() {
        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let host_addr = host.local_addr().unwrap();
        let mut alice = ClientNode::bind("127.0.0.1:0", host_addr, 1).unwrap();
        let mut bob = ClientNode::bind("127.0.0.1:0", host_addr, 2).unwrap();
        let alice_addr = alice.local_addr().unwrap();
        let bob_addr = bob.local_addr().unwrap();

        alice.begin_join("Alice");
        bob.begin_join("Bob");
        assert!(pump_until(
            || {
                let _ = host.poll_and_process();
                let _ = alice.poll_and_process();
                let _ = bob.poll_and_process();
                alice.is_connected() && bob.is_connected()
            },
            Duration::from_secs(2)
        ));

        host.set_media_state(10_000, 1.0, false);
        host.set_host_locked(true);
        host.allow_dj("alice");
        assert!(host.is_host_locked());
        assert!(host.can_peer_control(alice_addr));
        assert!(!host.can_peer_control(bob_addr));

        // Bob's Pause and SeekCommand are ignored, while RequestSyncSnapshot still succeeds.
        bob.send_peer_control(PeerControlAction::Pause, 0, 1.0).unwrap();
        bob.send_seek(55_000).unwrap();
        bob.request_sync_snapshot().unwrap();
        assert!(pump_until(
            || {
                let _ = host.poll_and_process();
                let _ = bob.poll_and_process();
                bob.latest_room_state().is_some()
            },
            Duration::from_secs(2)
        ));
        assert!(host.poll_peer_controls().is_empty());
        assert_eq!(host.ref_media_pts_ms(), 10_000);
        assert!(bob.is_host_locked(), "client must decode host_locked bit 1");
        assert!(
            !bob.latest_room_state().unwrap().is_paused,
            "host_locked bit 1 must not be mistaken for is_paused bit 0"
        );

        // Allowed DJ Alice can still send playback controls.
        alice.send_peer_control(PeerControlAction::Pause, 10_000, 1.0).unwrap();
        assert!(pump_until(
            || {
                let _ = host.poll_and_process();
                !host.pending_peer_controls.is_empty()
            },
            Duration::from_secs(2)
        ));
        let ctrls = host.poll_peer_controls();
        assert_eq!(ctrls.len(), 1);
        assert_eq!(ctrls[0].0, alice_addr);
        assert_eq!(ctrls[0].1.action, PeerControlAction::Pause);

        // Revoking Alice removes her permission immediately.
        host.deny_dj("Alice");
        assert!(!host.can_peer_control(alice_addr));
    }

    #[test]
    fn test_poll_state_broadcast_and_late_joiner_welcome_replay() {
        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let host_addr = host.local_addr().unwrap();
        let mut alice = ClientNode::bind("127.0.0.1:0", host_addr, 1).unwrap();
        alice.begin_join("Alice");
        assert!(pump_until(
            || {
                let _ = host.poll_and_process();
                let _ = alice.poll_and_process();
                alice.is_connected()
            },
            Duration::from_secs(2)
        ));

        let poll = PollStatePayload {
            poll_id: 7,
            question: "Movie?".to_string(),
            options: vec!["Dune".to_string(), "Heat".to_string()],
            votes: vec![3, 5],
            is_closed: false,
        };
        assert_eq!(host.broadcast_poll_state(poll.clone()).unwrap(), 1);
        assert_eq!(host.active_poll(), Some(&poll));

        let mut alice_polls = Vec::new();
        assert!(pump_until(
            || {
                let _ = alice.poll_and_process();
                alice_polls.extend(alice.poll_poll_states());
                !alice_polls.is_empty()
            },
            Duration::from_secs(2)
        ));
        assert_eq!(alice_polls, vec![poll.clone()]);

        // Late joiner Bob receives exact PollState via welcome replay.
        let mut bob = ClientNode::bind("127.0.0.1:0", host_addr, 2).unwrap();
        bob.begin_join("Bob");
        assert!(pump_until(
            || {
                let _ = host.poll_and_process();
                let _ = bob.poll_and_process();
                bob.is_connected()
            },
            Duration::from_secs(2)
        ));
        bob.request_sync_snapshot().unwrap();
        let mut bob_polls = Vec::new();
        assert!(pump_until(
            || {
                let _ = host.poll_and_process();
                let _ = bob.poll_and_process();
                bob_polls.extend(bob.poll_poll_states());
                !bob_polls.is_empty()
            },
            Duration::from_secs(2)
        ));
        assert_eq!(bob_polls, vec![poll]);
    }

    #[test]
    fn test_host_handoff_sent_twice_and_received_by_clients() {
        let mut host = HostServer::bind("127.0.0.1:0").unwrap();
        let host_addr = host.local_addr().unwrap();
        let mut client = ClientNode::bind("127.0.0.1:0", host_addr, 1).unwrap();
        let raw_peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        raw_peer.set_nonblocking(true).unwrap();
        let raw_addr = raw_peer.local_addr().unwrap();

        client.begin_join("Alice");
        assert!(pump_until(
            || {
                let _ = host.poll_and_process();
                let _ = client.poll_and_process();
                client.is_connected()
            },
            Duration::from_secs(2)
        ));
        host.register_client(raw_addr, 2, 10);
        host.set_media_state(42_000, 1.25, true);

        let target_addr: SocketAddr = "127.0.0.1:19999".parse().unwrap();
        let notified = host.broadcast_host_handoff(2, target_addr).unwrap();
        assert_eq!(notified, 2);

        let mut received = None;
        assert!(pump_until(
            || {
                let _ = client.poll_and_process();
                if let Some(h) = client.poll_host_handoff() {
                    received = Some(h);
                    true
                } else {
                    false
                }
            },
            Duration::from_secs(2)
        ));
        let handoff = received.unwrap();
        assert_eq!(handoff.target_client_id, 2);
        assert_eq!(handoff.target_addr, target_addr);
        assert_eq!(handoff.ref_media_pts_ms, 42_000);
        assert_eq!(handoff.target_speed_q16, (1.25 * 65536.0f64).round() as u32);
        assert!(handoff.is_paused);
        assert_eq!(handoff.host_epoch, host.host_epoch());

        // Verify duplicate transmission for UDP loss tolerance.
        let mut raw_count = 0usize;
        let mut buf = [0u8; 256];
        assert!(pump_until(
            || {
                while let Ok((n, _)) = raw_peer.recv_from(&mut buf) {
                    if let Ok(pkt) = WirePacket::from_bytes(&buf[..n]) {
                        if matches!(pkt.payload, PacketPayload::HostHandoff(_)) {
                            raw_count += 1;
                        }
                    }
                }
                raw_count >= 2
            },
            Duration::from_secs(2)
        ));
        assert_eq!(raw_count, 2);
    }
}
