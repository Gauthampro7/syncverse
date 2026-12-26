//! Watch-party networking runtime state, peer status helpers, and chat/control dispatch.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use syncverse_chat::{ChatRecord, RoomAnnouncement};
use syncverse_clock::MasterClock;
use syncverse_sync::{
    ClientNode, HostServer, LanRoomAnnouncer, PeerControlAction, PeerStatusPayload,
    RoomCryptoSession, UpnpMappingGuard, UpnpStatus,
};
use syncverse_ui::UiEvent;

/// Active watch-party role and networking engine.
pub(crate) enum WatchPartyRole {
    /// Standalone local playback with no watch-party networking active.
    None,
    /// Authoritative watch-party host room server.
    Host {
        /// UDP watch-party host server.
        server: HostServer,
        /// Room name identifier.
        _room: String,
        /// Local host display username.
        local_username: String,
        /// Cached client display names keyed by socket address.
        client_names: HashMap<SocketAddr, String>,
        /// Last timestamp when `RoomStateBroadcast` was emitted.
        last_state_broadcast: Instant,
        /// Last timestamp when UI `RoomMembersUpdated` was emitted.
        last_member_update: Instant,
        /// Peer count on last `RoomMembersUpdated` emission (triggers immediate UI update on join/leave).
        last_peer_count: usize,
        /// Last timestamp when NTP RTT probes were sent to peers.
        last_probe_sent: Instant,
        /// Receiver for asynchronous UPnP port-mapping completion.
        upnp_rx: Option<Receiver<(Option<UpnpMappingGuard>, UpnpStatus)>>,
        /// Active UPnP lease guard released cleanly when leaving/shutting down.
        upnp_guard: Option<UpnpMappingGuard>,
        /// Last UPnP lease renewal error string already surfaced to the user (one-shot guard).
        last_upnp_error: Option<String>,
        /// Last timestamp when `upnp_guard.last_error()` was polled.
        last_upnp_poll: Instant,
        /// Listening UDP port for UPnP notifications.
        upnp_port: u16,
        /// Optional room encryption session shared across peers.
        _crypto: Option<Arc<RoomCryptoSession>>,
        /// Pending scheduled server unpause target timestamp during two-phase barrier.
        pending_commit_unpause_ms: Option<u64>,
        /// Whether phase-3 commit confirmation has been broadcast for the pending barrier.
        barrier_committed: bool,
        /// Current authoritative room state broadcast sequence number (mirrors `HostServer`).
        room_sequence: u64,
        /// Optional non-blocking `SVLAN1` UDP LAN discovery beacon broadcaster.
        lan_announcer: Option<LanRoomAnnouncer>,
    },
    /// Watch-party client synchronized against a remote host server.
    Client {
        /// UDP client node managing NTP filtering and PLL steering.
        client: ClientNode,
        /// Room name identifier.
        _room: String,
        /// Local client display username.
        local_username: String,
        /// Host display username fallback before PeerStatus arrives.
        host_username: String,
        /// Last timestamp when an NTP probe was sent.
        last_probe_sent: Instant,
        /// Last timestamp when UI `RoomMembersUpdated` was emitted.
        last_member_update: Instant,
        /// Peer status count on last `RoomMembersUpdated` emission (triggers immediate UI update on join/welcome).
        last_peer_count: usize,
        /// Optional room encryption session shared across peers.
        _crypto: Option<Arc<RoomCryptoSession>>,
        /// Whether initial sync snap/lock against the room timeline has completed.
        initial_sync_locked: bool,
        /// Timestamp of the last 5Hz PLL controller evaluation.
        last_pll_update: Instant,
    },
}

