//! Automatic port forwarding for watch-party hosts: UPnP IGD (SOAP over HTTP) with NAT-PMP
//! (RFC 6886) as fallback.
//!
//! * UPnP: SSDP discovery, `AddPortMapping` with a 3600 s lease, renewal at 1800 s, and
//!   `GetSpecificPortMappingEntry` to verify after every add/renew. A leftover mapping of ours
//!   (same description) from a crashed earlier run is removed before mapping; a mapping that
//!   belongs to something else is never touched. Routers that accept only permanent leases
//!   (error 725) get a permanent mapping that is removed when the guard is dropped.
//! * NAT-PMP: UDP port mapping request to the default gateway on port 5351. The gateway is
//!   read from `/proc/net/route` on Linux and `route print -4 0.0.0.0` (with
//!   `CREATE_NO_WINDOW`) on Windows; on other systems [`NatPmpError::Unsupported`] is
//!   returned and UPnP remains the only method.
//!
//! [`UpnpMappingGuard::map_port`] tries UPnP first, then NAT-PMP. Dropping the guard stops the
//! renewal thread and removes the mapping from the router.
//!
//! Nothing here contacts a third-party server: only the local router is addressed.
//! Real routers are not available to the in-tree tests; they use fake IGD and NAT-PMP servers
//! on loopback, so behaviour on specific router models is unverified.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Default SSDP multicast discovery address for UPnP (`239.255.255.250:1900`).
pub const SSDP_MULTICAST_ADDR: &str = "239.255.255.250:1900";

/// Description string of mappings created by Syncverse (used to recognise stale ones).
pub const MAPPING_DESCRIPTION: &str = "Syncverse Watch Party";

/// Lease requested from the router, in seconds.
pub const DEFAULT_LEASE_SECS: u32 = 3600;

/// Time after which a mapping is renewed (half the lease).
pub const DEFAULT_RENEW_AFTER: Duration = Duration::from_secs(1800);

/// UDP port of a NAT-PMP gateway (RFC 6886).
pub const NATPMP_PORT: u16 = 5351;

/// UDP port of a PCP server (RFC 6887).
pub const PCP_PORT: u16 = 5351;

/// PCP protocol version (RFC 6887).
pub const PCP_VERSION: u8 = 2;

/// PCP `MAP` opcode (RFC 6887 section 11).
pub const PCP_OPCODE_MAP: u8 = 1;

/// IANA protocol number for UDP used in PCP `MAP` requests.
pub const PCP_PROTO_UDP: u8 = 17;

/// Fixed length in bytes of a PCP v2 `MAP` request or response without options.
pub const PCP_PACKET_LEN: usize = 60;

/// Errors of the UPnP IGD client.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum UpnpError {
    /// No IGD answered the SSDP search in time.
    #[error("UPnP IGD discovery timed out (no router answered)")]
    DiscoveryTimeout,
    /// SSDP answer without a `LOCATION` header.
    #[error("SSDP response is missing the LOCATION header")]
    MissingLocation,
    /// Router description is not served over plain HTTP.
    #[error("only http:// UPnP descriptors are supported")]
    UnsupportedScheme,
    /// Router description has no WANIPConnection / WANPPPConnection service.
    #[error("router has no WANIPConnection or WANPPPConnection service")]
    NoCompatibleService,
    /// Network I/O failed.
    #[error("network error while {context} ({kind:?})")]
    Io {
        /// What was being done.
        context: &'static str,
        /// OS error kind.
        kind: io::ErrorKind,
    },
    /// HTTP answer was not understood or had an unexpected status.
    #[error("router sent an invalid response: {0}")]
    InvalidResponse(&'static str),
    /// UPnP error 714: no such mapping.
    #[error("no such port mapping on the router (714)")]
    NoSuchEntry,
    /// UPnP error 718: the external port is already mapped for another host.
    #[error("external port is already mapped on the router (718)")]
    ConflictInMappingEntry,
    /// UPnP error 725: router supports only permanent leases.
    #[error("router supports only permanent leases (725)")]
    OnlyPermanentLeases,
    /// Any other UPnP SOAP fault.
    #[error("router rejected the request: UPnP error {code} {description}")]
    Soap {
        /// UPnP error code.
        code: u32,
        /// Router-provided description, may be empty.
        description: String,
    },
    /// The port is mapped by something that is not Syncverse; it was left alone.
    #[error("port is already forwarded by another program on the router")]
    PortUsedByOther,
    /// After adding, the router does not list the mapping as expected.
    #[error("router did not confirm the new port mapping")]
    VerificationFailed,
    /// Could not find the local address facing the router.
    #[error("could not determine the local address facing the router")]
    NoLocalAddress,
    /// Router WAN interface holds a non-routable private (RFC 1918) or CGNAT (RFC 6598) address.
    #[error("CGNAT or double-NAT detected: router reported non-routable WAN IP {ip} ({range}); incoming WAN connections cannot reach this port")]
    NonRoutableExternalIp {
        /// Non-routable external IP address reported by the router.
        ip: String,
        /// Human-readable classification of the non-routable range.
        range: &'static str,
    },
}

/// Errors of the NAT-PMP client.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum NatPmpError {
    /// NAT-PMP gateway lookup is not implemented for this operating system.
    #[error("NAT-PMP gateway discovery is not supported on this operating system")]
    Unsupported,
    /// No default IPv4 gateway is configured.
    #[error("no default IPv4 gateway found")]
    NoGateway,
    /// Gateway did not answer.
    #[error("NAT-PMP gateway did not answer")]
    Timeout,
    /// Answer has wrong size, version, opcode or fields.
    #[error("NAT-PMP gateway sent an invalid response")]
    BadResponse,
    /// Gateway answered with a non-zero result code.
    #[error("NAT-PMP gateway refused the request: {0}")]
    ResultCode(NatPmpResultCode),
    /// Gateway WAN interface holds a non-routable private (RFC 1918) or CGNAT (RFC 6598) address.
    #[error("CGNAT or double-NAT detected: gateway reported non-routable WAN IP {ip} ({range}); incoming WAN connections cannot reach this port")]
    NonRoutableExternalIp {
        /// Non-routable external IP address reported by the gateway.
        ip: String,
        /// Human-readable classification of the non-routable range.
        range: &'static str,
    },
    /// Network I/O failed.
    #[error("network error ({0:?})")]
    Io(io::ErrorKind),
}

/// NAT-PMP result codes (RFC 6886 section 3.5).
#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatPmpResultCode {
    /// Result 1.
    #[error("unsupported version")]
    UnsupportedVersion,
    /// Result 2.
    #[error("not authorized or refused")]
    NotAuthorized,
    /// Result 3.
    #[error("network failure")]
    NetworkFailure,
    /// Result 4.
    #[error("out of resources")]
    OutOfResources,
    /// Result 5.
    #[error("unsupported opcode")]
    UnsupportedOpcode,
    /// Any other non-zero value.
    #[error("unknown result code {0}")]
    Other(u16),
}

impl NatPmpResultCode {
    fn from_code(code: u16) -> Self {
        match code {
            1 => Self::UnsupportedVersion,
            2 => Self::NotAuthorized,
            3 => Self::NetworkFailure,
            4 => Self::OutOfResources,
            5 => Self::UnsupportedOpcode,
            other => Self::Other(other),
        }
    }
}

/// Failure of [`UpnpMappingGuard::try_map_port`]: which methods were tried and why they failed.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum PortMapError {
    /// UPnP failed and NAT-PMP was not attempted (disabled by configuration).
    #[error("UPnP: {0}")]
    Upnp(UpnpError),
    /// UPnP failed and NAT-PMP also failed.
    #[error("UPnP: {upnp}; NAT-PMP: {natpmp}")]
    Both {
        /// Why UPnP failed.
        upnp: UpnpError,
        /// Why NAT-PMP failed.
        natpmp: NatPmpError,
    },
    /// Renewal failed (only reported through [`UpnpMappingGuard::last_error`]).
    #[error("UPnP renewal failed: {0}")]
    UpnpRenewal(UpnpError),
    /// NAT-PMP renewal failed (only reported through [`UpnpMappingGuard::last_error`]).
    #[error("NAT-PMP renewal failed: {0}")]
    NatPmpRenewal(NatPmpError),
    /// PCP renewal failed (only reported through [`UpnpMappingGuard::last_error`]).
    #[error("PCP renewal failed: {0}")]
    PcpRenewal(PcpError),
}

/// Which protocol created a mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortMapProtocol {
    /// UPnP Internet Gateway Device.
    Upnp,
    /// Port Control Protocol (RFC 6887, IPv4/IPv6).
    Pcp,
    /// NAT-PMP (RFC 6886).
    NatPmp,
}

