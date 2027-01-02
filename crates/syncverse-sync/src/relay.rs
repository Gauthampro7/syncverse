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
use std::net::{IpAddr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ring::digest::{digest, SHA256};
use thiserror::Error;

/// Six-byte magic prefix identifying every legacy `SVREL1` UDP relay datagram.
pub const RELAY_MAGIC: &[u8; 6] = b"SVREL1";

/// Fixed header length in bytes for `SVREL1`: 6-byte magic + 1-byte flags + 16-byte room token.
pub const RELAY_HEADER_LEN: usize = 23;

/// Six-byte magic prefix identifying every routed `SVREL2` UDP relay datagram.
pub const RELAY_V2_MAGIC: &[u8; 6] = b"SVREL2";

/// Fixed header length in bytes for `SVREL2`:
/// 6-byte magic + 1-byte flags + 16-byte room token + 4-byte `sender_id` + 4-byte `dest_id`.
pub const RELAY_V2_HEADER_LEN: usize = 31;

/// Flag value for peer registration / keep-alive frames (not forwarded to other peers).
pub const RELAY_FLAG_REGISTER: u8 = 0x01;

/// Flag value for opaque data frames forwarded within the room.
pub const RELAY_FLAG_DATA: u8 = 0x02;

/// Flag value for `SVREL2` registration acknowledgement carrying the server-assigned peer ID.
pub const RELAY_FLAG_REGISTER_ACK: u8 = 0x03;

/// Flag value for `SVREL2` stateless anti-amplification cookie challenge carrying a 32-bit cookie.
pub const RELAY_FLAG_COOKIE_CHALLENGE: u8 = 0x04;

/// Length in bytes of the stateless 32-bit `SVREL2` registration cookie.
pub const RELAY_COOKIE_LEN: usize = 4;

/// MTU-safe maximum forwarded `Data` payload length in bytes (prevents UDP amplification & fragmentation).
pub const MAX_RELAY_FORWARD_PAYLOAD: usize = 1400;

/// Default maximum concurrent peer registrations permitted from a single canonical IP address.
pub const DEFAULT_MAX_PEERS_PER_IP: usize = 16;

/// Default multiplier applied to `max_pps_per_peer` to compute the per-IP rate cap.
const DEFAULT_IP_PPS_MULTIPLIER: u32 = 8;

/// Destination ID (`0`) instructing the relay to broadcast a `Data` frame to all other room peers.
pub const RELAY_DEST_BROADCAST: u32 = 0;

/// IPv6 ULA prefix (`fd00:5356:5245:4c32::/64`, ASCII `"SVREL2"`) used to synthesize unique
/// per-peer virtual socket addresses for relayed peers inside the sync transport.
const RELAY_VIRTUAL_PREFIX: [u16; 4] = [0xfd00, 0x5356, 0x5245, 0x4c32];

/// Fixed port assigned to synthesized virtual relay peer addresses.
const RELAY_VIRTUAL_PORT: u16 = 1;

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

/// Frame type encoded in the 1-byte `SVREL2` flags field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RelayV2FrameKind {
    /// Register or refresh this peer's presence in a room (`0x01`).
    Register = RELAY_FLAG_REGISTER,
    /// Forward opaque payload bytes to a specific `dest_id` or broadcast (`dest_id == 0`) (`0x02`).
    Data = RELAY_FLAG_DATA,
    /// Server reply to `Register` carrying the peer's assigned non-zero `peer_id` in `dest_id` (`0x03`).
    RegisterAck = RELAY_FLAG_REGISTER_ACK,
    /// Server reply to unverified `Register` carrying a 4-byte stateless cookie challenge (`0x04`).
    CookieChallenge = RELAY_FLAG_COOKIE_CHALLENGE,
}

