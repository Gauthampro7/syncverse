//! Binary wire protocol serialization, deserialization, and CRC32 framing.
//!
//! Provides the core network packet definitions for the SyncPlay Network Transport (SPNT).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use syncverse_common::Crc32;

use crate::crypto::RoomCryptoSession;
use crate::error::{CryptoErrorKind, SyncError};

/// 4-byte magic signature for SyncPlay Network Transport.
pub const WIRE_MAGIC: [u8; 4] = *b"SPNT";

/// Length of the fixed packet header in bytes:
/// 4 (magic) + 1 (packet_type) + 1 (flags) + 2 (payload_len) + 4 (crc32) = 12 bytes.
pub const HEADER_LEN: usize = 12;

/// Default flag value (no special options).
pub const FLAG_NONE: u8 = 0x00;

/// Flag indicating a barrier commit notification.
pub const FLAG_BARRIER_COMMIT: u8 = 0x01;

/// Flag indicating that payload is encrypted with ChaCha20-Poly1305.
pub const FLAG_ENCRYPTED: u8 = 0x02;

/// Bit 0 of [`RoomStatePayload::paused`]: playback is paused.
pub const ROOM_STATE_FLAG_PAUSED: u8 = 0x01;

/// Bit 1 of [`RoomStatePayload::paused`]: DJ / host-only playback control lock is active.
pub const ROOM_STATE_FLAG_HOST_LOCKED: u8 = 0x02;

/// Bit 2 of [`RoomStatePayload::paused`]: a two-phase barrier unpause prepare is in progress.
pub const ROOM_STATE_FLAG_BARRIER_PREPARING: u8 = 0x04;

/// Binary wire packet types for network synchronization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PacketType {
    /// 0x01: NTP Probe Request (`probe_id: u32`, `t1_client_send_ns: u64`)
    NtpProbeRequest = 0x01,
    /// 0x02: NTP Probe Response (`probe_id: u32`, `t1_client_send_ns: u64`, `t2_server_recv_ns: u64`, `t3_server_send_ns: u64`)
    NtpProbeResponse = 0x02,
    /// 0x03: Room State Broadcast (`sequence: u64`, `ref_media_pts_ms: u64`, `target_speed_q16: u32`, `ref_server_wall_ms: u64`, `paused: u8`)
    RoomStateBroadcast = 0x03,
    /// 0x04: Barrier Prepare / Schedule (`session_id: u32`, `target_unpause_server_ms: u64`, `preroll_budget_ms: u32`)
    BarrierPrepare = 0x04,
    /// 0x05: Barrier Ready / Commit Ack (`session_id: u32`, `client_id: u32`, `preroll_completed_ms: u32`)
    BarrierReady = 0x05,
    /// 0x06: Seek / Command Event (`event_id: u32`, `target_pts_ms: u64`)
    SeekCommand = 0x06,
    /// 0x08: In-band Chat Message (`sequence: u32`, `wall_timestamp_ms: u64`, `media_timestamp_ms: u64`, `payload: Vec<u8>`)
    ChatMessage = 0x08,
    /// 0x09: Peer Status Broadcast (`client_id: u32`, `has_media: bool`, `is_ready: bool`, `duration_ms: u64`, `file_size_bytes: u64`, `username: String`, `filename: String`, `media_hash: [u8; 32]`)
    PeerStatus = 0x09,
    /// 0x0A: Floating Emoji Reaction (`client_id: u32`, `media_pts_ms: u64`, `emoji: String`, `username: String`)
    Reaction = 0x0A,
    /// 0x0B: Authoritative Room Poll State (`poll_id: u32`, `question`, `options`, `votes`, `is_closed`)
    PollState = 0x0B,
    /// 0x0C: Voluntary Host Handoff notification (`target_client_id`, `target_addr`, timeline snapshot, `host_epoch`)
    HostHandoff = 0x0C,
    /// 0x0D: Bidirectional Peer Playback Control / Sync Snapshot Request (17 bytes big-endian)
    PeerControl = 0x0D,
    /// 0x0E: Compact 8-byte Control Acknowledgement (`acked_type: u8`, `reserved: [u8; 3]`, `sequence: u32`)
    ControlAck = 0x0E,
    /// 0x0F: Synchronized Shared Playlist Queue (`version`, `active_index`, bounded item list)
    PlaylistState = 0x0F,
    /// 0x10: Join handshake request (`version`, `nonce`, `requested_client_id`, `username`)
    Hello = 0x10,
    /// 0x11: Join handshake reply (`version`, `nonce`, `status`, `client_id`, `host_epoch`)
    HelloAck = 0x11,
    /// 0x12: Explicit session termination (`reason`, `client_id`)
    Bye = 0x12,
    /// 0x13: Liveness heartbeat / echo (`seq`, `is_reply`)
    Heartbeat = 0x13,
    /// 0x14: Host moderation / room-lock notice (`action`, `target_client_id`, `reason`)
    ModerationNotice = 0x14,
}

/// Wire protocol version spoken by this build (carried inside `Hello` / `HelloAck`).
///
/// Version `0` is the implicit v0.4 protocol that has no handshake at all; version `1`
/// introduces `Hello`/`HelloAck`/`Bye`/`Heartbeat`.
pub const PROTOCOL_VERSION: u8 = 1;

impl TryFrom<u8> for PacketType {
    type Error = SyncError;

    fn try_from(val: u8) -> Result<Self, Self::Error> {
        match val {
            0x01 => Ok(Self::NtpProbeRequest),
            0x02 => Ok(Self::NtpProbeResponse),
            0x03 => Ok(Self::RoomStateBroadcast),
            0x04 => Ok(Self::BarrierPrepare),
            0x05 => Ok(Self::BarrierReady),
            0x06 => Ok(Self::SeekCommand),
            0x08 => Ok(Self::ChatMessage),
            0x09 => Ok(Self::PeerStatus),
            0x0A => Ok(Self::Reaction),
            0x0B => Ok(Self::PollState),
            0x0C => Ok(Self::HostHandoff),
            0x0D => Ok(Self::PeerControl),
            0x0E => Ok(Self::ControlAck),
            0x0F => Ok(Self::PlaylistState),
            0x10 => Ok(Self::Hello),
            0x11 => Ok(Self::HelloAck),
            0x12 => Ok(Self::Bye),
            0x13 => Ok(Self::Heartbeat),
            0x14 => Ok(Self::ModerationNotice),
            other => Err(SyncError::UnknownPacketType(other)),
        }
    }
}

/// Control action issued by a watch-party peer (`0x0D` `PeerControl`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PeerControlAction {
    /// Pause playback across the watch-party room.
    Pause = 1,
    /// Resume or start playback across the watch-party room.
    Play = 2,
    /// Seek playback to `media_pts_ms`.
    Seek = 3,
    /// Update playback speed to `rate_q16`.
    SetSpeed = 4,
    /// Client join handshake requesting immediate `RoomStateBroadcast` and `PeerStatus`es.
    RequestSyncSnapshot = 5,
}

impl TryFrom<u8> for PeerControlAction {
    type Error = SyncError;

    fn try_from(val: u8) -> Result<Self, Self::Error> {
        match val {
            1 => Ok(Self::Pause),
            2 => Ok(Self::Play),
            3 => Ok(Self::Seek),
            4 => Ok(Self::SetSpeed),
            5 => Ok(Self::RequestSyncSnapshot),
            other => Err(SyncError::MalformedPayload(format!(
                "Unknown PeerControlAction: {}",
                other
            ))),
        }
    }
}

/// Outcome carried by a `HelloAck`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HelloStatus {
    /// The join was accepted; `client_id` is valid.
    Accepted = 0,
    /// The datagram failed encryption/authentication validation (wrong room password).
    AuthFailed = 1,
    /// The host refuses further peers.
    HostFull = 2,
    /// The host does not speak a compatible protocol version.
    VersionUnsupported = 3,
    /// The peer's username or IP address is banned by the host.
    Banned = 4,
    /// The host has locked the room against new joiners.
    RoomLocked = 5,
}

impl TryFrom<u8> for HelloStatus {
    type Error = SyncError;

    fn try_from(val: u8) -> Result<Self, Self::Error> {
        match val {
            0 => Ok(Self::Accepted),
            1 => Ok(Self::AuthFailed),
            2 => Ok(Self::HostFull),
            3 => Ok(Self::VersionUnsupported),
            4 => Ok(Self::Banned),
            5 => Ok(Self::RoomLocked),
            value => Err(SyncError::UnknownEnumValue {
                field: "HelloStatus",
                value,
            }),
        }
    }
}

/// Reason carried by a `Bye`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ByeReason {
    /// The sender left voluntarily.
    Leave = 0,
    /// The host closed the room.
    HostClosed = 1,
    /// The host does not know this peer (restart or prune); the peer should rejoin.
    NotJoined = 2,
    /// The host dropped the peer after prolonged silence.
    Timeout = 3,
    /// The host kicked the peer out of the room.
    Kicked = 4,
    /// The host banned the peer from the room.
    Banned = 5,
}

impl TryFrom<u8> for ByeReason {
    type Error = SyncError;

    fn try_from(val: u8) -> Result<Self, Self::Error> {
        match val {
            0 => Ok(Self::Leave),
            1 => Ok(Self::HostClosed),
            2 => Ok(Self::NotJoined),
            3 => Ok(Self::Timeout),
            4 => Ok(Self::Kicked),
            5 => Ok(Self::Banned),
            value => Err(SyncError::UnknownEnumValue {
                field: "ByeReason",
                value,
            }),
        }
    }
}

/// Maximum UTF-8 byte length permitted for a [`ModerationNoticePayload::reason`] on the wire.
pub const MAX_MODERATION_REASON_BYTES: usize = 256;

/// Action carried by a `0x14` [`ModerationNoticePayload`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ModerationAction {
    /// A peer was kicked out of the room (may rejoin).
    Kicked = 1,
    /// A peer was banned from the room (username and IP blocked).
    Banned = 2,
    /// The host locked the room against new joiners.
    RoomLocked = 3,
    /// The host unlocked the room for new joiners.
    RoomUnlocked = 4,
}

impl TryFrom<u8> for ModerationAction {
    type Error = SyncError;

    fn try_from(val: u8) -> Result<Self, Self::Error> {
        match val {
            1 => Ok(Self::Kicked),
            2 => Ok(Self::Banned),
            3 => Ok(Self::RoomLocked),
            4 => Ok(Self::RoomUnlocked),
            value => Err(SyncError::UnknownEnumValue {
                field: "ModerationAction",
                value,
            }),
        }
    }
}

/// Payload for `0x14` ModerationNotice: `[action:1][target_client_id:4][reason_len:2][reason]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModerationNoticePayload {
    /// Moderation action performed by the host.
    pub action: ModerationAction,
    /// Client id targeted by the moderation action (`0` for room-wide lock/unlock notices).
    pub target_client_id: u32,
    /// Optional human-readable reason (bounded to [`MAX_MODERATION_REASON_BYTES`] UTF-8 bytes).
    pub reason: String,
}

/// Payload for `0x10` Hello: `[version:1][nonce:4][requested_client_id:4][username_len:2][username]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloPayload {
    /// Protocol version the sender speaks ([`PROTOCOL_VERSION`]).
    pub version: u8,
    /// Random join attempt identifier echoed in the `HelloAck`.
    pub nonce: u32,
    /// Previously assigned client id to resume (`0` = none).
    pub requested_client_id: u32,
    /// Display name of the joining peer.
    pub username: String,
}

/// Payload for `0x11` HelloAck: `[version:1][nonce:4][status:1][client_id:4][host_epoch:4]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HelloAckPayload {
    /// Protocol version the host speaks.
    pub version: u8,
    /// Echo of the `Hello` nonce.
    pub nonce: u32,
    /// Join outcome.
    pub status: HelloStatus,
    /// Client id assigned by the host (valid when `status == Accepted`).
    pub client_id: u32,
    /// Random identifier of this host run; changes whenever the host restarts.
    pub host_epoch: u32,
}

/// Payload for `0x12` Bye: `[reason:1][client_id:4]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByePayload {
    /// Why the session ended.
    pub reason: ByeReason,
    /// Client id the message concerns (`0` if unknown).
    pub client_id: u32,
}

/// Payload for `0x13` Heartbeat: `[seq:4][is_reply:1]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatPayload {
    /// Sender-chosen sequence number, echoed in replies.
    pub seq: u32,
    /// `true` when this heartbeat answers a received one (never answered again).
    pub is_reply: bool,
}

/// Compact 8-byte acknowledgement for critical control packets (`0x0E`).
///
/// Wire layout: `[acked_type:1][reserved:3][sequence:4]` (8 bytes exact).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlAckPayload {
    /// Wire `PacketType` byte being acknowledged (e.g. `0x08` `ChatMessage`, `0x0B` `PollState`,
    /// `0x0F` `PlaylistState`, `0x14` `ModerationNotice`).
    pub acked_type: u8,
    /// Sequence number or deterministic packet ID matching the acknowledged control message.
    pub sequence: u32,
}

/// Computes the deterministic `(acked_type, sequence)` identity for critical control packets
/// covered by [`PacketType::ControlAck`] (`0x0E`).
///
/// Returns `None` for high-frequency/stateless packets (`NtpProbe*`, `RoomStateBroadcast`,
/// `Heartbeat`, etc.) so they incur zero acknowledgement overhead.
pub fn control_ack_id(payload: &PacketPayload) -> Option<(u8, u32)> {
    match payload {
        PacketPayload::ChatMessage(c) => Some((PacketType::ChatMessage as u8, c.sequence)),
        PacketPayload::PollState(p) => Some((PacketType::PollState as u8, p.poll_id)),
        PacketPayload::PlaylistState(pl) => {
            Some((PacketType::PlaylistState as u8, pl.version as u32))
        }
        PacketPayload::ModerationNotice(m) => {
            let mut key = Vec::with_capacity(5 + m.reason.len());
            key.push(m.action as u8);
            key.extend_from_slice(&m.target_client_id.to_le_bytes());
            key.extend_from_slice(m.reason.as_bytes());
            Some((PacketType::ModerationNotice as u8, Crc32::digest(&key)))
        }
        _ => None,
    }
}

