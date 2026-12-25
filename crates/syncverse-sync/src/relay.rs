//! Pure-Rust opaque end-to-end encrypted (`SVREL1`) UDP relay server and client framing.
//!
//! When two Syncverse peers are both behind symmetric NAT or CGNAT and direct UDP hole punching
//! cannot succeed, traffic can fall back to an untrusted UDP relay using the compact `SVREL1`
//! wire envelope:
//!
//! ```text
//! +------------------+----------+-------------------+------------------------+
//! | magic (6 bytes)  | flags 1B | room_token (16B)  | payload (opaque bytes) |
//! | b"SVREL1"        | 0x01/0x02| SHA-256[..16]     | ChaCha20-Poly1305 etc. |
//! +------------------+----------+-------------------+------------------------+
//! ```
//!
//! The relay server **never** decrypts, modifies, or inspects `payload`: Syncverse's
//! ChaCha20-Poly1305 AEAD layer remains strictly end-to-end encrypted between peers.

use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ring::digest::{digest, SHA256};
use thiserror::Error;

/// Six-byte magic prefix identifying every `SVREL1` UDP relay datagram.
pub const RELAY_MAGIC: &[u8; 6] = b"SVREL1";

/// Fixed header length in bytes: 6-byte magic + 1-byte flags + 16-byte room token.
pub const RELAY_HEADER_LEN: usize = 23;

/// Flag value for peer registration / keep-alive frames (not forwarded to other peers).
pub const RELAY_FLAG_REGISTER: u8 = 0x01;

/// Flag value for opaque data frames forwarded to all other peers in the same room.
pub const RELAY_FLAG_DATA: u8 = 0x02;

/// Maximum datagram size read by [`RelayServer`] in a single `recv_from`.
const RELAY_RECV_BUF_LEN: usize = 4096;

/// Upper bound of datagrams drained per [`RelayServer::poll_once`] call to prevent starvation.
const MAX_DATAGRAMS_PER_POLL: usize = 1024;

/// Strongly typed errors returned by `SVREL1` framing, client, and server operations.
#[derive(Error, Debug)]
pub enum RelayError {
    /// Datagram is shorter than the 23-byte `SVREL1` header.
    #[error("SVREL1 datagram too short ({len} bytes, need at least {RELAY_HEADER_LEN})")]
    TooShort {
        /// Actual byte length received.
        len: usize,
    },
    /// Datagram does not begin with the `SVREL1` magic prefix.
    #[error("invalid SVREL1 magic prefix")]
    InvalidMagic,
    /// Flags byte is neither [`RELAY_FLAG_REGISTER`] (`0x01`) nor [`RELAY_FLAG_DATA`] (`0x02`).
    #[error("unknown SVREL1 flags byte: 0x{0:02x}")]
    InvalidFlags(u8),
    /// Attempted to send via relay without configuring a relay endpoint first.
    #[error("no UDP relay endpoint is configured")]
    NotConfigured,
    /// Underlying UDP socket I/O error.
    #[error("relay socket I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Frame type encoded in the 1-byte `SVREL1` flags field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RelayFrameKind {
    /// Register or refresh this peer's presence in a room (`0x01`).
    Register = RELAY_FLAG_REGISTER,
    /// Forward opaque payload bytes to every other peer in the room (`0x02`).
    Data = RELAY_FLAG_DATA,
}

impl RelayFrameKind {
    /// Parses a wire flags byte into a [`RelayFrameKind`].
    #[inline]
    pub fn from_byte(byte: u8) -> Result<Self, RelayError> {
        match byte {
            RELAY_FLAG_REGISTER => Ok(Self::Register),
            RELAY_FLAG_DATA => Ok(Self::Data),
            other => Err(RelayError::InvalidFlags(other)),
        }
    }

    /// Returns the wire flags byte representation.
    #[inline]
    pub const fn as_byte(self) -> u8 {
        self as u8
    }
}

/// Decoded `SVREL1` relay frame with its 16-byte room token and opaque payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayFrame {
    /// Frame kind (`Register` or `Data`).
    pub kind: RelayFrameKind,
    /// 16-byte room routing token (see [`room_token_from_room`]).
    pub room_token: [u8; 16],
    /// Opaque application payload bytes (empty for standard registration frames).
    pub payload: Vec<u8>,
}

impl RelayFrame {
    /// Constructs a registration / keep-alive frame for `room_token`.
    pub fn new_register(room_token: [u8; 16]) -> Self {
        Self {
            kind: RelayFrameKind::Register,
            room_token,
            payload: Vec::new(),
        }
    }