impl PortMapProtocol {
    /// Display name.
    pub fn name(self) -> &'static str {
        match self {
            PortMapProtocol::Upnp => "UPnP",
            PortMapProtocol::Pcp => "PCP",
            PortMapProtocol::NatPmp => "NAT-PMP",
        }
    }
}

/// Tunables for port mapping; the defaults are what the application uses.
#[derive(Debug, Clone)]
pub struct PortMapConfig {
    /// Where the SSDP M-SEARCH goes (multicast by default; tests inject a loopback address).
    pub ssdp_addr: String,
    /// How long to wait for SSDP answers.
    pub discovery_timeout: Duration,
    /// Timeout for each HTTP request to the router.
    pub http_timeout: Duration,
    /// Lease requested in seconds (0 means permanent).
    pub lease_secs: u32,
    /// Renew this long after (re)mapping.
    pub renew_after: Duration,
    /// Local IPv4 to register as the internal client; discovered from the route when `None`.
    pub local_ip: Option<String>,
    /// NAT-PMP gateway; the default IPv4 gateway on port 5351 when `None`.
    pub natpmp_gateway: Option<SocketAddr>,
    /// NAT-PMP first retransmission timeout (doubles each try; RFC says 250 ms).
    pub natpmp_initial_timeout: Duration,
    /// NAT-PMP transmissions before giving up.
    pub natpmp_attempts: u32,
    /// Whether to try NAT-PMP when UPnP fails.
    pub try_natpmp: bool,
}

impl Default for PortMapConfig {
    fn default() -> Self {
        Self {
            ssdp_addr: SSDP_MULTICAST_ADDR.to_string(),
            discovery_timeout: Duration::from_millis(1500),
            http_timeout: Duration::from_millis(2000),
            lease_secs: DEFAULT_LEASE_SECS,
            renew_after: DEFAULT_RENEW_AFTER,
            local_ip: None,
            natpmp_gateway: None,
            natpmp_initial_timeout: Duration::from_millis(250),
            natpmp_attempts: 4,
            try_natpmp: true,
        }
    }
}

/// Discovered UPnP Internet Gateway Device control information.
#[derive(Debug, Clone)]
pub struct IgdService {
    /// Router host address (IP and port).
    pub host: String,
    /// Control path URL for WANIPConnection or WANPPPConnection.
    pub control_url: String,
    /// Exact service type schema string.
    pub service_type: String,
}

/// Status of automatic port forwarding for a watch-party session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpnpStatus {
    /// Port was forwarded (by UPnP or NAT-PMP, see [`UpnpMappingGuard::protocol`]).
    Active {
        /// Public WAN IP address of the router, if discoverable.
        external_ip: Option<String>,
        /// Forwarded UDP port.
        port: u16,
    },
    /// Neither UPnP nor NAT-PMP worked.
    Disabled {
        /// Human-readable reason for falling back to direct UDP.
        reason: String,
    },
}

#[derive(Clone)]
enum Backend {
    Igd {
        service: IgdService,
        local_ip: String,
    },
    Pcp {
        gateway: SocketAddr,
        client_ip: IpAddr,
        nonce: [u8; 12],
        initial_timeout: Duration,
    },
    NatPmp {
        client: NatPmpClient,
    },
}

struct GuardShared {
    stop: Mutex<bool>,
    wake: Condvar,
    renewals: AtomicU32,
    lease_secs: AtomicU32,
    external_port: AtomicU16,
    last_error: Mutex<Option<PortMapError>>,
}

/// Active port mapping. Renews itself in the background and unmaps the port when dropped.
pub struct UpnpMappingGuard {
    backend: Backend,
    internal_port: u16,
    external_ip: Option<String>,
    verified: bool,
    shared: Arc<GuardShared>,
    renew_thread: Option<JoinHandle<()>>,
}

impl UpnpMappingGuard {
    /// Returns the public WAN IP discovered from the router, if available.
    pub fn external_ip(&self) -> Option<&str> {
        self.external_ip.as_deref()
    }

    /// Returns the mapped external port.
    pub fn port(&self) -> u16 {
        self.shared.external_port.load(Ordering::Relaxed)
    }

    /// Which protocol created this mapping.
    pub fn protocol(&self) -> PortMapProtocol {
        match self.backend {
            Backend::Igd { .. } => PortMapProtocol::Upnp,
            Backend::Pcp { .. } => PortMapProtocol::Pcp,
            Backend::NatPmp { .. } => PortMapProtocol::NatPmp,
        }
    }

    /// Lease the router granted in seconds (0 = permanent, never renewed).
    pub fn lease_secs(&self) -> u32 {
        self.shared.lease_secs.load(Ordering::Relaxed)
    }

    /// True when the router listed the mapping back after it was added (UPnP only; NAT-PMP
    /// answers are the confirmation and count as verified).
    pub fn verified(&self) -> bool {
        self.verified
    }

    /// Number of successful renewals so far.
    pub fn renewals(&self) -> u32 {
        self.shared.renewals.load(Ordering::Relaxed)
    }

