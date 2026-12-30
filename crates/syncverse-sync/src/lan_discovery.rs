//! Zero-config LAN watch-party room auto-discovery (`SVLAN1` UDP beacon & scanner).
//!
//! Hosted Syncverse rooms can periodically announce their presence on the local network using
//! compact `SVLAN1` UDP datagrams sent to multicast group `239.255.18.243:18244` (TTL = 1,
//! strictly link/LAN-scoped) and limited broadcast `255.255.255.255:18244`.
//!
//! ```text
//! +------------------+----------+-----------+------------+--------+
//! | magic (6 bytes)  | ver (1B) | port (2B) | peers (2B) | flags  |
//! | b"SVLAN1"        | 0x01     | u16 BE    | u16 BE     | (1B)   |
//! +------------------+----------+-----------+------------+--------+
//! | user_len (1B)    | host_username (<= 48 bytes UTF-8)          |
//! +------------------+--------------------------------------------+
//! | title_len (1B)   | media_title (<= 96 bytes UTF-8)            |
//! +------------------+--------------------------------------------+
//! ```
//!
//! Security invariant: `SVLAN1` beacons **never** contain room passcodes, session keys, or
//! authentication tokens—only a single [`LAN_FLAG_HAS_PASSCODE`] indicator bit.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use thiserror::Error;

/// Six-byte magic prefix identifying every `SVLAN1` LAN discovery datagram.
pub const LAN_DISCOVERY_MAGIC: &[u8; 6] = b"SVLAN1";

/// Default UDP port for `SVLAN1` LAN discovery beacons and scanners.
pub const LAN_DISCOVERY_PORT: u16 = 18244;

/// Administratively scoped IPv4 multicast address for LAN-only discovery (TTL = 1).
pub const LAN_MULTICAST_V4: Ipv4Addr = Ipv4Addr::new(239, 255, 18, 243);

/// Hard upper bound on an `SVLAN1` beacon datagram size in bytes.
pub const MAX_LAN_BEACON_BYTES: usize = 256;

/// Default expiration TTL for discovered LAN rooms without a refreshed beacon.
pub const DEFAULT_ROOM_TTL: Duration = Duration::from_secs(6);

/// Recommended minimum interval between periodic room announcements.
pub const DEFAULT_ANNOUNCE_INTERVAL: Duration = Duration::from_millis(1500);

/// Current `SVLAN1` wire protocol version.
pub const LAN_BEACON_PROTOCOL_VERSION: u8 = 1;

/// Maximum encoded byte length for [`LanBeaconPacket::host_username`].
pub const MAX_HOST_USERNAME_BYTES: usize = 48;

/// Maximum encoded byte length for [`LanBeaconPacket::media_title`].
pub const MAX_MEDIA_TITLE_BYTES: usize = 96;

/// Fixed header length before variable string fields: magic (6) + version (1) + port (2) +
/// peer_count (2) + flags (1).
const LAN_BEACON_HEADER_LEN: usize = 12;

/// Upper bound of datagrams drained per [`LanRoomScanner::poll`] call to prevent flood starvation.
const MAX_DATAGRAMS_PER_POLL: usize = 64;

/// Maximum total number of distinct LAN rooms tracked concurrently by [`LanRoomScanner`].
pub const MAX_DISCOVERED_ROOMS: usize = 128;

/// Maximum number of distinct LAN rooms tracked from any single source IP address.
pub const MAX_DISCOVERED_ROOMS_PER_IP: usize = 4;

/// Beacon flag bit 0: room playback controls are locked to the host.
pub const LAN_FLAG_ROOM_LOCKED: u8 = 1 << 0;

/// Beacon flag bit 1: joining the room requires a passcode (never transmitted in the beacon).
pub const LAN_FLAG_HAS_PASSCODE: u8 = 1 << 1;

/// Beacon flag bit 2: room has an optional UDP relay fallback configured.
pub const LAN_FLAG_HAS_RELAY: u8 = 1 << 2;

