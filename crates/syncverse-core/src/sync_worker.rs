//! Dedicated decoupled watch-party synchronization worker thread.
//!
//! Owns [`WatchPartyRole`] (`Host` / `Client`) on its own OS thread named
//! `"syncverse-sync-worker"` so RFC 5905 NTP probing, `T2`/`T3`/`T4` timestamps,
//! discrete PI PLL micro-speed steering, barrier commits, and DNS resolution never
//! stall behind FFmpeg demuxing, decoding, or seeking.
//!
//! When idle (`WatchPartyRole::None`), the worker blocks unconditionally on
//! [`std::sync::mpsc::Receiver::recv`] for **0 Hz wakeups / zero idle CPU**.
//! When active in a watch party, it uses an adaptive `recv_timeout(2ms)` cadence.

use std::collections::HashMap;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState};
use syncverse_sync::client::{ClientConnectionState, ConnectionEvent};
use syncverse_sync::{
    spawn_upnp_mapping, ClientNode, HostServer, PeerControlAction, PeerStatusPayload, PllZone,
    RoomCryptoSession, UpnpStatus,
};

use crate::error::CoreError;
use crate::sync_runtime::{broadcast_host_room_state, WatchPartyRole};

/// Resolves a `host:port` string via OS DNS, preferring an IPv4 socket address when both
/// IPv4 and IPv6 records are returned, and falling back to the first IPv6 address otherwise.
///
/// Must only be invoked on a dedicated helper thread (never on playback/UI threads).
pub(crate) fn resolve_socket_addr_prefer_ipv4(addr: &str) -> Result<SocketAddr, String> {
    addr.to_socket_addrs()
        .map_err(|e| e.to_string())
        .and_then(|iter| {
            let addrs: Vec<SocketAddr> = iter.collect();
            addrs
                .iter()
                .copied()
                .find(SocketAddr::is_ipv4)
                .or_else(|| addrs.into_iter().next())
                .ok_or_else(|| "DNS lookup returned no addresses".to_string())
        })
}

/// Adaptive poll cadence while a watch-party host or client role is active.
pub const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(2);

/// Interval between periodic host room-state broadcasts.
const HOST_STATE_BROADCAST_INTERVAL: Duration = Duration::from_millis(100);

/// Interval between host-initiated NTP RTT probes to connected clients.
const HOST_NTP_PROBE_INTERVAL: Duration = Duration::from_millis(250);

/// Interval between periodic peer-status UI snapshots when count is unchanged.
const PEER_STATUS_REFRESH_INTERVAL: Duration = Duration::from_millis(500);

/// Interval between client-side 5 Hz discrete PI PLL evaluations.
const CLIENT_PLL_INTERVAL: Duration = Duration::from_millis(200);

/// Interval between non-blocking checks of an active UPnP lease guard for renewal errors.
const UPNP_ERROR_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Maximum time the host waits for `BarrierReady` replies before force-committing.
const BARRIER_PREPARE_TIMEOUT: Duration = Duration::from_millis(250);