    /// Error of the latest renewal attempt, cleared by the next success.
    pub fn last_error(&self) -> Option<PortMapError> {
        self.shared
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// One line for the host dialog, e.g. `UPnP active: 203.0.113.5:7000 (verified)`.
    pub fn status_text(&self) -> String {
        let ip = self.external_ip().unwrap_or("unknown address");
        let mut text = format!(
            "{} active: {}:{}{}",
            self.protocol().name(),
            ip,
            self.port(),
            if self.verified { " (verified)" } else { "" }
        );
        if let Some(err) = self.last_error() {
            text.push_str(&format!("; last renewal failed: {err}"));
        }
        text
    }

    /// Discovers a gateway and maps `port` with the default configuration.
    ///
    /// Uses a 1.5 s discovery budget. Returns [`UpnpStatus::Disabled`] with the reason when
    /// neither UPnP nor NAT-PMP works.
    pub fn map_port(port: u16) -> (UpnpStatus, Option<Self>) {
        Self::map_port_with(port, &PortMapConfig::default())
    }

    /// Like [`UpnpMappingGuard::map_port`] with explicit configuration.
    pub fn map_port_with(port: u16, cfg: &PortMapConfig) -> (UpnpStatus, Option<Self>) {
        match Self::try_map_port(port, cfg) {
            Ok(guard) => (
                UpnpStatus::Active {
                    external_ip: guard.external_ip.clone(),
                    port: guard.port(),
                },
                Some(guard),
            ),
            Err(err) => (
                UpnpStatus::Disabled {
                    reason: err.to_string(),
                },
                None,
            ),
        }
    }

    /// Typed variant: UPnP first, PCP (RFC 6887) second, NAT-PMP (RFC 6886) third.
    pub fn try_map_port(port: u16, cfg: &PortMapConfig) -> Result<Self, PortMapError> {
        let upnp_err = match Self::map_upnp(port, cfg) {
            Ok(g) => return Ok(g),
            Err(e) => e,
        };
        if !cfg.try_natpmp {
            return Err(PortMapError::Upnp(upnp_err));
        }
        match Self::map_pcp(port, cfg) {
            Ok(g) => return Ok(g),
            Err(PcpError::NonRoutableExternalIp { ip, range }) => {
                // Preserve CGNAT / double-NAT detection from PCP rather than masking it behind
                // a subsequent NAT-PMP timeout or refusal.
                return Err(PortMapError::Both {
                    upnp: upnp_err,
                    natpmp: NatPmpError::NonRoutableExternalIp { ip, range },
                });
            }
            Err(_) => {}
        }
        match Self::map_natpmp(port, cfg) {
            Ok(g) => Ok(g),
            Err(natpmp) => Err(PortMapError::Both {
                upnp: upnp_err,
                natpmp,
            }),
        }
    }

    fn new_shared(external_port: u16, lease: u32) -> Arc<GuardShared> {
        Arc::new(GuardShared {
            stop: Mutex::new(false),
            wake: Condvar::new(),
            renewals: AtomicU32::new(0),
            lease_secs: AtomicU32::new(lease),
            external_port: AtomicU16::new(external_port),
            last_error: Mutex::new(None),
        })
    }

    fn map_upnp(port: u16, cfg: &PortMapConfig) -> Result<Self, UpnpError> {
        let service = discover_igd(&cfg.ssdp_addr, cfg.discovery_timeout, cfg.http_timeout)?;
        let local_ip = match &cfg.local_ip {
            Some(ip) => ip.clone(),
            None => get_local_ip(&service.host).ok_or(UpnpError::NoLocalAddress)?,
        };
        let timeout = cfg.http_timeout;

        // Stale mapping cleanup: remove our own leftover, never somebody else's.
        match get_specific_mapping(&service, port, timeout) {
            Ok(entry) if entry.description == MAPPING_DESCRIPTION => {
                delete_port_mapping(&service, port, timeout)?;
            }
            Ok(_) => return Err(UpnpError::PortUsedByOther),
            Err(_) => {} // 714 or router without the action: just try to add
        }

        let mut lease = cfg.lease_secs;
        match add_port_mapping(&service, port, port, &local_ip, lease, timeout) {
            Ok(()) => {}
            Err(UpnpError::OnlyPermanentLeases) if lease != 0 => {
                lease = 0;
                add_port_mapping(&service, port, port, &local_ip, 0, timeout)?;
            }
            Err(e) => return Err(e),
        }
        let verified = verify_mapping(&service, port, &local_ip, timeout)?;
        let external_ip = match get_external_ip(&service, timeout) {
            Ok(ip) => Some(ip),
            Err(err @ UpnpError::NonRoutableExternalIp { .. }) => {
                // Avoid leaving a misleading port mapping behind a CGNAT/double-NAT gateway.
                let _ = delete_port_mapping(&service, port, timeout);
                return Err(err);
            }
            Err(_) => None,
        };

        let shared = Self::new_shared(port, lease);
        let backend = Backend::Igd { service, local_ip };
        let renew_thread = spawn_renewer(backend.clone(), port, Arc::clone(&shared), cfg, lease);
        Ok(Self {
            backend,
            internal_port: port,
            external_ip,
            verified,
            shared,
            renew_thread,
        })
    }

    fn map_pcp(port: u16, cfg: &PortMapConfig) -> Result<Self, PcpError> {
        let gateway = match cfg.natpmp_gateway {
            Some(g) => g,
            None => SocketAddr::from((
                IpAddr::V4(default_gateway().map_err(|e| match e {
                    NatPmpError::Unsupported => PcpError::Unsupported,
                    NatPmpError::NoGateway => PcpError::NoGateway,
                    NatPmpError::Io(k) => PcpError::Io(k),
                    _ => PcpError::NoGateway,
                })?),
                PCP_PORT,
            )),
        };
        let client_ip = match &cfg.local_ip {
            Some(ip_str) => ip_str
                .parse::<IpAddr>()
                .map_err(|_| PcpError::BadResponse("invalid configured local IP"))?,
            None => get_local_ip_addr(gateway).ok_or(PcpError::NoGateway)?,
        };
        let nonce = random_pcp_nonce()?;
        let initial_timeout = cfg.natpmp_initial_timeout.min(Duration::from_millis(120));
        let attempts = cfg.natpmp_attempts.clamp(1, 2);
        let granted = pcp_map_port_with_addr(
            gateway,
            port,
            port,
            cfg.lease_secs,
            client_ip,
            nonce,
            initial_timeout,
            attempts,
        )?;
        let external_ip = if granted.external_ip.is_unspecified() {
            None
        } else {
            Some(granted.external_ip.to_string())
        };
        let shared = Self::new_shared(granted.external_port, granted.lifetime_secs);
        let backend = Backend::Pcp {
            gateway,
            client_ip,
            nonce: granted.nonce,
            initial_timeout,
        };
        let renew_thread = spawn_renewer(
            backend.clone(),
            port,
            Arc::clone(&shared),
            cfg,
            granted.lifetime_secs,
        );
        Ok(Self {
            backend,
            internal_port: port,
            external_ip,
            verified: true,
            shared,
            renew_thread,
        })
    }

    fn map_natpmp(port: u16, cfg: &PortMapConfig) -> Result<Self, NatPmpError> {
        let gateway = match cfg.natpmp_gateway {
            Some(g) => g,
            None => SocketAddr::from((default_gateway()?, NATPMP_PORT)),
        };
        let client = NatPmpClient::new(gateway, cfg.natpmp_initial_timeout, cfg.natpmp_attempts);
        let external_ip = match client.external_address() {
            Ok(ip) => {
                if let Err(UpnpError::NonRoutableExternalIp { ip: ip_str, range }) =
                    validate_public_external_ipv4(ip)
                {
                    return Err(NatPmpError::NonRoutableExternalIp { ip: ip_str, range });
                }
                Some(ip.to_string())
            }
            Err(_) => None,
        };
        let granted = client.map_udp(port, port, cfg.lease_secs)?;
        let shared = Self::new_shared(granted.external_port, granted.lifetime_secs);
        let backend = Backend::NatPmp { client };
        let renew_thread = spawn_renewer(
            backend.clone(),
            port,
            Arc::clone(&shared),
            cfg,
            granted.lifetime_secs,
        );
        Ok(Self {
            backend,
            internal_port: port,
            external_ip,
            verified: true,
            shared,
            renew_thread,
        })
    }

    /// Explicitly unmaps the forwarded port from the router.
    pub fn release(self) {
        // Dropping stops the renewer and deletes the mapping.
        drop(self);
    }
}

impl Drop for UpnpMappingGuard {
    fn drop(&mut self) {
        *self.shared.stop.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.shared.wake.notify_all();
        if let Some(h) = self.renew_thread.take() {
            let _ = h.join();
        }
        let ext = self.port();
        match &self.backend {
            Backend::Igd { service, .. } => {
                let _ = delete_port_mapping(service, ext, Duration::from_millis(1500));
            }
            Backend::Pcp {
                gateway,
                client_ip,
                nonce,
                initial_timeout,
            } => {
                let _ = pcp_map_port_with_addr(
                    *gateway,
                    self.internal_port,
                    0,
                    0,
                    *client_ip,
                    *nonce,
                    *initial_timeout,
                    2,
                );
            }
            Backend::NatPmp { client } => {
                let _ = client.unmap_udp(self.internal_port);
            }
        }
    }
}

fn spawn_renewer(
    backend: Backend,
    internal_port: u16,
    shared: Arc<GuardShared>,
    cfg: &PortMapConfig,
    lease: u32,
) -> Option<JoinHandle<()>> {
    if lease == 0 {
        return None;
    }
    let renew_after = cfg.renew_after;
    let http_timeout = cfg.http_timeout;
    let requested_lease = cfg.lease_secs;
    std::thread::Builder::new()
        .name("syncverse-portmap-renew".to_string())
        .spawn(move || {
            let retry = renew_after.min(Duration::from_secs(30));
            let mut wait = renew_after;
            loop {
                {
                    let mut stopped = shared.stop.lock().unwrap_or_else(|e| e.into_inner());
                    let deadline = Instant::now() + wait;
                    while !*stopped {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        let (g, _) = shared
                            .wake
                            .wait_timeout(stopped, deadline - now)
                            .unwrap_or_else(|e| e.into_inner());
                        stopped = g;
                    }
                    if *stopped {
                        return;
                    }
                }
                let ext = shared.external_port.load(Ordering::Relaxed);
                let result = match &backend {
                    Backend::Igd { service, local_ip } => add_port_mapping(
                        service,
                        ext,
                        internal_port,
                        local_ip,
                        requested_lease,
                        http_timeout,
                    )
                    .and_then(|()| verify_mapping(service, ext, local_ip, http_timeout))
                    .map(|_| ())
                    .map_err(PortMapError::UpnpRenewal),
                    Backend::Pcp {
                        gateway,
                        client_ip,
                        nonce,
                        initial_timeout,
                    } => pcp_map_port_with_addr(
                        *gateway,
                        internal_port,
                        ext,
                        requested_lease,
                        *client_ip,
                        *nonce,
                        *initial_timeout,
                        2,
                    )
                    .map(|g| {
                        shared
                            .external_port
                            .store(g.external_port, Ordering::Relaxed);
                    })
                    .map_err(PortMapError::PcpRenewal),
                    Backend::NatPmp { client } => client
                        .map_udp(internal_port, ext, requested_lease)
                        .map(|g| {
                            shared
                                .external_port
                                .store(g.external_port, Ordering::Relaxed);
                        })
                        .map_err(PortMapError::NatPmpRenewal),
                };
                let mut last = shared.last_error.lock().unwrap_or_else(|e| e.into_inner());
                match result {
                    Ok(()) => {
                        shared.renewals.fetch_add(1, Ordering::Relaxed);
                        *last = None;
                        wait = renew_after;
                    }
                    Err(e) => {
                        *last = Some(e);
                        wait = retry;
                    }
                }
            }
        })
        .ok()
}

/// Spawns a background thread (`"syncverse-upnp"`) that discovers a gateway and maps the
/// given UDP port without stalling playback or watch-party initialisation.
///
/// The returned `mpsc::Receiver` yields `(Option<UpnpMappingGuard>, UpnpStatus)` once
/// discovery and mapping complete or fail. Keep the guard alive for as long as the mapping
/// should exist.
pub fn spawn_upnp_mapping(
    port: u16,
) -> std::sync::mpsc::Receiver<(Option<UpnpMappingGuard>, UpnpStatus)> {
    let (tx, rx) = std::sync::mpsc::channel();
    let tx_worker = tx.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("syncverse-upnp".to_string())
        .spawn(move || {
            let (status, guard) = UpnpMappingGuard::map_port(port);
            let _ = tx_worker.send((guard, status));
        })
    {
        let _ = tx.send((
            None,
            UpnpStatus::Disabled {
                reason: format!("Failed to spawn UPnP thread: {}", err),
            },
        ));
    }
    rx
}

fn io_err(context: &'static str) -> impl Fn(io::Error) -> UpnpError {
    move |e| UpnpError::Io {
        context,
        kind: e.kind(),
    }
}

/// Discovers an Internet Gateway Device via SSDP (supporting both IGDv1 and IGDv2).
fn discover_igd(
    ssdp_addr: &str,
    timeout: Duration,
    http_timeout: Duration,
) -> Result<IgdService, UpnpError> {
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(io_err("binding the SSDP socket"))?;
    let search_targets = [
        "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
        "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
        "urn:schemas-upnp-org:service:WANIPConnection:2",
    ];
    for st in &search_targets {
        let search_msg = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: {ssdp_addr}\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\n\
             ST: {st}\r\n\r\n"
        );
        socket
            .send_to(search_msg.as_bytes(), ssdp_addr)
            .map_err(io_err("sending the SSDP search"))?;
    }

    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 4096];
    let mut last_err = UpnpError::DiscoveryTimeout;
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(last_err);
        }
        socket
            .set_read_timeout(Some((deadline - now).max(Duration::from_millis(1))))
            .map_err(io_err("setting the SSDP timeout"))?;
        let (n, responder) = match socket.recv_from(&mut buf) {
            Ok((n, from)) => (n, from),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(last_err)
            }
            Err(e) => return Err(io_err("reading the SSDP answer")(e)),
        };
        let response = String::from_utf8_lossy(&buf[..n]);
        let Some(location) = extract_header_value(&response, "LOCATION") else {
            last_err = UpnpError::MissingLocation;
            continue;
        };
        match fetch_and_parse_root_desc(&location, responder.ip(), http_timeout) {
            Ok(svc) => return Ok(svc),
            Err(e) => last_err = e,
        }
    }
}