/// Strongly typed errors returned by `SVLAN1` beacon decoding and UDP socket operations.
#[derive(Error, Debug)]
pub enum LanDiscoveryError {
    /// Datagram exceeded [`MAX_LAN_BEACON_BYTES`].
    #[error("SVLAN1 beacon too large ({len} bytes, max {MAX_LAN_BEACON_BYTES})")]
    TooLarge {
        /// Actual byte length received.
        len: usize,
    },
    /// Datagram was shorter than required by the fixed header or a length-prefixed field.
    #[error("SVLAN1 beacon truncated (got {actual} bytes, need at least {expected})")]
    Truncated {
        /// Minimum expected byte count.
        expected: usize,
        /// Actual byte count available.
        actual: usize,
    },
    /// Datagram did not begin with [`LAN_DISCOVERY_MAGIC`].
    #[error("invalid SVLAN1 magic prefix")]
    InvalidMagic,
    /// Protocol version byte was not [`LAN_BEACON_PROTOCOL_VERSION`].
    #[error("unsupported SVLAN1 protocol version: {0}")]
    UnsupportedVersion(u8),
    /// A length-prefixed string field exceeded its protocol byte limit.
    #[error("SVLAN1 field {field} length {len} exceeds maximum {max} bytes")]
    FieldTooLong {
        /// Name of the offending field.
        field: &'static str,
        /// Length advertised on the wire.
        len: usize,
        /// Maximum allowed byte length.
        max: usize,
    },
    /// Unexpected bytes remained after decoding the last field.
    #[error("SVLAN1 beacon has {0} unexpected trailing bytes")]
    TrailingBytes(usize),
    /// A string field did not contain valid UTF-8.
    #[error("invalid UTF-8 in SVLAN1 field {field}")]
    InvalidUtf8 {
        /// Name of the offending field.
        field: &'static str,
        /// Underlying UTF-8 validation error.
        #[source]
        source: std::str::Utf8Error,
    },
    /// Underlying UDP socket I/O error.
    #[error("LAN discovery socket I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Decoded `SVLAN1` room announcement payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanBeaconPacket {
    /// Wire protocol version (currently [`LAN_BEACON_PROTOCOL_VERSION`] = `1`).
    pub protocol_version: u8,
    /// UDP sync port on which the room host accepts peer connections.
    pub host_port: u16,
    /// Current number of peers in the watch-party room (including host).
    pub peer_count: u16,
    /// Bitmask of room attributes (`LAN_FLAG_*`). Never carries secrets.
    pub flags: u8,
    /// Display name of the room host (truncated to [`MAX_HOST_USERNAME_BYTES`] UTF-8 bytes on encode).
    pub host_username: String,
    /// Active media title or filename (truncated to [`MAX_MEDIA_TITLE_BYTES`] UTF-8 bytes on encode).
    pub media_title: String,
}

impl LanBeaconPacket {
    /// Constructs a new `SVLAN1` v1 beacon packet from typed room metadata.
    pub fn new(
        host_port: u16,
        peer_count: u16,
        room_locked: bool,
        has_passcode: bool,
        has_relay: bool,
        host_username: impl Into<String>,
        media_title: impl Into<String>,
    ) -> Self {
        let mut flags = 0u8;
        if room_locked {
            flags |= LAN_FLAG_ROOM_LOCKED;
        }
        if has_passcode {
            flags |= LAN_FLAG_HAS_PASSCODE;
        }
        if has_relay {
            flags |= LAN_FLAG_HAS_RELAY;
        }
        Self {
            protocol_version: LAN_BEACON_PROTOCOL_VERSION,
            host_port,
            peer_count,
            flags,
            host_username: host_username.into(),
            media_title: media_title.into(),
        }
    }

    /// Returns `true` if bit 0 ([`LAN_FLAG_ROOM_LOCKED`]) is set.
    #[inline]
    pub fn is_room_locked(&self) -> bool {
        self.flags & LAN_FLAG_ROOM_LOCKED != 0
    }

    /// Returns `true` if bit 1 ([`LAN_FLAG_HAS_PASSCODE`]) is set.
    #[inline]
    pub fn has_passcode(&self) -> bool {
        self.flags & LAN_FLAG_HAS_PASSCODE != 0
    }

    /// Returns `true` if bit 2 ([`LAN_FLAG_HAS_RELAY`]) is set.
    #[inline]
    pub fn has_relay(&self) -> bool {
        self.flags & LAN_FLAG_HAS_RELAY != 0
    }