impl WatchPartyRole {
    /// Returns `true` when an active watch-party host or client role is running.
    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Extracts the local sender name for chat announcements and system records.
pub(crate) fn get_sender_name(party_role: &WatchPartyRole) -> String {
    match party_role {
        WatchPartyRole::Host { local_username, .. } => local_username.clone(),
        WatchPartyRole::Client { local_username, .. } => local_username.clone(),
        WatchPartyRole::None => std::env::var("USER").unwrap_or_else(|_| "You".to_string()),
    }
}

/// Broadcasts a standardized chat announcement locally and across connected room peers.
pub(crate) fn broadcast_chat_announcement(
    text: &str,
    now: Instant,
    clock: &MasterClock,
    party_role: &mut WatchPartyRole,
    event_tx: &Sender<UiEvent>,
) {
    let wall_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let media_ms = clock.current_pts(now).max(0.0) as u64;
    let rec = RoomAnnouncement::create_record(wall_ms, media_ms, text);
    let wire_bytes = rec.to_network_bytes();

    match party_role {
        WatchPartyRole::Host { server, .. } => {
            let _ = server.broadcast_chat_message(&wire_bytes);
        }
        WatchPartyRole::Client { client, .. } => {
            let _ = client.send_chat_message_with_pts(&wire_bytes, media_ms);
        }
        WatchPartyRole::None => {}
    }

    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
}

/// Broadcasts local peer media status to room peers and caches host status for new joiners.
pub(crate) fn broadcast_local_peer_status(
    has_media: bool,
    is_ready: bool,
    duration_ms: u64,
    file_size_bytes: u64,
    filename: &str,
    media_hash: [u8; 32],
    party_role: &mut WatchPartyRole,
) {
    match party_role {
        WatchPartyRole::Host {
            server,
            local_username,
            ..
        } => {
            let status = PeerStatusPayload::with_hash(
                0,
                has_media,
                is_ready,
                duration_ms,
                file_size_bytes,
                local_username.clone(),
                filename.to_string(),
                media_hash,
            );
            server.set_host_peer_status(status.clone());
            let _ = server.broadcast_peer_status(&status);
        }
        WatchPartyRole::Client {
            client,
            local_username,
            ..
        } => {
            let _ = client.send_peer_status_with_hash(
                has_media,
                is_ready,
                duration_ms,
                file_size_bytes,
                local_username,
                filename,
                media_hash,
            );
        }
        WatchPartyRole::None => {}
    }
}

/// Sends a bidirectional [`PeerControlAction`] from a watch-party client to the host.
#[inline]
pub(crate) fn send_client_peer_control(
    party_role: &mut WatchPartyRole,
    action: PeerControlAction,
    media_pts_ms: u64,
    rate: f64,
) {
    if let WatchPartyRole::Client { client, .. } = party_role {
        let _ = client.send_peer_control(action, media_pts_ms, rate);
    }
}

/// Returns the current active watch-party room sequence number (`0` in solo playback).
#[inline]
pub(crate) fn current_room_sequence(party_role: &WatchPartyRole) -> u64 {
    match party_role {
        WatchPartyRole::Host { room_sequence, .. } => *room_sequence,
        WatchPartyRole::Client { client, .. } => {
            client.latest_room_state().map(|rs| rs.seq).unwrap_or(0)
        }
        WatchPartyRole::None => 0,
    }
}

/// Broadcasts host room state and increments the mirrored authoritative `room_sequence` counter.
#[inline]
pub(crate) fn broadcast_host_room_state(server: &mut HostServer, room_sequence: &mut u64) {
    *room_sequence = room_sequence.wrapping_add(1);
    let _ = server.broadcast_room_state();
}

/// Interval between non-blocking checks of [`UpnpMappingGuard::last_error`].
const UPNP_ERROR_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Polls non-blocking UPnP completion and background lease-renewal errors on the host
/// without stalling playback or networking.
pub(crate) fn poll_host_upnp_status(
    party_role: &mut WatchPartyRole,
    clock: &MasterClock,
    event_tx: &Sender<UiEvent>,
) -> bool {
    let WatchPartyRole::Host {
        upnp_rx,
        upnp_guard,
        last_upnp_error,
        last_upnp_poll,
        upnp_port,
        ..
    } = party_role
    else {
        return false;
    };

    if let Some(rx) = upnp_rx.as_ref() {
        match rx.try_recv() {
            Ok((guard, status)) => {
                *upnp_guard = guard;
                *last_upnp_error = None;
                *last_upnp_poll = Instant::now();
                let port = *upnp_port;
                *upnp_rx = None;

                let wall_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let current_pts = clock.current_pts(Instant::now()).max(0.0) as u64;

                match status {
                    UpnpStatus::Active { external_ip, port } => {
                        let proto = upnp_guard
                            .as_ref()
                            .map(|g| g.protocol().name())
                            .unwrap_or("UPnP");
                        let upnp_msg = format!(
                            "🌐 {proto} Port Forwarded: {}:{}",
                            external_ip.as_deref().unwrap_or("WAN"),
                            port
                        );
                        let upnp_rec = ChatRecord::new_text(
                            wall_ms,
                            current_pts,
                            [0u8; 16],
                            "System".to_string(),
                            &upnp_msg,
                        );
                        let _ = event_tx.send(UiEvent::NewChatRecord(upnp_rec));
                        let _ = event_tx.send(UiEvent::UpnpStatusUpdated {
                            is_mapped: true,
                            external_ip,
                            port,
                            message: format!("{proto} port mapped successfully"),
                        });
                    }
                    UpnpStatus::Disabled { reason } => {
                        let _ = event_tx.send(UiEvent::UpnpStatusUpdated {
                            is_mapped: false,
                            external_ip: None,
                            port,
                            message: reason,
                        });
                    }
                }
                return true;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                let port = *upnp_port;
                *upnp_rx = None;
                let _ = event_tx.send(UiEvent::UpnpStatusUpdated {
                    is_mapped: false,
                    external_ip: None,
                    port,
                    message: "UPnP worker disconnected".to_string(),
                });
                return true;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }

    // Poll active lease guard periodically for background renewal failures (one-shot notice).
    let Some(guard) = upnp_guard.as_ref() else {
        return false;
    };
    let now = Instant::now();
    if now.duration_since(*last_upnp_poll) < UPNP_ERROR_POLL_INTERVAL {
        return false;
    }
    *last_upnp_poll = now;

    match guard.last_error() {
        Some(err) => {
            let err_text = err.to_string();
            if last_upnp_error.as_deref() == Some(err_text.as_str()) {
                return false;
            }
            *last_upnp_error = Some(err_text.clone());

            let notice = format!(
                "⚠️ UPnP lease renewal failed (port {}): {err_text}",
                guard.port()
            );
            let wall_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let current_pts = clock.current_pts(now).max(0.0) as u64;
            let rec = ChatRecord::new_text(
                wall_ms,
                current_pts,
                [0u8; 16],
                "System".to_string(),
                &notice,
            );
            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
            let _ = event_tx.send(UiEvent::HudNotification {
                text: notice,
                timestamp: now,
            });
            let _ = event_tx.send(UiEvent::UpnpStatusUpdated {
                is_mapped: false,
                external_ip: guard.external_ip().map(str::to_string),
                port: guard.port(),
                message: format!("Lease renewal failed: {err_text}"),
            });
            true
        }
        None => {
            if last_upnp_error.take().is_some() {
                let notice = format!("🌐 UPnP lease renewal recovered (port {})", guard.port());
                let wall_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let current_pts = clock.current_pts(now).max(0.0) as u64;
                let rec = ChatRecord::new_text(
                    wall_ms,
                    current_pts,
                    [0u8; 16],
                    "System".to_string(),
                    &notice,
                );
                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                let _ = event_tx.send(UiEvent::HudNotification {
                    text: notice,
                    timestamp: now,
                });
                let _ = event_tx.send(UiEvent::UpnpStatusUpdated {
                    is_mapped: true,
                    external_ip: guard.external_ip().map(str::to_string),
                    port: guard.port(),
                    message: "Port mapping renewed".to_string(),
                });
                return true;
            }
            false
        }
    }
}