/// Commands accepted by the dedicated [`SyncWorkerHandle`].
pub enum SyncWorkerCommand {
    /// Starts hosting a watch-party room bound to `bind_addr`.
    Host {
        /// Local UDP bind address (e.g. `"127.0.0.1:0"` or `"[::]:18243"`).
        bind_addr: String,
        /// Human-readable room identifier.
        room: String,
        /// Local host display username.
        username: String,
        /// Optional shared ChaCha20-Poly1305 encryption session.
        crypto: Option<Arc<RoomCryptoSession>>,
        /// Whether to spawn asynchronous UPnP port-mapping discovery.
        enable_upnp: bool,
        /// Initial authoritative media PTS in milliseconds.
        media_pts_ms: u64,
        /// Initial target playback speed ratio.
        target_speed: f64,
        /// Whether initial room playback is paused.
        paused: bool,
    },
    /// Connects immediately to an already-resolved host [`SocketAddr`].
    Connect {
        /// Resolved remote host UDP socket address.
        server_addr: SocketAddr,
        /// Human-readable room identifier.
        room: String,
        /// Local client display username.
        username: String,
        /// Fallback host display username before peer status arrives.
        host_username: String,
        /// Preferred client identifier.
        client_id: u32,
        /// Optional shared ChaCha20-Poly1305 encryption session.
        crypto: Option<Arc<RoomCryptoSession>>,
    },
    /// Resolves `addr` off the playback/UI thread and then connects to the resolved address.
    ResolveAndConnect {
        /// Hostname or IP:port string to resolve asynchronously.
        addr: String,
        /// Human-readable room identifier.
        room: String,
        /// Local client display username.
        username: String,
        /// Fallback host display username before peer status arrives.
        host_username: String,
        /// Preferred client identifier.
        client_id: u32,
        /// Optional shared ChaCha20-Poly1305 encryption session.
        crypto: Option<Arc<RoomCryptoSession>>,
    },
    /// Cleanly leaves the current watch party and returns to idle zero-CPU solo mode.
    Disconnect,
    /// Updates authoritative host media timeline state (ignored when not hosting).
    SetMediaState {
        /// Authoritative media presentation timestamp in milliseconds.
        ref_media_pts_ms: u64,
        /// Target playback speed ratio.
        target_speed: f64,
        /// Whether playback is currently paused.
        paused: bool,
    },
    /// Broadcasts (as host) or sends to host (as client) a chat payload.
    SendChat {
        /// Wire-encoded chat payload bytes.
        payload: Vec<u8>,
        /// Associated media presentation timestamp in milliseconds.
        media_pts_ms: u64,
    },
    /// Broadcasts (as host) or sends to host (as client) local peer media status.
    SendPeerStatus {
        /// Whether local media is loaded.
        has_media: bool,
        /// Whether the local user is ready to watch.
        is_ready: bool,
        /// Loaded media duration in milliseconds.
        duration_ms: u64,
        /// Loaded media file size in bytes.
        file_size_bytes: u64,
        /// Loaded media file basename.
        filename: String,
        /// SHA-256 fingerprint hash of the loaded media.
        media_hash: [u8; 32],
    },
    /// Sends a bidirectional [`PeerControlAction`] from client to host.
    SendPeerControl {
        /// Control action to send.
        action: PeerControlAction,
        /// Associated media PTS in milliseconds.
        media_pts_ms: u64,
        /// Playback speed rate parameter.
        rate: f64,
    },
    /// Initiates a two-phase barrier-synchronized unpause (host only).
    InitiateBarrier {
        /// Pre-roll decode budget in milliseconds.
        preroll_budget_ms: u32,
    },
    /// Cleanly stops the sync worker thread.
    Shutdown,
}

/// Events emitted by the dedicated [`SyncWorkerHandle`] to the coordinator/UI.
#[derive(Debug, Clone)]
pub enum SyncWorkerEvent {
    /// Asynchronous DNS resolution succeeded for a [`SyncWorkerCommand::ResolveAndConnect`].
    DnsResolved {
        /// Original address string submitted by the caller.
        input: String,
        /// Resolved socket address selected for connection.
        addr: SocketAddr,
    },
    /// Asynchronous DNS resolution or socket connect failed.
    ConnectFailed {
        /// Original target address string.
        target: String,
        /// Human-readable failure reason.
        reason: String,
    },
    /// Host socket bound or client handshake completed.
    Connected {
        /// `true` when operating as the room host; `false` when connected as a client.
        is_host: bool,
        /// Local bound UDP socket address.
        local_addr: SocketAddr,
        /// Remote host socket address (for clients).
        remote_addr: Option<SocketAddr>,
    },
    /// Watch-party session ended and the worker returned to idle solo mode.
    Disconnected {
        /// Reason for disconnection.
        reason: String,
    },
    /// Client received a newer authoritative room state broadcast from the host.
    RoomStateReceived {
        /// Reference media PTS in milliseconds.
        ref_media_pts_ms: u64,
        /// Commanded target playback speed ratio.
        target_speed: f64,
        /// Whether room playback is paused.
        is_paused: bool,
        /// Authoritative room state sequence number.
        seq: u64,
    },
    /// Inbound chat payload received from the host or a peer.
    ChatReceived {
        /// Raw wire chat payload bytes.
        payload: Vec<u8>,
        /// Chat sequence number from the wire packet.
        sequence: u32,
        /// Associated media presentation timestamp in milliseconds.
        media_pts_ms: u64,
    },
    /// Two-phase barrier unpause is committed and scheduled for simultaneous start.
    BarrierCommitReady {
        /// Scheduled unpause timestamp in milliseconds (server time on host, local time on client).
        target_unpause_ms: u64,
        /// `true` when emitted by the host, `false` when emitted by a client.
        is_host: bool,
    },
    /// Updated NTP RTT / clock offset telemetry.
    NtpUpdated {
        /// Measured RTT in milliseconds.
        rtt_ms: u64,
        /// Filtered clock offset in milliseconds (client only).
        offset_ms: Option<f64>,
        /// Number of accepted NTP samples (client) or connected clients (host).
        accepted_count: usize,
    },
    /// Snapshot of connected peer media statuses.
    PeerStatusUpdated {
        /// Current list of peer status payloads.
        statuses: Vec<PeerStatusPayload>,
    },
    /// Asynchronous UPnP port-mapping status update.
    UpnpUpdated {
        /// Whether a UPnP mapping is currently active.
        is_mapped: bool,
        /// External WAN IP address if reported by the gateway.
        external_ip: Option<String>,
        /// Mapped UDP port number.
        port: u16,
        /// Human-readable status detail.
        message: String,
    },
    /// Recoverable operational error reported by the sync worker.
    Error {
        /// Human-readable error message.
        message: String,
    },
}