impl RelayV2FrameKind {
    /// Parses a wire flags byte into a [`RelayV2FrameKind`].
    #[inline]
    pub fn from_byte(byte: u8) -> Result<Self, RelayError> {
        match byte {
            RELAY_FLAG_REGISTER => Ok(Self::Register),
            RELAY_FLAG_DATA => Ok(Self::Data),
            RELAY_FLAG_REGISTER_ACK => Ok(Self::RegisterAck),
            RELAY_FLAG_COOKIE_CHALLENGE => Ok(Self::CookieChallenge),
            other => Err(RelayError::InvalidFlags(other)),
        }
    }

    /// Returns the wire flags byte representation.
    #[inline]
    pub const fn as_byte(self) -> u8 {
        self as u8
    }
}

/// Decoded `SVREL2` routed relay frame carrying authenticated `sender_id` and `dest_id` routing
/// metadata alongside the 16-byte room token and opaque end-to-end encrypted payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayV2Frame {
    /// Frame kind (`Register`, `Data`, or `RegisterAck`).
    pub kind: RelayV2FrameKind,
    /// 16-byte room routing token (see [`room_token_from_room`]).
    pub room_token: [u8; 16],
    /// Server-stamped non-zero sender peer ID (`0` on client-originated frames before relay stamping).
    pub sender_id: u32,
    /// Target peer ID (`0` = broadcast to all other peers in room; for `RegisterAck`, the assigned peer ID).
    pub dest_id: u32,
    /// Opaque application payload bytes.
    pub payload: Vec<u8>,
}

impl RelayV2Frame {
    /// Constructs an `SVREL2` registration / keep-alive frame for `room_token`.
    pub fn new_register(room_token: [u8; 16]) -> Self {
        Self {
            kind: RelayV2FrameKind::Register,
            room_token,
            sender_id: 0,
            dest_id: RELAY_DEST_BROADCAST,
            payload: Vec::new(),
        }
    }

    /// Constructs an `SVREL2` registration acknowledgement carrying `assigned_peer_id`.
    pub fn new_register_ack(room_token: [u8; 16], assigned_peer_id: u32) -> Self {
        Self {
            kind: RelayV2FrameKind::RegisterAck,
            room_token,
            sender_id: 0,
            dest_id: assigned_peer_id,
            payload: Vec::new(),
        }
    }

    /// Constructs an `SVREL2` registration frame echoing a server-issued 32-bit cookie.
    pub fn new_register_with_cookie(room_token: [u8; 16], cookie: u32) -> Self {
        Self {
            kind: RelayV2FrameKind::Register,
            room_token,
            sender_id: 0,
            dest_id: RELAY_DEST_BROADCAST,
            payload: cookie.to_be_bytes().to_vec(),
        }
    }

    /// Constructs an `SVREL2` stateless cookie challenge frame carrying a 32-bit `cookie`.
    pub fn new_cookie_challenge(room_token: [u8; 16], cookie: u32) -> Self {
        Self {
            kind: RelayV2FrameKind::CookieChallenge,
            room_token,
            sender_id: 0,
            dest_id: RELAY_DEST_BROADCAST,
            payload: cookie.to_be_bytes().to_vec(),
        }
    }

    /// Constructs an `SVREL2` data forwarding frame with routing IDs and opaque `payload`.
    pub fn new_data(room_token: [u8; 16], sender_id: u32, dest_id: u32, payload: Vec<u8>) -> Self {
        Self {
            kind: RelayV2FrameKind::Data,
            room_token,
            sender_id,
            dest_id,
            payload,
        }
    }

    /// Encodes this frame into its compact 31-byte-header `SVREL2` wire representation.
    pub fn encode(&self) -> Vec<u8> {
        encode_v2_frame_parts(
            self.kind,
            &self.room_token,
            self.sender_id,
            self.dest_id,
            &self.payload,
        )
    }

    /// Decodes an `SVREL2` wire datagram into an owned [`RelayV2Frame`].
    pub fn decode(bytes: &[u8]) -> Result<Self, RelayError> {
        let (kind, room_token, sender_id, dest_id, payload) = Self::decode_slice(bytes)?;
        Ok(Self {
            kind,
            room_token,
            sender_id,
            dest_id,
            payload: payload.to_vec(),
        })
    }