/// Hard upper bound on HTTP response bytes read from an IGD router (256 KiB).
const MAX_HTTP_RESPONSE_BYTES: u64 = 256 * 1024;

/// Returns `true` when the SSDP `LOCATION` IP either matches the SSDP responder IP or lies
/// within a local private / link-local range (preventing SSDP-to-Internet or LAN-to-localhost SSRF).
fn is_allowed_ssdp_location_ip(location_ip: IpAddr, responder_ip: IpAddr) -> bool {
    let canonical = |ip: IpAddr| match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        v4 => v4,
    };
    let loc = canonical(location_ip);
    let resp = canonical(responder_ip);
    if loc == resp {
        return true;
    }
    match loc {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xFE00) == 0xFC00;
            let is_link_local = (seg0 & 0xFFC0) == 0xFE80;
            is_ula || is_link_local
        }
    }
}

/// Fetches the router's root XML description and extracts the WAN connection control URL.
fn fetch_and_parse_root_desc(
    location_url: &str,
    responder_ip: IpAddr,
    timeout: Duration,
) -> Result<IgdService, UpnpError> {
    let url_without_proto = location_url
        .trim()
        .strip_prefix("http://")
        .ok_or(UpnpError::UnsupportedScheme)?;
    let slash_idx = url_without_proto
        .find('/')
        .unwrap_or(url_without_proto.len());
    let raw_host = &url_without_proto[..slash_idx];
    // Default to port 80 when SSDP LOCATION omits an explicit port
    let host = if raw_host.starts_with('[') {
        if raw_host.contains("]:") {
            raw_host.to_string()
        } else {
            format!("{raw_host}:80")
        }
    } else if raw_host.contains(':') {
        raw_host.to_string()
    } else {
        format!("{raw_host}:80")
    };
    let parsed_host: SocketAddr = host
        .parse()
        .map_err(|_| UpnpError::InvalidResponse("SSDP LOCATION host is not a valid IP:port"))?;
    if !is_allowed_ssdp_location_ip(parsed_host.ip(), responder_ip) {
        return Err(UpnpError::InvalidResponse(
            "SSDP LOCATION host does not match responder or local private network",
        ));
    }
    let path = if slash_idx < url_without_proto.len() {
        &url_without_proto[slash_idx..]
    } else {
        "/"
    };
    let (status, body) = http_request("GET", &host, path, None, &[], timeout)?;
    if status != 200 {
        return Err(UpnpError::InvalidResponse(
            "device description is not HTTP 200",
        ));
    }
    let (service_type, control_url) = parse_service_descriptor(&body)?;
    let control_url = match control_url.strip_prefix("http://") {
        Some(rest) => rest
            .find('/')
            .map_or("/".to_string(), |i| rest[i..].to_string()),
        None if control_url.starts_with('/') => control_url,
        None => format!("/{control_url}"),
    };
    Ok(IgdService {
        host,
        control_url,
        service_type,
    })
}

/// Parses the service type and control URL from XML descriptor content.
fn parse_service_descriptor(xml: &str) -> Result<(String, String), UpnpError> {
    let services = [
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        "urn:schemas-upnp-org:service:WANIPConnection:2",
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
    ];
    for svc in &services {
        if let Some(pos) = xml.find(svc) {
            if let Some(ctrl) = xml_tag(&xml[pos..], "controlURL") {
                return Ok((svc.to_string(), ctrl));
            }
        }
    }
    Err(UpnpError::NoCompatibleService)
}

/// Returns the trimmed text of the first matching `<tag ...>..</tag>` or `<ns:tag ...>..</ns:tag>`
/// element in `xml`, handling optional XML namespace prefixes and attributes safely.
fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let bytes = xml.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel_lt) = xml[search_from..].find('<') {
        let lt = search_from + rel_lt;
        let after_lt = lt + 1;
        if after_lt >= bytes.len() {
            break;
        }
        // Skip closing tags, comments, processing instructions
        if matches!(bytes[after_lt], b'/' | b'!' | b'?') {
            search_from = after_lt;
            continue;
        }
        // Find the end of the opening tag `>`
        let Some(rel_gt) = xml[after_lt..].find('>') else {
            break;
        };
        let gt = after_lt + rel_gt;
        let tag_header = &xml[after_lt..gt];
        // Skip self-closing tags `<tag .../>`
        if tag_header.trim_end().ends_with('/') {
            search_from = gt + 1;
            continue;
        }
        // Extract qualified tag name (up to first whitespace)
        let qname_end = tag_header
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(tag_header.len());
        let qname = &tag_header[..qname_end];
        let local_name = qname.rsplit_once(':').map_or(qname, |(_, local)| local);

        if local_name == tag {
            let content_start = gt + 1;
            // Find matching closing tag `</qname>` (allowing optional whitespace before `>`)
            let close_prefix = format!("</{qname}");
            let mut close_search = content_start;
            while let Some(rel_close) = xml[close_search..].find(&close_prefix) {
                let close_pos = close_search + rel_close;
                let after_name = close_pos + close_prefix.len();
                let rest = &xml[after_name..];
                let trimmed = rest.trim_start();
                if trimmed.starts_with('>') {
                    return Some(xml[content_start..close_pos].trim().to_string());
                }
                close_search = after_name;
            }
            return None;
        }
        search_from = gt + 1;
    }
    None
}

/// Performs one SOAP action and maps SOAP faults to typed errors; returns the body on success.
fn soap_call(
    service: &IgdService,
    action: &str,
    args: &str,
    timeout: Duration,
) -> Result<String, UpnpError> {
    let body = format!(
        "<?xml version=\"1.0\"?>\r\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{}\">{args}</u:{action}></s:Body></s:Envelope>",
        service.service_type
    );
    let soap_action = format!("\"{}#{}\"", service.service_type, action);
    let (status, resp) = http_request(
        "POST",
        &service.host,
        &service.control_url,
        Some(&body),
        &[("SOAPAction", soap_action.as_str())],
        timeout,
    )?;
    if status == 200 {
        return Ok(resp);
    }
    match xml_tag(&resp, "errorCode").and_then(|c| c.parse::<u32>().ok()) {
        Some(714) => Err(UpnpError::NoSuchEntry),
        Some(718) => Err(UpnpError::ConflictInMappingEntry),
        Some(725) => Err(UpnpError::OnlyPermanentLeases),
        Some(code) => Err(UpnpError::Soap {
            code,
            description: xml_tag(&resp, "errorDescription").unwrap_or_default(),
        }),
        None => Err(UpnpError::InvalidResponse(
            "HTTP error without a UPnP error code",
        )),
    }
}