/// Internal message delivered on the worker's single command channel so DNS
/// completions wake an idle worker blocked in `recv()` without polling.
enum WorkerMsg {
    Cmd(SyncWorkerCommand),
    DnsDone {
        generation: u64,
        input: String,
        result: Result<SocketAddr, String>,
        room: String,
        username: String,
        host_username: String,
        client_id: u32,
        crypto: Option<Arc<RoomCryptoSession>>,
    },
}

/// Client-only runtime tracking state kept local to the worker thread.
#[derive(Default)]
struct ClientTrackState {
    emitted_connected: bool,
    last_room_seq: u64,
    last_ntp_accepted: usize,
    last_emitted_barrier_ms: Option<u64>,
}

/// Owning handle to the dedicated `"syncverse-sync-worker"` OS thread.
///
/// Dropping this handle signals [`SyncWorkerCommand::Shutdown`] and joins the
/// worker thread cleanly so no background sockets or threads leak.
pub struct SyncWorkerHandle {
    cmd_tx: Sender<WorkerMsg>,
    event_rx: Receiver<SyncWorkerEvent>,
    active: Arc<AtomicBool>,
    clock: Arc<MasterClock>,
    join_handle: Option<JoinHandle<()>>,
}

impl SyncWorkerHandle {
    /// Spawns the dedicated `"syncverse-sync-worker"` thread sharing `clock`.
    pub fn spawn(clock: Arc<MasterClock>) -> Result<Self, CoreError> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let active = Arc::new(AtomicBool::new(false));
        let active_worker = Arc::clone(&active);
        let clock_worker = Arc::clone(&clock);
        let dns_tx = cmd_tx.clone();

        let join_handle = thread::Builder::new()
            .name("syncverse-sync-worker".to_string())
            .spawn(move || {
                run_sync_worker(cmd_rx, dns_tx, event_tx, clock_worker, active_worker);
            })
            .map_err(|e| CoreError::Runtime(format!("failed to spawn sync worker thread: {e}")))?;

        Ok(Self {
            cmd_tx,
            event_rx,
            active,
            clock,
            join_handle: Some(join_handle),
        })
    }

    /// Sends a [`SyncWorkerCommand`] to the background worker without blocking.
    pub fn send(&self, cmd: SyncWorkerCommand) -> Result<(), CoreError> {
        self.cmd_tx
            .send(WorkerMsg::Cmd(cmd))
            .map_err(|_| CoreError::Runtime("sync worker command channel closed".to_string()))
    }

    /// Non-blocking poll for the next [`SyncWorkerEvent`].
    pub fn try_recv_event(&self) -> Result<SyncWorkerEvent, TryRecvError> {
        self.event_rx.try_recv()
    }

    /// Waits up to `timeout` for the next [`SyncWorkerEvent`].
    pub fn recv_event_timeout(&self, timeout: Duration) -> Result<SyncWorkerEvent, RecvTimeoutError> {
        self.event_rx.recv_timeout(timeout)
    }

    /// Returns a lock-free snapshot of whether a watch-party role is currently active.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Returns the shared [`MasterClock`] reference used by this worker.
    #[inline]
    pub fn clock(&self) -> &Arc<MasterClock> {
        &self.clock
    }

    /// Requests shutdown and joins the worker thread immediately.
    pub fn shutdown(&mut self) {
        if let Some(handle) = self.join_handle.take() {
            let _ = self.cmd_tx.send(WorkerMsg::Cmd(SyncWorkerCommand::Shutdown));
            let _ = handle.join();
        }
    }
}