    /// Zero-copy decoder returning `(kind, room_token, sender_id, dest_id, payload_slice)`.
    #[allow(clippy::type_complexity)]
    pub fn decode_slice(
        bytes: &[u8],
    ) -> Result<(RelayV2FrameKind, [u8; 16], u32, u32, &[u8]), RelayError> {
        if bytes.len() < RELAY_V2_HEADER_LEN {
            return Err(RelayError::TooShort { len: bytes.len() });
        }
        if &bytes[..RELAY_V2_MAGIC.len()] != RELAY_V2_MAGIC {
            return Err(RelayError::InvalidMagic);
        }
        let kind = RelayV2FrameKind::from_byte(bytes[6])?;
        let mut room_token = [0u8; 16];
        room_token.copy_from_slice(&bytes[7..23]);
        let sender_id = u32::from_be_bytes([bytes[23], bytes[24], bytes[25], bytes[26]]);
        let dest_id = u32::from_be_bytes([bytes[27], bytes[28], bytes[29], bytes[30]]);
        Ok((kind, room_token, sender_id, dest_id, &bytes[RELAY_V2_HEADER_LEN..]))
    }
}

/// Synthesizes a deterministic unique virtual IPv6 socket address for a relayed peer identified
/// by its non-zero `SVREL2` `sender_id`.
///
/// Uses the private ULA prefix `fd00:5356:5245:4c32::/64` so every relayed peer has a distinct
/// `SocketAddr` and `IpAddr` in [`crate::transport::HostServer::clients`] without ever colliding
/// with the relay server's real IP address or other relayed peers.
pub fn relay_virtual_addr(sender_id: u32) -> SocketAddr {
    let hi = (sender_id >> 16) as u16;
    let lo = (sender_id & 0xFFFF) as u16;
    let ip = Ipv6Addr::new(
        RELAY_VIRTUAL_PREFIX[0],
        RELAY_VIRTUAL_PREFIX[1],
        RELAY_VIRTUAL_PREFIX[2],
        RELAY_VIRTUAL_PREFIX[3],
        0,
        0,
        hi,
        lo,
    );
    SocketAddr::new(IpAddr::V6(ip), RELAY_VIRTUAL_PORT)
}

/// Extracts the non-zero `SVREL2` `sender_id` from a synthesized virtual address returned by
/// [`relay_virtual_addr`], or `None` for any normal (non-virtual) socket address.
pub fn relay_sender_id_from_virtual_addr(addr: SocketAddr) -> Option<u32> {
    let SocketAddr::V6(v6) = addr else {
        return None;
    };
    if v6.port() != RELAY_VIRTUAL_PORT {
        return None;
    }
    let segs = v6.ip().segments();
    if segs[0..4] != RELAY_VIRTUAL_PREFIX || segs[4] != 0 || segs[5] != 0 {
        return None;
    }
    let id = ((segs[6] as u32) << 16) | (segs[7] as u32);
    (id != 0).then_some(id)
}

/// Returns `true` if `addr` is a synthesized per-peer virtual relay address created by
/// [`relay_virtual_addr`].
#[inline]
pub fn is_relay_virtual_addr(addr: SocketAddr) -> bool {
    relay_sender_id_from_virtual_addr(addr).is_some()
}

/// Fast prefix predicate checking whether a datagram starts with the `SVREL1` or `SVREL2` magic bytes.
#[inline]
pub fn looks_like_relay(data: &[u8]) -> bool {
    data.len() >= RELAY_MAGIC.len()
        && (&data[..RELAY_MAGIC.len()] == RELAY_MAGIC
            || &data[..RELAY_V2_MAGIC.len()] == RELAY_V2_MAGIC)
}

/// Derives a deterministic 16-byte room routing token from `room_name` by truncating
/// its SHA-256 digest to the first 16 bytes.
pub fn room_token_from_room(room_name: &str) -> [u8; 16] {
    let hash = digest(&SHA256, room_name.as_bytes());
    let mut token = [0u8; 16];
    token.copy_from_slice(&hash.as_ref()[..16]);
    token
}