fn add_port_mapping(
    service: &IgdService,
    external_port: u16,
    internal_port: u16,
    local_ip: &str,
    lease: u32,
    timeout: Duration,
) -> Result<(), UpnpError> {
    let args = format!(
        "<NewRemoteHost></NewRemoteHost><NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>UDP</NewProtocol><NewInternalPort>{internal_port}</NewInternalPort>\
         <NewInternalClient>{local_ip}</NewInternalClient><NewEnabled>1</NewEnabled>\
         <NewPortMappingDescription>{MAPPING_DESCRIPTION}</NewPortMappingDescription>\
         <NewLeaseDuration>{lease}</NewLeaseDuration>"
    );
    soap_call(service, "AddPortMapping", &args, timeout).map(|_| ())
}

fn delete_port_mapping(
    service: &IgdService,
    external_port: u16,
    timeout: Duration,
) -> Result<(), UpnpError> {
    let args = format!(
        "<NewRemoteHost></NewRemoteHost><NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>UDP</NewProtocol>"
    );
    match soap_call(service, "DeletePortMapping", &args, timeout) {
        Ok(_) | Err(UpnpError::NoSuchEntry) => Ok(()),
        Err(e) => Err(e),
    }
}

/// A mapping as listed by the router.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MappingEntry {
    internal_client: String,
    description: String,
}

fn get_specific_mapping(
    service: &IgdService,
    external_port: u16,
    timeout: Duration,
) -> Result<MappingEntry, UpnpError> {
    let args = format!(
        "<NewRemoteHost></NewRemoteHost><NewExternalPort>{external_port}</NewExternalPort>\
         <NewProtocol>UDP</NewProtocol>"
    );
    let resp = soap_call(service, "GetSpecificPortMappingEntry", &args, timeout)?;
    let internal_client = xml_tag(&resp, "NewInternalClient").ok_or(UpnpError::InvalidResponse(
        "mapping entry without internal client",
    ))?;
    Ok(MappingEntry {
        internal_client,
        description: xml_tag(&resp, "NewPortMappingDescription").unwrap_or_default(),
    })
}

/// Checks that the router lists our mapping. `Ok(true)` verified, `Ok(false)` the router does
/// not implement the query (accepted, reported as unverified), `Err` the mapping is missing
/// or points elsewhere.
fn verify_mapping(
    service: &IgdService,
    external_port: u16,
    local_ip: &str,
    timeout: Duration,
) -> Result<bool, UpnpError> {
    match get_specific_mapping(service, external_port, timeout) {
        Ok(entry) if entry.internal_client == local_ip => Ok(true),
        Ok(_) | Err(UpnpError::NoSuchEntry) => Err(UpnpError::VerificationFailed),
        Err(UpnpError::Soap { .. }) | Err(UpnpError::InvalidResponse(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Returns `true` if `ip` falls inside the RFC 6598 Carrier-Grade NAT (CGNAT) shared address
/// space (`100.64.0.0/10`, i.e., `100.64.0.0` – `100.127.255.255`).
#[inline]
pub fn is_cgnat_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 100 && (b & 0xC0) == 64
}

/// Returns `true` if `ip` falls inside an RFC 1918 private network (`10.0.0.0/8`,
/// `172.16.0.0/12`, or `192.168.0.0/16`).
#[inline]
pub fn is_rfc1918_private_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_private()
}

/// Validates that a router-reported external IPv4 address is publicly routable (not RFC 6598
/// CGNAT, RFC 1918 private/double-NAT, loopback, link-local, or unspecified).
pub fn validate_public_external_ipv4(ip: Ipv4Addr) -> Result<Ipv4Addr, UpnpError> {
    if is_cgnat_ipv4(ip) {
        return Err(UpnpError::NonRoutableExternalIp {
            ip: ip.to_string(),
            range: "RFC 6598 CGNAT 100.64.0.0/10",
        });
    }
    if is_rfc1918_private_ipv4(ip) {
        return Err(UpnpError::NonRoutableExternalIp {
            ip: ip.to_string(),
            range: "RFC 1918 private / double-NAT",
        });
    }
    if ip.is_unspecified() || ip.is_loopback() || ip.is_link_local() || ip.is_broadcast() {
        return Err(UpnpError::NonRoutableExternalIp {
            ip: ip.to_string(),
            range: "non-routable local address",
        });
    }
    Ok(ip)
}

/// Queries the router's external public WAN IP address and rejects RFC 1918 / RFC 6598 CGNAT IPs.
fn get_external_ip(service: &IgdService, timeout: Duration) -> Result<String, UpnpError> {
    let resp = soap_call(service, "GetExternalIPAddress", "", timeout)?;
    let raw = xml_tag(&resp, "NewExternalIPAddress")
        .filter(|ip| !ip.is_empty() && ip != "0.0.0.0")
        .ok_or(UpnpError::InvalidResponse("no usable external IP address"))?;
    let parsed: std::net::IpAddr = raw
        .parse()
        .map_err(|_| UpnpError::InvalidResponse("external IP address is malformed"))?;
    match parsed {
        std::net::IpAddr::V4(v4) => {
            validate_public_external_ipv4(v4)?;
            Ok(v4.to_string())
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                validate_public_external_ipv4(v4)?;
                return Ok(v4.to_string());
            }
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xFE00) == 0xFC00;
            let is_link_local = (seg0 & 0xFFC0) == 0xFE80;
            if v6.is_unspecified() || v6.is_loopback() || is_ula || is_link_local {
                return Err(UpnpError::NonRoutableExternalIp {
                    ip: v6.to_string(),
                    range: "non-routable IPv6 address",
                });
            }
            Ok(v6.to_string())
        }
    }
}

/// Minimal HTTP/1.1 client (one request, `Connection: close`). Returns status and body.
fn http_request(
    method: &str,
    host: &str,
    path: &str,
    body: Option<&str>,
    extra: &[(&str, &str)],
    timeout: Duration,
) -> Result<(u16, String), UpnpError> {
    let addr: SocketAddr = host
        .parse()
        .map_err(|_| UpnpError::InvalidResponse("router address is not an IPv4 host:port"))?;
    let mut stream =
        TcpStream::connect_timeout(&addr, timeout).map_err(io_err("connecting to the router"))?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(io_err("setting router timeouts"))?;

    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: Syncverse/2.0.1\r\n");
    if let Some(b) = body {
        req.push_str(&format!(
            "Content-Type: text/xml; charset=\"utf-8\"\r\nContent-Length: {}\r\n",
            b.len()
        ));
    }
    for (k, v) in extra {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("Connection: close\r\n\r\n");
    if let Some(b) = body {
        req.push_str(b);
    }
    stream
        .write_all(req.as_bytes())
        .map_err(io_err("sending to the router"))?;

    let mut raw = Vec::new();
    // Cap HTTP response reading at 256 KiB (+1 sentinel byte) to prevent OOM from rogue LAN servers.
    let mut limited = stream.take(MAX_HTTP_RESPONSE_BYTES + 1);
    // A reset after a complete answer is common on cheap routers; keep what we have.
    if let Err(e) = limited.read_to_end(&mut raw) {
        if raw.is_empty() {
            return Err(io_err("reading the router answer")(e));
        }
    }
    if raw.len() as u64 > MAX_HTTP_RESPONSE_BYTES {
        return Err(UpnpError::InvalidResponse(
            "router HTTP response exceeded 256 KiB safety limit",
        ));
    }
    let text = String::from_utf8_lossy(&raw);
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or(UpnpError::InvalidResponse("malformed HTTP status line"))?;
    let body = text
        .split_once("\r\n\r\n")
        .map_or(String::new(), |(_, b)| b.to_string());
    Ok((status, body))
}

/// Discovers the local machine's IP on the network interface facing the router.
fn get_local_ip(target_host: &str) -> Option<String> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect(target_host).ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(v4) => Some(v4.ip().to_string()),
        SocketAddr::V6(_) => None,
    }
}

