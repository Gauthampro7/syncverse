//! NAT mapping classification and UDP hole punching built on top of [`crate::stun`].
//!
//! # What this does
//!
//! * [`NatMux`] sits on the room's UDP socket. It recognises STUN responses, `SVPUNCH1`
//!   datagrams, and `SVREL1` opaque relay datagrams, routing them appropriately while passing
//!   direct room packets through with zero overhead. It is plugged in through the transport's
//!   datagram interceptor ([`NatMux::interceptor`]); for a socket nobody else reads, call
//!   [`NatMux::spawn_reader`].
//! * [`NatMux::detect`] asks two STUN servers from the same socket and classifies the mapping:
//!   the same public port from both servers is [`NatMapping::EndpointIndependent`] (hole
//!   punching can work), different ports is [`NatMapping::Symmetric`] (it cannot; use UPnP,
//!   NAT-PMP, manual port-forwarding, or the [`crate::relay`] UDP relay fallback).
//! * [`NatMux::punch`] is the hole puncher. Both peers call it with the other side's public
//!   endpoint at about the same time. Each sends `SVPUNCH1` probes every 50 ms for at most
//!   5 s and answers probes from the peer; it returns [`PunchOutcome::Established`] once an
//!   acknowledgement of its own probe arrives from the peer address.
//! * [`NatMux::start_keepalive`] refreshes the NAT mapping every 15 s.
//!
//! # Limits
//!
//! Direct hole punching needs both sides behind endpoint-independent mappings. If both sides are
//! behind symmetric NAT or CGNAT, direct punching fails and peers can fall back to an opaque
//! `SVREL1` UDP relay ([`crate::relay::RelayServer`]) via [`NatMux::set_relay`].
//! Behaviour on real routers is not verified by the in-tree tests, which use loopback
//! simulators of port-restricted NAT.
//!
//! # Wire format of punch datagrams
//!
//! `"SVPUNCH1"` (8 bytes) | kind (1 byte: 0 probe, 1 ack, 2 keep-alive) | 8-byte value.
//! For a probe the value is the sender's random nonce, for an ack it echoes the nonce of the
//! probe being acknowledged, for a keep-alive it is zero. Probes are answered only for peers
//! the caller has allowed (by calling [`NatMux::punch`] or [`NatMux::allow_peer`]), so a
//! random host on the Internet gets no reply from the room socket.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};

use crate::relay::{
    looks_like_relay, RelayClient, RelayError, RelayFrame, RelayFrameKind, RelayV2Frame,
    RelayV2FrameKind, RELAY_DEST_BROADCAST,
};
use crate::stun::{
    decode_binding_response, encode_binding_request, looks_like_stun, map_target_for_local,
    normalize_mapped_addr, peek_transaction_id, resolve_server_candidates, StunConfig, StunError,
    TransactionId,
};

/// Magic prefix of punch datagrams.
pub const PUNCH_MAGIC: &[u8; 8] = b"SVPUNCH1";

/// Length of every punch datagram: magic + kind + 8-byte value.
pub const PUNCH_DATAGRAM_LEN: usize = 17;

/// Interval between mapping keep-alive datagrams.
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);

const KIND_PROBE: u8 = 0;
const KIND_ACK: u8 = 1;
const KIND_KEEPALIVE: u8 = 2;

/// How the NAT maps one local socket towards different destinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatMapping {
    /// Not determined (no or only one STUN answer).
    Unknown,
    /// The socket already has the public address: no NAT in between.
    Open,
    /// Same public endpoint towards every server: hole punching is possible.
    EndpointIndependent,
    /// Public endpoint depends on the destination: hole punching will not work.
    Symmetric,
}

impl NatMapping {
    /// Whether UDP hole punching can be expected to work with this mapping on our side.
    pub fn punchable(self) -> bool {
        matches!(self, NatMapping::Open | NatMapping::EndpointIndependent)
    }

    /// One-line explanation for the UI.
    pub fn describe(self) -> &'static str {
        match self {
            NatMapping::Unknown => "NAT type unknown",
            NatMapping::Open => "No NAT: this machine is directly reachable",
            NatMapping::EndpointIndependent => {
                "Cone NAT: hole punching should work if the other side is also a cone NAT"
            }
            NatMapping::Symmetric => {
                "Symmetric NAT: hole punching will not work, use UPnP or port-forwarding"
            }
        }
    }
}