impl Drop for SyncWorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_sync_worker(
    cmd_rx: Receiver<WorkerMsg>,
    dns_tx: Sender<WorkerMsg>,
    event_tx: Sender<SyncWorkerEvent>,
    clock: Arc<MasterClock>,
    active: Arc<AtomicBool>,
) {
    let mut party_role = WatchPartyRole::None;
    let mut client_track = ClientTrackState::default();
    let mut dns_generation: u64 = 0;

    loop {
        active.store(party_role.is_active(), Ordering::Release);

        // Zero idle CPU when solo: block indefinitely until a command or DNS completion arrives.
        let msg = if party_role.is_active() {
            match cmd_rx.recv_timeout(ACTIVE_POLL_INTERVAL) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match cmd_rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            }
        };

        if let Some(first_msg) = msg {
            if !handle_worker_msg(
                first_msg,
                &mut party_role,
                &mut client_track,
                &mut dns_generation,
                &dns_tx,
                &event_tx,
                &clock,
                &active,
            ) {
                break;
            }
            // Drain any additional queued commands before ticking sockets.
            let mut keep_running = true;
            while let Ok(next_msg) = cmd_rx.try_recv() {
                if !handle_worker_msg(
                    next_msg,
                    &mut party_role,
                    &mut client_track,
                    &mut dns_generation,
                    &dns_tx,
                    &event_tx,
                    &clock,
                    &active,
                ) {
                    keep_running = false;
                    break;
                }
            }
            if !keep_running {
                break;
            }
            active.store(party_role.is_active(), Ordering::Release);
        }

        let now = Instant::now();
        tick_party_role(&mut party_role, &mut client_track, &clock, &event_tx, now);
    }

    disconnect_role(&mut party_role, &mut client_track);
    active.store(false, Ordering::Release);
}

fn disconnect_role(party_role: &mut WatchPartyRole, client_track: &mut ClientTrackState) {
    match party_role {
        WatchPartyRole::Host { server, .. } => {
            server.close_room();
        }
        WatchPartyRole::Client { client, .. } => {
            client.leave();
        }
        WatchPartyRole::None => {}
    }
    *party_role = WatchPartyRole::None;
    *client_track = ClientTrackState::default();
}