    /// Encodes this beacon into compact big-endian `SVLAN1` wire bytes.
    ///
    /// Both `host_username` and `media_title` are safely truncated on UTF-8 character boundaries
    /// so encoding is infallible and never exceeds [`MAX_LAN_BEACON_BYTES`].
    pub fn encode(&self) -> Vec<u8> {
        let username = truncate_utf8(&self.host_username, MAX_HOST_USERNAME_BYTES);
        let title = truncate_utf8(&self.media_title, MAX_MEDIA_TITLE_BYTES);

        let capacity = LAN_BEACON_HEADER_LEN + 2 + username.len() + title.len();
        let mut out = Vec::with_capacity(capacity);
        out.extend_from_slice(LAN_DISCOVERY_MAGIC);
        out.push(self.protocol_version);
        out.extend_from_slice(&self.host_port.to_be_bytes());
        out.extend_from_slice(&self.peer_count.to_be_bytes());
        out.push(self.flags);
        out.push(username.len() as u8);
        out.extend_from_slice(username.as_bytes());
        out.push(title.len() as u8);
        out.extend_from_slice(title.as_bytes());
        debug_assert!(out.len() <= MAX_LAN_BEACON_BYTES);
        out
    }

    /// Strictly decodes and validates an `SVLAN1` wire datagram.
    ///
    /// Rejects oversized packets, truncated buffers, bad magic, unsupported protocol versions,
    /// oversized string fields, invalid UTF-8, and trailing bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, LanDiscoveryError> {
        if bytes.len() > MAX_LAN_BEACON_BYTES {
            return Err(LanDiscoveryError::TooLarge { len: bytes.len() });
        }
        if bytes.len() < LAN_BEACON_HEADER_LEN {
            return Err(LanDiscoveryError::Truncated {
                expected: LAN_BEACON_HEADER_LEN,
                actual: bytes.len(),
            });
        }
        if &bytes[..6] != LAN_DISCOVERY_MAGIC {
            return Err(LanDiscoveryError::InvalidMagic);
        }

        let protocol_version = bytes[6];
        if protocol_version != LAN_BEACON_PROTOCOL_VERSION {
            return Err(LanDiscoveryError::UnsupportedVersion(protocol_version));
        }

        let host_port = u16::from_be_bytes([bytes[7], bytes[8]]);
        let peer_count = u16::from_be_bytes([bytes[9], bytes[10]]);
        let flags = bytes[11];

        let mut cursor = LAN_BEACON_HEADER_LEN;
        let host_username =
            read_bounded_utf8(bytes, &mut cursor, "host_username", MAX_HOST_USERNAME_BYTES)?;
        let media_title =
            read_bounded_utf8(bytes, &mut cursor, "media_title", MAX_MEDIA_TITLE_BYTES)?;

        if cursor != bytes.len() {
            return Err(LanDiscoveryError::TrailingBytes(bytes.len() - cursor));
        }

        Ok(Self {
            protocol_version,
            host_port,
            peer_count,
            flags,
            host_username,
            media_title,
        })
    }
}

/// Truncates `s` to at most `max_bytes` UTF-8 bytes without splitting a Unicode scalar value.
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Reads a 1-byte length-prefixed UTF-8 string capped at `max_bytes`.
fn read_bounded_utf8(
    bytes: &[u8],
    cursor: &mut usize,
    field: &'static str,
    max_bytes: usize,
) -> Result<String, LanDiscoveryError> {
    let len_offset = *cursor;
    if bytes.len() < len_offset + 1 {
        return Err(LanDiscoveryError::Truncated {
            expected: len_offset + 1,
            actual: bytes.len(),
        });
    }
    let field_len = bytes[len_offset] as usize;
    if field_len > max_bytes {
        return Err(LanDiscoveryError::FieldTooLong {
            field,
            len: field_len,
            max: max_bytes,
        });
    }
    let start = len_offset + 1;
    let end = start + field_len;
    if bytes.len() < end {
        return Err(LanDiscoveryError::Truncated {
            expected: end,
            actual: bytes.len(),
        });
    }
    let text = std::str::from_utf8(&bytes[start..end])
        .map_err(|source| LanDiscoveryError::InvalidUtf8 { field, source })?;
    *cursor = end;
    Ok(text.to_owned())
}