/// Coarse failure class of a STUN probe, matching the UI's error categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeFailure {
    /// No server answered.
    NoResponse,
    /// A server answered with something unusable.
    BadResponse,
    /// Local socket or name-resolution failure.
    Socket,
}

/// Maps a [`StunError`] onto the coarse [`ProbeFailure`] classes.
pub fn probe_failure(err: &StunError) -> ProbeFailure {
    match err {
        StunError::Timeout => ProbeFailure::NoResponse,
        StunError::Resolve | StunError::Random | StunError::Io(_) => ProbeFailure::Socket,
        _ => ProbeFailure::BadResponse,
    }
}

/// Result of [`NatMux::detect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NatReport {
    /// Mapping classification.
    pub mapping: NatMapping,
    /// Public endpoint as seen by the first answering server, if any.
    pub public_addr: Option<SocketAddr>,
    /// Public endpoint as seen by the second server, if it answered.
    pub second_addr: Option<SocketAddr>,
    /// First error seen, if the report is incomplete.
    pub error: Option<StunError>,
}

/// Classifies two mapped endpoints observed for one local socket.
///
/// `local` is the socket's own address when known; equal to the mapped address means no NAT.
pub fn classify_mapping(
    local: Option<SocketAddr>,
    first: SocketAddr,
    second: SocketAddr,
) -> NatMapping {
    if first.ip() != second.ip() || first.port() != second.port() {
        return NatMapping::Symmetric;
    }
    if local == Some(first) {
        NatMapping::Open
    } else {
        NatMapping::EndpointIndependent
    }
}

/// Timing of the hole puncher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PunchConfig {
    /// Gap between probes (default 50 ms).
    pub interval: Duration,
    /// Give up after this long (default 5 s).
    pub timeout: Duration,
}

impl Default for PunchConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_millis(50),
            timeout: Duration::from_secs(5),
        }
    }
}

/// Outcome of [`NatMux::punch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PunchOutcome {
    /// The peer acknowledged one of our probes: packets flow both ways to this address.
    Established(SocketAddr),
    /// No acknowledgement within the time limit.
    Timeout,
}

/// Actionable diagnostics captured during a [`NatMux::punch`] / [`NatMux::punch_with_diagnostics`] attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PunchDiagnostics {
    /// Total `SVPUNCH1` probe datagrams transmitted toward the peer.
    pub probes_sent: u32,
    /// Total `SVPUNCH1` probe datagrams received from the peer during the attempt.
    pub peer_probes_received: u32,
}

impl PunchDiagnostics {
    /// Returns a concise, actionable diagnostic message suitable for UI / logs when a punch times out.
    pub fn describe(&self) -> String {
        if self.peer_probes_received == 0 {
            format!(
                "sent {} probes, received 0 — symmetric NAT likely",
                self.probes_sent
            )
        } else {
            format!(
                "sent {} probes, received {} — peer probes arrived without ack (firewall or asymmetric NAT)",
                self.probes_sent, self.peer_probes_received
            )
        }
    }
}

impl std::fmt::Display for PunchDiagnostics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.describe())
    }
}

struct PunchWait {
    nonce: u64,
    tx: Sender<()>,
    peer_probes_received: u32,
}

struct StunWait {
    server: SocketAddr,
    tx: Sender<Result<SocketAddr, StunError>>,
}

/// Application payload delivered through [`NatMux`]'s app channel (either direct or
/// unwrapped from an inbound `SVREL1` relay frame).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppDatagram {
    /// Raw application payload bytes (unwrapped when `via_relay` is `true`).
    pub payload: Vec<u8>,
    /// Source UDP address (`relay_addr` when `via_relay` is `true`, otherwise direct peer address).
    pub from: SocketAddr,
    /// `true` when this datagram arrived encapsulated in a `SVREL1` relay frame.
    pub via_relay: bool,
}