#[allow(clippy::too_many_arguments)]
fn handle_worker_msg(
    msg: WorkerMsg,
    party_role: &mut WatchPartyRole,
    client_track: &mut ClientTrackState,
    dns_generation: &mut u64,
    dns_tx: &Sender<WorkerMsg>,
    event_tx: &Sender<SyncWorkerEvent>,
    clock: &Arc<MasterClock>,
    active: &Arc<AtomicBool>,
) -> bool {
    match msg {
        WorkerMsg::Cmd(cmd) => match cmd {
            SyncWorkerCommand::Host {
                bind_addr,
                room,
                username,
                crypto,
                enable_upnp,
                media_pts_ms,
                target_speed,
                paused,
            } => {
                *dns_generation = dns_generation.wrapping_add(1);
                disconnect_role(party_role, client_track);
                let bind_res = if let Some(port_str) = bind_addr.trim().strip_prefix(':') {
                    match port_str.parse::<u16>() {
                        Ok(port) => HostServer::bind_dual_stack(port),
                        Err(_) => HostServer::bind(&bind_addr),
                    }
                } else if let Ok(sa) = bind_addr.trim().parse::<SocketAddr>() {
                    if sa.ip().is_unspecified() {
                        HostServer::bind_dual_stack(sa.port())
                    } else {
                        HostServer::bind(sa)
                    }
                } else {
                    HostServer::bind(&bind_addr)
                };
                match bind_res {
                    Ok(mut server) => {
                        server.set_crypto(crypto.clone());
                        server.set_media_state(media_pts_ms, target_speed, paused);
                        let local_addr = match server.local_addr() {
                            Ok(addr) => addr,
                            Err(e) => {
                                let _ = event_tx.send(SyncWorkerEvent::Error {
                                    message: format!("host local_addr failed: {e}"),
                                });
                                return true;
                            }
                        };
                        let upnp_port = local_addr.port();
                        let upnp_rx = if enable_upnp {
                            Some(spawn_upnp_mapping(upnp_port))
                        } else {
                            None
                        };
                        let now = Instant::now();
                        *party_role = WatchPartyRole::Host {
                            server,
                            _room: room,
                            local_username: username,
                            client_names: HashMap::new(),
                            last_state_broadcast: now,
                            last_member_update: now,
                            last_peer_count: 0,
                            last_probe_sent: now,
                            upnp_rx,
                            upnp_guard: None,
                            last_upnp_error: None,
                            last_upnp_poll: now,
                            upnp_port,
                            _crypto: crypto,
                            pending_commit_unpause_ms: None,
                            barrier_committed: false,
                            room_sequence: 0,
                            lan_announcer: None,
                        };
                        let _ = event_tx.send(SyncWorkerEvent::Connected {
                            is_host: true,
                            local_addr,
                            remote_addr: None,
                        });
                    }
                    Err(e) => {
                        let _ = event_tx.send(SyncWorkerEvent::ConnectFailed {
                            target: bind_addr,
                            reason: e.to_string(),
                        });
                    }
                }
            }
            SyncWorkerCommand::Connect {
                server_addr,
                room,
                username,
                host_username,
                client_id,
                crypto,
            } => {
                *dns_generation = dns_generation.wrapping_add(1);
                connect_client_to_addr(
                    server_addr,
                    room,
                    username,
                    host_username,
                    client_id,
                    crypto,
                    party_role,
                    client_track,
                    event_tx,
                );
            }
            SyncWorkerCommand::ResolveAndConnect {
                addr,
                room,
                username,
                host_username,
                client_id,
                crypto,
            } => {
                *dns_generation = dns_generation.wrapping_add(1);
                let generation = *dns_generation;

                // Fast path: already a literal SocketAddr — avoid spawning a resolver thread.
                if let Ok(sock_addr) = addr.parse::<SocketAddr>() {
                    let _ = event_tx.send(SyncWorkerEvent::DnsResolved {
                        input: addr,
                        addr: sock_addr,
                    });
                    connect_client_to_addr(
                        sock_addr,
                        room,
                        username,
                        host_username,
                        client_id,
                        crypto,
                        party_role,
                        client_track,
                        event_tx,
                    );
                    return true;
                }

                // Slow path: run blocking DNS lookup on a short-lived helper thread.
                let tx = dns_tx.clone();
                let addr_clone = addr.clone();
                let spawn_res = thread::Builder::new()
                    .name("syncverse-dns-resolver".to_string())
                    .spawn(move || {
                        let result = resolve_socket_addr_prefer_ipv4(&addr_clone);
                        let _ = tx.send(WorkerMsg::DnsDone {
                            generation,
                            input: addr_clone,
                            result,
                            room,
                            username,
                            host_username,
                            client_id,
                            crypto,
                        });
                    });
                if let Err(e) = spawn_res {
                    let _ = event_tx.send(SyncWorkerEvent::ConnectFailed {
                        target: addr,
                        reason: format!("failed to spawn DNS resolver thread: {e}"),
                    });
                }
            }
            SyncWorkerCommand::Disconnect => {
                *dns_generation = dns_generation.wrapping_add(1);
                let was_active = party_role.is_active();
                disconnect_role(party_role, client_track);
                active.store(false, Ordering::Release);
                if was_active {
                    let _ = event_tx.send(SyncWorkerEvent::Disconnected {
                        reason: "Disconnected".to_string(),
                    });
                }
            }
            SyncWorkerCommand::SetMediaState {
                ref_media_pts_ms,
                target_speed,
                paused,
            } => {
                if let WatchPartyRole::Host {
                    server,
                    room_sequence,
                    ..
                } = party_role
                {
                    server.set_media_state(ref_media_pts_ms, target_speed, paused);
                    broadcast_host_room_state(server, room_sequence);
                }
            }
            SyncWorkerCommand::SendChat {
                payload,
                media_pts_ms,
            } => match party_role {
                WatchPartyRole::Host { server, .. } => {
                    if let Err(e) = server.broadcast_chat_message(&payload) {
                        let _ = event_tx.send(SyncWorkerEvent::Error {
                            message: format!("host chat broadcast failed: {e}"),
                        });
                    }
                }
                WatchPartyRole::Client { client, .. } => {
                    if let Err(e) = client.send_chat_message_with_pts(&payload, media_pts_ms) {
                        let _ = event_tx.send(SyncWorkerEvent::Error {
                            message: format!("client chat send failed: {e}"),
                        });
                    }
                }
                WatchPartyRole::None => {}
            },
            SyncWorkerCommand::SendPeerStatus {
                has_media,
                is_ready,
                duration_ms,
                file_size_bytes,
                filename,
                media_hash,
            } => match party_role {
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
                        filename,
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
                        &filename,
                        media_hash,
                    );
                }
                WatchPartyRole::None => {}
            },
            SyncWorkerCommand::SendPeerControl {
                action,
                media_pts_ms,
                rate,
            } => {
                if let WatchPartyRole::Client { client, .. } = party_role {
                    let _ = client.send_peer_control(action, media_pts_ms, rate);
                }
            }
            SyncWorkerCommand::InitiateBarrier { preroll_budget_ms } => {
                if let WatchPartyRole::Host {
                    server,
                    pending_commit_unpause_ms,
                    barrier_committed,
                    ..
                } = party_role
                {
                    let pts_ms = clock.current_pts_ms(Instant::now());
                    server.set_media_state(pts_ms, clock.speed(), true);
                    match server.prepare_barrier_unpause(preroll_budget_ms) {
                        Ok(target_ms) => {
                            *pending_commit_unpause_ms = Some(target_ms);
                            *barrier_committed = false;
                            // If no remote clients are connected, commit immediately.
                            if server.clients().is_empty() {
                                let _ = server.commit_barrier_unpause(target_ms);
                                *barrier_committed = true;
                                let _ = event_tx.send(SyncWorkerEvent::BarrierCommitReady {
                                    target_unpause_ms: target_ms,
                                    is_host: true,
                                });
                            }
                        }
                        Err(e) => {
                            let _ = event_tx.send(SyncWorkerEvent::Error {
                                message: format!("barrier prepare failed: {e}"),
                            });
                        }
                    }
                }
            }
            SyncWorkerCommand::Shutdown => return false,
        },
        WorkerMsg::DnsDone {
            generation,
            input,
            result,
            room,
            username,
            host_username,
            client_id,
            crypto,
        } => {
            // Discard stale DNS resolutions superseded by Disconnect or newer Connect commands.
            if generation != *dns_generation {
                return true;
            }
            match result {
                Ok(addr) => {
                    let _ = event_tx.send(SyncWorkerEvent::DnsResolved { input, addr });
                    connect_client_to_addr(
                        addr,
                        room,
                        username,
                        host_username,
                        client_id,
                        crypto,
                        party_role,
                        client_track,
                        event_tx,
                    );
                }
                Err(reason) => {
                    let _ = event_tx.send(SyncWorkerEvent::ConnectFailed {
                        target: input,
                        reason,
                    });
                }
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn connect_client_to_addr(
    server_addr: SocketAddr,
    room: String,
    username: String,
    host_username: String,
    client_id: u32,
    crypto: Option<Arc<RoomCryptoSession>>,
    party_role: &mut WatchPartyRole,
    client_track: &mut ClientTrackState,
    event_tx: &Sender<SyncWorkerEvent>,
) {
    disconnect_role(party_role, client_track);
    match ClientNode::bind_for_target(server_addr, client_id) {
        Ok(mut client) => {
            client.set_crypto(crypto.clone());
            client.begin_join(&username);
            let _ = client.send_ntp_probe();
            let _ = client.request_sync_snapshot();
            let now = Instant::now();
            *party_role = WatchPartyRole::Client {
                client,
                _room: room,
                local_username: username,
                host_username,
                last_probe_sent: now,
                last_member_update: now,
                last_peer_count: 0,
                _crypto: crypto,
                initial_sync_locked: false,
                last_pll_update: now,
            };
        }
        Err(e) => {
            let _ = event_tx.send(SyncWorkerEvent::ConnectFailed {
                target: server_addr.to_string(),
                reason: e.to_string(),
            });
        }
    }
}

fn tick_party_role(
    party_role: &mut WatchPartyRole,
    client_track: &mut ClientTrackState,
    clock: &Arc<MasterClock>,
    event_tx: &Sender<SyncWorkerEvent>,
    now: Instant,
) {
    match party_role {
        WatchPartyRole::None => {}
        WatchPartyRole::Host {
            server,
            last_state_broadcast,
            last_member_update,
            last_peer_count,
            last_probe_sent,
            upnp_rx,
            upnp_guard,
            last_upnp_error,
            last_upnp_poll,
            upnp_port,
            pending_commit_unpause_ms,
            barrier_committed,
            room_sequence,
            ..
        } => {
            while let Ok(Some(_)) = server.poll_and_process() {}
            server.tick_control_retransmits();
            let _ = server.flush_welcome_to_new_peers();

            for chat in server.poll_chat_messages() {
                let _ = event_tx.send(SyncWorkerEvent::ChatReceived {
                    payload: chat.payload,
                    sequence: chat.sequence,
                    media_pts_ms: chat.media_timestamp_ms,
                });
            }

            let peer_count = server.clients().len();
            if peer_count != *last_peer_count
                || now.duration_since(*last_member_update) >= PEER_STATUS_REFRESH_INTERVAL
            {
                *last_peer_count = peer_count;
                *last_member_update = now;
                let _ = event_tx.send(SyncWorkerEvent::PeerStatusUpdated {
                    statuses: server.peer_statuses(),
                });
            }

            if peer_count > 0 && now.duration_since(*last_probe_sent) >= HOST_NTP_PROBE_INTERVAL {
                *last_probe_sent = now;
                let _ = server.probe_all_clients_rtt();
                let _ = event_tx.send(SyncWorkerEvent::NtpUpdated {
                    rtt_ms: server.max_rtt_ms(),
                    offset_ms: None,
                    accepted_count: peer_count,
                });
            }

            // Suppress periodic ambient RoomStateBroadcast while a barrier unpause is pending
            // (including while `pending_commit_unpause_ms.is_some() && !*barrier_committed`).
            if pending_commit_unpause_ms.is_none()
                && now.duration_since(*last_state_broadcast) >= HOST_STATE_BROADCAST_INTERVAL
            {
                *last_state_broadcast = now;
                if !server.is_paused() && clock.is_playing() {
                    server.set_media_state(clock.current_pts_ms(now), clock.speed(), false);
                }
                broadcast_host_room_state(server, room_sequence);
            }

            if let Some(target_ms) = *pending_commit_unpause_ms {
                if !*barrier_committed
                    && (server.are_all_clients_ready()
                        || server.is_barrier_prepare_timed_out(BARRIER_PREPARE_TIMEOUT))
                {
                    let _ = server.commit_barrier_unpause(target_ms);
                    *barrier_committed = true;
                    let _ = event_tx.send(SyncWorkerEvent::BarrierCommitReady {
                        target_unpause_ms: target_ms,
                        is_host: true,
                    });
                }
                if *barrier_committed && server.check_scheduled_unpause() {
                    *pending_commit_unpause_ms = None;
                    *barrier_committed = false;
                    clock.set_state(now, PlaybackState::Playing);
                }
            }

            poll_upnp_events(
                upnp_rx,
                upnp_guard,
                last_upnp_error,
                last_upnp_poll,
                *upnp_port,
                event_tx,
                now,
            );
        }
        WatchPartyRole::Client {
            client,
            last_probe_sent,
            last_member_update,
            last_peer_count,
            last_pll_update,
            ..
        } => {
            client.set_local_pts_ms(clock.current_pts_ms(now));
            client.set_playing(clock.is_playing());
            client.tick();

            while let Ok(Some(_)) = client.poll_and_process() {}

            for ev in client.poll_connection_events() {
                match ev {
                    ConnectionEvent::StateChanged(ClientConnectionState::Connected) => {
                        if !client_track.emitted_connected {
                            client_track.emitted_connected = true;
                            if let Ok(local_addr) = client.local_addr() {
                                let _ = event_tx.send(SyncWorkerEvent::Connected {
                                    is_host: false,
                                    local_addr,
                                    remote_addr: Some(client.host_addr()),
                                });
                            }
                        }
                    }
                    ConnectionEvent::StateChanged(ClientConnectionState::Failed(reason)) => {
                        let _ = event_tx.send(SyncWorkerEvent::ConnectFailed {
                            target: client.host_addr().to_string(),
                            reason: reason.to_string(),
                        });
                    }
                    ConnectionEvent::LegacyHostFallback => {
                        if !client_track.emitted_connected {
                            client_track.emitted_connected = true;
                            if let Ok(local_addr) = client.local_addr() {
                                let _ = event_tx.send(SyncWorkerEvent::Connected {
                                    is_host: false,
                                    local_addr,
                                    remote_addr: Some(client.host_addr()),
                                });
                            }
                        }
                    }
                    ConnectionEvent::Rejoined { .. } | ConnectionEvent::StateChanged(_) => {}
                }
            }

            if let Some(rs) = client.latest_room_state() {
                if rs.seq != client_track.last_room_seq {
                    client_track.last_room_seq = rs.seq;
                    let _ = event_tx.send(SyncWorkerEvent::RoomStateReceived {
                        ref_media_pts_ms: rs.tau_ref_media_ms,
                        target_speed: rs.r_target,
                        is_paused: rs.is_paused,
                        seq: rs.seq,
                    });
                }
            }

            for chat in client.poll_chat_messages() {
                let _ = event_tx.send(SyncWorkerEvent::ChatReceived {
                    payload: chat.payload,
                    sequence: chat.sequence,
                    media_pts_ms: chat.media_timestamp_ms,
                });
            }

            let peer_count = client.peer_statuses().len();
            if peer_count != *last_peer_count
                || now.duration_since(*last_member_update) >= PEER_STATUS_REFRESH_INTERVAL
            {
                *last_peer_count = peer_count;
                *last_member_update = now;
                let statuses: Vec<PeerStatusPayload> =
                    client.peer_statuses().values().cloned().collect();
                let _ = event_tx.send(SyncWorkerEvent::PeerStatusUpdated { statuses });
            }

            let probe_interval = client
                .recommended_ntp_probe_interval()
                .min(Duration::from_millis(250));
            if now.duration_since(*last_probe_sent) >= probe_interval {
                *last_probe_sent = now;
                let _ = client.send_ntp_probe();
            }

            let accepted = client.ntp_accepted_count();
            if accepted > client_track.last_ntp_accepted {
                client_track.last_ntp_accepted = accepted;
                let _ = event_tx.send(SyncWorkerEvent::NtpUpdated {
                    rtt_ms: client.median_rtt_ms(),
                    offset_ms: client.filtered_offset_nanos().map(|ns| ns / 1_000_000.0),
                    accepted_count: accepted,
                });
            }

            let pll_dt = now.duration_since(*last_pll_update);
            if pll_dt >= CLIENT_PLL_INTERVAL {
                *last_pll_update = now;
                if clock.is_playing() && accepted > 0 {
                    if let Some(corr) = client.update_pll(pll_dt.as_secs_f64()) {
                        match corr.zone {
                            PllZone::HardSeek => {
                                if let Some(target) = corr.hard_seek_target {
                                    clock.seek_to(target as f64, now);
                                }
                            }
                            PllZone::MicroSpeed | PllZone::Deadband => {
                                clock.reanchor(now, corr.speed_multiplier);
                            }
                        }
                    }
                }
            }

            if let Some(target_ms) = client.scheduled_unpause_local_ms() {
                if client_track.last_emitted_barrier_ms != Some(target_ms) {
                    client_track.last_emitted_barrier_ms = Some(target_ms);
                    let _ = event_tx.send(SyncWorkerEvent::BarrierCommitReady {
                        target_unpause_ms: target_ms,
                        is_host: false,
                    });
                }
            }
            if client.check_scheduled_unpause() {
                client_track.last_emitted_barrier_ms = None;
                clock.set_state(now, PlaybackState::Playing);
            }
        }
    }
}

fn poll_upnp_events(
    upnp_rx: &mut Option<Receiver<(Option<syncverse_sync::UpnpMappingGuard>, UpnpStatus)>>,
    upnp_guard: &mut Option<syncverse_sync::UpnpMappingGuard>,
    last_upnp_error: &mut Option<String>,
    last_upnp_poll: &mut Instant,
    upnp_port: u16,
    event_tx: &Sender<SyncWorkerEvent>,
    now: Instant,
) {
    if let Some(rx) = upnp_rx.as_ref() {
        match rx.try_recv() {
            Ok((guard, status)) => {
                *upnp_guard = guard;
                *last_upnp_error = None;
                *last_upnp_poll = now;
                *upnp_rx = None;
                match status {
                    UpnpStatus::Active { external_ip, port } => {
                        let _ = event_tx.send(SyncWorkerEvent::UpnpUpdated {
                            is_mapped: true,
                            external_ip,
                            port,
                            message: "Port mapped successfully".to_string(),
                        });
                    }
                    UpnpStatus::Disabled { reason } => {
                        let _ = event_tx.send(SyncWorkerEvent::UpnpUpdated {
                            is_mapped: false,
                            external_ip: None,
                            port: upnp_port,
                            message: reason,
                        });
                    }
                }
                return;
            }
            Err(TryRecvError::Disconnected) => {
                *upnp_rx = None;
                let _ = event_tx.send(SyncWorkerEvent::UpnpUpdated {
                    is_mapped: false,
                    external_ip: None,
                    port: upnp_port,
                    message: "UPnP worker disconnected".to_string(),
                });
                return;
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    let Some(guard) = upnp_guard.as_ref() else {
        return;
    };
    if now.duration_since(*last_upnp_poll) < UPNP_ERROR_POLL_INTERVAL {
        return;
    }
    *last_upnp_poll = now;
    match guard.last_error() {
        Some(err) => {
            let err_text = err.to_string();
            if last_upnp_error.as_deref() == Some(err_text.as_str()) {
                return;
            }
            *last_upnp_error = Some(err_text.clone());
            let _ = event_tx.send(SyncWorkerEvent::UpnpUpdated {
                is_mapped: false,
                external_ip: guard.external_ip().map(str::to_string),
                port: guard.port(),
                message: format!("Lease renewal failed: {err_text}"),
            });
        }
        None => {
            if last_upnp_error.take().is_some() {
                let _ = event_tx.send(SyncWorkerEvent::UpnpUpdated {
                    is_mapped: true,
                    external_ip: guard.external_ip().map(str::to_string),
                    port: guard.port(),
                    message: "Port mapping renewed".to_string(),
                });
            }
        }
    }
}