/// Derives a domain-separated 16-byte room routing token mixing an optional room secret/password.
///
/// When `secret` is `Some(s)` and non-empty, hashes `"Syncverse-Relay-v2:" || room_name || ":" || s`
/// with SHA-256 and returns the first 16 bytes so attackers knowing only the room name cannot
/// hijack or join the relay room. When `secret` is `None` or empty, falls back cleanly to
/// [`room_token_from_room`] for backward compatibility with passwordless rooms.
pub fn room_token_from_room_with_secret(room_name: &str, secret: Option<&str>) -> [u8; 16] {
    match secret.filter(|s| !s.is_empty()) {
        Some(s) => {
            let mut input = Vec::with_capacity(19 + room_name.len() + 1 + s.len());
            input.extend_from_slice(b"Syncverse-Relay-v2:");
            input.extend_from_slice(room_name.as_bytes());
            input.push(b':');
            input.extend_from_slice(s.as_bytes());
            let hash = digest(&SHA256, &input);
            let mut token = [0u8; 16];
            token.copy_from_slice(&hash.as_ref()[..16]);
            token
        }
        None => room_token_from_room(room_name),
    }
}

/// Canonicalizes an [`IpAddr`] so IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) share the
/// exact same rate/capacity bucket as native IPv4 addresses.
#[inline]
fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    }
}

fn encode_frame_parts(kind: RelayFrameKind, room_token: &[u8; 16], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(RELAY_HEADER_LEN + payload.len());
    out.extend_from_slice(RELAY_MAGIC);
    out.push(kind.as_byte());
    out.extend_from_slice(room_token);
    out.extend_from_slice(payload);
    out
}