/// A live watch-party room discovered on the local network via [`LanRoomScanner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredLanRoom {
    /// Source IP address observed on the UDP beacon datagram.
    pub host_ip: IpAddr,
    /// UDP sync port advertised by the host.
    pub host_port: u16,
    /// Ready-to-dial socket address combining `host_ip` and `host_port`.
    pub connect_addr: SocketAddr,
    /// Display name of the host.
    pub host_username: String,
    /// Title of the currently loaded media item.
    pub media_title: String,
    /// Latest peer count reported by the host.
    pub peer_count: u16,
    /// Whether host-only playback lock is enabled.
    pub room_locked: bool,
    /// Whether the room requires a passcode to join.
    pub has_passcode: bool,
    /// Timestamp of the most recent valid beacon received for this room.
    pub last_seen: Instant,
}

/// Non-blocking UDP broadcaster that emits `SVLAN1` room announcements on the LAN.
pub struct LanRoomAnnouncer {
    socket: UdpSocket,
    port: u16,
    targets: Vec<SocketAddr>,
    last_announce: Option<Instant>,
}

impl LanRoomAnnouncer {
    /// Creates an announcer broadcasting to [`LAN_MULTICAST_V4`] and `255.255.255.255` on
    /// [`LAN_DISCOVERY_PORT`].
    pub fn new() -> Result<Self, LanDiscoveryError> {
        Self::with_port(LAN_DISCOVERY_PORT)
    }

    /// Creates an announcer broadcasting to [`LAN_MULTICAST_V4`] and `255.255.255.255` on `port`.
    pub fn with_port(port: u16) -> Result<Self, LanDiscoveryError> {
        let targets = vec![
            SocketAddr::new(IpAddr::V4(LAN_MULTICAST_V4), port),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port),
        ];
        let mut announcer = Self::with_targets(targets)?;
        announcer.port = port;
        Ok(announcer)
    }

    /// Creates an announcer targeting only the supplied socket addresses (useful for deterministic
    /// loopback tests).
    pub fn with_targets(targets: Vec<SocketAddr>) -> Result<Self, LanDiscoveryError> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_nonblocking(true)?;
        // Best-effort: restricted sandboxes/containers may reject broadcast or multicast sockopts.
        let _ = socket.set_broadcast(true);
        let _ = socket.set_multicast_ttl_v4(1);
        let port = targets.first().map_or(LAN_DISCOVERY_PORT, SocketAddr::port);
        Ok(Self {
            socket,
            port,
            targets,
            last_announce: None,
        })
    }

    /// Appends an additional destination socket address (e.g., a loopback test endpoint).
    pub fn add_target(&mut self, target: SocketAddr) {
        if !self.targets.contains(&target) {
            self.targets.push(target);
        }
    }

    /// Returns the primary discovery port configured for this announcer.
    #[inline]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Immediately transmits `beacon` to all configured discovery targets.
    ///
    /// Transient send failures (e.g., `ENETUNREACH` when offline or `WouldBlock`) are ignored so
    /// announcement never disrupts media playback.
    pub fn announce(&self, beacon: &LanBeaconPacket) {
        let payload = beacon.encode();
        for target in &self.targets {
            let _ = self.socket.send_to(&payload, target);
        }
    }

    /// Transmits `beacon` only if no announcement has been sent yet or at least `interval` has
    /// elapsed since the previous one. Returns `true` when a beacon was sent.
    pub fn announce_if_due(
        &mut self,
        beacon: &LanBeaconPacket,
        now: Instant,
        interval: Duration,
    ) -> bool {
        let due = self
            .last_announce
            .is_none_or(|prev| now.saturating_duration_since(prev) >= interval);
        if due {
            self.announce(beacon);
            self.last_announce = Some(now);
            true
        } else {
            false
        }
    }
}

/// Non-blocking UDP listener that collects and expires `SVLAN1` LAN room announcements.
pub struct LanRoomScanner {
    socket: UdpSocket,
    ttl: Duration,
    rooms: HashMap<(IpAddr, u16), DiscoveredLanRoom>,
}