/// Payload for `0x0D` Bidirectional Peer Playback Control (17 bytes, big-endian).
///
/// Wire layout: `[peer_id:4][action:1][media_pts_ms:8][rate_q16:4]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerControlPayload {
    /// Identifier of the peer issuing the control command.
    pub peer_id: u32,
    /// Control action requested.
    pub action: PeerControlAction,
    /// Target media presentation timestamp in milliseconds.
    pub media_pts_ms: u64,
    /// Target playback rate in Q16 fixed-point format (`1.0 = 65536`).
    pub rate_q16: u32,
}

impl PeerControlPayload {
    /// Converts the Q16 fixed-point playback rate into an `f64` multiplier.
    pub fn rate_f64(&self) -> f64 {
        (self.rate_q16 as f64) / 65536.0
    }
}

/// Payload for `0x01` NTP Probe Request (12 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NtpProbeRequestPayload {
    /// Monotonic probe sequence ID.
    pub probe_id: u32,
    /// Client transmit timestamp in nanoseconds ($T_1$).
    pub t1_client_send_ns: u64,
}

/// Payload for `0x02` NTP Probe Response (28 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NtpProbeResponsePayload {
    /// Monotonic probe sequence ID matching the request.
    pub probe_id: u32,
    /// Client transmit timestamp in nanoseconds ($T_1$).
    pub t1_client_send_ns: u64,
    /// Server receive timestamp in nanoseconds ($T_2$).
    pub t2_server_recv_ns: u64,
    /// Server reply transmit timestamp in nanoseconds ($T_3$).
    pub t3_server_send_ns: u64,
}

/// Payload for `0x03` Room State Broadcast (29 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoomStatePayload {
    /// Monotonic update sequence number for out-of-order rejection.
    pub sequence: u64,
    /// Reference media presentation timestamp in milliseconds.
    pub ref_media_pts_ms: u64,
    /// Commanded playback speed in Q16 fixed-point format ($1.0 = 65536$).
    pub target_speed_q16: u32,
    /// Reference server wall-clock timestamp in milliseconds.
    pub ref_server_wall_ms: u64,
    /// Bit-packed room flags: bit 0 (`0x01`) = paused, bit 1 (`0x02`) = DJ / host-only lock.
    pub paused: u8,
}

impl RoomStatePayload {
    /// Packs `paused` (bit 0) and `host_locked` (bit 1) into the wire `paused` flags byte.
    #[inline]
    pub const fn pack_flags(paused: bool, host_locked: bool) -> u8 {
        Self::pack_flags_ext(paused, host_locked, false)
    }

    /// Packs `paused` (bit 0), `host_locked` (bit 1), and `barrier_preparing` (bit 2) into the
    /// existing 1-byte `paused` field (0 extra wire bytes).
    #[inline]
    pub const fn pack_flags_ext(paused: bool, host_locked: bool, barrier_preparing: bool) -> u8 {
        (if paused { ROOM_STATE_FLAG_PAUSED } else { 0 })
            | (if host_locked {
                ROOM_STATE_FLAG_HOST_LOCKED
            } else {
                0
            })
            | (if barrier_preparing {
                ROOM_STATE_FLAG_BARRIER_PREPARING
            } else {
                0
            })
    }

    /// Returns `true` if playback is paused (bit 0 of [`Self::paused`]).
    #[inline]
    pub const fn is_paused(&self) -> bool {
        (self.paused & ROOM_STATE_FLAG_PAUSED) != 0
    }

    /// Returns `true` if DJ / host-only playback control lock is active (bit 1 of [`Self::paused`]).
    #[inline]
    pub const fn host_locked(&self) -> bool {
        (self.paused & ROOM_STATE_FLAG_HOST_LOCKED) != 0
    }

    /// Returns `true` if a barrier unpause prepare is currently active on the host (bit 2 of [`Self::paused`]).
    #[inline]
    pub const fn barrier_preparing(&self) -> bool {
        (self.paused & ROOM_STATE_FLAG_BARRIER_PREPARING) != 0
    }
}

/// Payload for `0x04` Barrier Prepare / Schedule (16 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarrierPreparePayload {
    /// Unique unpause session ID.
    pub session_id: u32,
    /// Authoritative future server timestamp when presentation resumes.
    pub target_unpause_server_ms: u64,
    /// Allowed pre-roll decode budget in milliseconds (typically 200ms).
    pub preroll_budget_ms: u32,
}

/// Payload for `0x05` Barrier Ready / Commit Ack (12 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarrierReadyPayload {
    /// Unique unpause session ID matching the prepare broadcast.
    pub session_id: u32,
    /// Client identifier reporting readiness.
    pub client_id: u32,
    /// Actual duration taken to complete pre-roll decode in milliseconds.
    pub preroll_completed_ms: u32,
}

/// Payload for `0x06` Seek / Command Event (12 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeekCommandPayload {
    /// Monotonic event ID.
    pub event_id: u32,
    /// Commanded target media presentation timestamp in milliseconds.
    pub target_pts_ms: u64,
}

/// Payload for `0x08` Chat Message (minimum 20 bytes: 4 seq + 8 wall_ms + 8 media_ms + N payload bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessagePayload {
    /// Monotonic chat sequence number.
    pub sequence: u32,
    /// Physical wall-clock timestamp in milliseconds.
    pub wall_timestamp_ms: u64,
    /// Media presentation timestamp in milliseconds (or `u64::MAX` if unanchored).
    pub media_timestamp_ms: u64,
    /// Raw chat message payload bytes (e.g. framed ChatRecord or UTF-8 text).
    pub payload: Vec<u8>,
}

impl ChatMessagePayload {
    /// Constructs a new `ChatMessagePayload`.
    pub fn new(
        sequence: u32,
        wall_timestamp_ms: u64,
        media_timestamp_ms: u64,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            sequence,
            wall_timestamp_ms,
            media_timestamp_ms,
            payload,
        }
    }
}

/// Payload for `0x09` Peer Status (media metadata, readiness, and optional sync telemetry).
///
/// Encapsulates loaded media diagnostics (filename, duration, size, SHA-256 fingerprint),
/// persistent user watch readiness ("Ready to Watch" state), and backward-compatible trailing
/// telemetry (`is_buffering` and signed `drift_ms`) for auto-pause and drift badges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerStatusPayload {
    /// Identifier of the reporting client (0 for host).
    pub client_id: u32,
    /// Whether the peer currently has media loaded.
    pub has_media: bool,
    /// Persistent readiness state of the peer ("Ready to Watch" checkbox).
    pub is_ready: bool,
    /// Media container duration in milliseconds.
    pub duration_ms: u64,
    /// Media file size on disk in bytes.
    pub file_size_bytes: u64,
    /// Peer username.
    pub username: String,
    /// Loaded media file basename.
    pub filename: String,
    /// SHA-256 fingerprint hash of the media file (for desync and cut mismatch detection).
    pub media_hash: [u8; 32],
    /// Whether this peer is currently buffering / decoder-stalled (triggers auto-pause on host).
    pub is_buffering: bool,
    /// Peer's last reported sync phase drift in milliseconds (positive = behind target, negative = ahead).
    pub drift_ms: i32,
    /// Host-observed UDP socket address of this peer for live host migration (`None` when omitted).
    pub observed_addr: Option<SocketAddr>,
    /// Host-observed round-trip time of this peer in milliseconds (`0` when unknown/omitted).
    pub rtt_ms: u16,
    /// Classified NAT election tier (`0` = Open, `1` = EndpointIndependent, `2` = Unknown, `3` = Symmetric).
    pub nat_tier: u8,
}

impl PeerStatusPayload {
    /// Constructs a new `PeerStatusPayload` with a default zeroed media hash.
    pub fn new(
        client_id: u32,
        has_media: bool,
        is_ready: bool,
        duration_ms: u64,
        file_size_bytes: u64,
        username: impl Into<String>,
        filename: impl Into<String>,
    ) -> Self {
        Self::with_hash(
            client_id,
            has_media,
            is_ready,
            duration_ms,
            file_size_bytes,
            username,
            filename,
            [0u8; 32],
        )
    }

    /// Constructs a new `PeerStatusPayload` with an explicit SHA-256 media hash fingerprint.
    #[allow(clippy::too_many_arguments)]
    pub fn with_hash(
        client_id: u32,
        has_media: bool,
        is_ready: bool,
        duration_ms: u64,
        file_size_bytes: u64,
        username: impl Into<String>,
        filename: impl Into<String>,
        media_hash: [u8; 32],
    ) -> Self {
        Self {
            client_id,
            has_media,
            is_ready,
            duration_ms,
            file_size_bytes,
            username: username.into(),
            filename: filename.into(),
            media_hash,
            is_buffering: false,
            drift_ms: 0,
            observed_addr: None,
            rtt_ms: 0,
            nat_tier: 0,
        }
    }

    /// Builder-style helper to attach host-observed peer endpoint metadata for live host migration.
    pub fn with_migration_endpoint(
        mut self,
        observed_addr: Option<SocketAddr>,
        rtt_ms: u16,
        nat_tier: u8,
    ) -> Self {
        self.observed_addr = observed_addr;
        self.rtt_ms = rtt_ms;
        self.nat_tier = nat_tier;
        self
    }

    /// Builder-style helper to set the peer's buffering state.
    pub fn with_buffering(mut self, is_buffering: bool) -> Self {
        self.is_buffering = is_buffering;
        self
    }

    /// Builder-style helper to set the peer's reported sync drift in milliseconds.
    pub fn with_drift_ms(mut self, drift_ms: i32) -> Self {
        self.drift_ms = drift_ms;
        self
    }

    /// Builder-style helper to attach both buffering state and sync phase drift telemetry.
    pub fn with_sync_telemetry(mut self, is_buffering: bool, drift_ms: i32) -> Self {
        self.is_buffering = is_buffering;
        self.drift_ms = drift_ms;
        self
    }
}

/// Payload for `0x0A` Floating Emoji Reaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactionPayload {
    /// Reporting client identifier.
    pub client_id: u32,
    /// Media presentation timestamp in milliseconds.
    pub media_pts_ms: u64,
    /// UTF-8 emoji string (e.g. "❤️", "😂", "🔥", "👏", "🍿", "🎉").
    pub emoji: String,
    /// Peer username who sent the reaction.
    pub username: String,
}

impl ReactionPayload {
    /// Constructs a new `ReactionPayload`.
    pub fn new(
        client_id: u32,
        media_pts_ms: u64,
        emoji: impl Into<String>,
        username: impl Into<String>,
    ) -> Self {
        Self {
            client_id,
            media_pts_ms,
            emoji: emoji.into(),
            username: username.into(),
        }
    }
}

/// Payload for `0x0B` Authoritative Room Poll State.
///
/// Wire layout (little-endian):
/// `[poll_id:4][is_closed:1][question_len:2][question][option_count:2]([opt_len:2][opt][votes:4])*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollStatePayload {
    /// Unique identifier for this poll within the room session.
    pub poll_id: u32,
    /// Poll question text.
    pub question: String,
    /// Choice option labels in display order.
    pub options: Vec<String>,
    /// Authoritative vote counts corresponding to `options`.
    pub votes: Vec<u32>,
    /// Whether voting is closed (final tally locked).
    pub is_closed: bool,
}

impl PollStatePayload {
    /// Computes the exact serialized wire byte length of this poll payload.
    pub fn encoded_wire_len(&self) -> usize {
        let q_len = self.question.len().min(u16::MAX as usize);
        let opt_count = self.options.len().min(u16::MAX as usize);
        let mut total = 9usize.saturating_add(q_len);
        for opt in self.options.iter().take(opt_count) {
            total = total.saturating_add(2 + opt.len().min(u16::MAX as usize) + 4);
        }
        total
    }

    /// Returns a clone truncated cleanly on UTF-8 char boundaries so its serialized wire payload
    /// never exceeds `max_wire_bytes` (typically [`MAX_PLAYLIST_UDP_WIRE_BYTES`] = 1280 bytes).
    pub fn truncated_to_wire_budget(&self, max_wire_bytes: usize) -> Self {
        let header_budget = 9usize;
        let max_q = max_wire_bytes
            .saturating_sub(header_budget)
            .min(u16::MAX as usize);
        let question = truncate_utf8_bytes(&self.question, max_q).to_string();
        let mut used = header_budget.saturating_add(question.len());
        let mut options = Vec::new();
        let mut votes = Vec::new();
        for (idx, opt) in self.options.iter().take(u16::MAX as usize).enumerate() {
            let opt_str = truncate_utf8_bytes(opt, u16::MAX as usize);
            let item_bytes = 6usize.saturating_add(opt_str.len());
            if used.saturating_add(item_bytes) > max_wire_bytes {
                break;
            }
            used += item_bytes;
            options.push(opt_str.to_string());
            votes.push(self.votes.get(idx).copied().unwrap_or(0));
        }
        Self {
            poll_id: self.poll_id,
            question,
            options,
            votes,
            is_closed: self.is_closed,
        }
    }
}

/// Payload for `0x0C` Voluntary Host Handoff notification.
///
/// Wire layout (little-endian):
/// `[target_client_id:4][addr_family:1][ip:4|16][port:2][ref_media_pts_ms:8][target_speed_q16:4][is_paused:1][room_sequence:8][host_epoch:4]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostHandoffPayload {
    /// Client ID of the peer being promoted to host.
    pub target_client_id: u32,
    /// UDP socket address of the new host peer.
    pub target_addr: SocketAddr,
    /// Reference media presentation timestamp at handoff in milliseconds.
    pub ref_media_pts_ms: u64,
    /// Commanded playback speed in Q16 fixed-point format (`1.0 = 65536`).
    pub target_speed_q16: u32,
    /// Whether playback is currently paused at handoff.
    pub is_paused: bool,
    /// Last monotonic room state sequence number emitted by the outgoing host.
    pub room_sequence: u64,
    /// Outgoing host epoch identifier.
    pub host_epoch: u32,
}