/// Discovers the local machine's IP address (IPv4 or IPv6) facing `gateway`.
fn get_local_ip_addr(gateway: SocketAddr) -> Option<IpAddr> {
    let bind_addr = if gateway.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = UdpSocket::bind(bind_addr).ok()?;
    socket.connect(gateway).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

// ---------------------------------------------------------------------------------------------
// PCP (RFC 6887) IPv4 + IPv6 Port/Pinhole Client
// ---------------------------------------------------------------------------------------------

/// Errors returned by the RFC 6887 PCP version 2 client.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum PcpError {
    /// PCP gateway discovery is not supported on this operating system.
    #[error("PCP gateway discovery is not supported on this operating system")]
    Unsupported,
    /// No default gateway could be determined.
    #[error("no default gateway found for PCP")]
    NoGateway,
    /// PCP server did not respond in time.
    #[error("PCP server did not answer")]
    Timeout,
    /// PCP server returned a malformed or unexpected packet.
    #[error("PCP server sent an invalid response: {0}")]
    BadResponse(&'static str),
    /// Response mapping nonce did not match the request nonce.
    #[error("PCP response nonce did not match request nonce")]
    NonceMismatch,
    /// PCP server rejected the request with a non-zero RFC 6887 result code.
    #[error("PCP server refused the request with result code {0}")]
    ResultCode(u8),
    /// Assigned external IP address is non-routable (RFC 6598 CGNAT, RFC 1918, ULA, or link-local).
    #[error("CGNAT or double-NAT detected: PCP server reported non-routable external IP {ip} ({range}); incoming WAN connections cannot reach this port")]
    NonRoutableExternalIp {
        /// Non-routable external IP address reported by the PCP server.
        ip: String,
        /// Human-readable classification of the non-routable range.
        range: &'static str,
    },
    /// Network I/O error.
    #[error("PCP network error ({0:?})")]
    Io(io::ErrorKind),
}

/// A UDP port mapping or IPv6 pinhole granted by a PCP v2 server (RFC 6887).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcpMapping {
    /// Assigned external IP address (IPv4 or native IPv6).
    pub external_ip: IpAddr,
    /// Assigned external UDP port.
    pub external_port: u16,
    /// Internal UDP port that was mapped.
    pub internal_port: u16,
    /// Granted lifetime in seconds (`0` for deleted mapping).
    pub lifetime_secs: u32,
    /// Server epoch time in seconds.
    pub epoch_secs: u32,
    /// 12-byte mapping nonce echoed by the server (reuse for renewal and deletion).
    pub nonce: [u8; 12],
}

/// Encodes an [`IpAddr`] into a 16-byte RFC 6887 address field (`::ffff:a.b.c.d` for IPv4).
#[inline]
fn ip_to_pcp_bytes(ip: IpAddr) -> [u8; 16] {
    match ip {
        IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
        IpAddr::V6(v6) => v6.octets(),
    }
}

/// Decodes a 16-byte RFC 6887 address field back to [`IpAddr`] (unmapping `::ffff:a.b.c.d` to IPv4).
#[inline]
fn pcp_bytes_to_ip(bytes: [u8; 16]) -> IpAddr {
    let v6 = Ipv6Addr::from(bytes);
    match v6.to_ipv4_mapped() {
        Some(v4) => IpAddr::V4(v4),
        None => IpAddr::V6(v6),
    }
}

/// Validates that an external IPv4 or IPv6 address is publicly routable.
pub fn validate_public_external_ip(ip: IpAddr) -> Result<IpAddr, UpnpError> {
    match ip {
        IpAddr::V4(v4) => validate_public_external_ipv4(v4).map(IpAddr::V4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return validate_public_external_ipv4(v4).map(IpAddr::V4);
            }
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xFE00) == 0xFC00;
            let is_link_local = (seg0 & 0xFFC0) == 0xFE80;
            if is_ula {
                return Err(UpnpError::NonRoutableExternalIp {
                    ip: v6.to_string(),
                    range: "RFC 4193 IPv6 ULA fc00::/7",
                });
            }
            if is_link_local {
                return Err(UpnpError::NonRoutableExternalIp {
                    ip: v6.to_string(),
                    range: "IPv6 link-local fe80::/10",
                });
            }
            if v6.is_unspecified() || v6.is_loopback() {
                return Err(UpnpError::NonRoutableExternalIp {
                    ip: v6.to_string(),
                    range: "non-routable IPv6 address",
                });
            }
            Ok(IpAddr::V6(v6))
        }
    }
}

fn random_pcp_nonce() -> Result<[u8; 12], PcpError> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut nonce = [0u8; 12];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| PcpError::BadResponse("failed to generate PCP nonce"))?;
    Ok(nonce)
}

/// Encodes a 60-byte RFC 6887 PCP version 2 UDP `MAP` request packet.
pub fn encode_pcp_map_request(
    client_ip: IpAddr,
    internal_port: u16,
    external_port: u16,
    lifetime_secs: u32,
    nonce: [u8; 12],
) -> [u8; PCP_PACKET_LEN] {
    let mut buf = [0u8; PCP_PACKET_LEN];
    buf[0] = PCP_VERSION;
    buf[1] = PCP_OPCODE_MAP; // R = 0 (request), opcode = 1 (MAP)
    // bytes 2..4 reserved = 0
    buf[4..8].copy_from_slice(&lifetime_secs.to_be_bytes());
    buf[8..24].copy_from_slice(&ip_to_pcp_bytes(client_ip));
    buf[24..36].copy_from_slice(&nonce);
    buf[36] = PCP_PROTO_UDP;
    // bytes 37..40 reserved = 0
    buf[40..42].copy_from_slice(&internal_port.to_be_bytes());
    buf[42..44].copy_from_slice(&external_port.to_be_bytes());
    let suggested_ip = match client_ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    buf[44..60].copy_from_slice(&ip_to_pcp_bytes(suggested_ip));
    buf
}

/// Decodes and validates an RFC 6887 PCP version 2 UDP `MAP` response packet.
///
/// Validates packet length, version (`2`), response bit + `MAP` opcode (`0x81`), result code,
/// 12-byte mapping nonce, protocol (`17` = UDP), internal port, and (when `validate_external_ip`
/// is `true` and `lifetime_secs > 0`) that the assigned external IP is not RFC 6598 CGNAT,
/// RFC 1918 private, ULA, link-local, loopback, or unspecified.
pub fn decode_pcp_map_response(
    buf: &[u8],
    expected_nonce: &[u8; 12],
    expected_internal_port: u16,
    validate_external_ip: bool,
) -> Result<PcpMapping, PcpError> {
    if buf.len() < 4 {
        return Err(PcpError::BadResponse("response shorter than 4 bytes"));
    }
    if buf[0] != PCP_VERSION {
        return Err(PcpError::BadResponse("unexpected PCP version"));
    }
    if buf[1] != (0x80 | PCP_OPCODE_MAP) {
        return Err(PcpError::BadResponse("unexpected PCP response opcode"));
    }
    let result_code = buf[3];
    if result_code != 0 {
        return Err(PcpError::ResultCode(result_code));
    }
    if buf.len() < PCP_PACKET_LEN {
        return Err(PcpError::BadResponse("MAP response shorter than 60 bytes"));
    }
    let lifetime_secs = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let epoch_secs = u32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&buf[24..36]);
    if &nonce != expected_nonce {
        return Err(PcpError::NonceMismatch);
    }
    if buf[36] != PCP_PROTO_UDP {
        return Err(PcpError::BadResponse("unexpected protocol in MAP response"));
    }
    let internal_port = u16::from_be_bytes([buf[40], buf[41]]);
    if internal_port != expected_internal_port {
        return Err(PcpError::BadResponse("internal port mismatch"));
    }
    let external_port = u16::from_be_bytes([buf[42], buf[43]]);
    let mut ext_ip_bytes = [0u8; 16];
    ext_ip_bytes.copy_from_slice(&buf[44..60]);
    let external_ip = pcp_bytes_to_ip(ext_ip_bytes);
    if validate_external_ip && lifetime_secs > 0 {
        if let Err(UpnpError::NonRoutableExternalIp { ip, range }) =
            validate_public_external_ip(external_ip)
        {
            return Err(PcpError::NonRoutableExternalIp { ip, range });
        }
    }
    Ok(PcpMapping {
        external_ip,
        external_port,
        internal_port,
        lifetime_secs,
        epoch_secs,
        nonce,
    })
}

/// Sends an RFC 6887 PCP version 2 UDP `MAP` request to `gateway` on port `5351`.
///
/// Supports both IPv4 (encoded as IPv4-mapped `::ffff:a.b.c.d`) and native IPv6 pinholes.
/// Validates the response nonce, result code, and checks that the assigned external IP is
/// publicly routable (rejecting RFC 6598 CGNAT and RFC 1918 private addresses).
pub fn pcp_map_port(
    gateway: IpAddr,
    internal_port: u16,
    external_port: u16,
    lifetime_secs: u32,
    client_ip: IpAddr,
) -> Result<PcpMapping, PcpError> {
    let nonce = random_pcp_nonce()?;
    pcp_map_port_with_addr(
        SocketAddr::new(gateway, PCP_PORT),
        internal_port,
        external_port,
        lifetime_secs,
        client_ip,
        nonce,
        Duration::from_millis(250),
        4,
    )
}