    /// Constructs a data forwarding frame for `room_token` carrying opaque `payload`.
    pub fn new_data(room_token: [u8; 16], payload: Vec<u8>) -> Self {
        Self {
            kind: RelayFrameKind::Data,
            room_token,
            payload,
        }
    }

    /// Encodes this frame into its compact `SVREL1` wire representation.
    pub fn encode(&self) -> Vec<u8> {
        encode_frame_parts(self.kind, &self.room_token, &self.payload)
    }

    /// Decodes a `SVREL1` wire datagram into an owned [`RelayFrame`].
    pub fn decode(bytes: &[u8]) -> Result<Self, RelayError> {
        let (kind, room_token, payload) = Self::decode_slice(bytes)?;
        Ok(Self {
            kind,
            room_token,
            payload: payload.to_vec(),
        })
    }

    /// Zero-copy decoder returning `(kind, room_token, payload_slice)` from a raw datagram.
    pub fn decode_slice(bytes: &[u8]) -> Result<(RelayFrameKind, [u8; 16], &[u8]), RelayError> {
        if bytes.len() < RELAY_HEADER_LEN {
            return Err(RelayError::TooShort { len: bytes.len() });
        }
        if &bytes[..RELAY_MAGIC.len()] != RELAY_MAGIC {
            return Err(RelayError::InvalidMagic);
        }
        let kind = RelayFrameKind::from_byte(bytes[6])?;
        let mut room_token = [0u8; 16];
        room_token.copy_from_slice(&bytes[7..RELAY_HEADER_LEN]);
        Ok((kind, room_token, &bytes[RELAY_HEADER_LEN..]))
    }
}

/// Fast prefix predicate checking whether a datagram starts with the `SVREL1` magic bytes.
#[inline]
pub fn looks_like_relay(data: &[u8]) -> bool {
    data.len() >= RELAY_MAGIC.len() && &data[..RELAY_MAGIC.len()] == RELAY_MAGIC
}

/// Derives a deterministic 16-byte room routing token from `room_name` by truncating
/// its SHA-256 digest to the first 16 bytes.
pub fn room_token_from_room(room_name: &str) -> [u8; 16] {
    let hash = digest(&SHA256, room_name.as_bytes());
    let mut token = [0u8; 16];
    token.copy_from_slice(&hash.as_ref()[..16]);
    token
}

fn encode_frame_parts(kind: RelayFrameKind, room_token: &[u8; 16], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(RELAY_HEADER_LEN + payload.len());
    out.extend_from_slice(RELAY_MAGIC);
    out.push(kind.as_byte());
    out.extend_from_slice(room_token);
    out.extend_from_slice(payload);
    out
}

/// Stateless client helper for framing and unwrapping `SVREL1` datagrams for a given
/// relay server endpoint and 16-byte room token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayClient {
    relay_addr: SocketAddr,
    room_token: [u8; 16],
}

impl RelayClient {
    /// Creates a new [`RelayClient`] targeting `relay_addr` with `room_token`.
    pub const fn new(relay_addr: SocketAddr, room_token: [u8; 16]) -> Self {
        Self {
            relay_addr,
            room_token,
        }
    }

    /// Creates a new [`RelayClient`] deriving the 16-byte token from `room_name`.
    pub fn from_room_name(relay_addr: SocketAddr, room_name: &str) -> Self {
        Self::new(relay_addr, room_token_from_room(room_name))
    }

    /// Returns the relay server's UDP address.
    pub const fn relay_addr(&self) -> SocketAddr {
        self.relay_addr
    }

    /// Returns the 16-byte room routing token used by this client.
    pub const fn room_token(&self) -> [u8; 16] {
        self.room_token
    }

    /// Encodes a `SVREL1` registration / keep-alive datagram for this client's room.
    pub fn encode_register(&self) -> Vec<u8> {
        encode_frame_parts(RelayFrameKind::Register, &self.room_token, &[])
    }

    /// Encodes a `SVREL1` opaque data datagram for this client's room.
    pub fn encode_data(&self, payload: &[u8]) -> Vec<u8> {
        encode_frame_parts(RelayFrameKind::Data, &self.room_token, payload)
    }