/// Maximum number of entries permitted in a [`PlaylistStatePayload`].
pub const MAX_PLAYLIST_ITEMS: usize = 256;

/// Maximum UTF-8 byte length permitted for a [`SharedPlaylistItem::title`] on the wire.
pub const MAX_PLAYLIST_TITLE_BYTES: usize = 256;

/// MTU-safe maximum serialized payload length in bytes for `PlaylistState` / `PollState` UDP
/// datagrams so the complete frame (SPNT header + AEAD counter/tag + SVREL2 relay header) fits
/// inside a single non-fragmented UDP packet (`1280 + 12 + 24 + 31 = 1347 <= 1400`).
pub const MAX_PLAYLIST_UDP_WIRE_BYTES: usize = 1280;

/// Truncates `s` on a valid UTF-8 character boundary to at most `max_bytes` bytes.
#[inline]
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    let mut len = s.len().min(max_bytes);
    while len > 0 && !s.is_char_boundary(len) {
        len -= 1;
    }
    &s[..len]
}

/// Single media entry inside a synchronized shared playlist queue (`0x0F`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedPlaylistItem {
    /// Display title of the queued media item (UTF-8, truncated safely to `<= 256` bytes on wire).
    pub title: String,
    /// Media container duration in milliseconds.
    pub duration_ms: u64,
    /// SHA-256 fingerprint hash of the media item (`[0; 32]` if unknown).
    pub media_hash: [u8; 32],
}

/// Payload for `0x0F` Synchronized Shared Playlist Queue.
///
/// Wire layout (little-endian):
/// `[version:8][active_index:4][item_count:2]([title_len:2][title][duration_ms:8][media_hash:32])*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistStatePayload {
    /// Monotonic playlist revision number for out-of-order rejection.
    pub version: u64,
    /// Index of the currently active item in `items` (`u32::MAX` if no item is active).
    pub active_index: u32,
    /// Ordered list of queued media items (capped at [`MAX_PLAYLIST_ITEMS`]).
    pub items: Vec<SharedPlaylistItem>,
}

impl PlaylistStatePayload {
    /// Computes the exact serialized wire byte length of this payload (subject to
    /// [`MAX_PLAYLIST_ITEMS`] and [`MAX_PLAYLIST_TITLE_BYTES`]).
    pub fn encoded_wire_len(&self) -> usize {
        let mut total = 14usize;
        for item in self.items.iter().take(MAX_PLAYLIST_ITEMS) {
            let title_len = truncate_utf8_bytes(&item.title, MAX_PLAYLIST_TITLE_BYTES).len();
            total = total.saturating_add(2 + title_len + 8 + 32);
        }
        total
    }

    /// Returns a clone whose `items` list is truncated cleanly so its serialized wire payload
    /// never exceeds `max_wire_bytes` (typically [`MAX_PLAYLIST_UDP_WIRE_BYTES`]).
    pub fn truncated_to_wire_budget(&self, max_wire_bytes: usize) -> Self {
        let mut used = 14usize;
        let mut fitted = Vec::new();
        for item in self.items.iter().take(MAX_PLAYLIST_ITEMS) {
            let title_len = truncate_utf8_bytes(&item.title, MAX_PLAYLIST_TITLE_BYTES).len();
            let item_bytes = 2 + title_len + 8 + 32;
            if used.saturating_add(item_bytes) > max_wire_bytes {
                break;
            }
            used += item_bytes;
            fitted.push(item.clone());
        }
        let active_index = if self.active_index != u32::MAX
            && !fitted.is_empty()
            && (self.active_index as usize) >= fitted.len()
        {
            (fitted.len() - 1) as u32
        } else if fitted.is_empty() && self.active_index != u32::MAX {
            u32::MAX
        } else {
            self.active_index
        };
        Self {
            version: self.version,
            active_index,
            items: fitted,
        }
    }
}

/// Typed representation of wire packet payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PacketPayload {
    /// NTP Probe Request
    NtpProbeRequest(NtpProbeRequestPayload),
    /// NTP Probe Response
    NtpProbeResponse(NtpProbeResponsePayload),
    /// Room State Broadcast
    RoomStateBroadcast(RoomStatePayload),
    /// Barrier Prepare / Schedule
    BarrierPrepare(BarrierPreparePayload),
    /// Barrier Ready / Commit Ack
    BarrierReady(BarrierReadyPayload),
    /// Seek Command
    SeekCommand(SeekCommandPayload),
    /// In-band Chat Message
    ChatMessage(ChatMessagePayload),
    /// Peer Status Broadcast
    PeerStatus(PeerStatusPayload),
    /// Floating Emoji Reaction
    Reaction(ReactionPayload),
    /// Authoritative Room Poll State
    PollState(PollStatePayload),
    /// Voluntary Host Handoff notification
    HostHandoff(HostHandoffPayload),
    /// Bidirectional Peer Control
    PeerControl(PeerControlPayload),
    /// Compact 8-byte Control Acknowledgement
    ControlAck(ControlAckPayload),
    /// Synchronized Shared Playlist Queue
    PlaylistState(PlaylistStatePayload),
    /// Join handshake request
    Hello(HelloPayload),
    /// Join handshake reply
    HelloAck(HelloAckPayload),
    /// Explicit session termination
    Bye(ByePayload),
    /// Liveness heartbeat
    Heartbeat(HeartbeatPayload),
    /// Host moderation / room-lock notice
    ModerationNotice(ModerationNoticePayload),
}

impl PacketPayload {
    /// Serializes the typed payload into raw binary bytes.
    pub fn serialize(&self) -> Vec<u8> {
        match self {
            Self::NtpProbeRequest(p) => {
                let mut buf = Vec::with_capacity(12);
                buf.extend_from_slice(&p.probe_id.to_le_bytes());
                buf.extend_from_slice(&p.t1_client_send_ns.to_le_bytes());
                buf
            }
            Self::NtpProbeResponse(p) => {
                let mut buf = Vec::with_capacity(28);
                buf.extend_from_slice(&p.probe_id.to_le_bytes());
                buf.extend_from_slice(&p.t1_client_send_ns.to_le_bytes());
                buf.extend_from_slice(&p.t2_server_recv_ns.to_le_bytes());
                buf.extend_from_slice(&p.t3_server_send_ns.to_le_bytes());
                buf
            }
            Self::RoomStateBroadcast(p) => {
                let mut buf = Vec::with_capacity(29);
                buf.extend_from_slice(&p.sequence.to_le_bytes());
                buf.extend_from_slice(&p.ref_media_pts_ms.to_le_bytes());
                buf.extend_from_slice(&p.target_speed_q16.to_le_bytes());
                buf.extend_from_slice(&p.ref_server_wall_ms.to_le_bytes());
                buf.push(p.paused);
                buf
            }
            Self::BarrierPrepare(p) => {
                let mut buf = Vec::with_capacity(16);
                buf.extend_from_slice(&p.session_id.to_le_bytes());
                buf.extend_from_slice(&p.target_unpause_server_ms.to_le_bytes());
                buf.extend_from_slice(&p.preroll_budget_ms.to_le_bytes());
                buf
            }
            Self::BarrierReady(p) => {
                let mut buf = Vec::with_capacity(12);
                buf.extend_from_slice(&p.session_id.to_le_bytes());
                buf.extend_from_slice(&p.client_id.to_le_bytes());
                buf.extend_from_slice(&p.preroll_completed_ms.to_le_bytes());
                buf
            }
            Self::SeekCommand(p) => {
                let mut buf = Vec::with_capacity(12);
                buf.extend_from_slice(&p.event_id.to_le_bytes());
                buf.extend_from_slice(&p.target_pts_ms.to_le_bytes());
                buf
            }
            Self::ChatMessage(p) => {
                let mut buf = Vec::with_capacity(20 + p.payload.len());
                buf.extend_from_slice(&p.sequence.to_le_bytes());
                buf.extend_from_slice(&p.wall_timestamp_ms.to_le_bytes());
                buf.extend_from_slice(&p.media_timestamp_ms.to_le_bytes());
                buf.extend_from_slice(&p.payload);
                buf
            }
            Self::PeerStatus(p) => {
                let username_bytes = p.username.as_bytes();
                let filename_bytes = p.filename.as_bytes();
                let username_len = username_bytes.len().min(u16::MAX as usize) as u16;
                let filename_len = filename_bytes.len().min(u16::MAX as usize) as u16;
                let include_endpoint =
                    p.observed_addr.is_some() || p.rtt_ms != 0 || p.nat_tier != 0;
                let include_telemetry = p.is_buffering || p.drift_ms != 0 || include_endpoint;
                let endpoint_extra = if include_endpoint {
                    match p.observed_addr {
                        Some(SocketAddr::V4(_)) => 10,
                        Some(SocketAddr::V6(_)) => 22,
                        None => 4,
                    }
                } else {
                    0
                };
                let extra = if include_telemetry { 5 } else { 0 } + endpoint_extra;

                let mut buf = Vec::with_capacity(
                    26 + username_len as usize + filename_len as usize + 32 + extra,
                );
                buf.extend_from_slice(&p.client_id.to_le_bytes());
                buf.extend_from_slice(&p.duration_ms.to_le_bytes());
                buf.extend_from_slice(&p.file_size_bytes.to_le_bytes());
                buf.push(if p.is_ready { 1 } else { 0 });
                buf.push(if p.has_media { 1 } else { 0 });
                buf.extend_from_slice(&username_len.to_le_bytes());
                buf.extend_from_slice(&username_bytes[..username_len as usize]);
                buf.extend_from_slice(&filename_len.to_le_bytes());
                buf.extend_from_slice(&filename_bytes[..filename_len as usize]);
                buf.extend_from_slice(&p.media_hash);
                if include_telemetry {
                    buf.push(u8::from(p.is_buffering));
                    buf.extend_from_slice(&p.drift_ms.to_le_bytes());
                }
                if include_endpoint {
                    match p.observed_addr {
                        None => {
                            buf.push(0);
                        }
                        Some(SocketAddr::V4(v4)) => {
                            buf.push(4);
                            buf.extend_from_slice(&v4.ip().octets());
                            buf.extend_from_slice(&v4.port().to_le_bytes());
                        }
                        Some(SocketAddr::V6(v6)) => {
                            buf.push(6);
                            buf.extend_from_slice(&v6.ip().octets());
                            buf.extend_from_slice(&v6.port().to_le_bytes());
                        }
                    }
                    buf.extend_from_slice(&p.rtt_ms.to_le_bytes());
                    buf.push(p.nat_tier);
                }
                buf
            }
            Self::Reaction(p) => {
                let emoji_bytes = p.emoji.as_bytes();
                let username_bytes = p.username.as_bytes();
                let emoji_len = emoji_bytes.len().min(u16::MAX as usize) as u16;
                let username_len = username_bytes.len().min(u16::MAX as usize) as u16;

                let mut buf = Vec::with_capacity(16 + emoji_bytes.len() + username_bytes.len());
                buf.extend_from_slice(&p.client_id.to_le_bytes());
                buf.extend_from_slice(&p.media_pts_ms.to_le_bytes());
                buf.extend_from_slice(&emoji_len.to_le_bytes());
                buf.extend_from_slice(&emoji_bytes[..emoji_len as usize]);
                buf.extend_from_slice(&username_len.to_le_bytes());
                buf.extend_from_slice(&username_bytes[..username_len as usize]);
                buf
            }
            Self::PollState(p) => {
                let q_bytes = p.question.as_bytes();
                let q_len = q_bytes.len().min(u16::MAX as usize) as u16;
                let opt_count = p.options.len().min(u16::MAX as usize) as u16;
                let mut buf = Vec::with_capacity(9 + q_len as usize + opt_count as usize * 16);
                buf.extend_from_slice(&p.poll_id.to_le_bytes());
                buf.push(u8::from(p.is_closed));
                buf.extend_from_slice(&q_len.to_le_bytes());
                buf.extend_from_slice(&q_bytes[..q_len as usize]);
                buf.extend_from_slice(&opt_count.to_le_bytes());
                for idx in 0..opt_count as usize {
                    let opt_bytes = p.options[idx].as_bytes();
                    let opt_len = opt_bytes.len().min(u16::MAX as usize) as u16;
                    let vote_count = p.votes.get(idx).copied().unwrap_or(0);
                    buf.extend_from_slice(&opt_len.to_le_bytes());
                    buf.extend_from_slice(&opt_bytes[..opt_len as usize]);
                    buf.extend_from_slice(&vote_count.to_le_bytes());
                }
                buf
            }
            Self::HostHandoff(p) => {
                let mut buf = Vec::with_capacity(48);
                buf.extend_from_slice(&p.target_client_id.to_le_bytes());
                match p.target_addr {
                    SocketAddr::V4(v4) => {
                        buf.push(4);
                        buf.extend_from_slice(&v4.ip().octets());
                        buf.extend_from_slice(&v4.port().to_le_bytes());
                    }
                    SocketAddr::V6(v6) => {
                        buf.push(6);
                        buf.extend_from_slice(&v6.ip().octets());
                        buf.extend_from_slice(&v6.port().to_le_bytes());
                    }
                }
                buf.extend_from_slice(&p.ref_media_pts_ms.to_le_bytes());
                buf.extend_from_slice(&p.target_speed_q16.to_le_bytes());
                buf.push(u8::from(p.is_paused));
                buf.extend_from_slice(&p.room_sequence.to_le_bytes());
                buf.extend_from_slice(&p.host_epoch.to_le_bytes());
                buf
            }
            Self::PeerControl(p) => {
                let mut buf = Vec::with_capacity(17);
                buf.extend_from_slice(&p.peer_id.to_be_bytes());
                buf.push(p.action as u8);
                buf.extend_from_slice(&p.media_pts_ms.to_be_bytes());
                buf.extend_from_slice(&p.rate_q16.to_be_bytes());
                buf
            }
            Self::ControlAck(p) => {
                let mut buf = Vec::with_capacity(8);
                buf.push(p.acked_type);
                buf.extend_from_slice(&[0u8; 3]);
                buf.extend_from_slice(&p.sequence.to_le_bytes());
                buf
            }
            Self::PlaylistState(p) => {
                let item_count = p.items.len().min(MAX_PLAYLIST_ITEMS);
                let mut buf = Vec::with_capacity(14 + item_count * 48);
                buf.extend_from_slice(&p.version.to_le_bytes());
                buf.extend_from_slice(&p.active_index.to_le_bytes());
                buf.extend_from_slice(&(item_count as u16).to_le_bytes());
                for item in p.items.iter().take(item_count) {
                    let title = truncate_utf8_bytes(&item.title, MAX_PLAYLIST_TITLE_BYTES);
                    let title_bytes = title.as_bytes();
                    buf.extend_from_slice(&(title_bytes.len() as u16).to_le_bytes());
                    buf.extend_from_slice(title_bytes);
                    buf.extend_from_slice(&item.duration_ms.to_le_bytes());
                    buf.extend_from_slice(&item.media_hash);
                }
                buf
            }
            Self::Hello(p) => {
                let mut name_len = p.username.len().min(256);
                while name_len > 0 && !p.username.is_char_boundary(name_len) {
                    name_len -= 1;
                }
                let name = &p.username.as_bytes()[..name_len];
                let mut buf = Vec::with_capacity(11 + name_len);
                buf.push(p.version);
                buf.extend_from_slice(&p.nonce.to_le_bytes());
                buf.extend_from_slice(&p.requested_client_id.to_le_bytes());
                buf.extend_from_slice(&(name_len as u16).to_le_bytes());
                buf.extend_from_slice(name);
                buf
            }
            Self::HelloAck(p) => {
                let mut buf = Vec::with_capacity(14);
                buf.push(p.version);
                buf.extend_from_slice(&p.nonce.to_le_bytes());
                buf.push(p.status as u8);
                buf.extend_from_slice(&p.client_id.to_le_bytes());
                buf.extend_from_slice(&p.host_epoch.to_le_bytes());
                buf
            }
            Self::Bye(p) => {
                let mut buf = Vec::with_capacity(5);
                buf.push(p.reason as u8);
                buf.extend_from_slice(&p.client_id.to_le_bytes());
                buf
            }
            Self::Heartbeat(p) => {
                let mut buf = Vec::with_capacity(5);
                buf.extend_from_slice(&p.seq.to_le_bytes());
                buf.push(u8::from(p.is_reply));
                buf
            }
            Self::ModerationNotice(p) => {
                let reason = truncate_utf8_bytes(&p.reason, MAX_MODERATION_REASON_BYTES);
                let reason_bytes = reason.as_bytes();
                let mut buf = Vec::with_capacity(7 + reason_bytes.len());
                buf.push(p.action as u8);
                buf.extend_from_slice(&p.target_client_id.to_le_bytes());
                buf.extend_from_slice(&(reason_bytes.len() as u16).to_le_bytes());
                buf.extend_from_slice(reason_bytes);
                buf
            }
        }
    }