impl LanRoomScanner {
    /// Binds a non-blocking scanner socket on `0.0.0.0:port` using [`DEFAULT_ROOM_TTL`].
    ///
    /// Joining [`LAN_MULTICAST_V4`] is attempted best-effort and never causes binding to fail in
    /// environments without multicast support.
    pub fn bind(port: u16) -> Result<Self, LanDiscoveryError> {
        Self::bind_with_ttl(port, DEFAULT_ROOM_TTL)
    }

    /// Binds a non-blocking scanner socket on `0.0.0.0:port` with a custom room expiration TTL.
    pub fn bind_with_ttl(port: u16, ttl: Duration) -> Result<Self, LanDiscoveryError> {
        Self::bind_addr(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port), ttl)
    }

    /// Binds a non-blocking scanner socket on an explicit address (e.g. `127.0.0.1:0` in tests).
    pub fn bind_addr(addr: SocketAddr, ttl: Duration) -> Result<Self, LanDiscoveryError> {
        let socket = UdpSocket::bind(addr)?;
        socket.set_nonblocking(true)?;
        if let IpAddr::V4(ip) = addr.ip() {
            if !ip.is_loopback() {
                let _ = socket.join_multicast_v4(&LAN_MULTICAST_V4, &Ipv4Addr::UNSPECIFIED);
            }
        }
        Ok(Self {
            socket,
            ttl,
            rooms: HashMap::new(),
        })
    }

    /// Returns the local socket address bound by this scanner.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Returns the room expiration TTL configured for this scanner.
    #[inline]
    pub fn ttl(&self) -> Duration {
        self.ttl
    }

    /// Drains up to 64 queued UDP datagrams, upserts valid `SVLAN1` rooms, and prunes rooms whose
    /// `last_seen` timestamp is strictly older than `self.ttl`.
    ///
    /// Returns the number of valid room beacons accepted during this call.
    pub fn poll(&mut self, now: Instant) -> usize {
        // +1 byte detects oversized datagrams instead of silently accepting a truncated prefix.
        let mut buf = [0u8; MAX_LAN_BEACON_BYTES + 1];
        let mut accepted = 0usize;

        for _ in 0..MAX_DATAGRAMS_PER_POLL {
            match self.socket.recv_from(&mut buf) {
                Ok((len, src)) => {
                    if len > MAX_LAN_BEACON_BYTES {
                        continue;
                    }
                    let Ok(packet) = LanBeaconPacket::decode(&buf[..len]) else {
                        continue;
                    };
                    if packet.host_port == 0 {
                        continue;
                    }
                    let host_ip = src.ip();
                    let host_port = packet.host_port;
                    let key = (host_ip, host_port);
                    if !self.rooms.contains_key(&key) {
                        self.rooms.retain(|_, room| {
                            now.saturating_duration_since(room.last_seen) <= self.ttl
                        });
                        let per_ip_count = self
                            .rooms
                            .keys()
                            .filter(|(ip, _)| *ip == host_ip)
                            .count();
                        if per_ip_count >= MAX_DISCOVERED_ROOMS_PER_IP
                            || self.rooms.len() >= MAX_DISCOVERED_ROOMS
                        {
                            continue;
                        }
                    }
                    let room_locked = packet.is_room_locked();
                    let has_passcode = packet.has_passcode();
                    let room = DiscoveredLanRoom {
                        host_ip,
                        host_port,
                        connect_addr: SocketAddr::new(host_ip, host_port),
                        host_username: packet.host_username,
                        media_title: packet.media_title,
                        peer_count: packet.peer_count,
                        room_locked,
                        has_passcode,
                        last_seen: now,
                    };
                    self.rooms.insert(key, room);
                    accepted += 1;
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }

        self.rooms
            .retain(|_, room| now.saturating_duration_since(room.last_seen) <= self.ttl);

        accepted
    }

    /// Returns all active discovered rooms sorted deterministically by `host_username` and then
    /// `connect_addr`.
    pub fn rooms(&self) -> Vec<DiscoveredLanRoom> {
        let mut list: Vec<DiscoveredLanRoom> = self.rooms.values().cloned().collect();
        list.sort_by(|a, b| {
            a.host_username
                .cmp(&b.host_username)
                .then_with(|| a.connect_addr.cmp(&b.connect_addr))
        });
        list
    }

    /// Returns the number of currently active discovered LAN rooms.
    #[inline]
    pub fn room_count(&self) -> usize {
        self.rooms.len()
    }
}
