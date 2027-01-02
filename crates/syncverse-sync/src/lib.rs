//! Long-distance high-RTT network synchronization engine for Syncverse.

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

pub mod barrier;
pub mod client;
pub mod crypto;
pub mod error;
pub mod fingerprint;
pub mod host;
pub mod invite;
pub mod lan_discovery;
pub mod migration;
pub mod nat;
pub mod ntp;
pub mod pll;
pub mod relay;
pub mod timeline;
pub mod stun;
pub mod transport;
pub mod upnp;
pub mod wire;

pub use barrier::{
    compute_target_unpause_server, BarrierCountdown, BarrierPhase, BarrierStateMachine,
};
pub use crypto::RoomCryptoSession;
pub use error::SyncError;
pub use fingerprint::{MediaFingerprint, MediaMatchStatus};
pub use invite::{InviteError, RoomInvite};
pub use lan_discovery::{
    DiscoveredLanRoom, LanBeaconPacket, LanDiscoveryError, LanRoomAnnouncer, LanRoomScanner,
    DEFAULT_ANNOUNCE_INTERVAL, DEFAULT_ROOM_TTL, LAN_BEACON_PROTOCOL_VERSION, LAN_DISCOVERY_MAGIC,
    LAN_DISCOVERY_PORT, LAN_FLAG_HAS_PASSCODE, LAN_FLAG_HAS_RELAY, LAN_FLAG_ROOM_LOCKED,
    LAN_MULTICAST_V4, MAX_DISCOVERED_ROOMS, MAX_DISCOVERED_ROOMS_PER_IP, MAX_HOST_USERNAME_BYTES,
    MAX_LAN_BEACON_BYTES, MAX_MEDIA_TITLE_BYTES,
};
pub use migration::{
    elect_next_host, nat_election_tier, nat_mapping_from_tier, DirectRelayRacer, HostCandidate,
    HostMigrationEvent, HostMigrationPlan, HostMigrationReason, MigrationTimelineSnapshot,
    PathCandidate, PathKind, PathState, RacerAction, DEFAULT_DIRECT_MISS_THRESHOLD,
    DEFAULT_DIRECT_PROBE_TIMEOUT, DEFAULT_RELAY_REPROBE_INTERVAL,
};
pub use ntp::{ProbeSample, Rfc5905Filter};
#[allow(unused_imports)] // scaffold: module is empty until the NAT work package lands
pub use nat::*;
#[allow(unused_imports)] // scaffold: module is empty until the NAT work package lands
pub use stun::*;
pub use pll::{PllCorrection, PllSpeedController, PllZone};
pub use relay::{
    is_relay_virtual_addr, looks_like_relay, relay_sender_id_from_virtual_addr, relay_virtual_addr,
    room_token_from_room, room_token_from_room_with_secret, RelayClient, RelayConfig, RelayError,
    RelayFrame, RelayFrameKind, RelayServer, RelayStats, RelayV2Frame, RelayV2FrameKind,
    DEFAULT_MAX_PEERS_PER_IP, MAX_RELAY_FORWARD_PAYLOAD, RELAY_COOKIE_LEN, RELAY_DEST_BROADCAST,
    RELAY_FLAG_COOKIE_CHALLENGE, RELAY_FLAG_DATA, RELAY_FLAG_REGISTER, RELAY_FLAG_REGISTER_ACK,
    RELAY_HEADER_LEN, RELAY_MAGIC, RELAY_V2_HEADER_LEN, RELAY_V2_MAGIC,
};
pub use timeline::RoomState;
pub use transport::{
    bind_dual_stack_udp, ClientNode, ClientSession, HostMediaInfo, HostServer, UdpSyncTransport,
};
pub use upnp::{spawn_upnp_mapping, UpnpMappingGuard, UpnpStatus};
pub use wire::{
    control_ack_id, ByeReason, ChatMessagePayload, ControlAckPayload, HelloStatus,
    HostHandoffPayload, ModerationAction, ModerationNoticePayload, PacketPayload, PacketType,
    PeerControlAction, PeerControlPayload, PeerStatusPayload, PlaylistStatePayload,
    PollStatePayload, ReactionPayload, SharedPlaylistItem, WirePacket, MAX_MODERATION_REASON_BYTES,
    MAX_PLAYLIST_UDP_WIRE_BYTES, ROOM_STATE_FLAG_BARRIER_PREPARING, ROOM_STATE_FLAG_HOST_LOCKED,
    ROOM_STATE_FLAG_PAUSED,
};