    /// Returns the associated `PacketType` for this payload.
    pub fn packet_type(&self) -> PacketType {
        match self {
            Self::NtpProbeRequest(_) => PacketType::NtpProbeRequest,
            Self::NtpProbeResponse(_) => PacketType::NtpProbeResponse,
            Self::RoomStateBroadcast(_) => PacketType::RoomStateBroadcast,
            Self::BarrierPrepare(_) => PacketType::BarrierPrepare,
            Self::BarrierReady(_) => PacketType::BarrierReady,
            Self::SeekCommand(_) => PacketType::SeekCommand,
            Self::ChatMessage(_) => PacketType::ChatMessage,
            Self::PeerStatus(_) => PacketType::PeerStatus,
            Self::Reaction(_) => PacketType::Reaction,
            Self::PollState(_) => PacketType::PollState,
            Self::HostHandoff(_) => PacketType::HostHandoff,
            Self::PeerControl(_) => PacketType::PeerControl,
            Self::ControlAck(_) => PacketType::ControlAck,
            Self::PlaylistState(_) => PacketType::PlaylistState,
            Self::Hello(_) => PacketType::Hello,
            Self::HelloAck(_) => PacketType::HelloAck,
            Self::Bye(_) => PacketType::Bye,
            Self::Heartbeat(_) => PacketType::Heartbeat,
            Self::ModerationNotice(_) => PacketType::ModerationNotice,
        }
    }
}

/// Structured binary wire packet for SyncPlay Network Transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WirePacket {
    /// Packet type.
    pub packet_type: PacketType,
    /// Protocol flags.
    pub flags: u8,
    /// Typed payload.
    pub payload: PacketPayload,
}

impl WirePacket {
    /// Creates a new `WirePacket` with the specified packet type, flags, and payload.
    pub fn new(packet_type: PacketType, flags: u8, payload: PacketPayload) -> Self {
        Self {
            packet_type,
            flags,
            payload,
        }
    }

    /// Constructs an NTP Probe Request packet (`0x01`).
    pub fn ntp_request(probe_id: u32, t1_client_send_ns: u64) -> Self {
        Self {
            packet_type: PacketType::NtpProbeRequest,
            flags: FLAG_NONE,
            payload: PacketPayload::NtpProbeRequest(NtpProbeRequestPayload {
                probe_id,
                t1_client_send_ns,
            }),
        }
    }

    /// Constructs an NTP Probe Response packet (`0x02`).
    pub fn ntp_response(
        probe_id: u32,
        t1_client_send_ns: u64,
        t2_server_recv_ns: u64,
        t3_server_send_ns: u64,
    ) -> Self {
        Self {
            packet_type: PacketType::NtpProbeResponse,
            flags: FLAG_NONE,
            payload: PacketPayload::NtpProbeResponse(NtpProbeResponsePayload {
                probe_id,
                t1_client_send_ns,
                t2_server_recv_ns,
                t3_server_send_ns,
            }),
        }
    }

    /// Constructs a Room State Broadcast packet (`0x03`).
    pub fn room_state(
        sequence: u64,
        ref_media_pts_ms: u64,
        target_speed_q16: u32,
        ref_server_wall_ms: u64,
        paused: bool,
    ) -> Self {
        Self::room_state_with_lock(
            sequence,
            ref_media_pts_ms,
            target_speed_q16,
            ref_server_wall_ms,
            paused,
            false,
        )
    }

    /// Constructs a Room State Broadcast packet (`0x03`) packing both `paused` (bit 0)
    /// and `host_locked` (bit 1) into the existing 1-byte flags field (0 extra wire bytes).
    pub fn room_state_with_lock(
        sequence: u64,
        ref_media_pts_ms: u64,
        target_speed_q16: u32,
        ref_server_wall_ms: u64,
        paused: bool,
        host_locked: bool,
    ) -> Self {
        Self::room_state_with_flags(
            sequence,
            ref_media_pts_ms,
            target_speed_q16,
            ref_server_wall_ms,
            paused,
            host_locked,
            false,
        )
    }

    /// Constructs a Room State Broadcast packet (`0x03`) packing `paused` (bit 0),
    /// `host_locked` (bit 1), and `barrier_preparing` (bit 2) into the existing 1-byte flags
    /// field (0 extra wire bytes).
    pub fn room_state_with_flags(
        sequence: u64,
        ref_media_pts_ms: u64,
        target_speed_q16: u32,
        ref_server_wall_ms: u64,
        paused: bool,
        host_locked: bool,
        barrier_preparing: bool,
    ) -> Self {
        Self {
            packet_type: PacketType::RoomStateBroadcast,
            flags: FLAG_NONE,
            payload: PacketPayload::RoomStateBroadcast(RoomStatePayload {
                sequence,
                ref_media_pts_ms,
                target_speed_q16,
                ref_server_wall_ms,
                paused: RoomStatePayload::pack_flags_ext(paused, host_locked, barrier_preparing),
            }),
        }
    }

    /// Constructs a compact 8-byte `ControlAck` (`0x0E`) packet.
    pub fn control_ack(acked_type: u8, sequence: u32) -> Self {
        Self::plain(PacketPayload::ControlAck(ControlAckPayload {
            acked_type,
            sequence,
        }))
    }

    /// Constructs an authoritative Room Poll State packet (`0x0B`).
    pub fn poll_state(payload: PollStatePayload) -> Self {
        Self::plain(PacketPayload::PollState(payload))
    }

    /// Constructs a voluntary Host Handoff packet (`0x0C`).
    pub fn host_handoff(payload: HostHandoffPayload) -> Self {
        Self::plain(PacketPayload::HostHandoff(payload))
    }

    /// Constructs a Synchronized Shared Playlist State packet (`0x0F`).
    pub fn playlist_state(payload: PlaylistStatePayload) -> Self {
        Self::plain(PacketPayload::PlaylistState(payload))
    }

    /// Constructs a Barrier Prepare / Schedule packet (`0x04`).
    pub fn barrier_prepare(
        session_id: u32,
        target_unpause_server_ms: u64,
        preroll_budget_ms: u32,
        is_commit: bool,
    ) -> Self {
        Self {
            packet_type: PacketType::BarrierPrepare,
            flags: if is_commit {
                FLAG_BARRIER_COMMIT
            } else {
                FLAG_NONE
            },
            payload: PacketPayload::BarrierPrepare(BarrierPreparePayload {
                session_id,
                target_unpause_server_ms,
                preroll_budget_ms,
            }),
        }
    }

    /// Constructs a Barrier Ready / Commit Ack packet (`0x05`).
    pub fn barrier_ready(session_id: u32, client_id: u32, preroll_completed_ms: u32) -> Self {
        Self {
            packet_type: PacketType::BarrierReady,
            flags: FLAG_NONE,
            payload: PacketPayload::BarrierReady(BarrierReadyPayload {
                session_id,
                client_id,
                preroll_completed_ms,
            }),
        }
    }

    /// Constructs a Seek / Command Event packet (`0x06`).
    pub fn seek_command(event_id: u32, target_pts_ms: u64) -> Self {
        Self {
            packet_type: PacketType::SeekCommand,
            flags: FLAG_NONE,
            payload: PacketPayload::SeekCommand(SeekCommandPayload {
                event_id,
                target_pts_ms,
            }),
        }
    }