    /// Unwraps an inbound `SVREL1` datagram, returning `Ok(Some(payload))` when it is a
    /// valid `Data` frame matching this client's `room_token`, `Ok(None)` for `Register`
    /// frames or frames belonging to another room, or `Err` if malformed.
    pub fn unwrap_data<'a>(&self, datagram: &'a [u8]) -> Result<Option<&'a [u8]>, RelayError> {
        let (kind, token, payload) = RelayFrame::decode_slice(datagram)?;
        if kind == RelayFrameKind::Data && token == self.room_token {
            Ok(Some(payload))
        } else {
            Ok(None)
        }
    }

    /// Sends a registration / keep-alive frame to the relay over `socket`.
    pub fn send_register(&self, socket: &UdpSocket) -> Result<usize, RelayError> {
        let frame = self.encode_register();
        Ok(socket.send_to(&frame, self.relay_addr)?)
    }

    /// Sends an opaque data frame to the relay over `socket`.
    pub fn send_data(&self, socket: &UdpSocket, payload: &[u8]) -> Result<usize, RelayError> {
        let frame = self.encode_data(payload);
        Ok(socket.send_to(&frame, self.relay_addr)?)
    }
}

/// Capacity, eviction, and rate-limiting configuration for [`RelayServer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayConfig {
    /// Maximum number of concurrent active rooms tracked by the relay (default: `256`).
    pub max_rooms: usize,
    /// Maximum number of concurrent peers allowed in each room (default: `32`).
    pub max_peers_per_room: usize,
    /// Idle duration after which an inactive peer (and any emptied room) is evicted (default: `120s`).
    pub idle_ttl: Duration,
    /// Per-peer sustained packet rate limit in packets per second (default: `200`).
    pub max_pps_per_peer: u32,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            max_rooms: 256,
            max_peers_per_room: 32,
            idle_ttl: Duration::from_secs(120),
            max_pps_per_peer: 200,
        }
    }
}

/// Diagnostic counters reported by [`RelayServer::stats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RelayStats {
    /// Total datagram copies forwarded to room peers.
    pub forwarded_packets: u64,
    /// Total datagrams dropped because a peer exceeded `max_pps_per_peer`.
    pub dropped_rate_limited: u64,
    /// Total datagrams dropped due to `max_rooms` or `max_peers_per_room` caps.
    pub dropped_capacity: u64,
    /// Total malformed datagrams discarded.
    pub dropped_malformed: u64,
    /// Total peer registrations evicted after exceeding `idle_ttl`.
    pub evicted_peers: u64,
    /// Current number of active rooms.
    pub active_rooms: usize,
    /// Current total number of registered peers across all rooms.
    pub active_peers: usize,
}

struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
    last_seen: Instant,
}

impl TokenBucket {
    fn new(max_pps: u32, now: Instant) -> Self {
        Self {
            tokens: max_pps as f64,
            last_refill: now,
            last_seen: now,
        }
    }

    fn try_consume(&mut self, max_pps: u32, now: Instant) -> bool {
        self.last_seen = now;
        if max_pps == 0 {
            return false;
        }
        let capacity = max_pps as f64;
        let elapsed = now.saturating_duration_since(self.last_refill).as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * capacity).min(capacity);
            self.last_refill = now;
        }
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
struct RoomEntry {
    peers: HashMap<SocketAddr, Instant>,
}

/// Pure-Rust opaque-E2EE UDP relay server implementing the `SVREL1` protocol.
///
/// The relay groups peers by their 16-byte `room_token` and forwards every `Data` frame
/// verbatim (without inspecting or decrypting `payload`) to all other registered peers
/// in the same room.
pub struct RelayServer {
    socket: UdpSocket,
    config: RelayConfig,
    rooms: HashMap<[u8; 16], RoomEntry>,
    peer_buckets: HashMap<SocketAddr, TokenBucket>,
    stats: RelayStats,
}

impl RelayServer {
    /// Binds a non-blocking UDP socket on `addr` and initializes a new [`RelayServer`].
    pub fn bind(addr: SocketAddr, config: RelayConfig) -> Result<Self, RelayError> {
        let socket = UdpSocket::bind(addr)?;
        Self::from_socket(socket, config)
    }