/// Variant of [`pcp_map_port`] accepting an explicit gateway `SocketAddr`, mapping `nonce`,
/// initial retransmission timeout, and attempt count.
#[allow(clippy::too_many_arguments)]
pub fn pcp_map_port_with_addr(
    gateway: SocketAddr,
    internal_port: u16,
    external_port: u16,
    lifetime_secs: u32,
    client_ip: IpAddr,
    nonce: [u8; 12],
    initial_timeout: Duration,
    attempts: u32,
) -> Result<PcpMapping, PcpError> {
    let req = encode_pcp_map_request(client_ip, internal_port, external_port, lifetime_secs, nonce);
    let bind_addr = if gateway.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = UdpSocket::bind(bind_addr).map_err(|e| PcpError::Io(e.kind()))?;
    socket
        .connect(gateway)
        .map_err(|e| PcpError::Io(e.kind()))?;

    let mut timeout = initial_timeout;
    let mut buf = [0u8; 128];
    let max_attempts = attempts.max(1);
    let mut saw_nonce_mismatch = false;
    for _ in 0..max_attempts {
        socket.send(&req).map_err(|e| PcpError::Io(e.kind()))?;
        let attempt_deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= attempt_deadline {
                break;
            }
            let remaining = (attempt_deadline - now).max(Duration::from_millis(1));
            socket
                .set_read_timeout(Some(remaining))
                .map_err(|e| PcpError::Io(e.kind()))?;
            match socket.recv(&mut buf) {
                Ok(n) => {
                    match decode_pcp_map_response(
                        &buf[..n],
                        &nonce,
                        internal_port,
                        lifetime_secs > 0,
                    ) {
                        Ok(mapping) => return Ok(mapping),
                        Err(PcpError::NonceMismatch) => {
                            // Discard stale or mismatched-nonce PCP datagrams and keep waiting
                            // until the attempt deadline for the matching response.
                            saw_nonce_mismatch = true;
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    break;
                }
                Err(e) => return Err(PcpError::Io(e.kind())),
            }
        }
        timeout *= 2;
    }
    if saw_nonce_mismatch {
        Err(PcpError::NonceMismatch)
    } else {
        Err(PcpError::Timeout)
    }
}

/// Helper to extract header value from HTTP/SSDP headers case-insensitively.
fn extract_header_value(headers: &str, target_key: &str) -> Option<String> {
    for line in headers.lines() {
        if let Some(colon) = line.find(':') {
            let key = line[..colon].trim();
            if key.eq_ignore_ascii_case(target_key) {
                return Some(line[colon + 1..].trim().to_string());
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// NAT-PMP (RFC 6886)
// ---------------------------------------------------------------------------------------------

/// A mapping granted by a NAT-PMP gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NatPmpMapping {
    /// External UDP port the gateway assigned (may differ from the one requested).
    pub external_port: u16,
    /// Lifetime granted in seconds.
    pub lifetime_secs: u32,
    /// Gateway "seconds since start of epoch" counter; a drop means the gateway rebooted.
    pub epoch_secs: u32,
}

/// NAT-PMP client for one gateway.
#[derive(Debug, Clone)]
pub struct NatPmpClient {
    gateway: SocketAddr,
    initial_timeout: Duration,
    attempts: u32,
}

impl NatPmpClient {
    /// Creates a client. Retransmission timeout starts at `initial_timeout` and doubles.
    pub fn new(gateway: SocketAddr, initial_timeout: Duration, attempts: u32) -> Self {
        Self {
            gateway,
            initial_timeout,
            attempts: attempts.max(1),
        }
    }

    /// Creates a client for the default IPv4 gateway with RFC timing.
    ///
    /// # Errors
    /// [`NatPmpError::Unsupported`] on unsupported operating systems, [`NatPmpError::NoGateway`] without a route.
    pub fn for_default_gateway() -> Result<Self, NatPmpError> {
        Ok(Self::new(
            SocketAddr::from((default_gateway()?, NATPMP_PORT)),
            Duration::from_millis(250),
            4,
        ))
    }

    fn exchange(
        &self,
        request: &[u8],
        expect_len: usize,
        expect_op: u8,
    ) -> Result<Vec<u8>, NatPmpError> {
        let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| NatPmpError::Io(e.kind()))?;
        socket
            .connect(self.gateway)
            .map_err(|e| NatPmpError::Io(e.kind()))?;
        let mut timeout = self.initial_timeout;
        let mut buf = [0u8; 64];
        for _ in 0..self.attempts {
            socket
                .send(request)
                .map_err(|e| NatPmpError::Io(e.kind()))?;
            socket
                .set_read_timeout(Some(timeout))
                .map_err(|e| NatPmpError::Io(e.kind()))?;
            // The socket is connected, so only the gateway can answer.
            match socket.recv(&mut buf) {
                Ok(n) => {
                    if n < 4 || buf[0] != 0 || buf[1] != expect_op {
                        return Err(NatPmpError::BadResponse);
                    }
                    let result = u16::from_be_bytes([buf[2], buf[3]]);
                    if result != 0 {
                        return Err(NatPmpError::ResultCode(NatPmpResultCode::from_code(result)));
                    }
                    if n != expect_len {
                        return Err(NatPmpError::BadResponse);
                    }
                    return Ok(buf[..n].to_vec());
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::ConnectionRefused
                    ) => {}
                Err(e) => return Err(NatPmpError::Io(e.kind())),
            }
            timeout *= 2;
        }
        Err(NatPmpError::Timeout)
    }

    /// Asks the gateway for its public IPv4 address (opcode 0).
    pub fn external_address(&self) -> Result<Ipv4Addr, NatPmpError> {
        let resp = self.exchange(&[0, 0], 12, 128)?;
        Ok(Ipv4Addr::new(resp[8], resp[9], resp[10], resp[11]))
    }

    /// Requests (or renews) a UDP mapping (opcode 1 = UDP in RFC 6886).
    pub fn map_udp(
        &self,
        internal_port: u16,
        suggested_external: u16,
        lifetime_secs: u32,
    ) -> Result<NatPmpMapping, NatPmpError> {
        let mut req = [0u8; 12];
        req[1] = 1; // UDP
        req[4..6].copy_from_slice(&internal_port.to_be_bytes());
        req[6..8].copy_from_slice(&suggested_external.to_be_bytes());
        req[8..12].copy_from_slice(&lifetime_secs.to_be_bytes());
        let resp = self.exchange(&req, 16, 129)?;
        if u16::from_be_bytes([resp[8], resp[9]]) != internal_port {
            return Err(NatPmpError::BadResponse);
        }
        Ok(NatPmpMapping {
            epoch_secs: u32::from_be_bytes([resp[4], resp[5], resp[6], resp[7]]),
            external_port: u16::from_be_bytes([resp[10], resp[11]]),
            lifetime_secs: u32::from_be_bytes([resp[12], resp[13], resp[14], resp[15]]),
        })
    }

    /// Removes the mapping of `internal_port` (lifetime 0, external port 0 per RFC 6886).
    pub fn unmap_udp(&self, internal_port: u16) -> Result<(), NatPmpError> {
        self.map_udp(internal_port, 0, 0).map(|_| ())
    }
}

/// Finds the default IPv4 gateway. Implemented for Linux (`/proc/net/route`) and
/// Windows (`route print -4 0.0.0.0` with `CREATE_NO_WINDOW`).
///
/// # Errors
/// [`NatPmpError::NoGateway`] without a default route, [`NatPmpError::Io`] on OS query failure.
#[cfg(target_os = "linux")]
pub fn default_gateway() -> Result<Ipv4Addr, NatPmpError> {
    let text = std::fs::read_to_string("/proc/net/route").map_err(|e| NatPmpError::Io(e.kind()))?;
    parse_proc_net_route(&text).ok_or(NatPmpError::NoGateway)
}

/// Finds the default IPv4 gateway on Windows by querying the IPv4 active routing table
/// (`route print -4 0.0.0.0`) with `CREATE_NO_WINDOW` so no console window flashes.
///
/// # Errors
/// [`NatPmpError::NoGateway`] without an active default IPv4 route, or [`NatPmpError::Io`]
/// if `route.exe` could not be executed.
#[cfg(target_os = "windows")]
pub fn default_gateway() -> Result<Ipv4Addr, NatPmpError> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let route_exe = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(|root| {
            std::path::PathBuf::from(root)
                .join("System32")
                .join("route.exe")
        })
        .filter(|p| p.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("route"));

    let output = Command::new(route_exe)
        .args(["print", "-4", "0.0.0.0"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| NatPmpError::Io(e.kind()))?;

    let text = String::from_utf8_lossy(&output.stdout);
    parse_windows_route_print(&text).ok_or(NatPmpError::NoGateway)
}

/// Finds the default IPv4 gateway. Not implemented on this operating system.
///
/// # Errors
/// Always [`NatPmpError::Unsupported`].
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn default_gateway() -> Result<Ipv4Addr, NatPmpError> {
    Err(NatPmpError::Unsupported)
}

/// Parses the text of Windows `route print -4 0.0.0.0` (locale-independent) and returns the
/// active IPv4 default gateway with the lowest route metric.
///
/// Active IPv4 default route rows always contain 5 whitespace-separated fields:
/// `0.0.0.0  0.0.0.0  <gateway_ipv4>  <interface_ipv4>  <metric_u32>`.
/// Persistent routes (4 fields) and on-link entries (non-IPv4 gateway text) are ignored.
pub fn parse_windows_route_print(text: &str) -> Option<Ipv4Addr> {
    let mut best: Option<(u32, Ipv4Addr)> = None;
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() != 5 || cols[0] != "0.0.0.0" || cols[1] != "0.0.0.0" {
            continue;
        }
        let (Ok(gw), Ok(_iface), Ok(metric)) = (
            cols[2].parse::<Ipv4Addr>(),
            cols[3].parse::<Ipv4Addr>(),
            cols[4].parse::<u32>(),
        ) else {
            continue;
        };
        if gw.is_unspecified() || gw.is_loopback() {
            continue;
        }
        if best.is_none_or(|(m, _)| metric < m) {
            best = Some((metric, gw));
        }
    }
    best.map(|(_, ip)| ip)
}

/// Parses the text of `/proc/net/route` and returns the gateway of the default route with
/// the lowest metric (flags must include UP and GATEWAY).
pub fn parse_proc_net_route(text: &str) -> Option<Ipv4Addr> {
    let mut best: Option<(u32, Ipv4Addr)> = None;
    for line in text.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 8 || cols[1] != "00000000" || cols[7] != "00000000" {
            continue;
        }
        let (Ok(gw), Ok(flags), Ok(metric)) = (
            u32::from_str_radix(cols[2], 16),
            u32::from_str_radix(cols[3], 16),
            cols[6].parse::<u32>(),
        ) else {
            continue;
        };
        if flags & 0x3 != 0x3 || gw == 0 {
            continue;
        }
        // The kernel prints the in_addr as a host-order integer.
        let ip = Ipv4Addr::from(gw.to_ne_bytes());
        if best.is_none_or(|(m, _)| metric < m) {
            best = Some((metric, ip));
        }
    }
    best.map(|(_, ip)| ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_header_value() {
        let headers = "HTTP/1.1 200 OK\r\nLocation: http://192.168.1.1:49152/root.xml\r\nServer: Router/1.0\r\n\r\n";
        assert_eq!(
            extract_header_value(headers, "LOCATION"),
            Some("http://192.168.1.1:49152/root.xml".to_string())
        );
        assert_eq!(
            extract_header_value(headers, "location"),
            Some("http://192.168.1.1:49152/root.xml".to_string())
        );
        assert_eq!(extract_header_value(headers, "NON_EXISTENT"), None);
    }

    #[test]
    fn test_parse_service_descriptor() {
        let xml = r#"
            <root xmlns="urn:schemas-upnp-org:device-1-0">
                <service>
                    <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
                    <controlURL>/ctl/IPConn</controlURL>
                </service>
            </root>
        "#;
        let (svc, ctrl) = parse_service_descriptor(xml).unwrap();
        assert_eq!(svc, "urn:schemas-upnp-org:service:WANIPConnection:1");
        assert_eq!(ctrl, "/ctl/IPConn");
        assert_eq!(
            parse_service_descriptor("<root/>"),
            Err(UpnpError::NoCompatibleService)
        );
    }

    #[test]
    fn test_spawn_upnp_mapping_is_non_blocking() {
        let start = std::time::Instant::now();
        let rx = spawn_upnp_mapping(18242);
        // Spawning must return immediately well below the 1500ms SSDP timeout.
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "spawn_upnp_mapping must not block the caller thread"
        );
        // Channel stays open until the background thread completes or drops.
        drop(rx);
    }

    #[test]
    fn proc_net_route_gateway() {
        let text =
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
                    wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
                    eth0\t00000000\t0100000A\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
                    wlan0\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0\n";
        if cfg!(target_endian = "little") {
            assert_eq!(parse_proc_net_route(text), Some(Ipv4Addr::new(10, 0, 0, 1)));
        }
        assert_eq!(parse_proc_net_route("Iface\n"), None);
    }

    #[test]
    fn windows_route_print_gateway_picks_lowest_metric_and_is_locale_independent() {
        let english_output = "\
===========================================================================\r\n\
IPv4 Route Table\r\n\
===========================================================================\r\n\
Active Routes:\r\n\
Network Destination        Netmask          Gateway       Interface  Metric\r\n\
          0.0.0.0          0.0.0.0      192.168.1.1    192.168.1.42     55\r\n\
          0.0.0.0          0.0.0.0         10.0.0.1       10.0.0.15     20\r\n\
          0.0.0.0          0.0.0.0          On-link       10.99.0.2      5\r\n\
===========================================================================\r\n\
Persistent Routes:\r\n\
  Network Address          Netmask  Gateway Address  Metric\r\n\
          0.0.0.0          0.0.0.0      172.16.0.1        1\r\n\
===========================================================================\r\n";
        assert_eq!(
            parse_windows_route_print(english_output),
            Some(Ipv4Addr::new(10, 0, 0, 1))
        );

        // Localized (e.g. German) headers and "Auf Verbindung" on-link text must parse cleanly.
        let localized_output = "\
Aktive Routen:\r\n\
     Netzwerkziel    Netzwerkmaske          Gateway    Schnittstelle Metrik\r\n\
          0.0.0.0          0.0.0.0   Auf Verbindung      192.168.56.1    10\r\n\
          0.0.0.0          0.0.0.0    192.168.178.1    192.168.178.22    35\r\n";
        assert_eq!(
            parse_windows_route_print(localized_output),
            Some(Ipv4Addr::new(192, 168, 178, 1))
        );

        // Persistent-only or empty table returns None.
        let persistent_only = "\
Persistent Routes:\r\n\
          0.0.0.0          0.0.0.0      192.168.1.1  Default\r\n";
        assert_eq!(parse_windows_route_print(persistent_only), None);
        assert_eq!(parse_windows_route_print(""), None);
    }

    #[test]
    fn test_cgnat_and_rfc1918_external_ip_validation() {
        // RFC 6598 CGNAT (100.64.0.0/10) must be rejected with explicit CGNAT warning.
        for ip in [
            Ipv4Addr::new(100, 64, 0, 1),
            Ipv4Addr::new(100, 100, 50, 25),
            Ipv4Addr::new(100, 127, 255, 254),
        ] {
            assert!(is_cgnat_ipv4(ip), "{ip} must be classified as CGNAT");
            let err = validate_public_external_ipv4(ip).unwrap_err();
            assert!(matches!(err, UpnpError::NonRoutableExternalIp { .. }));
            assert!(err.to_string().contains("CGNAT"), "{err}");
        }

        // Boundaries adjacent to 100.64.0.0/10 are public, not CGNAT.
        assert!(!is_cgnat_ipv4(Ipv4Addr::new(100, 63, 255, 255)));
        assert!(!is_cgnat_ipv4(Ipv4Addr::new(100, 128, 0, 0)));
        assert!(validate_public_external_ipv4(Ipv4Addr::new(100, 63, 255, 255)).is_ok());
        assert!(validate_public_external_ipv4(Ipv4Addr::new(100, 128, 0, 0)).is_ok());

        // RFC 1918 private ranges (10/8, 172.16/12, 192.168/16) must be rejected.
        for ip in [
            Ipv4Addr::new(10, 0, 0, 1),
            Ipv4Addr::new(172, 16, 0, 1),
            Ipv4Addr::new(172, 31, 255, 254),
            Ipv4Addr::new(192, 168, 1, 1),
        ] {
            assert!(is_rfc1918_private_ipv4(ip), "{ip} must be RFC 1918 private");
            let err = validate_public_external_ipv4(ip).unwrap_err();
            assert!(matches!(err, UpnpError::NonRoutableExternalIp { .. }));
            assert!(err.to_string().contains("RFC 1918"), "{err}");
        }

        // Loopback, unspecified, and link-local are also rejected.
        for ip in [
            Ipv4Addr::new(0, 0, 0, 0),
            Ipv4Addr::new(127, 0, 0, 1),
            Ipv4Addr::new(169, 254, 1, 1),
        ] {
            assert!(matches!(
                validate_public_external_ipv4(ip),
                Err(UpnpError::NonRoutableExternalIp { .. })
            ));
        }

        // Routable public IPv4 addresses pass validation.
        for ip in [
            Ipv4Addr::new(172, 15, 255, 255),
            Ipv4Addr::new(172, 32, 0, 1),
            Ipv4Addr::new(203, 0, 113, 5),
            Ipv4Addr::new(1, 1, 1, 1),
        ] {
            assert_eq!(validate_public_external_ipv4(ip), Ok(ip));
        }
    }
}