    /// Constructs a Chat Message packet (`0x08`).
    pub fn chat_message(
        sequence: u32,
        wall_timestamp_ms: u64,
        media_timestamp_ms: u64,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            packet_type: PacketType::ChatMessage,
            flags: FLAG_NONE,
            payload: PacketPayload::ChatMessage(ChatMessagePayload {
                sequence,
                wall_timestamp_ms,
                media_timestamp_ms,
                payload,
            }),
        }
    }

    /// Constructs a Peer Status packet (`0x09`).
    pub fn peer_status(
        client_id: u32,
        has_media: bool,
        is_ready: bool,
        duration_ms: u64,
        file_size_bytes: u64,
        username: impl Into<String>,
        filename: impl Into<String>,
    ) -> Self {
        Self::peer_status_with_hash(
            client_id,
            has_media,
            is_ready,
            duration_ms,
            file_size_bytes,
            username,
            filename,
            [0u8; 32],
        )
    }

    /// Constructs a Peer Status packet (`0x09`) with an explicit SHA-256 media hash.
    #[allow(clippy::too_many_arguments)]
    pub fn peer_status_with_hash(
        client_id: u32,
        has_media: bool,
        is_ready: bool,
        duration_ms: u64,
        file_size_bytes: u64,
        username: impl Into<String>,
        filename: impl Into<String>,
        media_hash: [u8; 32],
    ) -> Self {
        Self {
            packet_type: PacketType::PeerStatus,
            flags: FLAG_NONE,
            payload: PacketPayload::PeerStatus(PeerStatusPayload::with_hash(
                client_id,
                has_media,
                is_ready,
                duration_ms,
                file_size_bytes,
                username,
                filename,
                media_hash,
            )),
        }
    }

    /// Constructs a Peer Status packet (`0x09`) directly from a [`PeerStatusPayload`],
    /// preserving optional buffering and drift telemetry fields.
    pub fn from_peer_status(status: PeerStatusPayload) -> Self {
        Self {
            packet_type: PacketType::PeerStatus,
            flags: FLAG_NONE,
            payload: PacketPayload::PeerStatus(status),
        }
    }

    /// Constructs a Floating Emoji Reaction packet (`0x0A`).
    pub fn reaction(
        client_id: u32,
        media_pts_ms: u64,
        emoji: impl Into<String>,
        username: impl Into<String>,
    ) -> Self {
        Self {
            packet_type: PacketType::Reaction,
            flags: FLAG_NONE,
            payload: PacketPayload::Reaction(ReactionPayload::new(
                client_id,
                media_pts_ms,
                emoji,
                username,
            )),
        }
    }

    /// Constructs a Bidirectional Peer Control packet (`0x0D`).
    pub fn peer_control(
        _seq: u32,
        peer_id: u32,
        action: PeerControlAction,
        media_pts_ms: u64,
        rate: f64,
    ) -> Self {
        let rate_q16 = (rate.clamp(0.1, 8.0) * 65536.0).round() as u32;
        Self {
            packet_type: PacketType::PeerControl,
            flags: FLAG_NONE,
            payload: PacketPayload::PeerControl(PeerControlPayload {
                peer_id,
                action,
                media_pts_ms,
                rate_q16,
            }),
        }
    }

    /// Wraps a typed payload in a packet with no flags set.
    fn plain(payload: PacketPayload) -> Self {
        Self {
            packet_type: payload.packet_type(),
            flags: FLAG_NONE,
            payload,
        }
    }

    /// Constructs a join handshake request (`0x10`).
    pub fn hello(
        nonce: u32,
        requested_client_id: u32,
        username: impl Into<String>,
    ) -> Self {
        Self::plain(PacketPayload::Hello(HelloPayload {
            version: PROTOCOL_VERSION,
            nonce,
            requested_client_id,
            username: username.into(),
        }))
    }

    /// Constructs a join handshake reply (`0x11`).
    pub fn hello_ack(nonce: u32, status: HelloStatus, client_id: u32, host_epoch: u32) -> Self {
        Self::plain(PacketPayload::HelloAck(HelloAckPayload {
            version: PROTOCOL_VERSION,
            nonce,
            status,
            client_id,
            host_epoch,
        }))
    }

    /// Constructs a session termination notice (`0x12`).
    pub fn bye(reason: ByeReason, client_id: u32) -> Self {
        Self::plain(PacketPayload::Bye(ByePayload { reason, client_id }))
    }

    /// Constructs a liveness heartbeat (`0x13`).
    pub fn heartbeat(seq: u32, is_reply: bool) -> Self {
        Self::plain(PacketPayload::Heartbeat(HeartbeatPayload { seq, is_reply }))
    }

    /// Constructs a host moderation / room-lock notice (`0x14`).
    pub fn moderation_notice(
        action: ModerationAction,
        target_client_id: u32,
        reason: impl Into<String>,
    ) -> Self {
        Self::plain(PacketPayload::ModerationNotice(ModerationNoticePayload {
            action,
            target_client_id,
            reason: reason.into(),
        }))
    }

    /// Returns `true` for a `HelloAck` whose status is a refusal.
    ///
    /// Such packets are the only plaintext datagrams an encrypted client accepts, since a
    /// host that cannot authenticate a `Hello` has no shared key to answer with.
    pub fn is_hello_rejection(&self) -> bool {
        matches!(&self.payload, PacketPayload::HelloAck(a) if a.status != HelloStatus::Accepted)
            && (self.flags & FLAG_ENCRYPTED) == 0
    }

    /// Serializes this packet into caller-provided `out`, clearing it first and avoiding
    /// heap allocations when `out` has sufficient capacity.
    pub fn try_to_bytes_into(&self, out: &mut Vec<u8>) -> Result<(), SyncError> {
        let payload_bytes = self.payload.serialize();
        let payload_len = u16::try_from(payload_bytes.len()).map_err(|_| {
            SyncError::MalformedPayload(format!(
                "wire packet payload length {} exceeds u16::MAX",
                payload_bytes.len()
            ))
        })?;
        let crc = Crc32::digest(&payload_bytes);

        out.clear();
        out.reserve(HEADER_LEN + payload_bytes.len());
        out.extend_from_slice(&WIRE_MAGIC);
        out.push(self.packet_type as u8);
        out.push(self.flags);
        out.extend_from_slice(&payload_len.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&payload_bytes);
        Ok(())
    }

    /// Serializes this packet into a binary byte vector with header framing and CRC32.
    ///
    /// Returns `Err(SyncError::MalformedPayload)` if the serialized payload exceeds `u16::MAX` bytes.
    pub fn try_to_bytes(&self) -> Result<Vec<u8>, SyncError> {
        let mut buf = Vec::new();
        self.try_to_bytes_into(&mut buf)?;
        Ok(buf)
    }

    /// Serializes this packet into a binary byte vector with header framing and CRC32.
    ///
    /// # Panics
    /// Panics if the serialized payload exceeds `u16::MAX` (65535) bytes; use [`Self::try_to_bytes`]
    /// for fallible serialization.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.try_to_bytes()
            .expect("wire packet payload exceeds u16::MAX (65535 bytes)")
    }

    /// Serializes and encrypts this packet directly into caller-provided `out`, reusing `scratch`
    /// for the ChaCha20-Poly1305 AEAD seal so repeated sends avoid heap allocations.
    pub fn to_bytes_encrypted_into(
        &self,
        crypto: &RoomCryptoSession,
        out: &mut Vec<u8>,
        scratch: &mut Vec<u8>,
    ) -> Result<(), SyncError> {
        let payload_bytes = self.payload.serialize();
        let flags = self.flags | FLAG_ENCRYPTED;

        // Associated Data (AAD): fixed header metadata [magic (4B), packet_type (1B), flags (1B)]
        let mut aad = [0u8; 6];
        aad[0..4].copy_from_slice(&WIRE_MAGIC);
        aad[4] = self.packet_type as u8;
        aad[5] = flags;

        let counter = crypto.encrypt_into(&payload_bytes, &aad, scratch)?;

        let body_len_usize = 8usize.saturating_add(scratch.len());
        let body_len = u16::try_from(body_len_usize).map_err(|_| {
            SyncError::MalformedPayload(format!(
                "encrypted wire packet body length {body_len_usize} exceeds u16::MAX"
            ))
        })?;

        out.clear();
        out.reserve(HEADER_LEN + body_len_usize);
        out.extend_from_slice(&WIRE_MAGIC);
        out.push(self.packet_type as u8);
        out.push(flags);
        out.extend_from_slice(&body_len.to_le_bytes());
        out.extend_from_slice(&[0u8; 4]); // CRC placeholder
        out.extend_from_slice(&counter.to_le_bytes());
        out.extend_from_slice(scratch);

        let crc = Crc32::digest(&out[HEADER_LEN..]);
        out[8..12].copy_from_slice(&crc.to_le_bytes());
        Ok(())
    }

    /// Serializes this packet into an encrypted binary byte vector using the provided room crypto session.
    pub fn to_bytes_encrypted(&self, crypto: &RoomCryptoSession) -> Result<Vec<u8>, SyncError> {
        let mut out = Vec::new();
        let mut scratch = Vec::new();
        self.to_bytes_encrypted_into(crypto, &mut out, &mut scratch)?;
        Ok(out)
    }

    /// Alias for [`WirePacket::to_bytes_encrypted`].
    #[inline]
    pub fn to_encrypted_bytes(&self, crypto: &RoomCryptoSession) -> Result<Vec<u8>, SyncError> {
        self.to_bytes_encrypted(crypto)
    }

    /// Deserializes a binary byte buffer into a validated `WirePacket`.
    pub fn from_bytes(buf: &[u8]) -> Result<Self, SyncError> {
        Self::from_bytes_with_crypto(buf, None)
    }

    /// Alias for [`WirePacket::from_bytes_with_crypto`].
    #[inline]
    pub fn from_encrypted_bytes(
        buf: &[u8],
        crypto: Option<&RoomCryptoSession>,
    ) -> Result<Self, SyncError> {
        Self::from_bytes_with_crypto(buf, crypto)
    }

    /// Deserializes a binary byte buffer into a validated `WirePacket`, decrypting with caller
    /// scratch memory so repeated opens perform zero heap allocations.
    pub fn from_encrypted_bytes_with_scratch(
        buf: &[u8],
        crypto: Option<&RoomCryptoSession>,
        scratch: &mut Vec<u8>,
    ) -> Result<Self, SyncError> {
        if buf.len() < HEADER_LEN {
            return Err(SyncError::PacketTooShort(buf.len()));
        }

        let magic = [buf[0], buf[1], buf[2], buf[3]];
        if magic != WIRE_MAGIC {
            return Err(SyncError::InvalidMagic(magic));
        }

        let packet_type_raw = buf[4];
        let flags = buf[5];
        let packet_type = PacketType::try_from(packet_type_raw)?;

        let payload_len = u16::from_le_bytes([buf[6], buf[7]]) as usize;
        let expected_crc = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);

        if buf.len() < HEADER_LEN + payload_len {
            return Err(SyncError::PayloadTruncated {
                expected: payload_len,
                actual: buf.len() - HEADER_LEN,
            });
        }

        let payload_slice = &buf[HEADER_LEN..HEADER_LEN + payload_len];
        let computed_crc = Crc32::digest(payload_slice);
        if computed_crc != expected_crc {
            return Err(SyncError::CrcMismatch {
                expected: expected_crc,
                actual: computed_crc,
            });
        }

        if (flags & FLAG_ENCRYPTED) != 0 {
            let crypto_sess = crypto.ok_or(SyncError::Crypto(CryptoErrorKind::MissingRoomKey))?;

            if payload_slice.len() < 8 + crate::crypto::AEAD_TAG_LEN {
                return Err(SyncError::MalformedPayload(
                    "Encrypted payload too short for nonce and authentication tag".to_string(),
                ));
            }

            let counter = u64::from_le_bytes(payload_slice[0..8].try_into().unwrap());
            let ciphertext = &payload_slice[8..];

            let mut aad = [0u8; 6];
            aad[0..4].copy_from_slice(&WIRE_MAGIC);
            aad[4] = packet_type_raw;
            aad[5] = flags;

            let plain_len = crypto_sess.decrypt_into(counter, ciphertext, &aad, scratch)?;
            let payload = PacketPayload::deserialize(packet_type, &scratch[..plain_len])?;
            Ok(WirePacket {
                packet_type,
                flags: flags & !FLAG_ENCRYPTED,
                payload,
            })
        } else {
            if crypto.is_some() {
                return Err(SyncError::Crypto(CryptoErrorKind::PlaintextRejected));
            }
            let payload = PacketPayload::deserialize(packet_type, payload_slice)?;
            Ok(WirePacket {
                packet_type,
                flags,
                payload,
            })
        }
    }

    /// Deserializes a binary byte buffer into a validated `WirePacket`, decrypting if encrypted.
    pub fn from_bytes_with_crypto(
        buf: &[u8],
        crypto: Option<&RoomCryptoSession>,
    ) -> Result<Self, SyncError> {
        let mut scratch = Vec::new();
        Self::from_encrypted_bytes_with_scratch(buf, crypto, &mut scratch)
    }
}