    /// Initializes a new [`RelayServer`] from an already-bound `UdpSocket`, switching it
    /// into non-blocking mode.
    pub fn from_socket(socket: UdpSocket, config: RelayConfig) -> Result<Self, RelayError> {
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            config,
            rooms: HashMap::new(),
            peer_buckets: HashMap::new(),
            stats: RelayStats::default(),
        })
    }

    /// Binds a dual-stack UDP socket on `port` via [`crate::transport::bind_dual_stack_udp`]
    /// and initializes a new [`RelayServer`].
    pub fn bind_dual_stack(port: u16, config: RelayConfig) -> Result<Self, RelayError> {
        let socket = crate::transport::bind_dual_stack_udp(port)?;
        Self::from_socket(socket, config)
    }

    /// Returns the local UDP socket address this relay is bound to.
    pub fn local_addr(&self) -> Result<SocketAddr, RelayError> {
        Ok(self.socket.local_addr()?)
    }

    /// Returns the server's active [`RelayConfig`].
    pub const fn config(&self) -> RelayConfig {
        self.config
    }

    /// Returns the current number of active rooms.
    pub fn room_count(&self) -> usize {
        self.rooms.len()
    }

    /// Returns the number of registered peers in `room_token`.
    pub fn peer_count(&self, room_token: &[u8; 16]) -> usize {
        self.rooms.get(room_token).map_or(0, |r| r.peers.len())
    }

    /// Returns the total number of registered peer memberships across all rooms.
    pub fn total_peer_count(&self) -> usize {
        self.rooms.values().map(|r| r.peers.len()).sum()
    }

    /// Returns a snapshot of current relay counters and occupancy.
    pub fn stats(&self) -> RelayStats {
        let mut s = self.stats;
        s.active_rooms = self.room_count();
        s.active_peers = self.total_peer_count();
        s
    }

    /// Evicts peers (and emptied rooms) that have been idle for at least `idle_ttl` as of `now`.
    /// Returns the number of evicted peer memberships.
    pub fn evict_idle_at(&mut self, now: Instant) -> usize {
        let ttl = self.config.idle_ttl;
        let mut evicted = 0usize;
        self.rooms.retain(|_, room| {
            let before = room.peers.len();
            room.peers
                .retain(|_, last_seen| now.saturating_duration_since(*last_seen) < ttl);
            evicted += before - room.peers.len();
            !room.peers.is_empty()
        });
        self.peer_buckets
            .retain(|_, bucket| now.saturating_duration_since(bucket.last_seen) < ttl);
        self.stats.evicted_peers = self.stats.evicted_peers.saturating_add(evicted as u64);
        evicted
    }

    /// Evicts idle peers and empty rooms relative to `Instant::now()`.
    pub fn evict_idle(&mut self) -> usize {
        self.evict_idle_at(Instant::now())
    }

    /// Drains currently queued UDP datagrams without blocking, forwarding `Data` frames
    /// and evicting expired peers/rooms.
    ///
    /// Returns the number of datagrams read from the socket during this call.
    pub fn poll_once(&mut self) -> Result<usize, RelayError> {
        let mut buf = [0u8; RELAY_RECV_BUF_LEN];
        let mut processed = 0usize;
        let now = Instant::now();
        self.evict_idle_at(now);

        for _ in 0..MAX_DATAGRAMS_PER_POLL {
            match self.socket.recv_from(&mut buf) {
                Ok((n, from)) => {
                    processed += 1;
                    self.handle_datagram_at(&buf[..n], from, Instant::now());
                }
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(ref e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionRefused
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(RelayError::from(e)),
            }
        }
        Ok(processed)
    }

    /// Runs the relay forwarding loop until `running` becomes `false`.
    ///
    /// Uses a short socket read timeout so packets are forwarded immediately on arrival
    /// while idle eviction and shutdown checks run periodically without busy-spinning.
    /// Restores non-blocking mode before returning.
    pub fn run_until(&mut self, running: &AtomicBool) -> Result<(), RelayError> {
        self.socket.set_nonblocking(false)?;
        self.socket
            .set_read_timeout(Some(Duration::from_millis(10)))?;
        let mut buf = [0u8; RELAY_RECV_BUF_LEN];
        let mut result = Ok(());

        while running.load(Ordering::Acquire) {
            self.evict_idle_at(Instant::now());
            match self.socket.recv_from(&mut buf) {
                Ok((n, from)) => {
                    self.handle_datagram_at(&buf[..n], from, Instant::now());
                }
                Err(ref e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionRefused
                    ) => {}
                Err(e) => {
                    result = Err(RelayError::from(e));
                    break;
                }
            }
        }

        let _ = self.socket.set_read_timeout(None);
        let _ = self.socket.set_nonblocking(true);
        result
    }

    /// Processes a single inbound datagram at timestamp `now` (used by `poll_once`/`run_until`).
    fn handle_datagram_at(&mut self, raw: &[u8], from: SocketAddr, now: Instant) {
        let (kind, room_token, _payload) = match RelayFrame::decode_slice(raw) {
            Ok(decoded) => decoded,
            Err(_) => {
                self.stats.dropped_malformed = self.stats.dropped_malformed.saturating_add(1);
                return;
            }
        };

        // Enforce per-peer token-bucket rate limit before mutating room state or forwarding.
        let max_tracked_buckets = self
            .config
            .max_rooms
            .saturating_mul(self.config.max_peers_per_room)
            .saturating_mul(2)
            .max(64);
        if !self.peer_buckets.contains_key(&from) && self.peer_buckets.len() >= max_tracked_buckets
        {
            self.evict_idle_at(now);
            if self.peer_buckets.len() >= max_tracked_buckets {
                self.stats.dropped_capacity = self.stats.dropped_capacity.saturating_add(1);
                return;
            }
        }
        let bucket = self
            .peer_buckets
            .entry(from)
            .or_insert_with(|| TokenBucket::new(self.config.max_pps_per_peer, now));
        if !bucket.try_consume(self.config.max_pps_per_peer, now) {
            self.stats.dropped_rate_limited = self.stats.dropped_rate_limited.saturating_add(1);
            return;
        }

        // Register or refresh the peer in the room, enforcing room and per-room peer caps.
        let room_exists = self.rooms.contains_key(&room_token);
        if !room_exists && self.rooms.len() >= self.config.max_rooms {
            self.stats.dropped_capacity = self.stats.dropped_capacity.saturating_add(1);
            return;
        }
        if let Some(existing_room) = self.rooms.get(&room_token) {
            if !existing_room.peers.contains_key(&from)
                && existing_room.peers.len() >= self.config.max_peers_per_room
            {
                self.stats.dropped_capacity = self.stats.dropped_capacity.saturating_add(1);
                return;
            }
        } else if self.config.max_peers_per_room == 0 {
            self.stats.dropped_capacity = self.stats.dropped_capacity.saturating_add(1);
            return;
        }

        let room = self.rooms.entry(room_token).or_default();
        room.peers.insert(from, now);

        if kind == RelayFrameKind::Data {
            // Forward the exact raw SVREL1 frame untouched to all other peers in this room.
            let mut forwarded = 0u64;
            for &peer_addr in room.peers.keys() {
                if peer_addr != from && self.socket.send_to(raw, peer_addr).is_ok() {
                    forwarded = forwarded.saturating_add(1);
                }
            }
            self.stats.forwarded_packets = self.stats.forwarded_packets.saturating_add(forwarded);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_encode_decode_roundtrip() {
        let token = room_token_from_room("movie-night");
        let reg = RelayFrame::new_register(token);
        let reg_bytes = reg.encode();
        assert_eq!(reg_bytes.len(), RELAY_HEADER_LEN);
        assert!(looks_like_relay(&reg_bytes));
        assert_eq!(RelayFrame::decode(&reg_bytes).unwrap(), reg);

        let payload = b"\xde\xad\xbe\xefopaque-ciphertext".to_vec();
        let data = RelayFrame::new_data(token, payload.clone());
        let data_bytes = data.encode();
        assert_eq!(data_bytes.len(), RELAY_HEADER_LEN + payload.len());
        assert_eq!(RelayFrame::decode(&data_bytes).unwrap(), data);
    }

    #[test]
    fn frame_decode_rejects_invalid_inputs() {
        assert!(matches!(
            RelayFrame::decode(&[0u8; 10]),
            Err(RelayError::TooShort { len: 10 })
        ));
        let mut bad_magic = [0u8; RELAY_HEADER_LEN];
        bad_magic[..6].copy_from_slice(b"BADMGC");
        bad_magic[6] = RELAY_FLAG_DATA;
        assert!(matches!(
            RelayFrame::decode(&bad_magic),
            Err(RelayError::InvalidMagic)
        ));

        let mut bad_flags = [0u8; RELAY_HEADER_LEN];
        bad_flags[..6].copy_from_slice(RELAY_MAGIC);
        bad_flags[6] = 0x7F;
        assert!(matches!(
            RelayFrame::decode(&bad_flags),
            Err(RelayError::InvalidFlags(0x7F))
        ));
    }

    #[test]
    fn room_token_is_deterministic_sha256_prefix() {
        let t1 = room_token_from_room("anime-night");
        let t2 = room_token_from_room("anime-night");
        let t3 = room_token_from_room("other-room");
        assert_eq!(t1, t2);
        assert_ne!(t1, t3);

        let expected = digest(&SHA256, b"anime-night");
        assert_eq!(&t1[..], &expected.as_ref()[..16]);
    }
}