#[derive(Default)]
struct MuxState {
    stun: HashMap<TransactionId, StunWait>,
    punch: HashMap<SocketAddr, PunchWait>,
    allowed: HashSet<SocketAddr>,
    last_punch_diagnostics: Option<PunchDiagnostics>,
    relay: Option<(SocketAddr, [u8; 16])>,
    app_tx: Option<Sender<AppDatagram>>,
}

struct MuxInner {
    socket: Arc<UdpSocket>,
    state: Mutex<MuxState>,
    consumed: AtomicU64,
}

impl MuxInner {
    fn state(&self) -> MutexGuard<'_, MuxState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Demultiplexer for STUN and punch datagrams on one UDP socket. Cheap to clone.
#[derive(Clone)]
pub struct NatMux {
    inner: Arc<MuxInner>,
}

fn random_u64() -> u64 {
    let mut b = [0u8; 8];
    // A failing system RNG is practically impossible; a zero nonce would only weaken matching.
    let _ = SystemRandom::new().fill(&mut b);
    u64::from_be_bytes(b)
}

fn punch_datagram(kind: u8, value: u64) -> [u8; PUNCH_DATAGRAM_LEN] {
    let mut out = [0u8; PUNCH_DATAGRAM_LEN];
    out[..8].copy_from_slice(PUNCH_MAGIC);
    out[8] = kind;
    out[9..].copy_from_slice(&value.to_be_bytes());
    out
}

/// The keep-alive datagram (consumed by the peer's [`NatMux`], ignored by the wire parser).
///
/// Exposed so the room heartbeat can double as mapping keep-alive if the caller prefers.
pub fn keepalive_datagram() -> [u8; PUNCH_DATAGRAM_LEN] {
    punch_datagram(KIND_KEEPALIVE, 0)
}

/// Whether a datagram carries the `SVPUNCH1` magic.
pub fn looks_like_punch(data: &[u8]) -> bool {
    data.len() >= PUNCH_MAGIC.len() && &data[..8] == PUNCH_MAGIC
}

impl NatMux {
    /// Wraps a socket. The socket is shared, not owned exclusively.
    pub fn new(socket: Arc<UdpSocket>) -> Self {
        Self {
            inner: Arc::new(MuxInner {
                socket,
                state: Mutex::new(MuxState::default()),
                consumed: AtomicU64::new(0),
            }),
        }
    }

    /// Wraps a duplicate handle of `socket` (same underlying socket, same NAT mapping).
    pub fn from_socket(socket: &UdpSocket) -> io::Result<Self> {
        Ok(Self::new(Arc::new(socket.try_clone()?)))
    }

    /// Number of STUN and punch datagrams consumed so far.
    pub fn consumed_count(&self) -> u64 {
        self.inner.consumed.load(Ordering::Relaxed)
    }

    /// Builds the closure for the transport's datagram interceptor
    /// (`FnMut(&[u8], SocketAddr) -> bool`, true = consumed, not parsed as a room packet).
    pub fn interceptor(&self) -> impl FnMut(&[u8], SocketAddr) -> bool + Send + 'static {
        let mux = self.clone();
        move |data, from| mux.handle_datagram(data, from)
    }

    /// Offers one received datagram to the mux. Returns `true` if it was a STUN, punch, or
    /// `SVREL1` relay datagram (consumed by the mux), or `false` for direct room packets
    /// with zero lock or allocation overhead.
    pub fn handle_datagram(&self, data: &[u8], from: SocketAddr) -> bool {
        if looks_like_punch(data) {
            self.inner.consumed.fetch_add(1, Ordering::Relaxed);
            self.handle_punch(data, from);
            return true;
        }
        if looks_like_stun(data) {
            self.inner.consumed.fetch_add(1, Ordering::Relaxed);
            self.handle_stun(data, from);
            return true;
        }
        if looks_like_relay(data) {
            self.inner.consumed.fetch_add(1, Ordering::Relaxed);
            self.handle_relay(data, from);
            return true;
        }
        false
    }