impl PacketPayload {
    /// Deserializes a typed `PacketPayload` from a validated slice based on the packet type.
    pub fn deserialize(packet_type: PacketType, payload_slice: &[u8]) -> Result<Self, SyncError> {
        let payload = match packet_type {
            PacketType::NtpProbeRequest => {
                if payload_slice.len() != 12 {
                    return Err(SyncError::MalformedPayload(format!(
                        "NtpProbeRequest expected 12 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let probe_id = u32::from_le_bytes(payload_slice[0..4].try_into().unwrap());
                let t1_client_send_ns =
                    u64::from_le_bytes(payload_slice[4..12].try_into().unwrap());
                PacketPayload::NtpProbeRequest(NtpProbeRequestPayload {
                    probe_id,
                    t1_client_send_ns,
                })
            }
            PacketType::NtpProbeResponse => {
                if payload_slice.len() != 28 {
                    return Err(SyncError::MalformedPayload(format!(
                        "NtpProbeResponse expected 28 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let probe_id = u32::from_le_bytes(payload_slice[0..4].try_into().unwrap());
                let t1_client_send_ns =
                    u64::from_le_bytes(payload_slice[4..12].try_into().unwrap());
                let t2_server_recv_ns =
                    u64::from_le_bytes(payload_slice[12..20].try_into().unwrap());
                let t3_server_send_ns =
                    u64::from_le_bytes(payload_slice[20..28].try_into().unwrap());
                PacketPayload::NtpProbeResponse(NtpProbeResponsePayload {
                    probe_id,
                    t1_client_send_ns,
                    t2_server_recv_ns,
                    t3_server_send_ns,
                })
            }
            PacketType::RoomStateBroadcast => {
                if payload_slice.len() != 29 {
                    return Err(SyncError::MalformedPayload(format!(
                        "RoomStateBroadcast expected 29 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let sequence = u64::from_le_bytes(payload_slice[0..8].try_into().unwrap());
                let ref_media_pts_ms =
                    u64::from_le_bytes(payload_slice[8..16].try_into().unwrap());
                let target_speed_q16 =
                    u32::from_le_bytes(payload_slice[16..20].try_into().unwrap());
                let ref_server_wall_ms =
                    u64::from_le_bytes(payload_slice[20..28].try_into().unwrap());
                let paused = payload_slice[28];
                PacketPayload::RoomStateBroadcast(RoomStatePayload {
                    sequence,
                    ref_media_pts_ms,
                    target_speed_q16,
                    ref_server_wall_ms,
                    paused,
                })
            }
            PacketType::BarrierPrepare => {
                if payload_slice.len() != 16 {
                    return Err(SyncError::MalformedPayload(format!(
                        "BarrierPrepare expected 16 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let session_id = u32::from_le_bytes(payload_slice[0..4].try_into().unwrap());
                let target_unpause_server_ms =
                    u64::from_le_bytes(payload_slice[4..12].try_into().unwrap());
                let preroll_budget_ms =
                    u32::from_le_bytes(payload_slice[12..16].try_into().unwrap());
                PacketPayload::BarrierPrepare(BarrierPreparePayload {
                    session_id,
                    target_unpause_server_ms,
                    preroll_budget_ms,
                })
            }
            PacketType::BarrierReady => {
                if payload_slice.len() != 12 {
                    return Err(SyncError::MalformedPayload(format!(
                        "BarrierReady expected 12 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let session_id = u32::from_le_bytes(payload_slice[0..4].try_into().unwrap());
                let client_id = u32::from_le_bytes(payload_slice[4..8].try_into().unwrap());
                let preroll_completed_ms =
                    u32::from_le_bytes(payload_slice[8..12].try_into().unwrap());
                PacketPayload::BarrierReady(BarrierReadyPayload {
                    session_id,
                    client_id,
                    preroll_completed_ms,
                })
            }
            PacketType::SeekCommand => {
                if payload_slice.len() != 12 {
                    return Err(SyncError::MalformedPayload(format!(
                        "SeekCommand expected 12 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let event_id = u32::from_le_bytes(payload_slice[0..4].try_into().unwrap());
                let target_pts_ms =
                    u64::from_le_bytes(payload_slice[4..12].try_into().unwrap());
                PacketPayload::SeekCommand(SeekCommandPayload {
                    event_id,
                    target_pts_ms,
                })
            }
            PacketType::ChatMessage => {
                if payload_slice.len() < 20 {
                    return Err(SyncError::MalformedPayload(format!(
                        "ChatMessage expected at least 20 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let sequence = u32::from_le_bytes(payload_slice[0..4].try_into().unwrap());
                let wall_timestamp_ms =
                    u64::from_le_bytes(payload_slice[4..12].try_into().unwrap());
                let media_timestamp_ms =
                    u64::from_le_bytes(payload_slice[12..20].try_into().unwrap());
                let payload = payload_slice[20..].to_vec();
                PacketPayload::ChatMessage(ChatMessagePayload {
                    sequence,
                    wall_timestamp_ms,
                    media_timestamp_ms,
                    payload,
                })
            }
            PacketType::PeerStatus => {
                if payload_slice.len() < 26 {
                    return Err(SyncError::MalformedPayload(format!(
                        "PeerStatus expected at least 26 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let client_id = u32::from_le_bytes(payload_slice[0..4].try_into().unwrap());
                let duration_ms = u64::from_le_bytes(payload_slice[4..12].try_into().unwrap());
                let file_size_bytes =
                    u64::from_le_bytes(payload_slice[12..20].try_into().unwrap());
                let is_ready = payload_slice[20] != 0;
                let has_media = payload_slice[21] != 0;
                let username_len =
                    u16::from_le_bytes(payload_slice[22..24].try_into().unwrap()) as usize;
                if 24 + username_len + 2 > payload_slice.len() {
                    return Err(SyncError::MalformedPayload(format!(
                        "PeerStatus username length {} exceeds buffer boundary",
                        username_len
                    )));
                }
                let username_bytes = &payload_slice[24..24 + username_len];
                let username = std::str::from_utf8(username_bytes)
                    .map_err(|e| {
                        SyncError::MalformedPayload(format!(
                            "PeerStatus invalid UTF-8 username: {}",
                            e
                        ))
                    })?
                    .to_string();

                let fn_len_offset = 24 + username_len;
                let filename_len = u16::from_le_bytes(
                    payload_slice[fn_len_offset..fn_len_offset + 2]
                        .try_into()
                        .unwrap(),
                ) as usize;
                let fn_bytes_offset = fn_len_offset + 2;
                let expected_without_hash = fn_bytes_offset + filename_len;
                let expected_with_hash = expected_without_hash + 32;
                let expected_with_telemetry = expected_with_hash + 5;

                let mut media_hash = [0u8; 32];
                let mut is_buffering = false;
                let mut drift_ms = 0i32;
                let mut observed_addr = None;
                let mut rtt_ms = 0u16;
                let mut nat_tier = 0u8;

                if payload_slice.len() >= expected_with_telemetry {
                    media_hash.copy_from_slice(
                        &payload_slice[expected_without_hash..expected_with_hash],
                    );
                    is_buffering = payload_slice[expected_with_hash] != 0;
                    drift_ms = i32::from_le_bytes(
                        payload_slice[expected_with_hash + 1..expected_with_telemetry]
                            .try_into()
                            .unwrap(),
                    );
                    let tail = &payload_slice[expected_with_telemetry..];
                    if !tail.is_empty() {
                        match tail[0] {
                            0 if tail.len() == 4 => {
                                rtt_ms = u16::from_le_bytes([tail[1], tail[2]]);
                                nat_tier = tail[3];
                            }
                            4 if tail.len() == 10 => {
                                let ip = Ipv4Addr::new(tail[1], tail[2], tail[3], tail[4]);
                                let port = u16::from_le_bytes([tail[5], tail[6]]);
                                observed_addr = Some(SocketAddr::new(IpAddr::V4(ip), port));
                                rtt_ms = u16::from_le_bytes([tail[7], tail[8]]);
                                nat_tier = tail[9];
                            }
                            6 if tail.len() == 22 => {
                                let octets: [u8; 16] = tail[1..17].try_into().unwrap();
                                let ip = Ipv6Addr::from(octets);
                                let port = u16::from_le_bytes([tail[17], tail[18]]);
                                observed_addr = Some(SocketAddr::new(IpAddr::V6(ip), port));
                                rtt_ms = u16::from_le_bytes([tail[19], tail[20]]);
                                nat_tier = tail[21];
                            }
                            _ => {
                                return Err(SyncError::MalformedPayload(format!(
                                    "PeerStatus declared payload length mismatch: malformed trailing endpoint block ({} bytes, tag={})",
                                    tail.len(),
                                    tail[0]
                                )));
                            }
                        }
                    }
                } else if payload_slice.len() == expected_with_hash {
                    media_hash.copy_from_slice(
                        &payload_slice[expected_without_hash..expected_with_hash],
                    );
                } else if payload_slice.len() != expected_without_hash {
                    return Err(SyncError::MalformedPayload(format!(
                        "PeerStatus declared payload length mismatch: expected total {}, {}, or >= {} bytes, got {}",
                        expected_without_hash,
                        expected_with_hash,
                        expected_with_telemetry,
                        payload_slice.len()
                    )));
                }
                let filename_bytes =
                    &payload_slice[fn_bytes_offset..expected_without_hash];
                let filename = std::str::from_utf8(filename_bytes)
                    .map_err(|e| {
                        SyncError::MalformedPayload(format!(
                            "PeerStatus invalid UTF-8 filename: {}",
                            e
                        ))
                    })?
                    .to_string();

                PacketPayload::PeerStatus(PeerStatusPayload {
                    client_id,
                    has_media,
                    is_ready,
                    duration_ms,
                    file_size_bytes,
                    username,
                    filename,
                    media_hash,
                    is_buffering,
                    drift_ms,
                    observed_addr,
                    rtt_ms,
                    nat_tier,
                })
            }
            PacketType::Reaction => {
                if payload_slice.len() < 16 {
                    return Err(SyncError::MalformedPayload(format!(
                        "Reaction expected at least 16 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let client_id = u32::from_le_bytes(payload_slice[0..4].try_into().unwrap());
                let media_pts_ms = u64::from_le_bytes(payload_slice[4..12].try_into().unwrap());
                let emoji_len =
                    u16::from_le_bytes(payload_slice[12..14].try_into().unwrap()) as usize;
                if 14 + emoji_len + 2 > payload_slice.len() {
                    return Err(SyncError::MalformedPayload(format!(
                        "Reaction emoji length {} exceeds buffer boundary",
                        emoji_len
                    )));
                }
                let emoji_bytes = &payload_slice[14..14 + emoji_len];
                let emoji = std::str::from_utf8(emoji_bytes)
                    .map_err(|e| {
                        SyncError::MalformedPayload(format!("Reaction invalid UTF-8 emoji: {}", e))
                    })?
                    .to_string();

                let un_len_offset = 14 + emoji_len;
                let username_len = u16::from_le_bytes(
                    payload_slice[un_len_offset..un_len_offset + 2]
                        .try_into()
                        .unwrap(),
                ) as usize;
                let un_bytes_offset = un_len_offset + 2;
                if un_bytes_offset + username_len != payload_slice.len() {
                    return Err(SyncError::MalformedPayload(format!(
                        "Reaction declared payload length mismatch: expected total {} bytes, got {}",
                        un_bytes_offset + username_len,
                        payload_slice.len()
                    )));
                }
                let username_bytes = &payload_slice[un_bytes_offset..un_bytes_offset + username_len];
                let username = std::str::from_utf8(username_bytes)
                    .map_err(|e| {
                        SyncError::MalformedPayload(format!("Reaction invalid UTF-8 username: {}", e))
                    })?
                    .to_string();

                PacketPayload::Reaction(ReactionPayload {
                    client_id,
                    media_pts_ms,
                    emoji,
                    username,
                })
            }
            PacketType::PollState => {
                if payload_slice.len() < 9 {
                    return Err(SyncError::MalformedPayload(format!(
                        "PollState expected at least 9 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let poll_id = u32::from_le_bytes(payload_slice[0..4].try_into().unwrap());
                let is_closed = payload_slice[4] != 0;
                let q_len = u16::from_le_bytes(payload_slice[5..7].try_into().unwrap()) as usize;
                let mut offset = 7;
                if offset + q_len + 2 > payload_slice.len() {
                    return Err(SyncError::MalformedPayload(format!(
                        "PollState question length {} exceeds buffer boundary",
                        q_len
                    )));
                }
                let question = std::str::from_utf8(&payload_slice[offset..offset + q_len])
                    .map_err(|e| SyncError::InvalidUtf8 {
                        field: "PollState.question",
                        valid_up_to: e.valid_up_to(),
                    })?
                    .to_string();
                offset += q_len;

                let opt_count = u16::from_le_bytes(
                    payload_slice[offset..offset + 2].try_into().unwrap(),
                ) as usize;
                offset += 2;

                let mut options = Vec::with_capacity(opt_count.min(256));
                let mut votes = Vec::with_capacity(opt_count.min(256));
                for _ in 0..opt_count {
                    if offset + 2 > payload_slice.len() {
                        return Err(SyncError::MalformedPayload(
                            "PollState truncated before option length".into(),
                        ));
                    }
                    let opt_len = u16::from_le_bytes(
                        payload_slice[offset..offset + 2].try_into().unwrap(),
                    ) as usize;
                    offset += 2;
                    if offset + opt_len + 4 > payload_slice.len() {
                        return Err(SyncError::MalformedPayload(format!(
                            "PollState option length {} exceeds buffer boundary",
                            opt_len
                        )));
                    }
                    let opt = std::str::from_utf8(&payload_slice[offset..offset + opt_len])
                        .map_err(|e| SyncError::InvalidUtf8 {
                            field: "PollState.option",
                            valid_up_to: e.valid_up_to(),
                        })?
                        .to_string();
                    offset += opt_len;
                    let vote_count = u32::from_le_bytes(
                        payload_slice[offset..offset + 4].try_into().unwrap(),
                    );
                    offset += 4;
                    options.push(opt);
                    votes.push(vote_count);
                }
                if offset != payload_slice.len() {
                    return Err(SyncError::MalformedPayload(format!(
                        "PollState trailing bytes: parsed {} of {}",
                        offset,
                        payload_slice.len()
                    )));
                }
                PacketPayload::PollState(PollStatePayload {
                    poll_id,
                    question,
                    options,
                    votes,
                    is_closed,
                })
            }
            PacketType::HostHandoff => {
                if payload_slice.len() < 36 {
                    return Err(SyncError::MalformedPayload(format!(
                        "HostHandoff expected at least 36 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let target_client_id = u32::from_le_bytes(payload_slice[0..4].try_into().unwrap());
                let (target_addr, offset) = match payload_slice[4] {
                    4 => {
                        if payload_slice.len() != 36 {
                            return Err(SyncError::MalformedPayload(format!(
                                "HostHandoff IPv4 expected 36 bytes, got {}",
                                payload_slice.len()
                            )));
                        }
                        let ip = Ipv4Addr::new(
                            payload_slice[5],
                            payload_slice[6],
                            payload_slice[7],
                            payload_slice[8],
                        );
                        let port = u16::from_le_bytes([payload_slice[9], payload_slice[10]]);
                        (SocketAddr::new(IpAddr::V4(ip), port), 11)
                    }
                    6 => {
                        if payload_slice.len() != 48 {
                            return Err(SyncError::MalformedPayload(format!(
                                "HostHandoff IPv6 expected 48 bytes, got {}",
                                payload_slice.len()
                            )));
                        }
                        let octets: [u8; 16] = payload_slice[5..21].try_into().unwrap();
                        let ip = Ipv6Addr::from(octets);
                        let port = u16::from_le_bytes([payload_slice[21], payload_slice[22]]);
                        (SocketAddr::new(IpAddr::V6(ip), port), 23)
                    }
                    other => {
                        return Err(SyncError::UnknownEnumValue {
                            field: "HostHandoff.addr_family",
                            value: other,
                        });
                    }
                };
                let ref_media_pts_ms =
                    u64::from_le_bytes(payload_slice[offset..offset + 8].try_into().unwrap());
                let target_speed_q16 =
                    u32::from_le_bytes(payload_slice[offset + 8..offset + 12].try_into().unwrap());
                let is_paused = payload_slice[offset + 12] != 0;
                let room_sequence =
                    u64::from_le_bytes(payload_slice[offset + 13..offset + 21].try_into().unwrap());
                let host_epoch =
                    u32::from_le_bytes(payload_slice[offset + 21..offset + 25].try_into().unwrap());
                PacketPayload::HostHandoff(HostHandoffPayload {
                    target_client_id,
                    target_addr,
                    ref_media_pts_ms,
                    target_speed_q16,
                    is_paused,
                    room_sequence,
                    host_epoch,
                })
            }
            PacketType::PeerControl => {
                if payload_slice.len() != 17 {
                    return Err(SyncError::MalformedPayload(format!(
                        "PeerControl expected 17 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let peer_id = u32::from_be_bytes(payload_slice[0..4].try_into().unwrap());
                let action = PeerControlAction::try_from(payload_slice[4])?;
                let media_pts_ms = u64::from_be_bytes(payload_slice[5..13].try_into().unwrap());
                let rate_q16 = u32::from_be_bytes(payload_slice[13..17].try_into().unwrap());
                PacketPayload::PeerControl(PeerControlPayload {
                    peer_id,
                    action,
                    media_pts_ms,
                    rate_q16,
                })
            }
            PacketType::ControlAck => {
                if payload_slice.len() != 8 {
                    return Err(SyncError::MalformedPayload(format!(
                        "ControlAck expected 8 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let acked_type = payload_slice[0];
                let sequence = u32::from_le_bytes(payload_slice[4..8].try_into().unwrap());
                PacketPayload::ControlAck(ControlAckPayload {
                    acked_type,
                    sequence,
                })
            }
            PacketType::PlaylistState => {
                if payload_slice.len() < 14 {
                    return Err(SyncError::MalformedPayload(format!(
                        "PlaylistState expected at least 14 bytes, got {}",
                        payload_slice.len()
                    )));
                }
                let version = u64::from_le_bytes(payload_slice[0..8].try_into().unwrap());
                let active_index = u32::from_le_bytes(payload_slice[8..12].try_into().unwrap());
                let item_count = u16::from_le_bytes(payload_slice[12..14].try_into().unwrap()) as usize;
                if item_count > MAX_PLAYLIST_ITEMS {
                    return Err(SyncError::MalformedPayload(format!(
                        "PlaylistState item_count {} exceeds max {}",
                        item_count, MAX_PLAYLIST_ITEMS
                    )));
                }
                let mut offset = 14usize;
                let mut items = Vec::with_capacity(item_count);
                for _ in 0..item_count {
                    if offset + 2 > payload_slice.len() {
                        return Err(SyncError::MalformedPayload(
                            "PlaylistState truncated before item title length".into(),
                        ));
                    }
                    let title_len =
                        u16::from_le_bytes(payload_slice[offset..offset + 2].try_into().unwrap())
                            as usize;
                    offset += 2;
                    if title_len > MAX_PLAYLIST_TITLE_BYTES {
                        return Err(SyncError::MalformedPayload(format!(
                            "PlaylistState title length {} exceeds max {}",
                            title_len, MAX_PLAYLIST_TITLE_BYTES
                        )));
                    }
                    let item_end = offset
                        .checked_add(title_len)
                        .and_then(|n| n.checked_add(8 + 32))
                        .ok_or_else(|| {
                            SyncError::MalformedPayload("PlaylistState offset overflow".into())
                        })?;
                    if item_end > payload_slice.len() {
                        return Err(SyncError::MalformedPayload(format!(
                            "PlaylistState item length exceeds buffer boundary (need {}, have {})",
                            item_end,
                            payload_slice.len()
                        )));
                    }
                    let title = std::str::from_utf8(&payload_slice[offset..offset + title_len])
                        .map_err(|e| SyncError::InvalidUtf8 {
                            field: "PlaylistState.item.title",
                            valid_up_to: e.valid_up_to(),
                        })?
                        .to_string();
                    offset += title_len;
                    let duration_ms =
                        u64::from_le_bytes(payload_slice[offset..offset + 8].try_into().unwrap());
                    offset += 8;
                    let mut media_hash = [0u8; 32];
                    media_hash.copy_from_slice(&payload_slice[offset..offset + 32]);
                    offset += 32;
                    items.push(SharedPlaylistItem {
                        title,
                        duration_ms,
                        media_hash,
                    });
                }
                if offset != payload_slice.len() {
                    return Err(SyncError::MalformedPayload(format!(
                        "PlaylistState trailing bytes: parsed {} of {}",
                        offset,
                        payload_slice.len()
                    )));
                }
                PacketPayload::PlaylistState(PlaylistStatePayload {
                    version,
                    active_index,
                    items,
                })
            }
            PacketType::Hello => {
                if payload_slice.len() < 11 {
                    return Err(SyncError::PayloadTruncated {
                        expected: 11,
                        actual: payload_slice.len(),
                    });
                }
                let name_len =
                    u16::from_le_bytes(payload_slice[9..11].try_into().unwrap()) as usize;
                if payload_slice.len() != 11 + name_len {
                    return Err(SyncError::PayloadTruncated {
                        expected: 11 + name_len,
                        actual: payload_slice.len(),
                    });
                }
                let username = std::str::from_utf8(&payload_slice[11..])
                    .map_err(|e| SyncError::InvalidUtf8 {
                        field: "Hello.username",
                        valid_up_to: e.valid_up_to(),
                    })?
                    .to_string();
                PacketPayload::Hello(HelloPayload {
                    version: payload_slice[0],
                    nonce: u32::from_le_bytes(payload_slice[1..5].try_into().unwrap()),
                    requested_client_id: u32::from_le_bytes(
                        payload_slice[5..9].try_into().unwrap(),
                    ),
                    username,
                })
            }
            PacketType::HelloAck => {
                if payload_slice.len() != 14 {
                    return Err(SyncError::PayloadTruncated {
                        expected: 14,
                        actual: payload_slice.len(),
                    });
                }
                PacketPayload::HelloAck(HelloAckPayload {
                    version: payload_slice[0],
                    nonce: u32::from_le_bytes(payload_slice[1..5].try_into().unwrap()),
                    status: HelloStatus::try_from(payload_slice[5])?,
                    client_id: u32::from_le_bytes(payload_slice[6..10].try_into().unwrap()),
                    host_epoch: u32::from_le_bytes(payload_slice[10..14].try_into().unwrap()),
                })
            }
            PacketType::Bye => {
                if payload_slice.len() != 5 {
                    return Err(SyncError::PayloadTruncated {
                        expected: 5,
                        actual: payload_slice.len(),
                    });
                }
                PacketPayload::Bye(ByePayload {
                    reason: ByeReason::try_from(payload_slice[0])?,
                    client_id: u32::from_le_bytes(payload_slice[1..5].try_into().unwrap()),
                })
            }
            PacketType::Heartbeat => {
                if payload_slice.len() != 5 {
                    return Err(SyncError::PayloadTruncated {
                        expected: 5,
                        actual: payload_slice.len(),
                    });
                }
                PacketPayload::Heartbeat(HeartbeatPayload {
                    seq: u32::from_le_bytes(payload_slice[0..4].try_into().unwrap()),
                    is_reply: payload_slice[4] != 0,
                })
            }
            PacketType::ModerationNotice => {
                if payload_slice.len() < 7 {
                    return Err(SyncError::PayloadTruncated {
                        expected: 7,
                        actual: payload_slice.len(),
                    });
                }
                let action = ModerationAction::try_from(payload_slice[0])?;
                let target_client_id =
                    u32::from_le_bytes(payload_slice[1..5].try_into().unwrap());
                let reason_len =
                    u16::from_le_bytes(payload_slice[5..7].try_into().unwrap()) as usize;
                if reason_len > MAX_MODERATION_REASON_BYTES {
                    return Err(SyncError::MalformedPayload(format!(
                        "ModerationNotice reason length {} exceeds max {}",
                        reason_len, MAX_MODERATION_REASON_BYTES
                    )));
                }
                if payload_slice.len() != 7 + reason_len {
                    return Err(SyncError::MalformedPayload(format!(
                        "ModerationNotice declared payload length mismatch: expected {} bytes, got {}",
                        7 + reason_len,
                        payload_slice.len()
                    )));
                }
                let reason = std::str::from_utf8(&payload_slice[7..])
                    .map_err(|e| SyncError::InvalidUtf8 {
                        field: "ModerationNotice.reason",
                        valid_up_to: e.valid_up_to(),
                    })?
                    .to_string();
                PacketPayload::ModerationNotice(ModerationNoticePayload {
                    action,
                    target_client_id,
                    reason,
                })
            }
        };

        Ok(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ntp_probe_roundtrip() {
        let req = WirePacket::ntp_request(42, 1_000_000_000);
        let bytes = req.to_bytes();
        assert_eq!(&bytes[0..4], b"SPNT");
        assert_eq!(bytes[4], 0x01); // type
        assert_eq!(bytes.len(), 12 + 12);

        let parsed = WirePacket::from_bytes(&bytes).expect("deserialization should succeed");
        assert_eq!(req, parsed);

        let resp = WirePacket::ntp_response(42, 1_000_000_000, 1_150_000_000, 1_155_000_000);
        let resp_bytes = resp.to_bytes();
        assert_eq!(resp_bytes.len(), 12 + 28);
        let parsed_resp = WirePacket::from_bytes(&resp_bytes).expect("deserialization should succeed");
        assert_eq!(resp, parsed_resp);
    }

    #[test]
    fn test_room_state_roundtrip() {
        let pkt = WirePacket::room_state(1001, 45_000, 65536, 12_345, false);
        let bytes = pkt.to_bytes();
        assert_eq!(bytes.len(), 12 + 29);
        let parsed = WirePacket::from_bytes(&bytes).unwrap();
        assert_eq!(pkt, parsed);
    }

    #[test]
    fn test_barrier_roundtrip() {
        let prep = WirePacket::barrier_prepare(77, 900_000, 200, false);
        let prep_bytes = prep.to_bytes();
        assert_eq!(prep_bytes.len(), 12 + 16);
        let parsed_prep = WirePacket::from_bytes(&prep_bytes).unwrap();
        assert_eq!(prep, parsed_prep);

        let ready = WirePacket::barrier_ready(77, 10, 120);
        let ready_bytes = ready.to_bytes();
        assert_eq!(ready_bytes.len(), 12 + 12);
        let parsed_ready = WirePacket::from_bytes(&ready_bytes).unwrap();
        assert_eq!(ready, parsed_ready);
    }

    #[test]
    fn test_seek_command_roundtrip() {
        let seek = WirePacket::seek_command(5, 60_000);
        let bytes = seek.to_bytes();
        assert_eq!(bytes.len(), 12 + 12);
        let parsed = WirePacket::from_bytes(&bytes).unwrap();
        assert_eq!(seek, parsed);
    }

    #[test]
    fn test_invalid_magic() {
        let mut bytes = WirePacket::ntp_request(1, 100).to_bytes();
        bytes[0] = b'X';
        assert!(matches!(
            WirePacket::from_bytes(&bytes),
            Err(SyncError::InvalidMagic(_))
        ));
    }

    #[test]
    fn test_crc_mismatch() {
        let mut bytes = WirePacket::ntp_request(1, 100).to_bytes();
        // Corrupt payload byte
        let last_idx = bytes.len() - 1;
        bytes[last_idx] ^= 0xFF;
        assert!(matches!(
            WirePacket::from_bytes(&bytes),
            Err(SyncError::CrcMismatch { .. })
        ));
    }

    #[test]
    fn test_truncated_packet() {
        let bytes = WirePacket::ntp_request(1, 100).to_bytes();
        assert!(matches!(
            WirePacket::from_bytes(&bytes[..bytes.len() - 2]),
            Err(SyncError::PayloadTruncated { .. })
        ));
        assert!(matches!(
            WirePacket::from_bytes(&bytes[..6]),
            Err(SyncError::PacketTooShort(6))
        ));
    }

    #[test]
    fn test_unknown_packet_type() {
        let mut bytes = WirePacket::ntp_request(1, 100).to_bytes();
        bytes[4] = 0xFF; // invalid type
        assert!(matches!(
            WirePacket::from_bytes(&bytes),
            Err(SyncError::UnknownPacketType(0xFF))
        ));
    }

    #[test]
    fn test_chat_message_roundtrip() {
        let payload = b"Hello watch party!".to_vec();
        let pkt = WirePacket::chat_message(7, 1_700_000_000_123, 45_678, payload.clone());
        let bytes = pkt.to_bytes();

        assert_eq!(&bytes[0..4], b"SPNT");
        assert_eq!(bytes[4], 0x08); // type = ChatMessage

        let parsed = WirePacket::from_bytes(&bytes).expect("parse chat message");
        assert_eq!(pkt, parsed);

        if let PacketPayload::ChatMessage(chat) = parsed.payload {
            assert_eq!(chat.sequence, 7);
            assert_eq!(chat.wall_timestamp_ms, 1_700_000_000_123);
            assert_eq!(chat.media_timestamp_ms, 45_678);
            assert_eq!(chat.payload, payload);
        } else {
            panic!("expected ChatMessage payload");
        }
    }

    #[test]
    fn test_peer_status_roundtrip() {
        let pkt = WirePacket::peer_status(
            3,
            true,
            true,
            7_200_000,
            1_500_000_000,
            "Gautham",
            "sintel_trailer.mp4",
        );
        let bytes = pkt.to_bytes();

        assert_eq!(&bytes[0..4], b"SPNT");
        assert_eq!(bytes[4], 0x09); // type = PeerStatus

        let parsed = WirePacket::from_bytes(&bytes).expect("parse peer status");
        assert_eq!(pkt, parsed);

        if let PacketPayload::PeerStatus(status) = parsed.payload {
            assert_eq!(status.client_id, 3);
            assert!(status.has_media);
            assert!(status.is_ready);
            assert_eq!(status.duration_ms, 7_200_000);
            assert_eq!(status.file_size_bytes, 1_500_000_000);
            assert_eq!(status.username, "Gautham");
            assert_eq!(status.filename, "sintel_trailer.mp4");
        } else {
            panic!("expected PeerStatus payload");
        }
    }

    #[test]
    fn test_peer_status_empty_strings() {
        let pkt = WirePacket::peer_status(0, false, false, 0, 0, "", "");
        let bytes = pkt.to_bytes();
        assert_eq!(bytes.len(), HEADER_LEN + 26 + 32);

        let parsed = WirePacket::from_bytes(&bytes).expect("parse empty strings peer status");
        assert_eq!(pkt, parsed);
    }

    #[test]
    fn test_peer_status_unicode_and_large_values() {
        let pkt = WirePacket::peer_status(
            u32::MAX,
            true,
            false,
            u64::MAX,
            u64::MAX,
            "ユーザーA 🎬",
            "言の葉の庭_1080p.mkv",
        );
        let bytes = pkt.to_bytes();
        let parsed = WirePacket::from_bytes(&bytes).expect("parse unicode peer status");
        assert_eq!(pkt, parsed);
    }

    #[test]
    fn test_peer_status_malformed_payload() {
        // Create packet with truncated payload (< 26 bytes)
        let mut bytes = WirePacket::peer_status(1, true, true, 100, 200, "user", "file").to_bytes();
        // Set payload length to 10
        bytes[6] = 10;
        bytes[7] = 0;
        // Recompute CRC for truncated 10 bytes
        let truncated_crc = Crc32::digest(&bytes[HEADER_LEN..HEADER_LEN + 10]);
        bytes[8..12].copy_from_slice(&truncated_crc.to_le_bytes());
        bytes.truncate(HEADER_LEN + 10);

        let res = WirePacket::from_bytes(&bytes);
        assert!(matches!(res, Err(SyncError::MalformedPayload(_))));
    }

    #[test]
    fn test_reaction_roundtrip() {
        let pkt = WirePacket::reaction(42, 12345, "🔥", "Alice");
        let bytes = pkt.to_bytes();
        let parsed = WirePacket::from_bytes(&bytes).expect("parse reaction packet");
        assert_eq!(pkt, parsed);

        if let PacketPayload::Reaction(r) = parsed.payload {
            assert_eq!(r.client_id, 42);
            assert_eq!(r.media_pts_ms, 12345);
            assert_eq!(r.emoji, "🔥");
            assert_eq!(r.username, "Alice");
        } else {
            panic!("expected Reaction payload");
        }
    }

    #[test]
    fn test_peer_status_with_hash_roundtrip() {
        let hash = [0xABu8; 32];
        let pkt = WirePacket::peer_status_with_hash(
            1,
            true,
            true,
            5000,
            10000,
            "Bob",
            "sample.mkv",
            hash,
        );
        let bytes = pkt.to_bytes();
        let parsed = WirePacket::from_bytes(&bytes).expect("parse peer status with hash");
        assert_eq!(pkt, parsed);

        if let PacketPayload::PeerStatus(p) = parsed.payload {
            assert_eq!(p.media_hash, hash);
        } else {
            panic!("expected PeerStatus payload");
        }
    }

    #[test]
    fn test_encrypted_wire_packet_roundtrip() {
        let crypto = RoomCryptoSession::from_password("anime-room", "secret456").unwrap();
        let original_pkt = WirePacket::seek_command(101, 75000);

        let encrypted_bytes = original_pkt
            .to_bytes_encrypted(&crypto)
            .expect("encrypt wire packet");
        assert_eq!(&encrypted_bytes[0..4], b"SPNT");
        assert_eq!(encrypted_bytes[5] & FLAG_ENCRYPTED, FLAG_ENCRYPTED);

        // Parsing without crypto must fail with SyncError::Crypto
        let err_no_crypto = WirePacket::from_bytes(&encrypted_bytes);
        assert!(err_no_crypto.is_err());

        // Parsing with correct crypto succeeds and clears FLAG_ENCRYPTED
        let decrypted_pkt = WirePacket::from_bytes_with_crypto(&encrypted_bytes, Some(&crypto))
            .expect("decrypt wire packet");
        assert_eq!(decrypted_pkt.packet_type, PacketType::SeekCommand);
        assert_eq!(decrypted_pkt.flags, FLAG_NONE);
        assert_eq!(decrypted_pkt.payload, original_pkt.payload);

        // Plaintext packet must be rejected when crypto is configured
        let plaintext_bytes = original_pkt.to_bytes();
        let err_plaintext = WirePacket::from_encrypted_bytes(&plaintext_bytes, Some(&crypto));
        assert!(matches!(err_plaintext, Err(SyncError::Crypto(_))));
    }

    #[test]
    fn test_peer_control_roundtrip_and_big_endian_layout() {
        let actions = [
            PeerControlAction::Pause,
            PeerControlAction::Play,
            PeerControlAction::Seek,
            PeerControlAction::SetSpeed,
            PeerControlAction::RequestSyncSnapshot,
        ];
        for action in actions {
            let pkt = WirePacket::peer_control(9, 0x01020304, action, 0x0011223344556677, 1.5);
            let bytes = pkt.to_bytes();
            assert_eq!(bytes.len(), HEADER_LEN + 17);
            assert_eq!(bytes[4], PacketType::PeerControl as u8);

            // Verify 17-byte big-endian payload layout: [peer_id:4][action:1][media_pts_ms:8][rate_q16:4]
            let payload = &bytes[HEADER_LEN..];
            assert_eq!(&payload[0..4], &0x01020304u32.to_be_bytes());
            assert_eq!(payload[4], action as u8);
            assert_eq!(&payload[5..13], &0x0011223344556677u64.to_be_bytes());
            assert_eq!(&payload[13..17], &(98304u32).to_be_bytes());

            let parsed = WirePacket::from_bytes(&bytes).expect("parse PeerControl");
            assert_eq!(parsed, pkt);
            if let PacketPayload::PeerControl(ctrl) = parsed.payload {
                assert!((ctrl.rate_f64() - 1.5).abs() < 1e-4);
            } else {
                panic!("expected PeerControl payload");
            }
        }

        // Clamping test
        let clamped_low = WirePacket::peer_control(1, 1, PeerControlAction::SetSpeed, 0, 0.01);
        if let PacketPayload::PeerControl(ctrl) = clamped_low.payload {
            assert!((ctrl.rate_f64() - 0.1).abs() < 1e-3);
        }
        let clamped_high = WirePacket::peer_control(2, 1, PeerControlAction::SetSpeed, 0, 99.0);
        if let PacketPayload::PeerControl(ctrl) = clamped_high.payload {
            assert!((ctrl.rate_f64() - 8.0).abs() < 1e-3);
        }
    }

    #[test]
    fn test_peer_status_trailing_endpoint_roundtrip_and_legacy_compat() {
        // Legacy payload (no telemetry, no endpoint): omitted on the wire
        let legacy = PeerStatusPayload::new(7, true, true, 120_000, 1024, "Alice", "movie.mkv");
        let legacy_bytes = WirePacket::from_peer_status(legacy.clone()).to_bytes();
        // 26 fixed + 5 ("Alice") + 9 ("movie.mkv") + 32 (hash) = 72 payload bytes
        assert_eq!(legacy_bytes.len(), HEADER_LEN + 72);
        let decoded_legacy = WirePacket::from_bytes(&legacy_bytes).unwrap();
        assert_eq!(decoded_legacy.payload, PacketPayload::PeerStatus(legacy));

        // IPv4 trailing endpoint block
        let v4_addr: SocketAddr = "203.0.113.42:51820".parse().unwrap();
        let with_v4 = PeerStatusPayload::new(8, true, true, 120_000, 2048, "Bob", "movie.mkv")
            .with_sync_telemetry(false, -12)
            .with_migration_endpoint(Some(v4_addr), 45, 1);
        let v4_bytes = WirePacket::from_peer_status(with_v4.clone()).to_bytes();
        let decoded_v4 = WirePacket::from_bytes(&v4_bytes).unwrap();
        assert_eq!(decoded_v4.payload, PacketPayload::PeerStatus(with_v4));

        // IPv6 trailing endpoint block
        let v6_addr: SocketAddr = "[2001:db8::1]:60000".parse().unwrap();
        let with_v6 = PeerStatusPayload::new(9, true, false, 60_000, 512, "Cara", "clip.mp4")
            .with_migration_endpoint(Some(v6_addr), 110, 0);
        let v6_bytes = WirePacket::from_peer_status(with_v6.clone()).to_bytes();
        let decoded_v6 = WirePacket::from_bytes(&v6_bytes).unwrap();
        assert_eq!(decoded_v6.payload, PacketPayload::PeerStatus(with_v6));

        // None address with non-zero rtt_ms / nat_tier
        let no_addr = PeerStatusPayload::new(10, false, false, 0, 0, "Dan", "")
            .with_migration_endpoint(None, 33, 3);
        let no_addr_bytes = WirePacket::from_peer_status(no_addr.clone()).to_bytes();
        let decoded_no_addr = WirePacket::from_bytes(&no_addr_bytes).unwrap();
        assert_eq!(decoded_no_addr.payload, PacketPayload::PeerStatus(no_addr));
    }

    #[test]
    fn test_peer_control_encrypted_and_invalid_inputs() {
        let crypto = RoomCryptoSession::from_password("sync-room", "pw-xyz").unwrap();
        let pkt = WirePacket::peer_control(1, 7, PeerControlAction::Seek, 42_000, 1.25);
        let enc = pkt.to_encrypted_bytes(&crypto).unwrap();
        let dec = WirePacket::from_encrypted_bytes(&enc, Some(&crypto)).unwrap();
        assert_eq!(dec, pkt);

        // Invalid action byte
        let mut bad_action = pkt.to_bytes();
        bad_action[HEADER_LEN + 4] = 99;
        let payload_slice = &bad_action[HEADER_LEN..];
        let crc = Crc32::digest(payload_slice);
        bad_action[8..12].copy_from_slice(&crc.to_le_bytes());
        assert!(matches!(
            WirePacket::from_bytes(&bad_action),
            Err(SyncError::MalformedPayload(_))
        ));
    }

    #[test]
    fn test_hello_username_utf8_char_boundary_truncation() {
        // 3-byte CJK character ('あ' = 3 bytes): 90 chars = 270 bytes (byte 256 splits char 86).
        let cjk_long = "あ".repeat(90);
        let pkt_cjk = WirePacket::hello(42, 7, cjk_long);
        let bytes_cjk = pkt_cjk.try_to_bytes().unwrap();
        let decoded_cjk = WirePacket::from_bytes(&bytes_cjk)
            .expect("UTF-8 char-boundary truncation must never produce InvalidUtf8");
        match decoded_cjk.payload {
            PacketPayload::Hello(h) => {
                assert!(h.username.len() <= 256);
                assert_eq!(h.username.len(), 255); // 85 * 3 = 255 bytes
                assert_eq!(h.username, "あ".repeat(85));
            }
            other => panic!("expected Hello, got {other:?}"),
        }

        // 4-byte emoji ('🎬' = 4 bytes) with 1-byte ASCII prefix so byte 256 splits the 64th emoji.
        let emoji_long = format!("x{}", "🎬".repeat(70));
        let pkt_emoji = WirePacket::hello(99, 8, emoji_long);
        let bytes_emoji = pkt_emoji.try_to_bytes().unwrap();
        let decoded_emoji = WirePacket::from_bytes(&bytes_emoji)
            .expect("4-byte UTF-8 boundary truncation must decode cleanly");
        match decoded_emoji.payload {
            PacketPayload::Hello(h) => {
                assert!(h.username.len() <= 256);
                assert_eq!(h.username.len(), 1 + 63 * 4); // 253 bytes
                assert!(h.username.starts_with('x'));
            }
            other => panic!("expected Hello, got {other:?}"),
        }
    }

    #[test]
    fn test_room_state_host_locked_bit_packing() {
        for (paused, locked) in [(false, false), (true, false), (false, true), (true, true)] {
            let pkt = WirePacket::room_state_with_lock(7, 12_345, 65_536, 999, paused, locked);
            let bytes = pkt.to_bytes();
            assert_eq!(bytes.len(), HEADER_LEN + 29, "zero extra wire bytes");
            let decoded = WirePacket::from_bytes(&bytes).unwrap();
            match decoded.payload {
                PacketPayload::RoomStateBroadcast(rs) => {
                    assert_eq!(rs.is_paused(), paused);
                    assert_eq!(rs.host_locked(), locked);
                    assert_eq!(rs.sequence, 7);
                    assert_eq!(rs.ref_media_pts_ms, 12_345);
                }
                other => panic!("expected RoomStateBroadcast, got {other:?}"),
            }
        }
        // Legacy constructor keeps host_locked = false and exact byte values 0 / 1.
        let legacy_play = WirePacket::room_state(1, 0, 65_536, 1, false);
        let legacy_pause = WirePacket::room_state(2, 0, 65_536, 2, true);
        if let PacketPayload::RoomStateBroadcast(rs) = legacy_play.payload {
            assert_eq!(rs.paused, 0);
            assert!(!rs.host_locked());
        }
        if let PacketPayload::RoomStateBroadcast(rs) = legacy_pause.payload {
            assert_eq!(rs.paused, 1);
            assert!(!rs.host_locked());
        }
    }

    #[test]
    fn test_poll_state_roundtrip_and_encrypted() {
        let poll = PollStatePayload {
            poll_id: 42,
            question: "Which cut? 🎬".to_string(),
            options: vec!["Theatrical".to_string(), "Director's Cut".to_string()],
            votes: vec![3, 7],
            is_closed: true,
        };
        let pkt = WirePacket::poll_state(poll.clone());
        let bytes = pkt.try_to_bytes().unwrap();
        let decoded = WirePacket::from_bytes(&bytes).unwrap();
        assert_eq!(decoded.packet_type, PacketType::PollState);
        assert_eq!(decoded.payload, PacketPayload::PollState(poll.clone()));

        let crypto = RoomCryptoSession::from_password("party-room", "party-pass").unwrap();
        let enc = pkt.to_encrypted_bytes(&crypto).unwrap();
        let dec = WirePacket::from_encrypted_bytes(&enc, Some(&crypto)).unwrap();
        assert_eq!(dec.payload, PacketPayload::PollState(poll));

        // Truncated PollState must fail cleanly.
        assert!(PacketPayload::deserialize(PacketType::PollState, &[1, 2, 3]).is_err());
    }

    #[test]
    fn test_host_handoff_roundtrip_ipv4_and_ipv6() {
        let v4 = HostHandoffPayload {
            target_client_id: 5,
            target_addr: "203.0.113.42:18242".parse().unwrap(),
            ref_media_pts_ms: 98_765,
            target_speed_q16: 65_536,
            is_paused: false,
            room_sequence: 123,
            host_epoch: 0xDEAD_BEEF,
        };
        let pkt_v4 = WirePacket::host_handoff(v4);
        let bytes_v4 = pkt_v4.try_to_bytes().unwrap();
        assert_eq!(bytes_v4.len(), HEADER_LEN + 36);
        let dec_v4 = WirePacket::from_bytes(&bytes_v4).unwrap();
        assert_eq!(dec_v4.packet_type, PacketType::HostHandoff);
        assert_eq!(dec_v4.payload, PacketPayload::HostHandoff(v4));

        let v6 = HostHandoffPayload {
            target_client_id: 9,
            target_addr: "[2001:db8::7]:19000".parse().unwrap(),
            ref_media_pts_ms: 54_321,
            target_speed_q16: 81_920,
            is_paused: true,
            room_sequence: 456,
            host_epoch: 0xCAFE_BABE,
        };
        let pkt_v6 = WirePacket::host_handoff(v6);
        let bytes_v6 = pkt_v6.try_to_bytes().unwrap();
        assert_eq!(bytes_v6.len(), HEADER_LEN + 48);
        let dec_v6 = WirePacket::from_bytes(&bytes_v6).unwrap();
        assert_eq!(dec_v6.payload, PacketPayload::HostHandoff(v6));
    }
}