fn encode_v2_frame_parts(
    kind: RelayV2FrameKind,
    room_token: &[u8; 16],
    sender_id: u32,
    dest_id: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(RELAY_V2_HEADER_LEN + payload.len());
    out.extend_from_slice(RELAY_V2_MAGIC);
    out.push(kind.as_byte());
    out.extend_from_slice(room_token);
    out.extend_from_slice(&sender_id.to_be_bytes());
    out.extend_from_slice(&dest_id.to_be_bytes());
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

    /// Encodes a legacy `SVREL1` registration / keep-alive datagram for this client's room.
    pub fn encode_register(&self) -> Vec<u8> {
        encode_frame_parts(RelayFrameKind::Register, &self.room_token, &[])
    }

    /// Encodes an `SVREL2` registration / keep-alive datagram for this client's room.
    pub fn encode_register_v2(&self) -> Vec<u8> {
        encode_v2_frame_parts(
            RelayV2FrameKind::Register,
            &self.room_token,
            0,
            RELAY_DEST_BROADCAST,
            &[],
        )
    }

    /// Encodes an `SVREL2` registration datagram echoing a server-issued 32-bit stateless cookie.
    pub fn encode_register_v2_with_cookie(&self, cookie: u32) -> Vec<u8> {
        encode_v2_frame_parts(
            RelayV2FrameKind::Register,
            &self.room_token,
            0,
            RELAY_DEST_BROADCAST,
            &cookie.to_be_bytes(),
        )
    }

    /// Encodes a legacy `SVREL1` opaque data datagram for this client's room.
    pub fn encode_data(&self, payload: &[u8]) -> Vec<u8> {
        encode_frame_parts(RelayFrameKind::Data, &self.room_token, payload)
    }

    /// Encodes an `SVREL2` routed opaque data datagram targeting `dest_id` (`0` = room broadcast).
    pub fn encode_data_v2(&self, dest_id: u32, payload: &[u8]) -> Vec<u8> {
        encode_v2_frame_parts(
            RelayV2FrameKind::Data,
            &self.room_token,
            0,
            dest_id,
            payload,
        )
    }

    /// Unwraps an inbound `SVREL1` or `SVREL2` datagram, returning `Ok(Some(payload))` when it
    /// is a valid `Data` frame matching this client's `room_token`, `Ok(None)` for `Register` /
    /// `RegisterAck` frames or frames belonging to another room, or `Err` if malformed.
    pub fn unwrap_data<'a>(&self, datagram: &'a [u8]) -> Result<Option<&'a [u8]>, RelayError> {
        if datagram.len() >= RELAY_V2_MAGIC.len()
            && &datagram[..RELAY_V2_MAGIC.len()] == RELAY_V2_MAGIC
        {
            let (kind, token, _sender_id, _dest_id, payload) =
                RelayV2Frame::decode_slice(datagram)?;
            if kind == RelayV2FrameKind::Data && token == self.room_token {
                return Ok(Some(payload));
            }
            return Ok(None);
        }
        let (kind, token, payload) = RelayFrame::decode_slice(datagram)?;
        if kind == RelayFrameKind::Data && token == self.room_token {
            Ok(Some(payload))
        } else {
            Ok(None)
        }
    }

    /// Unwraps an inbound `SVREL2` `Data` datagram matching this client's `room_token`,
    /// returning `Ok(Some((sender_id, dest_id, payload)))` or `Ok(None)` for control/other-room frames.
    #[allow(clippy::type_complexity)]
    pub fn unwrap_routed_data<'a>(
        &self,
        datagram: &'a [u8],
    ) -> Result<Option<(u32, u32, &'a [u8])>, RelayError> {
        let (kind, token, sender_id, dest_id, payload) = RelayV2Frame::decode_slice(datagram)?;
        if kind == RelayV2FrameKind::Data && token == self.room_token {
            Ok(Some((sender_id, dest_id, payload)))
        } else {
            Ok(None)
        }
    }

    /// Resolves `self.relay_addr` to a socket address compatible with `socket`'s address family
    /// (mapping IPv4 to `[::ffff:a.b.c.d]` when sending over a dual-stack `[::]:port` socket).
    fn target_for_socket(&self, socket: &UdpSocket) -> SocketAddr {
        socket
            .local_addr()
            .ok()
            .and_then(|local| crate::stun::map_target_for_local(self.relay_addr, &local))
            .unwrap_or(self.relay_addr)
    }

    /// Sends a legacy `SVREL1` registration / keep-alive frame to the relay over `socket`.
    pub fn send_register(&self, socket: &UdpSocket) -> Result<usize, RelayError> {
        let frame = self.encode_register();
        Ok(socket.send_to(&frame, self.target_for_socket(socket))?)
    }

    /// Sends an `SVREL2` registration / keep-alive frame to the relay over `socket`.
    pub fn send_register_v2(&self, socket: &UdpSocket) -> Result<usize, RelayError> {
        let frame = self.encode_register_v2();
        Ok(socket.send_to(&frame, self.target_for_socket(socket))?)
    }

    /// Sends an `SVREL2` registration frame echoing a server-issued 32-bit cookie over `socket`.
    pub fn send_register_v2_with_cookie(
        &self,
        socket: &UdpSocket,
        cookie: u32,
    ) -> Result<usize, RelayError> {
        let frame = self.encode_register_v2_with_cookie(cookie);
        Ok(socket.send_to(&frame, self.target_for_socket(socket))?)
    }

    /// Sends a legacy `SVREL1` opaque data frame to the relay over `socket`.
    pub fn send_data(&self, socket: &UdpSocket, payload: &[u8]) -> Result<usize, RelayError> {
        let frame = self.encode_data(payload);
        Ok(socket.send_to(&frame, self.target_for_socket(socket))?)
    }

    /// Sends an `SVREL2` routed opaque data frame targeting `dest_id` (`0` = broadcast) over `socket`.
    pub fn send_data_v2(
        &self,
        socket: &UdpSocket,
        dest_id: u32,
        payload: &[u8],
    ) -> Result<usize, RelayError> {
        let frame = self.encode_data_v2(dest_id, payload);
        Ok(socket.send_to(&frame, self.target_for_socket(socket))?)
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

#[derive(Debug, Clone, Copy)]
struct RelayPeerEntry {
    peer_id: u32,
    last_seen: Instant,
    supports_v2: bool,
}

#[derive(Default)]
struct RoomEntry {
    peers: HashMap<SocketAddr, RelayPeerEntry>,
}

/// Pure-Rust opaque-E2EE UDP relay server implementing both `SVREL1` (legacy broadcast) and
/// `SVREL2` (authenticated `sender_id` tagging + unicast `dest_id` routing).
///
/// The relay groups peers by their 16-byte `room_token` and forwards every `Data` frame's
/// opaque `payload` without inspecting or decrypting it. For `SVREL2` peers, every forwarded
/// datagram is stamped with the server-verified `sender_id` of the source socket and honors
/// unicast `dest_id` targets so private control/moderation replies never leak to the whole room.
pub struct RelayServer {
    socket: UdpSocket,
    config: RelayConfig,
    rooms: HashMap<[u8; 16], RoomEntry>,
    peer_buckets: HashMap<SocketAddr, TokenBucket>,
    ip_buckets: HashMap<IpAddr, TokenBucket>,
    max_peers_per_ip: usize,
    max_pps_per_ip: u32,
    require_register_cookie: bool,
    cookie_secret: [u8; 32],
    next_peer_id: u32,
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
        let mut cookie_secret = [0u8; 32];
        if let Err(e) = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut cookie_secret) {
            return Err(RelayError::Io(io::Error::other(format!("CSPRNG failed: {e}"))));
        }
        let max_pps_per_ip = config
            .max_pps_per_peer
            .saturating_mul(DEFAULT_IP_PPS_MULTIPLIER)
            .max(config.max_pps_per_peer);
        Ok(Self {
            socket,
            config,
            rooms: HashMap::new(),
            peer_buckets: HashMap::new(),
            ip_buckets: HashMap::new(),
            max_peers_per_ip: DEFAULT_MAX_PEERS_PER_IP,
            max_pps_per_ip,
            require_register_cookie: false,
            cookie_secret,
            next_peer_id: 1,
            stats: RelayStats::default(),
        })
    }

    /// Sets the maximum number of concurrent peer registrations allowed per canonical IP address.
    pub fn with_max_peers_per_ip(mut self, max_peers_per_ip: usize) -> Self {
        self.max_peers_per_ip = max_peers_per_ip;
        self
    }

    /// Updates the maximum number of concurrent peer registrations allowed per canonical IP address.
    pub fn set_max_peers_per_ip(&mut self, max_peers_per_ip: usize) {
        self.max_peers_per_ip = max_peers_per_ip;
    }

    /// Returns the active per-IP peer registration cap.
    pub const fn max_peers_per_ip(&self) -> usize {
        self.max_peers_per_ip
    }

    /// Sets the aggregate packet rate cap (packets/sec) enforced per canonical IP address.
    pub fn with_max_pps_per_ip(mut self, max_pps_per_ip: u32) -> Self {
        self.max_pps_per_ip = max_pps_per_ip;
        self
    }

    /// Updates the aggregate packet rate cap (packets/sec) enforced per canonical IP address.
    pub fn set_max_pps_per_ip(&mut self, max_pps_per_ip: u32) {
        self.max_pps_per_ip = max_pps_per_ip;
    }

    /// Returns the active aggregate per-IP packet rate cap.
    pub const fn max_pps_per_ip(&self) -> u32 {
        self.max_pps_per_ip
    }

    /// Enables or disables mandatory stateless 32-bit cookie verification on `SVREL2` `Register`
    /// before allocating room membership or forwarding `Data`.
    pub fn with_require_register_cookie(mut self, require: bool) -> Self {
        self.require_register_cookie = require;
        self
    }

    /// Updates whether stateless 32-bit cookie verification is enforced on `SVREL2` `Register`.
    pub fn set_require_register_cookie(&mut self, require: bool) {
        self.require_register_cookie = require;
    }

    /// Returns whether stateless 32-bit cookie verification is enforced on `SVREL2` `Register`.
    pub const fn require_register_cookie(&self) -> bool {
        self.require_register_cookie
    }

    /// Computes the deterministic stateless 32-bit registration cookie for `(room_token, from)`.
    pub fn compute_register_cookie(&self, room_token: &[u8; 16], from: SocketAddr) -> u32 {
        let mut ctx = ring::digest::Context::new(&SHA256);
        ctx.update(b"SVREL2-COOKIE-v1:");
        ctx.update(&self.cookie_secret);
        ctx.update(room_token);
        match canonical_ip(from.ip()) {
            IpAddr::V4(v4) => {
                ctx.update(&[4]);
                ctx.update(&v4.octets());
            }
            IpAddr::V6(v6) => {
                ctx.update(&[6]);
                ctx.update(&v6.octets());
            }
        }
        ctx.update(&from.port().to_be_bytes());
        let d = ctx.finish();
        let bytes = d.as_ref();
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    fn count_peers_for_ip(&self, ip: IpAddr) -> usize {
        self.rooms
            .values()
            .flat_map(|r| r.peers.keys())
            .filter(|addr| canonical_ip(addr.ip()) == ip)
            .count()
    }

    fn alloc_peer_id(&mut self, room_token: &[u8; 16]) -> u32 {
        loop {
            let candidate = self.next_peer_id;
            self.next_peer_id = self.next_peer_id.wrapping_add(1).max(1);
            let in_use = self
                .rooms
                .get(room_token)
                .is_some_and(|r| r.peers.values().any(|p| p.peer_id == candidate));
            if !in_use {
                return candidate;
            }
        }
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
                .retain(|_, entry| now.saturating_duration_since(entry.last_seen) < ttl);
            evicted += before - room.peers.len();
            !room.peers.is_empty()
        });
        self.peer_buckets
            .retain(|_, bucket| now.saturating_duration_since(bucket.last_seen) < ttl);
        self.ip_buckets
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
        let is_v2 = raw.len() >= RELAY_V2_MAGIC.len()
            && &raw[..RELAY_V2_MAGIC.len()] == RELAY_V2_MAGIC;

        let (kind_is_data, kind_is_register, room_token, dest_id, payload) = if is_v2 {
            match RelayV2Frame::decode_slice(raw) {
                Ok((RelayV2FrameKind::Data, token, _client_sender, dest_id, payload)) => {
                    (true, false, token, dest_id, payload)
                }
                Ok((RelayV2FrameKind::Register, token, _, _, payload)) => {
                    (false, true, token, RELAY_DEST_BROADCAST, payload)
                }
                Ok((RelayV2FrameKind::RegisterAck, _, _, _, _))
                | Ok((RelayV2FrameKind::CookieChallenge, _, _, _, _))
                | Err(_) => {
                    self.stats.dropped_malformed = self.stats.dropped_malformed.saturating_add(1);
                    return;
                }
            }
        } else {
            match RelayFrame::decode_slice(raw) {
                Ok((RelayFrameKind::Data, token, payload)) => {
                    (true, false, token, RELAY_DEST_BROADCAST, payload)
                }
                Ok((RelayFrameKind::Register, token, payload)) => {
                    (false, true, token, RELAY_DEST_BROADCAST, payload)
                }
                Err(_) => {
                    self.stats.dropped_malformed = self.stats.dropped_malformed.saturating_add(1);
                    return;
                }
            }
        };

        // Enforce MTU-safe forwarded payload cap before allocating buckets or relaying.
        if kind_is_data && payload.len() > MAX_RELAY_FORWARD_PAYLOAD {
            self.stats.dropped_malformed = self.stats.dropped_malformed.saturating_add(1);
            return;
        }

        let src_ip = canonical_ip(from.ip());
        // Enforce canonical per-IP and per-peer token-bucket rate limits before mutating room state.
        let max_tracked_buckets = self
            .config
            .max_rooms
            .saturating_mul(self.config.max_peers_per_room)
            .saturating_mul(2)
            .max(64);
        if !self.ip_buckets.contains_key(&src_ip) && self.ip_buckets.len() >= max_tracked_buckets {
            self.evict_idle_at(now);
            if self.ip_buckets.len() >= max_tracked_buckets {
                self.stats.dropped_capacity = self.stats.dropped_capacity.saturating_add(1);
                return;
            }
        }
        let ip_bucket = self
            .ip_buckets
            .entry(src_ip)
            .or_insert_with(|| TokenBucket::new(self.max_pps_per_ip, now));
        if !ip_bucket.try_consume(self.max_pps_per_ip, now) {
            self.stats.dropped_rate_limited = self.stats.dropped_rate_limited.saturating_add(1);
            return;
        }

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

        let already_in_room = self
            .rooms
            .get(&room_token)
            .is_some_and(|r| r.peers.contains_key(&from));

        // Optional stateless 32-bit cookie handshake on SVREL2 Register before allocating room
        // membership or forwarding Data (prevents spoofed-source registration & amplification).
        if self.require_register_cookie && is_v2 && !already_in_room {
            if kind_is_register {
                let expected_cookie = self.compute_register_cookie(&room_token, from);
                let cookie_valid = payload.len() == RELAY_COOKIE_LEN
                    && u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
                        == expected_cookie;
                if !cookie_valid {
                    let challenge = encode_v2_frame_parts(
                        RelayV2FrameKind::CookieChallenge,
                        &room_token,
                        0,
                        RELAY_DEST_BROADCAST,
                        &expected_cookie.to_be_bytes(),
                    );
                    let _ = self.socket.send_to(&challenge, from);
                    return;
                }
            } else {
                // Drop unverified Data frames without allocating membership or forwarding.
                self.stats.dropped_malformed = self.stats.dropped_malformed.saturating_add(1);
                return;
            }
        }

        // Enforce per-IP registration cap across all rooms so port cycling cannot exhaust capacity.
        if !already_in_room
            && self.max_peers_per_ip > 0
            && self.count_peers_for_ip(src_ip) >= self.max_peers_per_ip
        {
            self.stats.dropped_capacity = self.stats.dropped_capacity.saturating_add(1);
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

        let existing_id = self
            .rooms
            .get(&room_token)
            .and_then(|r| r.peers.get(&from))
            .map(|p| p.peer_id);
        let sender_peer_id = match existing_id {
            Some(id) => id,
            None => self.alloc_peer_id(&room_token),
        };

        let room = self.rooms.entry(room_token).or_default();
        let entry = room.peers.entry(from).or_insert(RelayPeerEntry {
            peer_id: sender_peer_id,
            last_seen: now,
            supports_v2: is_v2,
        });
        entry.last_seen = now;
        if is_v2 {
            entry.supports_v2 = true;
        }

        if kind_is_register && is_v2 {
            let ack = encode_v2_frame_parts(
                RelayV2FrameKind::RegisterAck,
                &room_token,
                0,
                sender_peer_id,
                &[],
            );
            let _ = self.socket.send_to(&ack, from);
            return;
        }

        if kind_is_data {
            // Prepare encoded frames lazily so we never re-allocate per recipient.
            let mut v2_frame: Option<Vec<u8>> = None;
            let mut v1_frame: Option<Vec<u8>> = None;
            let mut forwarded = 0u64;

            for (&peer_addr, peer_entry) in &room.peers {
                if peer_addr == from {
                    continue;
                }
                if dest_id != RELAY_DEST_BROADCAST && peer_entry.peer_id != dest_id {
                    continue;
                }
                let wire: &[u8] = if peer_entry.supports_v2 {
                    v2_frame.get_or_insert_with(|| {
                        // Always stamp the server-verified `sender_peer_id` so no peer can spoof
                        // another peer or the room host over the shared relay.
                        encode_v2_frame_parts(
                            RelayV2FrameKind::Data,
                            &room_token,
                            sender_peer_id,
                            dest_id,
                            payload,
                        )
                    })
                } else if !is_v2 {
                    raw
                } else {
                    v1_frame.get_or_insert_with(|| {
                        encode_frame_parts(RelayFrameKind::Data, &room_token, payload)
                    })
                };
                if self.socket.send_to(wire, peer_addr).is_ok() {
                    forwarded = forwarded.saturating_add(1);
                }
                if dest_id != RELAY_DEST_BROADCAST {
                    break;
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