    /// Zero-copy inline demultiplexer for a received UDP datagram.
    ///
    /// - STUN and `SVPUNCH1` control datagrams are handled internally and return `None`.
    /// - `SVREL1` relay `Data` datagrams matching the configured `(relay_addr, room_token)`
    ///   return `Some((unwrapped_payload, relay_addr, true))`.
    /// - Malformed, non-data, or unexpected-source `SVREL1` datagrams return `None`.
    /// - Direct application datagrams (e.g. `SPNT`) pass through untouched as
    ///   `Some((data, from, false))` with zero locks and zero allocations.
    pub fn demux_datagram<'a>(
        &self,
        data: &'a [u8],
        from: SocketAddr,
    ) -> Option<(&'a [u8], SocketAddr, bool)> {
        if looks_like_punch(data) {
            self.inner.consumed.fetch_add(1, Ordering::Relaxed);
            self.handle_punch(data, from);
            return None;
        }
        if looks_like_stun(data) {
            self.inner.consumed.fetch_add(1, Ordering::Relaxed);
            self.handle_stun(data, from);
            return None;
        }
        if looks_like_relay(data) {
            self.inner.consumed.fetch_add(1, Ordering::Relaxed);
            let (room_token, payload) = match RelayV2Frame::decode_slice(data) {
                Ok((RelayV2FrameKind::Data, token, _sender_id, _dest_id, payload)) => {
                    (token, payload)
                }
                Ok(_) => return None,
                Err(_) => {
                    let (kind, token, payload) = RelayFrame::decode_slice(data).ok()?;
                    if kind != RelayFrameKind::Data {
                        return None;
                    }
                    (token, payload)
                }
            };
            let norm_from = normalize_mapped_addr(from);
            let (relay_addr, expected_token) = self.inner.state().relay?;
            if room_token == expected_token && normalize_mapped_addr(relay_addr) == norm_from {
                return Some((payload, relay_addr, true));
            }
            return None;
        }
        Some((data, from, false))
    }

    /// Configures or clears the fallback `SVREL1` UDP relay endpoint and 16-byte room token.
    pub fn set_relay(&self, relay: Option<(SocketAddr, [u8; 16])>) {
        self.inner.state().relay = relay;
    }

    /// Returns the currently configured `(relay_addr, room_token)`, if any.
    pub fn relay(&self) -> Option<(SocketAddr, [u8; 16])> {
        self.inner.state().relay
    }

    /// Installs and returns a receiver channel for inbound application datagrams delivered
    /// by [`NatMux::spawn_reader`] (both direct datagrams and unwrapped `SVREL1` payloads)
    /// or unwrapped `SVREL1` payloads seen by [`NatMux::handle_datagram`].
    pub fn subscribe_app_channel(&self) -> Receiver<AppDatagram> {
        let (tx, rx) = mpsc::channel();
        self.inner.state().app_tx = Some(tx);
        rx
    }

    /// Sends an `SVREL2` registration / keep-alive datagram to the configured relay server.
    pub fn send_relay_register(&self) -> Result<usize, RelayError> {
        let (relay_addr, room_token) = self
            .inner
            .state()
            .relay
            .ok_or(RelayError::NotConfigured)?;
        let target = self.map_relay_target(relay_addr);
        let client = RelayClient::new(target, room_token);
        client.send_register_v2(&self.inner.socket)
    }

    /// Encapsulates `payload` inside an `SVREL2` broadcast `Data` frame and transmits it to the
    /// configured relay server over this mux's UDP socket.
    pub fn send_via_relay(&self, payload: &[u8]) -> Result<usize, RelayError> {
        let (relay_addr, room_token) = self
            .inner
            .state()
            .relay
            .ok_or(RelayError::NotConfigured)?;
        let target = self.map_relay_target(relay_addr);
        let client = RelayClient::new(target, room_token);
        client.send_data_v2(&self.inner.socket, RELAY_DEST_BROADCAST, payload)
    }

    fn map_relay_target(&self, relay_addr: SocketAddr) -> SocketAddr {
        self.inner
            .socket
            .local_addr()
            .ok()
            .and_then(|local| map_target_for_local(relay_addr, &local))
            .unwrap_or(relay_addr)
    }

    fn handle_relay(&self, data: &[u8], from: SocketAddr) {
        let (room_token, payload) = match RelayV2Frame::decode_slice(data) {
            Ok((RelayV2FrameKind::Data, token, _sender_id, _dest_id, payload)) => (token, payload),
            Ok(_) => return,
            Err(_) => {
                let Ok((kind, token, payload)) = RelayFrame::decode_slice(data) else {
                    return;
                };
                if kind != RelayFrameKind::Data {
                    return;
                }
                (token, payload)
            }
        };
        let norm_from = normalize_mapped_addr(from);
        let mut state = self.inner.state();
        let Some((relay_addr, expected_token)) = state.relay else {
            return;
        };
        if room_token != expected_token || normalize_mapped_addr(relay_addr) != norm_from {
            return;
        }
        if let Some(tx) = state.app_tx.as_ref() {
            if tx
                .send(AppDatagram {
                    payload: payload.to_vec(),
                    from: relay_addr,
                    via_relay: true,
                })
                .is_err()
            {
                state.app_tx = None;
            }
        }
    }

    fn forward_direct_to_app(&self, data: &[u8], from: SocketAddr) {
        let mut state = self.inner.state();
        if let Some(tx) = state.app_tx.as_ref() {
            if tx
                .send(AppDatagram {
                    payload: data.to_vec(),
                    from: normalize_mapped_addr(from),
                    via_relay: false,
                })
                .is_err()
            {
                state.app_tx = None;
            }
        }
    }

    fn handle_stun(&self, data: &[u8], from: SocketAddr) {
        let Some(txid) = peek_transaction_id(data) else {
            return;
        };
        let norm_from = normalize_mapped_addr(from);
        let state = self.inner.state();
        if let Some(wait) = state.stun.get(&txid) {
            if normalize_mapped_addr(wait.server) == norm_from {
                let _ = wait.tx.send(decode_binding_response(data, Some(&txid)));
            }
        }
    }

    fn handle_punch(&self, data: &[u8], from: SocketAddr) {
        if data.len() != PUNCH_DATAGRAM_LEN {
            return;
        }
        let kind = data[8];
        let mut value = [0u8; 8];
        value.copy_from_slice(&data[9..]);
        let value = u64::from_be_bytes(value);
        let norm_from = normalize_mapped_addr(from);
        let mut state = self.inner.state();
        if !state.allowed.contains(&norm_from) {
            return;
        }
        match kind {
            KIND_PROBE => {
                if let Some(wait) = state.punch.get_mut(&norm_from) {
                    wait.peer_probes_received = wait.peer_probes_received.saturating_add(1);
                }
                // Reply to raw `from` so the address family matches the bound socket (e.g. `[::ffff:...]`).
                let _ = self
                    .inner
                    .socket
                    .send_to(&punch_datagram(KIND_ACK, value), from);
            }
            KIND_ACK => {
                if let Some(wait) = state.punch.get(&norm_from) {
                    if wait.nonce == value {
                        let _ = wait.tx.send(());
                    }
                }
            }
            _ => {}
        }
    }

    /// Lets the mux answer punch probes coming from `peer` (also done by [`NatMux::punch`]).
    pub fn allow_peer(&self, peer: SocketAddr) {
        self.inner.state().allowed.insert(normalize_mapped_addr(peer));
    }

    /// Stops answering probes from `peer`.
    pub fn forget_peer(&self, peer: SocketAddr) {
        self.inner.state().allowed.remove(&normalize_mapped_addr(peer));
    }

    /// Sends one Binding request to `server` from the room socket and waits for the answer.
    ///
    /// When the room socket is bound on dual-stack `[::]:port`, IPv4 `server` targets are
    /// transparently mapped to IPv4-mapped IPv6 (`[::ffff:a.b.c.d]:port`).
    ///
    /// Contacts `server`: the caller must only call this on a user action.
    pub fn stun_binding(
        &self,
        server: SocketAddr,
        cfg: &StunConfig,
    ) -> Result<SocketAddr, StunError> {
        let target = self
            .inner
            .socket
            .local_addr()
            .ok()
            .and_then(|local| map_target_for_local(server, &local))
            .unwrap_or(server);
        let txid = TransactionId::random()?;
        let (tx, rx) = mpsc::channel();
        self.inner
            .state()
            .stun
            .insert(txid, StunWait { server: target, tx });
        let request = encode_binding_request(&txid);
        let mut result = Err(StunError::Timeout);
        let mut wait = cfg.rto;
        for _ in 0..cfg.attempts.max(1) {
            if let Err(e) = self.inner.socket.send_to(&request, target) {
                // ICMP errors of earlier datagrams can surface here; retry on those.
                if e.kind() != io::ErrorKind::ConnectionRefused {
                    result = Err(e.into());
                    break;
                }
            }
            match rx.recv_timeout(wait) {
                Ok(answer) => {
                    result = answer.map(normalize_mapped_addr);
                    break;
                }
                Err(_) => {
                    // RFC 8489 section 7.2.1: double retransmission interval on each attempt
                    wait = wait.saturating_mul(2);
                    continue;
                }
            }
        }
        self.inner.state().stun.remove(&txid);
        result
    }

    /// Resolves STUN server names and classifies the NAT mapping. Contacts the servers.
    ///
    /// On dual-stack `[::]:port` sockets, resolves both IPv6 (`AAAA`) and IPv4 (`A`) records per
    /// server and falls back to IPv4-mapped IPv6 (`[::ffff:a.b.c.d]:port`) when IPv6 is
    /// unreachable (e.g. IPv4-only ISPs). At most one successful binding is accepted per named
    /// server so dual-stack servers never compare an IPv6 answer against an IPv4 answer.
    pub fn detect_named(&self, servers: &[&str], cfg: &StunConfig) -> NatReport {
        let local = self
            .inner
            .socket
            .local_addr()
            .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
        let mut answers: Vec<SocketAddr> = Vec::new();
        let mut first_answering_server: Option<SocketAddr> = None;
        let mut error = None;

        for s in servers {
            if answers.len() >= 2 {
                break;
            }
            let mut candidates = match resolve_server_candidates(s, &local) {
                Ok(c) => c,
                Err(e) => {
                    error.get_or_insert(e);
                    continue;
                }
            };
            // Once we have a first answer, prioritize candidates matching that answer's effective
            // IP family (IPv4 vs native IPv6) so we compare apples to apples and avoid re-probing
            // an unreachable IPv6 path on subsequent servers.
            if let Some(first_mapped) = answers.first() {
                let want_v4 = first_mapped.is_ipv4();
                candidates.sort_by_key(|c| usize::from(normalize_mapped_addr(*c).is_ipv4() != want_v4));
            }
            for cand in candidates {
                match self.stun_binding(cand, cfg) {
                    Ok(mapped) => {
                        if first_answering_server.is_none() {
                            first_answering_server = Some(cand);
                        }
                        answers.push(mapped);
                        break;
                    }
                    Err(e) => {
                        error.get_or_insert(e);
                    }
                }
            }
        }

        let local_ep = self.local_endpoint(first_answering_server);
        match answers.as_slice() {
            [a, b] => NatReport {
                mapping: classify_mapping(local_ep, *a, *b),
                public_addr: Some(*a),
                second_addr: Some(*b),
                error: None,
            },
            [a] => NatReport {
                mapping: NatMapping::Unknown,
                public_addr: Some(*a),
                second_addr: None,
                error,
            },
            _ => NatReport {
                mapping: NatMapping::Unknown,
                public_addr: None,
                second_addr: None,
                error: error.or(Some(StunError::Timeout)),
            },
        }
    }

    /// Queries STUN servers from this socket until two succeed (falling back to 3rd+ servers)
    /// and classifies the mapping.
    ///
    /// Contacts the servers: the caller must only call this on a user action.
    pub fn detect(&self, servers: &[SocketAddr], cfg: &StunConfig) -> NatReport {
        let mut answers: Vec<SocketAddr> = Vec::new();
        let mut first_answering_server: Option<SocketAddr> = None;
        let mut error = None;
        for server in servers {
            if answers.len() >= 2 {
                break;
            }
            match self.stun_binding(*server, cfg) {
                Ok(a) => {
                    if first_answering_server.is_none() {
                        first_answering_server = Some(*server);
                    }
                    answers.push(a);
                }
                Err(e) => {
                    error.get_or_insert(e);
                }
            }
        }
        let local = self.local_endpoint(first_answering_server.or_else(|| servers.first().copied()));
        match answers.as_slice() {
            [a, b] => NatReport {
                mapping: classify_mapping(local, *a, *b),
                public_addr: Some(*a),
                second_addr: Some(*b),
                error: None,
            },
            [a] => NatReport {
                mapping: NatMapping::Unknown,
                public_addr: Some(*a),
                second_addr: None,
                error,
            },
            _ => NatReport {
                mapping: NatMapping::Unknown,
                public_addr: None,
                second_addr: None,
                error: error.or(Some(StunError::Timeout)),
            },
        }
    }

    /// Best guess of the socket's own endpoint with a concrete IP (to detect "no NAT").
    fn local_endpoint(&self, toward: Option<SocketAddr>) -> Option<SocketAddr> {
        let local = self.inner.socket.local_addr().ok()?;
        if !local.ip().is_unspecified() {
            return Some(normalize_mapped_addr(local));
        }
        let target = normalize_mapped_addr(toward?);
        let probe = UdpSocket::bind(if target.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })
        .ok()?;
        // connect() on UDP only selects a route; no packet is sent.
        probe.connect(target).ok()?;
        let ip: IpAddr = normalize_mapped_addr(probe.local_addr().ok()?).ip();
        Some(SocketAddr::new(ip, local.port()))
    }

    /// Punches towards `peer`; both sides must call this with each other's public endpoint.
    ///
    /// Blocks up to `cfg.timeout`. Probes go out every `cfg.interval`. Afterwards the peer
    /// stays allowed so late probes from the other side are still answered; call
    /// [`NatMux::forget_peer`] to stop that.
    ///
    /// Diagnostics from the attempt are stored and can be inspected via
    /// [`NatMux::last_punch_diagnostics`] or obtained directly via [`NatMux::punch_with_diagnostics`].
    pub fn punch(&self, peer: SocketAddr, cfg: &PunchConfig) -> PunchOutcome {
        self.punch_with_diagnostics(peer, cfg).0
    }

    /// Punches towards `peer` and returns both the [`PunchOutcome`] and [`PunchDiagnostics`]
    /// (probe counts sent and received) for actionable timeout diagnostics.
    pub fn punch_with_diagnostics(
        &self,
        peer: SocketAddr,
        cfg: &PunchConfig,
    ) -> (PunchOutcome, PunchDiagnostics) {
        let norm_peer = normalize_mapped_addr(peer);
        let target = self
            .inner
            .socket
            .local_addr()
            .ok()
            .and_then(|local| map_target_for_local(norm_peer, &local))
            .unwrap_or(peer);
        let nonce = random_u64();
        let (tx, rx) = mpsc::channel();
        {
            let mut state = self.inner.state();
            state.allowed.insert(norm_peer);
            state.punch.insert(
                norm_peer,
                PunchWait {
                    nonce,
                    tx,
                    peer_probes_received: 0,
                },
            );
        }
        let probe = punch_datagram(KIND_PROBE, nonce);
        let deadline = Instant::now() + cfg.timeout;
        let mut outcome = PunchOutcome::Timeout;
        let mut probes_sent = 0u32;
        while Instant::now() < deadline {
            // Send errors (e.g. ICMP unreachable echoes) are expected while the peer is not ready.
            let _ = self.inner.socket.send_to(&probe, target);
            probes_sent = probes_sent.saturating_add(1);
            if rx.recv_timeout(cfg.interval).is_ok() {
                outcome = PunchOutcome::Established(peer);
                break;
            }
        }
        let peer_probes_received = {
            let mut state = self.inner.state();
            let received = state
                .punch
                .remove(&norm_peer)
                .map(|w| w.peer_probes_received)
                .unwrap_or(0);
            state.last_punch_diagnostics = Some(PunchDiagnostics {
                probes_sent,
                peer_probes_received: received,
            });
            received
        };
        (
            outcome,
            PunchDiagnostics {
                probes_sent,
                peer_probes_received,
            },
        )
    }

    /// Returns the [`PunchDiagnostics`] from the most recent punch attempt on this mux, if any.
    pub fn last_punch_diagnostics(&self) -> Option<PunchDiagnostics> {
        self.inner.state().last_punch_diagnostics
    }

    /// Starts a thread that sends a keep-alive datagram to `peer` every `interval`
    /// (use [`KEEPALIVE_INTERVAL`] normally). Dropping the handle stops it.
    pub fn start_keepalive(&self, peer: SocketAddr, interval: Duration) -> KeepAlive {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_thread = Arc::clone(&stop);
        let socket = Arc::clone(&self.inner.socket);
        let target = self
            .inner
            .socket
            .local_addr()
            .ok()
            .and_then(|local| map_target_for_local(peer, &local))
            .unwrap_or(peer);
        let handle = std::thread::Builder::new()
            .name("syncverse-nat-keepalive".to_string())
            .spawn(move || {
                let (flag, cv) = &*stop_thread;
                let mut stopped = flag.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    let _ = socket.send_to(&keepalive_datagram(), target);
                    let (guard, _) = cv
                        .wait_timeout(stopped, interval)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = guard;
                }
            })
            .ok();
        KeepAlive { stop, handle }
    }

    /// Starts a thread that reads the socket and feeds the mux. For sockets with no other
    /// reader (standalone STUN checks, tests). Do not use on a room socket the transport
    /// already reads: use [`NatMux::interceptor`] there.
    pub fn spawn_reader(&self) -> io::Result<ReaderGuard> {
        // Ensure blocking mode so set_read_timeout is honored instead of spinning at 100% CPU
        self.inner.socket.set_nonblocking(false)?;
        self.inner
            .socket
            .set_read_timeout(Some(Duration::from_millis(20)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let mux = self.clone();
        let handle = std::thread::Builder::new()
            .name("syncverse-nat-reader".to_string())
            .spawn(move || {
                let mut buf = [0u8; 4096];
                while !stop_thread.load(Ordering::Relaxed) {
                    if let Ok((n, from)) = mux.inner.socket.recv_from(&mut buf) {
                        let data = &buf[..n];
                        if !mux.handle_datagram(data, from) {
                            mux.forward_direct_to_app(data, from);
                        }
                    }
                }
            })?;
        Ok(ReaderGuard {
            stop,
            handle: Some(handle),
        })
    }
}

/// Keep-alive sender; stops when dropped.
pub struct KeepAlive {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        let (flag, cv) = &*self.stop;
        *flag.lock().unwrap_or_else(|e| e.into_inner()) = true;
        cv.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Reader thread started by [`NatMux::spawn_reader`]; stops when dropped.
pub struct ReaderGuard {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sa(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn classification_rules() {
        let a = sa("198.51.100.1:5000");
        assert_eq!(
            classify_mapping(None, a, a),
            NatMapping::EndpointIndependent
        );
        assert_eq!(
            classify_mapping(None, a, sa("198.51.100.1:5001")),
            NatMapping::Symmetric
        );
        assert_eq!(classify_mapping(Some(a), a, a), NatMapping::Open);
        assert!(NatMapping::EndpointIndependent.punchable());
        assert!(!NatMapping::Symmetric.punchable());
        assert!(!NatMapping::Unknown.punchable());
    }

    #[test]
    fn punch_datagram_shape() {
        let d = punch_datagram(KIND_PROBE, 42);
        assert!(looks_like_punch(&d));
        assert_eq!(d.len(), PUNCH_DATAGRAM_LEN);
        assert!(!looks_like_stun(&d));
    }

    #[test]
    fn punch_diagnostics_timeout_and_describe() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let blackhole = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer_addr = blackhole.local_addr().unwrap();
        let mux = NatMux::new(Arc::new(sock));
        let cfg = PunchConfig {
            interval: Duration::from_millis(10),
            timeout: Duration::from_millis(45),
        };
        let (outcome, diag) = mux.punch_with_diagnostics(peer_addr, &cfg);
        assert_eq!(outcome, PunchOutcome::Timeout);
        assert!(diag.probes_sent >= 1);
        assert_eq!(diag.peer_probes_received, 0);
        assert_eq!(mux.last_punch_diagnostics(), Some(diag));
        assert!(diag.describe().contains("symmetric NAT likely"));

        let one_way = PunchDiagnostics {
            probes_sent: 20,
            peer_probes_received: 3,
        };
        assert!(one_way.describe().contains("sent 20 probes, received 3"));
    }
}
