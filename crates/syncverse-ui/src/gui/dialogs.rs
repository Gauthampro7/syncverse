//! Modal dialogs for watch-party hosting, connecting, keyboard shortcuts, audio/video/subtitle configuration, and engine information.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};
use egui::{Align2, Color32, Context, RichText, Vec2};
use syncverse_common::keybindings::{KeyAction, KeyBindings, KeyCombo, KeybindPreset, LogicalKey};
use syncverse_common::{
    build_unified_timeline, format_hms_timestamp, ChapterCategory, MediaBookmark, TimelineEntryKind,
};
use syncverse_sync::invite::{InviteError, RoomInvite, INVITE_SCHEME};
use syncverse_sync::{DiscoveredLanRoom, LanRoomScanner, LAN_DISCOVERY_PORT};

use crate::command::PlayerCommand;
use crate::gui::aspect_ratio::AspectRatioOverride;
use crate::gui::recent_rooms::RecentRoomStore;
use crate::gui::sidebar::{RoomMember, SidebarState};
use crate::gui::theme::CopyFeedback;

/// Computes the viewport-clamped maximum size for modal windows so none overflow compact,
/// ultra-tiny (`0x0`), or high-DPI screens.
#[inline]
pub(crate) fn modal_max_size(ctx: &Context) -> Vec2 {
    let screen = ctx.content_rect().size();
    let avail = (screen - Vec2::new(24.0, 24.0)).max(Vec2::splat(64.0));
    avail.min(screen)
}

/// Queries the local network interface IP address without external dependencies.
pub fn get_local_lan_ip() -> String {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| {
            s.connect("8.8.8.8:80")?;
            s.local_addr()
        })
        .map(|addr| addr.ip().to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string())
}

/// Modal dialog for hosting a synchronized watch-party room.
#[derive(Debug, Clone)]
pub struct HostPartyDialog {
    /// Whether the dialog window is open.
    pub is_open: bool,
    /// Port number to bind the room server to.
    pub port: u16,
    /// Room name identifier.
    pub room_name: String,
    /// Username for the local host.
    pub username: String,
    /// Detected local LAN IP address.
    pub local_ip: String,
    /// Optional room password for ChaCha20-Poly1305 E2E encryption.
    pub password: String,
    /// Whether to attempt UPnP automatic port-forwarding on router.
    pub enable_upnp: bool,
    /// Transient status message (e.g. "Copied!").
    pub status_message: Option<String>,
    /// Last STUN NAT classification for the host socket.
    pub nat_kind: Option<crate::event::NatKind>,
    /// Discovered public `"ip:port"` endpoint from STUN.
    pub public_addr: Option<String>,
    /// Last STUN probe error description, if any.
    pub nat_error: Option<String>,
    /// Peer `"ip:port"` input for UDP hole punching.
    pub peer_punch_addr: String,
    /// Latest UPnP/NAT-PMP mapping status text.
    pub upnp_status_text: Option<String>,
    /// True while a STUN public-address probe is in flight.
    pub is_probing_stun: bool,
    /// True while a UDP hole-punch burst is in flight.
    pub is_punching_peer: bool,
    /// True while UPnP/NAT-PMP router port mapping is in flight.
    pub is_upnp_mapping: bool,
    /// True while host server bind/start is pending confirmation.
    pub is_hosting_pending: bool,
    /// Inline status badge for the latest hole-punch attempt (`(message, is_ok)`).
    pub punch_status: Option<(String, bool)>,
    /// Optional UDP relay server address (`host:port`) for Symmetric NAT / CGNAT traversal.
    pub relay_addr: String,
    /// Last invite URL encoded into `cached_qr` so per-frame rendering does zero encoding work.
    cached_qr_url: String,
    /// Cached pure-Rust QR code matrix for the current invite link.
    cached_qr: Option<crate::qr_code::QrCode>,
    /// Transient `"✓ Copied"` button confirmation feedback tracker (1.8s morph).
    copy_feedback: CopyFeedback,
}

impl Default for HostPartyDialog {
    fn default() -> Self {
        Self {
            is_open: false,
            port: 18242,
            room_name: "Watch Party".to_string(),
            username: std::env::var("USER").unwrap_or_else(|_| "Host".to_string()),
            local_ip: get_local_lan_ip(),
            password: String::new(),
            enable_upnp: true,
            status_message: None,
            nat_kind: None,
            public_addr: None,
            nat_error: None,
            peer_punch_addr: String::new(),
            upnp_status_text: None,
            is_probing_stun: false,
            is_punching_peer: false,
            is_upnp_mapping: false,
            is_hosting_pending: false,
            punch_status: None,
            relay_addr: String::new(),
            cached_qr_url: String::new(),
            cached_qr: None,
            copy_feedback: CopyFeedback::new(),
        }
    }
}

impl HostPartyDialog {
    /// Opens the dialog and refreshes the local LAN IP address.
    pub fn open(&mut self) {
        self.is_open = true;
        self.local_ip = get_local_lan_ip();
        self.status_message = None;
        self.is_hosting_pending = false;
    }

    /// Returns a reference to the transient copy confirmation tracker.
    pub fn copy_feedback(&self) -> &CopyFeedback {
        &self.copy_feedback
    }

    /// Returns the currently cached invite [`crate::qr_code::QrCode`], if encoded.
    pub fn cached_qr(&self) -> Option<&crate::qr_code::QrCode> {
        self.cached_qr.as_ref()
    }

    /// Returns the invite URL key currently stored in the QR cache.
    pub fn cached_qr_url(&self) -> &str {
        &self.cached_qr_url
    }

    /// Ensures the cached QR code matches `invite_url`, re-encoding only when the URL changes.
    pub fn ensure_invite_qr_cached(
        &mut self,
        invite_url: &str,
    ) -> Option<&crate::qr_code::QrCode> {
        if self.cached_qr_url != invite_url {
            self.cached_qr_url.clear();
            self.cached_qr_url.push_str(invite_url);
            self.cached_qr = crate::qr_code::QrCode::encode_str(invite_url).ok();
        }
        self.cached_qr.as_ref()
    }

    /// Builds a shareable [`RoomInvite`] from the dialog's public (STUN) or local LAN endpoint,
    /// room name, and optional password.
    pub fn build_invite(&self) -> RoomInvite {
        let (host, port) = self
            .public_addr
            .as_deref()
            .and_then(|s| s.trim().parse::<SocketAddr>().ok())
            .map(|sa| (sa.ip().to_string(), sa.port()))
            .unwrap_or_else(|| {
                let h = self.local_ip.trim();
                let host = if h.is_empty() { "127.0.0.1" } else { h };
                (host.to_string(), self.port.max(1))
            });

        let room = {
            let trimmed = self.room_name.trim();
            if trimmed.is_empty() {
                "Watch Party"
            } else {
                trimmed
            }
        };
        let password = {
            let trimmed = self.password.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };

        let relay = {
            let trimmed = self.relay_addr.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };

        RoomInvite::new(host, port, room, password).with_relay(relay)
    }

    /// Encodes the current host configuration as a shareable `syncverse://...` invite link.
    pub fn invite_link(&self) -> String {
        self.build_invite().encode()
    }

    /// Dispatches the optional relay configuration (`SetRelayAddr`) followed by `HostParty`
    /// in deterministic order so the runtime applies the relay before binding the room.
    pub fn submit_host(
        &mut self,
        sidebar: &mut SidebarState,
        command_tx: &Sender<PlayerCommand>,
    ) {
        let pwd = if self.password.trim().is_empty() {
            None
        } else {
            Some(self.password.trim().to_string())
        };
        let relay = {
            let trimmed = self.relay_addr.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
        self.is_hosting_pending = true;
        self.is_upnp_mapping = self.enable_upnp;
        if let Some(relay_addr) = relay {
            let _ = command_tx.send(PlayerCommand::SetRelayAddr(Some(relay_addr)));
        }
        let _ = command_tx.send(PlayerCommand::HostParty {
            port: self.port,
            room: self.room_name.clone(),
            username: self.username.clone(),
            password: pwd,
            enable_upnp: self.enable_upnp,
        });

        sidebar.members = vec![RoomMember::new(
            self.username.clone(),
            true,
            true,
            0.0,
        )];
        sidebar.local_username = self.username.clone();
    }

    /// Renders the Host Party modal dialog if open.
    pub fn show(
        &mut self,
        ctx: &Context,
        sidebar: &mut SidebarState,
        command_tx: &Sender<PlayerCommand>,
    ) {
        if !self.is_open {
            return;
        }

        let mut is_open = self.is_open;
        let mut close_clicked = false;
        let screen = ctx.content_rect();
        let max_size = modal_max_size(ctx);
        let input_w = (max_size.x - 150.0).clamp(80.0, 220.0);

        egui::Window::new("🌐 Host Watch Party Room")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .vscroll(true)
            .default_width(420.0f32.min(max_size.x))
            .max_size(max_size)
            .constrain_to(screen)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Host a deterministic clock-synchronized watch party.")
                        .italics()
                        .color(Color32::from_rgb(156, 163, 175)),
                );
                ui.separator();

                egui::Grid::new("host_party_grid")
                    .num_columns(2)
                    .spacing([10.0, 8.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Room Name:").strong());
                        ui.add(
                            egui::TextEdit::singleline(&mut self.room_name).desired_width(input_w),
                        );
                        ui.end_row();

                        ui.label(RichText::new("Server Port:").strong());
                        ui.add(egui::DragValue::new(&mut self.port).range(1024..=65535));
                        ui.end_row();

                        ui.label(RichText::new("Your Username:").strong());
                        ui.add(
                            egui::TextEdit::singleline(&mut self.username).desired_width(input_w),
                        );
                        ui.end_row();

                        ui.label(RichText::new("Room Password:").strong());
                        ui.add(
                            egui::TextEdit::singleline(&mut self.password)
                                .password(true)
                                .desired_width(input_w),
                        )
                        .on_hover_text(
                            "Optional password for ChaCha20-Poly1305 end-to-end encryption",
                        );
                        ui.end_row();
                    });

                ui.add_space(4.0);
                ui.checkbox(
                    &mut self.enable_upnp,
                    "Enable UPnP automatic port-forwarding on router",
                )
                .on_hover_text(
                    "Allows WAN friends to connect automatically without manual router port-forwarding",
                );

                ui.add_space(8.0);
                ui.group(|ui| {
                    ui.label(
                        RichText::new("Your Connection Addresses:")
                            .strong()
                            .color(Color32::from_rgb(56, 189, 248)),
                    );
                    ui.horizontal_wrapped(|ui| {
                        let lan_addr = format!("{}:{}", self.local_ip, self.port);
                        ui.label(format!("LAN / Wi-Fi / VPN: {}", lan_addr));
                        if self
                            .copy_feedback
                            .copy_button(ui, "host_lan", "📋 Copy")
                            .on_hover_text("Copy LAN address to clipboard")
                            .clicked()
                        {
                            ui.ctx().copy_text(lan_addr);
                            self.copy_feedback.trigger("host_lan");
                        }
                    });

                    ui.horizontal_wrapped(|ui| {
                        let loopback_addr = format!("127.0.0.1:{}", self.port);
                        ui.label(format!("Localhost: {}", loopback_addr));
                        if self
                            .copy_feedback
                            .copy_button(ui, "host_localhost", "📋 Copy")
                            .on_hover_text("Copy localhost address to clipboard")
                            .clicked()
                        {
                            ui.ctx().copy_text(loopback_addr);
                            self.copy_feedback.trigger("host_localhost");
                        }
                    });

                    ui.add_space(4.0);
                    let invite_uri = self.invite_link();
                    self.ensure_invite_qr_cached(&invite_uri);
                    ui.horizontal_wrapped(|ui| {
                        if self
                            .copy_feedback
                            .copy_button(ui, "host_invite_link", "🔗 Copy Invite Link")
                            .on_hover_text(format!("Copy shareable invite code: {}", invite_uri))
                            .clicked()
                        {
                            ui.ctx().copy_text(invite_uri.clone());
                            self.copy_feedback.trigger("host_invite_link");
                        }
                        ui.label(
                            RichText::new("One-click syncverse:// room invite")
                                .small()
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                    });

                    egui::CollapsingHeader::new(
                        RichText::new("📱 Show Invite QR Code").strong(),
                    )
                    .id_salt("host_invite_qr_collapse")
                    .default_open(false)
                    .show(ui, |ui| {
                        let qr_size = (ui.available_width() - 16.0)
                            .min((max_size.x - 48.0).max(88.0))
                            .min((max_size.y * 0.55).max(88.0))
                            .clamp(88.0, 180.0);
                        if let Some(ref qr) = self.cached_qr {
                            ui.vertical_centered(|ui| {
                                crate::qr_code::render_qr_code(ui, qr, qr_size);
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new("Scan to share syncverse:// invite link")
                                        .small()
                                        .color(Color32::from_rgb(148, 163, 184)),
                                );
                            });
                        } else {
                            ui.label(
                                RichText::new("Invite link exceeds QR code byte limit (271 bytes).")
                                    .small()
                                    .italics()
                                    .color(Color32::from_rgb(251, 146, 60)),
                            );
                        }
                    });

                    ui.label(
                        RichText::new(
                            "Share this address with friends so they can join your synchronized room.",
                        )
                        .small()
                        .color(Color32::from_rgb(148, 163, 184)),
                    );

                    if self.is_upnp_mapping {
                        ui.horizontal_wrapped(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Mapping router port via UPnP...")
                                    .small()
                                    .color(Color32::from_rgb(250, 204, 21)),
                            );
                        });
                    } else if let Some(ref upnp_txt) = self.upnp_status_text {
                        let upnp_color = if upnp_txt.contains("mapped") {
                            Color32::from_rgb(74, 222, 128)
                        } else {
                            Color32::from_rgb(251, 146, 60)
                        };
                        ui.label(
                            RichText::new(format!("Port Mapping: {}", upnp_txt))
                                .small()
                                .color(upnp_color),
                        );
                    }
                });

                ui.add_space(6.0);
                ui.group(|ui| {
                    ui.label(
                        RichText::new("WAN / NAT Traversal (STUN & Hole Punch):")
                            .strong()
                            .color(Color32::from_rgb(56, 189, 248)),
                    );
                    ui.horizontal_wrapped(|ui| {
                        if self.is_probing_stun {
                            ui.spinner();
                            ui.add_enabled(false, egui::Button::new("Probing STUN..."));
                        } else if ui.button("🔍 Detect Public Address").clicked() {
                            self.is_probing_stun = true;
                            self.nat_error = None;
                            let _ = command_tx.send(PlayerCommand::DetectPublicAddress);
                        }
                        if let Some(ref pub_addr) = self.public_addr {
                            ui.label(
                                RichText::new(pub_addr)
                                    .monospace()
                                    .color(Color32::from_rgb(74, 222, 128)),
                            );
                            if self
                                .copy_feedback
                                .copy_button(ui, "host_public_addr", "📋 Copy")
                                .clicked()
                            {
                                ui.ctx().copy_text(pub_addr.clone());
                                self.copy_feedback.trigger("host_public_addr");
                            }
                        }
                    });
                    if let Some(kind) = self.nat_kind {
                        let (badge_color, badge_prefix) = match kind {
                            crate::event::NatKind::Open
                            | crate::event::NatKind::EndpointIndependent => {
                                (Color32::from_rgb(74, 222, 128), "✓")
                            }
                            crate::event::NatKind::Symmetric => {
                                (Color32::from_rgb(248, 113, 113), "⚠")
                            }
                            crate::event::NatKind::Unknown => {
                                (Color32::from_rgb(148, 163, 184), "•")
                            }
                        };
                        ui.label(
                            RichText::new(format!("{} NAT Type: {:?}", badge_prefix, kind))
                                .small()
                                .color(badge_color),
                        );
                    }
                    if let Some(ref err) = self.nat_error {
                        ui.label(
                            RichText::new(format!("✖ STUN: {}", err))
                                .small()
                                .color(Color32::from_rgb(248, 113, 113)),
                        );
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Allow peer (hole punch):");
                        let punch_w = (max_size.x - 60.0).clamp(80.0, 175.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.peer_punch_addr)
                                .hint_text("ip:port")
                                .desired_width(punch_w),
                        );
                        let can_punch =
                            !self.peer_punch_addr.trim().is_empty() && !self.is_punching_peer;
                        if self.is_punching_peer {
                            ui.spinner();
                            ui.add_enabled(false, egui::Button::new("Punching..."));
                        } else if ui
                            .add_enabled(can_punch, egui::Button::new("🔓 Punch"))
                            .on_disabled_hover_text("Enter a peer's public ip:port first")
                            .clicked()
                        {
                            self.is_punching_peer = true;
                            self.punch_status =
                                Some(("Hole punch packets dispatched...".to_string(), true));
                            let _ = command_tx.send(PlayerCommand::PunchPeer(
                                self.peer_punch_addr.trim().to_string(),
                            ));
                        }
                    });
                    if let Some((ref status, is_ok)) = self.punch_status {
                        let color = if is_ok {
                            Color32::from_rgb(74, 222, 128)
                        } else {
                            Color32::from_rgb(248, 113, 113)
                        };
                        ui.label(RichText::new(status).small().color(color));
                    }
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Relay Server (optional, for CGNAT):");
                        let relay_w = (max_size.x - 60.0).clamp(80.0, 220.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.relay_addr)
                                .hint_text("relay.example.com:18243")
                                .desired_width(relay_w),
                        )
                        .on_hover_text(
                            "Optional UDP relay server for Symmetric NAT or carrier-grade NAT (CGNAT)",
                        );
                    });
                });

                if let Some(ref msg) = self.status_message {
                    ui.add_space(4.0);
                    ui.label(RichText::new(msg).color(Color32::from_rgb(74, 222, 128)));
                }

                ui.add_space(10.0);
                ui.separator();

                ui.horizontal_wrapped(|ui| {
                    if ui.button("Cancel").clicked() {
                        close_clicked = true;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.is_hosting_pending {
                            ui.spinner();
                            ui.add_enabled(false, egui::Button::new("Starting Room..."));
                        } else if ui
                            .button(
                                RichText::new("★ Start Hosting Room")
                                    .strong()
                                    .color(Color32::from_rgb(34, 197, 94)),
                            )
                            .clicked()
                        {
                            self.submit_host(sidebar, command_tx);
                            close_clicked = true;
                        }
                    });
                });
            });

        self.is_open = is_open && !close_clicked;
    }
}

/// Modal dialog for connecting to a remote watch-party host.
pub struct ConnectPartyDialog {
    /// Whether the dialog window is open.
    pub is_open: bool,
    /// Target host address string (e.g. "127.0.0.1:18242" or "192.168.1.10:18242").
    pub host_addr: String,
    /// Room name identifier.
    pub room_name: String,
    /// Username for the local client.
    pub username: String,
    /// Optional room password for ChaCha20-Poly1305 E2E encryption.
    pub password: String,
    /// Error message on validation failure.
    pub error_msg: Option<String>,
    /// Last STUN NAT classification for the local socket.
    pub nat_kind: Option<crate::event::NatKind>,
    /// Discovered public `"ip:port"` endpoint to share with the host.
    pub public_addr: Option<String>,
    /// Last STUN probe error description, if any.
    pub nat_error: Option<String>,
    /// Whether to run UDP hole punching before connecting.
    pub use_hole_punch: bool,
    /// True while a STUN public-address probe is in flight.
    pub is_probing_stun: bool,
    /// Quick-paste `syncverse://...` invite link input buffer.
    pub invite_link_input: String,
    /// True once a pasted `syncverse://...` invite link was cleanly decoded and applied.
    pub invite_parsed: bool,
    /// Inline parse error when an invalid `syncverse://...` invite link is pasted.
    pub invite_error: Option<String>,
    /// True while a room connection handshake is in flight.
    pub is_connecting_pending: bool,
    /// Optional UDP relay server address (`host:port`) for Symmetric NAT / CGNAT traversal.
    pub relay_addr: String,
    /// Transient `"✓ Copied"` button confirmation feedback tracker (1.8s morph).
    copy_feedback: CopyFeedback,
    /// Active non-blocking UDP LAN room scanner (bound ONLY while `is_open == true`).
    lan_scanner: Option<LanRoomScanner>,
    /// Prevents re-attempting UDP bind every frame if port is busy/sandboxed during one open cycle.
    lan_scanner_attempted: bool,
    /// Latest discovered local-network watch-party rooms.
    discovered_lan_rooms: Vec<DiscoveredLanRoom>,
    /// When `true`, `discovered_lan_rooms` was explicitly injected (e.g. deterministic UI tests)
    /// and must not be overwritten by live UDP polling until re-opened.
    manual_lan_rooms: bool,
}

impl std::fmt::Debug for ConnectPartyDialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectPartyDialog")
            .field("is_open", &self.is_open)
            .field("host_addr", &self.host_addr)
            .field("room_name", &self.room_name)
            .field("username", &self.username)
            .field("relay_addr", &self.relay_addr)
            .field("lan_scanner_active", &self.lan_scanner.is_some())
            .field("discovered_lan_rooms", &self.discovered_lan_rooms)
            .finish()
    }
}

impl Clone for ConnectPartyDialog {
    fn clone(&self) -> Self {
        Self {
            is_open: self.is_open,
            host_addr: self.host_addr.clone(),
            room_name: self.room_name.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            error_msg: self.error_msg.clone(),
            nat_kind: self.nat_kind,
            public_addr: self.public_addr.clone(),
            nat_error: self.nat_error.clone(),
            use_hole_punch: self.use_hole_punch,
            is_probing_stun: self.is_probing_stun,
            invite_link_input: self.invite_link_input.clone(),
            invite_parsed: self.invite_parsed,
            invite_error: self.invite_error.clone(),
            is_connecting_pending: self.is_connecting_pending,
            relay_addr: self.relay_addr.clone(),
            copy_feedback: self.copy_feedback.clone(),
            lan_scanner: None,
            lan_scanner_attempted: false,
            discovered_lan_rooms: self.discovered_lan_rooms.clone(),
            manual_lan_rooms: self.manual_lan_rooms,
        }
    }
}

impl Default for ConnectPartyDialog {
    fn default() -> Self {
        Self {
            is_open: false,
            host_addr: "127.0.0.1:18242".to_string(),
            room_name: "Watch Party".to_string(),
            username: std::env::var("USER").unwrap_or_else(|_| "Peer".to_string()),
            password: String::new(),
            error_msg: None,
            nat_kind: None,
            public_addr: None,
            nat_error: None,
            use_hole_punch: false,
            is_probing_stun: false,
            invite_link_input: String::new(),
            invite_parsed: false,
            invite_error: None,
            is_connecting_pending: false,
            relay_addr: String::new(),
            copy_feedback: CopyFeedback::new(),
            lan_scanner: None,
            lan_scanner_attempted: false,
            discovered_lan_rooms: Vec::new(),
            manual_lan_rooms: false,
        }
    }
}

impl ConnectPartyDialog {
    /// Opens the connection dialog and starts non-blocking LAN room discovery on [`LAN_DISCOVERY_PORT`].
    pub fn open(&mut self) {
        self.is_open = true;
        self.error_msg = None;
        self.invite_error = None;
        self.is_connecting_pending = false;
        self.manual_lan_rooms = false;
        self.lan_scanner_attempted = true;
        self.lan_scanner = LanRoomScanner::bind(LAN_DISCOVERY_PORT).ok();
    }

    /// Closes the connection dialog and releases any active LAN discovery UDP socket immediately.
    pub fn close(&mut self) {
        self.is_open = false;
        self.lan_scanner = None;
        self.lan_scanner_attempted = false;
    }

    /// Injects an explicit list of discovered LAN watch-party rooms for deterministic testing.
    pub fn set_discovered_lan_rooms(&mut self, rooms: Vec<DiscoveredLanRoom>) {
        self.discovered_lan_rooms = rooms;
        self.manual_lan_rooms = true;
    }

    /// Returns the currently displayed list of discovered LAN watch-party rooms.
    pub fn discovered_lan_rooms(&self) -> &[DiscoveredLanRoom] {
        &self.discovered_lan_rooms
    }

    /// Returns `true` when a live non-blocking [`LanRoomScanner`] UDP socket is currently bound.
    pub fn has_active_lan_scanner(&self) -> bool {
        self.lan_scanner.is_some()
    }

    /// Parses a `syncverse://...` room invite code and auto-fills host address, port,
    /// room name, and optional password.
    pub fn try_apply_invite(&mut self, uri: &str) -> Result<RoomInvite, InviteError> {
        match RoomInvite::decode(uri) {
            Ok(invite) => {
                let host_fmt = if invite.host.contains(':') && !invite.host.starts_with('[') {
                    format!("[{}]:{}", invite.host, invite.port)
                } else {
                    format!("{}:{}", invite.host, invite.port)
                };
                self.host_addr = host_fmt;
                self.room_name = invite.room.clone();
                self.password = invite.password.clone().unwrap_or_default();
                self.relay_addr = invite.relay.clone().unwrap_or_default();
                self.invite_parsed = true;
                self.invite_error = None;
                self.error_msg = None;
                Ok(invite)
            }
            Err(err) => {
                self.invite_parsed = false;
                self.invite_error = Some(err.to_string());
                Err(err)
            }
        }
    }

    /// Dispatches the connect command (and optional hole punch in the correct order:
    /// `ConnectParty` FIRST so the runtime creates `nat_mux`, THEN `PunchPeer`).
    pub fn submit_connect(
        &mut self,
        sidebar: &mut SidebarState,
        command_tx: &Sender<PlayerCommand>,
    ) -> bool {
        if self.host_addr.trim().is_empty() {
            self.error_msg = Some("Please provide a host address.".to_string());
            return false;
        }

        let pwd = if self.password.trim().is_empty() {
            None
        } else {
            Some(self.password.trim().to_string())
        };
        let relay = {
            let trimmed = self.relay_addr.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        };
        let target_addr = self.host_addr.trim().to_string();

        // CRITICAL ORDERING: emit SetRelayAddr BEFORE ConnectParty (when configured) so core
        // attaches the relay alongside the client socket, and ConnectParty BEFORE PunchPeer so
        // core binds nat_mux first.
        if let Some(relay_addr) = relay {
            let _ = command_tx.send(PlayerCommand::SetRelayAddr(Some(relay_addr)));
        }
        let _ = command_tx.send(PlayerCommand::ConnectParty {
            addr: target_addr.clone(),
            room: self.room_name.clone(),
            username: self.username.clone(),
            password: pwd,
        });
        if self.use_hole_punch {
            let _ = command_tx.send(PlayerCommand::PunchPeer(target_addr));
        }

        self.is_connecting_pending = true;
        sidebar.party_connection_state = Some(crate::event::PartyConnectionState::Connecting);
        sidebar.members = vec![RoomMember::new(
            self.username.clone(),
            true,
            false,
            0.0,
        )];
        sidebar.local_username = self.username.clone();
        true
    }

    /// Renders the Connect Party modal dialog if open (without saved/recent room persistence).
    pub fn show(
        &mut self,
        ctx: &Context,
        sidebar: &mut SidebarState,
        command_tx: &Sender<PlayerCommand>,
    ) {
        let mut empty_rooms = RecentRoomStore::new();
        let _ = self.show_with_recent_rooms(ctx, sidebar, command_tx, &mut empty_rooms);
    }

    /// Renders the Connect Party modal dialog alongside the persistent **Saved & Recent Rooms**
    /// list (pinned-first, 1-click autofill, pin/unpin, remove; never stores passcodes).
    ///
    /// Returns `(connected_room, rooms_mutated)`:
    /// - `connected_room`: `Some((host_addr, relay_addr, username))` when the user initiates a
    ///   connection during this frame.
    /// - `rooms_mutated`: `true` when the user pinned, unpinned, or removed a saved room entry.
    pub fn show_with_recent_rooms(
        &mut self,
        ctx: &Context,
        sidebar: &mut SidebarState,
        command_tx: &Sender<PlayerCommand>,
        recent_rooms: &mut RecentRoomStore,
    ) -> (Option<(String, Option<String>, String)>, bool) {
        if !self.is_open {
            self.lan_scanner = None;
            self.lan_scanner_attempted = false;
            return (None, false);
        }

        if !self.manual_lan_rooms {
            if self.lan_scanner.is_none() && !self.lan_scanner_attempted {
                self.lan_scanner_attempted = true;
                self.lan_scanner = LanRoomScanner::bind(LAN_DISCOVERY_PORT).ok();
            }
            if let Some(ref mut scanner) = self.lan_scanner {
                scanner.poll(Instant::now());
                self.discovered_lan_rooms = scanner.rooms();
                ctx.request_repaint_after(Duration::from_millis(500));
            }
        }

        let mut is_open = self.is_open;
        let mut close_clicked = false;
        let mut connected_room: Option<(String, Option<String>, String)> = None;
        let mut rooms_mutated = false;
        let screen = ctx.content_rect();
        let max_size = modal_max_size(ctx);
        let input_w = (max_size.x - 150.0).clamp(80.0, 220.0);

        egui::Window::new("🔗 Connect to Watch Party")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .vscroll(true)
            .default_width(400.0f32.min(max_size.x))
            .default_height(560.0f32.min(max_size.y))
            .max_size(max_size)
            .constrain_to(screen)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Connect to a friend's watch party room.")
                        .italics()
                        .color(Color32::from_rgb(156, 163, 175)),
                );
                ui.separator();

                // Zero-config LAN Watch-Party Discovery list (visible immediately without scrolling)
                ui.group(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("🏠 Local Rooms on LAN")
                                .strong()
                                .color(Color32::from_rgb(125, 211, 252)),
                        );
                        if !self.discovered_lan_rooms.is_empty() {
                            ui.label(
                                RichText::new(format!("({})", self.discovered_lan_rooms.len()))
                                    .small()
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                        }
                    });
                    if self.discovered_lan_rooms.is_empty() {
                        ui.label(
                            RichText::new("Scanning local network for hosted rooms...")
                                .small()
                                .italics()
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                    } else {
                        let lan_list_h = (max_size.y * 0.22).clamp(48.0, 96.0);
                        let mut clicked_addr: Option<String> = None;
                        egui::ScrollArea::vertical()
                            .id_salt("connect_party_lan_rooms_scroll")
                            .max_height(lan_list_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                for room in &self.discovered_lan_rooms {
                                    let title_label = if room.media_title.trim().is_empty() {
                                        "No media loaded"
                                    } else {
                                        room.media_title.trim()
                                    };
                                    let mut badges = format!("👥 {}", room.peer_count);
                                    if room.room_locked {
                                        badges.push_str(" 🔒");
                                    }
                                    if room.has_passcode {
                                        badges.push_str(" 🔑");
                                    }
                                    let row_text = format!(
                                        "{} · {}  [{}]",
                                        room.host_username, title_label, badges
                                    );
                                    let is_selected =
                                        self.host_addr.trim() == room.connect_addr.to_string();
                                    let btn = egui::Button::new(
                                        RichText::new(row_text).small().color(if is_selected {
                                            Color32::from_rgb(125, 211, 252)
                                        } else {
                                            Color32::from_rgb(226, 232, 240)
                                        }),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Truncate)
                                    .min_size(Vec2::new(ui.available_width().max(80.0), 22.0));
                                    if ui
                                        .add(btn)
                                        .on_hover_text(format!(
                                            "Click to fill {} ({})",
                                            room.connect_addr, title_label
                                        ))
                                        .clicked()
                                    {
                                        clicked_addr = Some(room.connect_addr.to_string());
                                    }
                                }
                            });
                        if let Some(addr) = clicked_addr {
                            self.host_addr = addr;
                            self.error_msg = None;
                        }
                    }
                });

                // Saved & Recent Watch-Party Rooms (pinned first, 1-click autofill, never stores passcodes)
                if !recent_rooms.entries().is_empty() {
                    ui.add_space(4.0);
                    ui.group(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("⭐ Saved & Recent Rooms")
                                    .strong()
                                    .color(Color32::from_rgb(250, 204, 21)),
                            );
                            ui.label(
                                RichText::new(format!("({})", recent_rooms.entries().len()))
                                    .small()
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                        });

                        let saved_list_h = (max_size.y * 0.22).clamp(48.0, 96.0);
                        let mut toggle_pin_host: Option<String> = None;
                        let mut remove_host: Option<String> = None;
                        let mut fill_room: Option<(String, Option<String>, String)> = None;

                        egui::ScrollArea::vertical()
                            .id_salt("connect_party_recent_rooms_scroll")
                            .max_height(saved_list_h)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                for (idx, entry) in recent_rooms.entries().iter().enumerate() {
                                    ui.push_id(idx, |ui| {
                                        ui.horizontal(|ui| {
                                            let (pin_glyph, pin_color, pin_tip) = if entry.pinned {
                                                (
                                                    "★",
                                                    Color32::from_rgb(250, 204, 21),
                                                    "Unpin saved room",
                                                )
                                            } else {
                                                (
                                                    "☆",
                                                    Color32::from_rgb(148, 163, 184),
                                                    "Pin saved room to top",
                                                )
                                            };
                                            if ui
                                                .small_button(
                                                    RichText::new(pin_glyph).color(pin_color),
                                                )
                                                .on_hover_text(pin_tip)
                                                .clicked()
                                            {
                                                toggle_pin_host = Some(entry.host_addr.clone());
                                            }

                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if ui
                                                        .small_button(
                                                            RichText::new("×").color(
                                                                Color32::from_rgb(148, 163, 184),
                                                            ),
                                                        )
                                                        .on_hover_text("Remove saved room")
                                                        .clicked()
                                                    {
                                                        remove_host = Some(entry.host_addr.clone());
                                                    }

                                                    ui.with_layout(
                                                        egui::Layout::left_to_right(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            let is_selected = self
                                                                .host_addr
                                                                .trim()
                                                                .eq_ignore_ascii_case(
                                                                    &entry.host_addr,
                                                                );
                                                            let mut label = if entry.name
                                                                == entry.host_addr
                                                            {
                                                                entry.host_addr.clone()
                                                            } else {
                                                                format!(
                                                                    "{} · {}",
                                                                    entry.name, entry.host_addr
                                                                )
                                                            };
                                                            if !entry.username.is_empty() {
                                                                label.push_str(&format!(
                                                                    " ({})",
                                                                    entry.username
                                                                ));
                                                            }
                                                            if entry.relay_addr.is_some() {
                                                                label.push_str(" [Relay]");
                                                            }
                                                            let btn = egui::Button::new(
                                                                RichText::new(label).small().color(
                                                                    if is_selected {
                                                                        Color32::from_rgb(
                                                                            125, 211, 252,
                                                                        )
                                                                    } else {
                                                                        Color32::from_rgb(
                                                                            226, 232, 240,
                                                                        )
                                                                    },
                                                                ),
                                                            )
                                                            .wrap_mode(
                                                                egui::TextWrapMode::Truncate,
                                                            )
                                                            .min_size(Vec2::new(
                                                                ui.available_width().max(60.0),
                                                                22.0,
                                                            ));
                                                            let tip = match &entry.relay_addr {
                                                                Some(r) => format!(
                                                                    "Click to autofill {}\nRelay: {}",
                                                                    entry.host_addr, r
                                                                ),
                                                                None => format!(
                                                                    "Click to autofill {}",
                                                                    entry.host_addr
                                                                ),
                                                            };
                                                            if ui
                                                                .add(btn)
                                                                .on_hover_text(tip)
                                                                .clicked()
                                                            {
                                                                fill_room = Some((
                                                                    entry.host_addr.clone(),
                                                                    entry.relay_addr.clone(),
                                                                    entry.username.clone(),
                                                                ));
                                                            }
                                                        },
                                                    );
                                                },
                                            );
                                        });
                                    });
                                }
                            });

                        if let Some(host) = toggle_pin_host {
                            if recent_rooms.toggle_pin(&host).is_some() {
                                rooms_mutated = true;
                            }
                        }
                        if let Some(host) = remove_host {
                            if recent_rooms.remove(&host) {
                                rooms_mutated = true;
                            }
                        }
                        if let Some((host, relay, user)) = fill_room {
                            self.host_addr = host;
                            self.relay_addr = relay.unwrap_or_default();
                            if !user.is_empty() {
                                self.username = user;
                            }
                            self.error_msg = None;
                        }
                    });
                }
                ui.add_space(4.0);

                // Quick-paste syncverse:// invite link row
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Invite Link:").strong());
                    let invite_resp = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.invite_link_input)
                                .hint_text("syncverse://host:port/room?pw=...")
                                .desired_width(input_w),
                        )
                        .on_hover_text("Paste a syncverse:// invite link to auto-fill room details");
                    if invite_resp.changed() {
                        let raw = self.invite_link_input.trim().to_string();
                        if raw.is_empty() {
                            self.invite_parsed = false;
                            self.invite_error = None;
                        } else {
                            let _ = self.try_apply_invite(&raw);
                        }
                    }
                    if self.invite_parsed {
                        ui.label(
                            RichText::new("✓ Invite parsed")
                                .small()
                                .strong()
                                .color(Color32::from_rgb(74, 222, 128)),
                        );
                    }
                });
                if let Some(ref inv_err) = self.invite_error {
                    ui.label(
                        RichText::new(format!("⚠ {}", inv_err))
                            .small()
                            .color(Color32::from_rgb(248, 113, 113)),
                    );
                }
                ui.add_space(4.0);

                egui::Grid::new("connect_party_grid")
                    .num_columns(2)
                    .spacing([10.0, 8.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Host Address:").strong());
                        let host_resp = ui
                            .add(
                                egui::TextEdit::singleline(&mut self.host_addr)
                                    .desired_width(input_w),
                            )
                            .on_hover_text(
                                "e.g. 192.168.1.50:18242, 127.0.0.1:18242, or paste a syncverse:// link",
                            );
                        if host_resp.changed()
                            && self.host_addr.trim().starts_with(INVITE_SCHEME)
                        {
                            let raw = self.host_addr.trim().to_string();
                            self.invite_link_input = raw.clone();
                            let _ = self.try_apply_invite(&raw);
                        }
                        ui.end_row();

                        ui.label(RichText::new("Your Username:").strong());
                        ui.add(
                            egui::TextEdit::singleline(&mut self.username).desired_width(input_w),
                        );
                        ui.end_row();

                        ui.label(RichText::new("Room Name:").strong());
                        ui.add(
                            egui::TextEdit::singleline(&mut self.room_name).desired_width(input_w),
                        );
                        ui.end_row();

                        ui.label(RichText::new("Room Password:").strong());
                        ui.add(
                            egui::TextEdit::singleline(&mut self.password)
                                .password(true)
                                .desired_width(input_w),
                        )
                        .on_hover_text(
                            "Optional password for ChaCha20-Poly1305 end-to-end encryption",
                        );
                        ui.end_row();
                    });

                ui.add_space(6.0);
                ui.group(|ui| {
                    ui.horizontal_wrapped(|ui| {
                        if self.is_probing_stun {
                            ui.spinner();
                            ui.add_enabled(false, egui::Button::new("Probing STUN..."));
                        } else if ui.button("🔍 Detect My Public Address").clicked() {
                            self.is_probing_stun = true;
                            self.nat_error = None;
                            let _ = command_tx.send(PlayerCommand::DetectPublicAddress);
                        }
                        if let Some(ref pub_addr) = self.public_addr {
                            ui.label(
                                RichText::new(pub_addr)
                                    .monospace()
                                    .color(Color32::from_rgb(74, 222, 128)),
                            );
                            if self
                                .copy_feedback
                                .copy_button(ui, "connect_public_addr", "📋 Copy")
                                .clicked()
                            {
                                ui.ctx().copy_text(pub_addr.clone());
                                self.copy_feedback.trigger("connect_public_addr");
                            }
                        }
                    });
                    if let Some(kind) = self.nat_kind {
                        let (badge_color, badge_prefix) = match kind {
                            crate::event::NatKind::Open
                            | crate::event::NatKind::EndpointIndependent => {
                                (Color32::from_rgb(74, 222, 128), "✓")
                            }
                            crate::event::NatKind::Symmetric => {
                                (Color32::from_rgb(248, 113, 113), "⚠")
                            }
                            crate::event::NatKind::Unknown => {
                                (Color32::from_rgb(148, 163, 184), "•")
                            }
                        };
                        ui.label(
                            RichText::new(format!("{} NAT Type: {:?}", badge_prefix, kind))
                                .small()
                                .color(badge_color),
                        );
                    }
                    if let Some(ref err) = self.nat_error {
                        ui.label(
                            RichText::new(format!("✖ STUN: {}", err))
                                .small()
                                .color(Color32::from_rgb(248, 113, 113)),
                        );
                    }
                    let punch_allowed = self.nat_kind != Some(crate::event::NatKind::Symmetric);
                    ui.add_enabled(
                        punch_allowed,
                        egui::Checkbox::new(&mut self.use_hole_punch, "Use UDP hole punch"),
                    )
                    .on_disabled_hover_text(
                        "UDP hole punching is unavailable behind Symmetric NAT",
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Relay Server (optional, for CGNAT):");
                        let relay_w = (max_size.x - 60.0).clamp(80.0, 220.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.relay_addr)
                                .hint_text("relay.example.com:18243")
                                .desired_width(relay_w),
                        )
                        .on_hover_text(
                            "Optional UDP relay server for Symmetric NAT or carrier-grade NAT (CGNAT)",
                        );
                    });
                });

                if let Some(ref err) = self.error_msg {
                    ui.add_space(6.0);
                    ui.label(RichText::new(err).color(Color32::from_rgb(239, 68, 68)));
                }

                ui.add_space(10.0);
                ui.separator();

                ui.horizontal_wrapped(|ui| {
                    if ui.button("Cancel").clicked() {
                        close_clicked = true;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.is_connecting_pending {
                            ui.spinner();
                            ui.add_enabled(false, egui::Button::new("Connecting..."));
                        } else if ui
                            .button(
                                RichText::new("🔗 Connect to Room")
                                    .strong()
                                    .color(Color32::from_rgb(59, 130, 246)),
                            )
                            .clicked()
                            && self.submit_connect(sidebar, command_tx)
                        {
                            let relay_opt = {
                                let trimmed = self.relay_addr.trim();
                                if trimmed.is_empty() {
                                    None
                                } else {
                                    Some(trimmed.to_string())
                                }
                            };
                            connected_room = Some((
                                self.host_addr.trim().to_string(),
                                relay_opt,
                                self.username.trim().to_string(),
                            ));
                            close_clicked = true;
                        }
                    });
                });
            });

        self.is_open = is_open && !close_clicked;
        if !self.is_open {
            self.lan_scanner = None;
            self.lan_scanner_attempted = false;
        }
        (connected_room, rooms_mutated)
    }
}

/// Validates a network media stream URL (`http://`, `https://`, `rtsp://`, including HLS `.m3u8` and DASH `.mpd`).
///
/// Trims surrounding whitespace and matching quotes, rejects empty strings or whitespace-containing URLs,
/// and verifies a supported scheme followed by a non-empty host authority.
pub fn validate_stream_url(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if trimmed.is_empty() {
        return Err("Please enter a stream URL.");
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err("Stream URL cannot contain whitespace.");
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = if let Some(r) = lower.strip_prefix("http://") {
        r
    } else if let Some(r) = lower.strip_prefix("https://") {
        r
    } else if let Some(r) = lower.strip_prefix("rtsp://") {
        r
    } else if let Some(r) = lower.strip_prefix("rtmp://") {
        r
    } else {
        return Err("Unsupported scheme. Use http://, https://, rtsp://, or rtmp:// (HLS .m3u8 / DASH .mpd supported).");
    };
    let host = rest.split('/').next().unwrap_or("");
    if host.is_empty() {
        return Err("Stream URL must include a valid host name.");
    }
    Ok(trimmed.to_string())
}

/// Modal dialog for opening a network media stream URL (`http://`, `https://`, `.m3u8`, `.mpd`, `rtsp://`).
#[derive(Debug, Default, Clone)]
pub struct OpenUrlDialog {
    /// Whether the Open Network URL modal window is open.
    pub is_open: bool,
    /// User-entered network stream URL buffer.
    pub url_input: String,
    /// Inline validation error message, if any.
    pub error_msg: Option<String>,
    /// Requests initial focus on the URL input field when freshly opened.
    request_focus: bool,
    /// Inline confirmation feedback for bookmark pin/remove actions.
    copy_feedback: CopyFeedback,
}

impl OpenUrlDialog {
    /// Opens the dialog and focuses the URL input field.
    pub fn open(&mut self) {
        self.is_open = true;
        self.error_msg = None;
        self.request_focus = true;
    }

    /// Closes the dialog.
    pub fn close(&mut self) {
        self.is_open = false;
    }

    /// Validates `self.url_input` and, if valid, emits `PlayerCommand::OpenFile(PathBuf::from(url))`
    /// and closes the dialog.
    pub fn try_submit(&mut self, command_tx: &Sender<PlayerCommand>) -> Result<String, &'static str> {
        match validate_stream_url(&self.url_input) {
            Ok(url) => {
                self.error_msg = None;
                self.is_open = false;
                let _ = command_tx.send(PlayerCommand::OpenFile(PathBuf::from(&url)));
                Ok(url)
            }
            Err(err) => {
                self.error_msg = Some(err.to_string());
                Err(err)
            }
        }
    }

    /// Renders the Open Network Stream URL modal dialog if open.
    ///
    /// Returns `Some(url)` on the frame a valid URL was submitted.
    pub fn show(
        &mut self,
        ctx: &Context,
        cached_clipboard: Option<&str>,
        command_tx: &Sender<PlayerCommand>,
    ) -> Option<String> {
        let mut empty = crate::gui::stream_bookmarks::StreamBookmarkStore::new();
        self.show_with_bookmarks(ctx, cached_clipboard, command_tx, &mut empty)
            .0
    }

    /// Renders the Open Network Stream URL modal dialog along with a scrollable
    /// `"⭐ Saved & Recent Streams"` list backed by [`crate::gui::StreamBookmarkStore`].
    ///
    /// Returns `(submitted_url, bookmarks_mutated)` where `bookmarks_mutated` is `true`
    /// when the user pinned, unpinned, or removed an entry so the caller can atomically
    /// persist the updated store.
    pub fn show_with_bookmarks(
        &mut self,
        ctx: &Context,
        cached_clipboard: Option<&str>,
        command_tx: &Sender<PlayerCommand>,
        bookmarks: &mut crate::gui::stream_bookmarks::StreamBookmarkStore,
    ) -> (Option<String>, bool) {
        if !self.is_open {
            return (None, false);
        }

        let mut is_open = self.is_open;
        let mut close_clicked = false;
        let mut submitted_url: Option<String> = None;
        let mut bookmarks_mutated = false;
        let screen = ctx.content_rect();
        let max_size = modal_max_size(ctx);
        let input_w = (max_size.x - 110.0).clamp(100.0, 360.0);

        egui::Window::new("🌐 Open Network Stream URL")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .vscroll(true)
            .default_width(480.0f32.min(max_size.x))
            .max_size(max_size)
            .constrain_to(screen)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Enter a direct HTTP/HTTPS media URL, HLS (.m3u8), DASH (.mpd), or RTSP stream.",
                    )
                    .italics()
                    .color(Color32::from_rgb(156, 163, 175)),
                );
                ui.separator();

                ui.horizontal_wrapped(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.url_input)
                            .hint_text("https://example.com/stream.m3u8")
                            .desired_width(input_w),
                    );
                    if self.request_focus {
                        resp.request_focus();
                        self.request_focus = false;
                    }
                    if resp.changed() {
                        self.error_msg = None;
                    }
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        if let Ok(url) = self.try_submit(command_tx) {
                            submitted_url = Some(url);
                            close_clicked = true;
                        }
                    }

                    if ui
                        .button("📋 Paste")
                        .on_hover_text("Paste stream URL from clipboard")
                        .clicked()
                    {
                        let pasted = ctx
                            .input(|i| {
                                for ev in &i.raw.events {
                                    if let egui::Event::Paste(text) = ev {
                                        return Some(text.clone());
                                    }
                                }
                                None
                            })
                            .or_else(|| cached_clipboard.map(str::to_string));
                        if let Some(text) = pasted {
                            self.url_input = text.trim().to_string();
                            self.error_msg = None;
                        }
                    }
                });

                if let Some(ref err) = self.error_msg {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("⚠ {}", err))
                            .small()
                            .color(Color32::from_rgb(248, 113, 113)),
                    );
                }

                // Compact scrollable "Saved & Recent Streams" list (pinned first, 1-click open, pin/remove)
                if !bookmarks.entries().is_empty() {
                    ui.add_space(6.0);
                    ui.separator();
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("⭐ Saved & Recent Streams")
                                .small()
                                .strong()
                                .color(Color32::from_rgb(250, 204, 21)),
                        );
                        ui.label(
                            RichText::new(format!("({})", bookmarks.entries().len()))
                                .small()
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                    });
                    ui.add_space(2.0);

                    let list_max_h = (max_size.y - 190.0).clamp(64.0, 180.0);
                    let mut toggle_pin_url: Option<String> = None;
                    let mut remove_url: Option<String> = None;
                    let mut open_url: Option<String> = None;

                    egui::ScrollArea::vertical()
                        .id_salt("open_url_bookmarks_scroll")
                        .max_height(list_max_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for (idx, entry) in bookmarks.entries().iter().enumerate() {
                                ui.push_id(idx, |ui| {
                                    ui.horizontal(|ui| {
                                        let (pin_glyph, pin_color, pin_tip) = if entry.pinned {
                                            (
                                                "★",
                                                Color32::from_rgb(250, 204, 21),
                                                "Unpin stream",
                                            )
                                        } else {
                                            (
                                                "☆",
                                                Color32::from_rgb(148, 163, 184),
                                                "Pin stream to top",
                                            )
                                        };
                                        if ui
                                            .small_button(RichText::new(pin_glyph).color(pin_color))
                                            .on_hover_text(pin_tip)
                                            .clicked()
                                        {
                                            toggle_pin_url = Some(entry.url.clone());
                                        }

                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui
                                                    .small_button(
                                                        RichText::new("×").color(
                                                            Color32::from_rgb(148, 163, 184),
                                                        ),
                                                    )
                                                    .on_hover_text("Remove stream")
                                                    .clicked()
                                                {
                                                    remove_url = Some(entry.url.clone());
                                                }

                                                ui.with_layout(
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        let label_txt = format!(
                                                            "{}  ·  {}",
                                                            entry.name, entry.url
                                                        );
                                                        let btn = egui::Button::new(
                                                            RichText::new(label_txt)
                                                                .small()
                                                                .color(Color32::from_rgb(
                                                                    226, 232, 240,
                                                                )),
                                                        )
                                                        .truncate()
                                                        .frame(false);
                                                        if ui
                                                            .add_sized(
                                                                Vec2::new(
                                                                    ui.available_width().max(40.0),
                                                                    20.0,
                                                                ),
                                                                btn,
                                                            )
                                                            .on_hover_text(format!(
                                                                "Click to open:\n{}",
                                                                entry.url
                                                            ))
                                                            .clicked()
                                                        {
                                                            open_url = Some(entry.url.clone());
                                                        }
                                                    },
                                                );
                                            },
                                        );
                                    });
                                });
                            }
                        });

                    if let Some(url) = toggle_pin_url {
                        if let Some(now_pinned) = bookmarks.toggle_pin(&url) {
                            bookmarks_mutated = true;
                            self.copy_feedback
                                .trigger(if now_pinned { "url_bm_pinned" } else { "url_bm_unpinned" });
                        }
                    }
                    if let Some(url) = remove_url {
                        if bookmarks.remove(&url) {
                            bookmarks_mutated = true;
                            self.copy_feedback.trigger("url_bm_removed");
                        }
                    }
                    if self.copy_feedback.is_copied("url_bm_pinned") {
                        ui.label(
                            RichText::new("✓ Stream pinned")
                                .small()
                                .color(Color32::from_rgb(74, 222, 128)),
                        );
                    } else if self.copy_feedback.is_copied("url_bm_unpinned") {
                        ui.label(
                            RichText::new("✓ Stream unpinned")
                                .small()
                                .color(Color32::from_rgb(148, 163, 184)),
                        );
                    } else if self.copy_feedback.is_copied("url_bm_removed") {
                        ui.label(
                            RichText::new("✓ Bookmark removed")
                                .small()
                                .color(Color32::from_rgb(251, 191, 36)),
                        );
                    }
                    if let Some(url) = open_url {
                        self.url_input = url;
                        if let Ok(opened) = self.try_submit(command_tx) {
                            submitted_url = Some(opened);
                            close_clicked = true;
                        }
                    }
                }

                ui.add_space(10.0);
                ui.separator();

                ui.horizontal_wrapped(|ui| {
                    if ui.button("Cancel").clicked() {
                        close_clicked = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let can_open = !self.url_input.trim().is_empty();
                        if ui
                            .add_enabled(
                                can_open,
                                egui::Button::new(
                                    RichText::new("▶ Open Stream")
                                        .strong()
                                        .color(Color32::from_rgb(56, 189, 248)),
                                ),
                            )
                            .clicked()
                        {
                            if let Ok(url) = self.try_submit(command_tx) {
                                submitted_url = Some(url);
                                close_clicked = true;
                            }
                        }
                    });
                });
            });

        self.is_open = is_open && !close_clicked;
        (submitted_url, bookmarks_mutated)
    }
}

/// Converts UI overlay subtitle cues into [`syncverse_common::SubtitleCue`] items suitable for
/// [`syncverse_common::search_subtitle_cues`] and [`syncverse_common::export_subtitles_to_path`].
pub fn ui_cues_to_common(
    cues: &[crate::gui::subtitle_overlay::SubtitleCue],
) -> Vec<syncverse_common::SubtitleCue> {
    cues.iter()
        .map(|c| {
            let start_ms = c.start_ms.max(0) as u64;
            let end_ms = c.end_ms.max(c.start_ms).max(0) as u64;
            syncverse_common::SubtitleCue::new(
                syncverse_common::MediaTime::from_millis(start_ms),
                syncverse_common::MediaTime::from_millis(end_ms),
                c.text.clone(),
            )
        })
        .collect()
}

/// Action emitted by [`SubtitleSearchDialog::show`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubtitleSearchAction {
    /// Jump playback to the selected matching subtitle cue timestamp.
    JumpToCue {
        /// Presentation start timestamp in milliseconds.
        start_ms: u64,
        /// Formatted `HH:MM:SS` timecode for OSD toast feedback.
        timecode: String,
        /// Single-line subtitle preview text.
        text: String,
    },
    /// Export the active subtitle track in the chosen format (`.srt`, `.vtt`, or `.txt`).
    Export(syncverse_common::SubtitleExportFormat),
}

/// Modal dialog for instant Unicode/CJK subtitle dialogue search (`Ctrl+Shift+F`) and
/// pure-Rust `.srt` / `.vtt` / `.txt` subtitle export.
#[derive(Debug, Clone, Default)]
pub struct SubtitleSearchDialog {
    /// Whether the subtitle search modal is open.
    pub is_open: bool,
    /// Current search query entered by the user.
    pub query: String,
    /// Zero-based highlighted row index within `cached_hits`.
    selected_index: usize,
    /// Requests initial keyboard focus on the search `TextEdit` when freshly opened.
    request_focus: bool,
    /// Cached query key corresponding to `cached_hits`.
    cached_query: String,
    /// Cached cue slice length corresponding to `cached_hits`.
    cached_cues_len: usize,
    /// Lightweight O(1) boundary signature for `cues` to detect track switches of equal length.
    cached_cues_sig: u64,
    /// Whether `cached_hits` has been initialized at least once.
    cache_initialized: bool,
    /// Cached ranked search hits (recomputed only when `(query, cues_len, cues_sig)` changes).
    cached_hits: Vec<syncverse_common::SubtitleSearchHit>,
    /// `true` while a background pass is indexing embedded container subtitle cues.
    pub is_indexing: bool,
    /// `true` when the active subtitle track is a bitmap-only format (PGS/VobSub/DVB).
    pub is_bitmap_track: bool,
}

impl SubtitleSearchDialog {
    /// Maximum number of ranked search results retained in the scrollable list.
    pub const MAX_RESULTS: usize = 250;

    /// Constructs a new closed [`SubtitleSearchDialog`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the dialog and focuses the search query input.
    pub fn open(&mut self) {
        self.is_open = true;
        self.selected_index = 0;
        self.request_focus = true;
    }

    /// Closes the dialog.
    pub fn close(&mut self) {
        self.is_open = false;
        self.request_focus = false;
    }

    /// Toggles the dialog open/closed.
    pub fn toggle(&mut self) {
        if self.is_open {
            self.close();
        } else {
            self.open();
        }
    }

    /// Replaces the current search query and resets row selection to the top hit.
    pub fn set_query(&mut self, query: impl Into<String>) {
        self.query = query.into();
        self.selected_index = 0;
    }

    /// Returns the currently highlighted row index.
    pub fn selected_index(&self) -> usize {
        self.selected_index
    }

    /// Returns the currently cached ranked search hits.
    pub fn results(&self) -> &[syncverse_common::SubtitleSearchHit] {
        &self.cached_hits
    }

    /// Computes an O(1) signature over the cue slice boundaries to detect track changes.
    fn compute_cues_sig(cues: &[crate::gui::subtitle_overlay::SubtitleCue]) -> u64 {
        let mut h: u64 = cues.len() as u64;
        if let Some(first) = cues.first() {
            h = h.rotate_left(13) ^ (first.start_ms as u64);
            h = h.rotate_left(7) ^ (first.text.len() as u64);
        }
        if let Some(last) = cues.last() {
            h = h.rotate_left(17) ^ (last.end_ms as u64);
            h = h.rotate_left(5) ^ (last.text.len() as u64);
        }
        h
    }

    /// Refreshes cached search hits only when `(query, cues.len(), boundary_sig)` has changed.
    pub fn refresh_results(&mut self, cues: &[crate::gui::subtitle_overlay::SubtitleCue]) {
        let sig = Self::compute_cues_sig(cues);
        if self.cache_initialized
            && self.cached_query == self.query
            && self.cached_cues_len == cues.len()
            && self.cached_cues_sig == sig
        {
            return;
        }
        let common_cues = ui_cues_to_common(cues);
        self.cached_hits =
            syncverse_common::search_subtitle_cues(&common_cues, &self.query, Self::MAX_RESULTS);
        self.cached_query.clear();
        self.cached_query.push_str(&self.query);
        self.cached_cues_len = cues.len();
        self.cached_cues_sig = sig;
        self.cache_initialized = true;
        if self.cached_hits.is_empty() || self.selected_index >= self.cached_hits.len() {
            self.selected_index = 0;
        }
    }

    /// Renders the Subtitle Dialogue Search & Export modal window if open.
    ///
    /// Clamps cleanly to compact `480×360` viewports, supports `ArrowUp`/`ArrowDown`
    /// navigation, `Enter` or row click to jump to `hit.start_ms`, and `.SRT`/`.VTT`/`.TXT`
    /// export buttons in the footer.
    pub fn show(
        &mut self,
        ctx: &Context,
        track_label: Option<&str>,
        cues: &[crate::gui::subtitle_overlay::SubtitleCue],
    ) -> Option<SubtitleSearchAction> {
        if !self.is_open {
            return None;
        }

        self.refresh_results(cues);

        // Handle keyboard navigation before widget rendering so Enter/Arrows work while focused.
        let arrow_down = ctx.input(|i| i.key_pressed(egui::Key::ArrowDown));
        let arrow_up = ctx.input(|i| i.key_pressed(egui::Key::ArrowUp));
        let enter_pressed = ctx.input(|i| i.key_pressed(egui::Key::Enter));

        if !self.cached_hits.is_empty() {
            if self.selected_index >= self.cached_hits.len() {
                self.selected_index = self.cached_hits.len() - 1;
            }
            if arrow_down {
                self.selected_index = (self.selected_index + 1) % self.cached_hits.len();
            } else if arrow_up {
                self.selected_index = if self.selected_index == 0 {
                    self.cached_hits.len() - 1
                } else {
                    self.selected_index - 1
                };
            }
            if enter_pressed {
                let hit = &self.cached_hits[self.selected_index];
                let action = SubtitleSearchAction::JumpToCue {
                    start_ms: hit.start_ms,
                    timecode: hit.timecode.clone(),
                    text: hit.text.clone(),
                };
                self.close();
                return Some(action);
            }
        }

        let mut is_open = self.is_open;
        let mut close_clicked = false;
        let mut emitted: Option<SubtitleSearchAction> = None;

        let screen = ctx.content_rect();
        let max_size = modal_max_size(ctx);
        let default_size = Vec2::new(520.0, 420.0).min(max_size);
        let default_pos = screen.center() - default_size * 0.5;
        let input_w = (max_size.x - 100.0).clamp(120.0, 420.0);

        egui::Window::new("🔍 Search Subtitles & Export")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .movable(true)
            .vscroll(false)
            .default_pos(default_pos)
            .default_size(default_size)
            .max_size(max_size)
            .constrain_to(screen)
            .show(ctx, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);

                // Track info + hit count header
                ui.horizontal_wrapped(|ui| {
                    let track_txt = track_label.unwrap_or("No active subtitle track");
                    ui.label(
                        RichText::new(track_txt)
                            .small()
                            .strong()
                            .color(Color32::from_rgb(186, 230, 253)),
                    );
                    if self.is_bitmap_track {
                        ui.label(
                            RichText::new("· Bitmap subtitles (PGS/VobSub) are not text-searchable")
                                .small()
                                .color(Color32::from_rgb(251, 191, 36)),
                        );
                    } else if self.is_indexing {
                        ui.label(
                            RichText::new("· Indexing embedded subtitles...")
                                .small()
                                .color(Color32::from_rgb(56, 189, 248)),
                        );
                    } else {
                        ui.label(
                            RichText::new(format!(
                                "· {} match{} ({} cues)",
                                self.cached_hits.len(),
                                if self.cached_hits.len() == 1 { "" } else { "es" },
                                cues.len()
                            ))
                            .small()
                            .color(Color32::from_rgb(148, 163, 184)),
                        );
                    }
                });

                ui.add_space(4.0);

                // Auto-focused search input bar
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.query)
                            .hint_text("Search subtitle dialogue (Unicode / CJK)...")
                            .desired_width(input_w),
                    );
                    if self.request_focus {
                        resp.request_focus();
                        self.request_focus = false;
                    }
                    if resp.changed() {
                        self.selected_index = 0;
                        self.refresh_results(cues);
                    }
                    if !self.query.is_empty()
                        && ui
                            .small_button("✕")
                            .on_hover_text("Clear search query")
                            .clicked()
                    {
                        self.query.clear();
                        self.selected_index = 0;
                        self.refresh_results(cues);
                    }
                });

                ui.add_space(4.0);
                ui.separator();

                // Scrollable search results list clamped cleanly for 480×360 viewports
                let list_h = (max_size.y - 165.0).clamp(64.0, 250.0);
                egui::ScrollArea::vertical()
                    .id_salt("subtitle_search_results_scroll")
                    .max_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.is_bitmap_track {
                            ui.add_space(12.0);
                            ui.label(
                                RichText::new(
                                    "Bitmap subtitles (PGS/VobSub) are not text-searchable.",
                                )
                                .italics()
                                .color(Color32::from_rgb(251, 191, 36)),
                            );
                        } else if self.is_indexing && cues.is_empty() {
                            ui.add_space(12.0);
                            ui.label(
                                RichText::new("⏳ Indexing embedded subtitles...")
                                    .italics()
                                    .color(Color32::from_rgb(56, 189, 248)),
                            );
                        } else if cues.is_empty() {
                            ui.add_space(12.0);
                            ui.label(
                                RichText::new(
                                    "No subtitle cues loaded. Select or load a subtitle track to search or export.",
                                )
                                .italics()
                                .color(Color32::from_rgb(148, 163, 184)),
                            );
                        } else if self.cached_hits.is_empty() {
                            ui.add_space(12.0);
                            ui.label(
                                RichText::new("No matching subtitle dialogue found.")
                                    .italics()
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                        } else {
                            let row_w = ui.available_width().max(100.0);
                            for (idx, hit) in self.cached_hits.iter().enumerate() {
                                let is_selected = idx == self.selected_index;
                                let row_fill = if is_selected {
                                    Color32::from_rgba_unmultiplied(56, 189, 248, 36)
                                } else {
                                    Color32::TRANSPARENT
                                };
                                let row_stroke = if is_selected {
                                    egui::Stroke::new(1.0, Color32::from_rgb(56, 189, 248))
                                } else {
                                    egui::Stroke::NONE
                                };

                                let resp = egui::Frame::new()
                                    .fill(row_fill)
                                    .stroke(row_stroke)
                                    .corner_radius(egui::CornerRadius::same(4))
                                    .inner_margin(egui::Margin::symmetric(6, 4))
                                    .show(ui, |ui| {
                                        ui.set_min_width((row_w - 14.0).max(80.0));
                                        ui.horizontal(|ui| {
                                            egui::Frame::new()
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    56, 189, 248, 28,
                                                ))
                                                .corner_radius(egui::CornerRadius::same(4))
                                                .inner_margin(egui::Margin::symmetric(5, 1))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        RichText::new(format!("[{}]", hit.timecode))
                                                            .small()
                                                            .monospace()
                                                            .strong()
                                                            .color(Color32::from_rgb(
                                                                125, 211, 252,
                                                            )),
                                                    );
                                                });
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&hit.text)
                                                        .small()
                                                        .color(Color32::from_rgb(226, 232, 240)),
                                                )
                                                .truncate(),
                                            );
                                        });
                                    })
                                    .response
                                    .interact(egui::Sense::click())
                                    .on_hover_text(format!(
                                        "Jump to [{}]\n{}",
                                        hit.timecode, hit.text
                                    ));

                                if resp.clicked() {
                                    emitted = Some(SubtitleSearchAction::JumpToCue {
                                        start_ms: hit.start_ms,
                                        timecode: hit.timecode.clone(),
                                        text: hit.text.clone(),
                                    });
                                    close_clicked = true;
                                } else if resp.hovered() {
                                    self.selected_index = idx;
                                }
                            }
                        }
                    });

                ui.separator();

                // Footer export buttons (.SRT / .VTT / .TXT) + Close
                let has_cues = !cues.is_empty();
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(has_cues, egui::Button::new("💾 .SRT"))
                        .on_hover_text("Export active subtitle track as SubRip (.srt)")
                        .on_disabled_hover_text("Load a subtitle track first")
                        .clicked()
                    {
                        emitted = Some(SubtitleSearchAction::Export(
                            syncverse_common::SubtitleExportFormat::Srt,
                        ));
                    }
                    if ui
                        .add_enabled(has_cues, egui::Button::new(".VTT"))
                        .on_hover_text("Export active subtitle track as WebVTT (.vtt)")
                        .on_disabled_hover_text("Load a subtitle track first")
                        .clicked()
                    {
                        emitted = Some(SubtitleSearchAction::Export(
                            syncverse_common::SubtitleExportFormat::WebVtt,
                        ));
                    }
                    if ui
                        .add_enabled(has_cues, egui::Button::new(".TXT"))
                        .on_hover_text("Export active subtitle track as plain transcript (.txt)")
                        .on_disabled_hover_text("Load a subtitle track first")
                        .clicked()
                    {
                        emitted = Some(SubtitleSearchAction::Export(
                            syncverse_common::SubtitleExportFormat::PlainTranscript,
                        ));
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            close_clicked = true;
                        }
                    });
                });
            });

        self.is_open = is_open && !close_clicked;
        emitted
    }
}

/// Action emitted by [`BookmarksChaptersDialog::show`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BookmarksChaptersAction {
    /// Seek playback to the clicked chapter or user bookmark timestamp.
    SeekTo {
        /// Presentation start timestamp in milliseconds.
        start_ms: u64,
        /// Display title of the chapter or bookmark.
        title: String,
        /// Formatted `HH:MM:SS` start timecode.
        timecode: String,
    },
    /// Save a new persistent bookmark at the current playback position.
    AddBookmark {
        /// Target presentation timestamp in milliseconds.
        timestamp_ms: u64,
        /// User-supplied label for the bookmark.
        label: String,
    },
    /// Delete an existing user bookmark anchored at `timestamp_ms`.
    RemoveBookmark {
        /// Timestamp of the bookmark to delete in milliseconds.
        timestamp_ms: u64,
    },
    /// Export the active media's bookmarks to a Markdown (`.md`) jump sheet.
    ExportMarkdown,
}

/// Unified Chapters & Persistent Media Bookmarks drawer (`Ctrl+Shift+B`).
///
/// Interleaves container chapters (with `Intro` / `Recap` / `Outro` / `Preview` pill badges)
/// and user-saved persistent bookmarks in chronological order via [`build_unified_timeline`].
#[derive(Debug, Clone, Default)]
pub struct BookmarksChaptersDialog {
    /// Whether the Chapters & Bookmarks drawer window is currently open.
    pub is_open: bool,
    /// Inline label draft for creating a new bookmark at the current timestamp.
    pub new_label: String,
    /// Requests initial focus for the inline label box when opened.
    request_focus: bool,
    /// Inline confirmation feedback for bookmark add/remove/export actions.
    copy_feedback: CopyFeedback,
}

impl BookmarksChaptersDialog {
    /// Constructs a new closed [`BookmarksChaptersDialog`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the Chapters & Bookmarks drawer.
    pub fn open(&mut self) {
        self.is_open = true;
        self.request_focus = true;
    }

    /// Closes the Chapters & Bookmarks drawer.
    pub fn close(&mut self) {
        self.is_open = false;
        self.request_focus = false;
    }

    /// Toggles the Chapters & Bookmarks drawer open or closed.
    pub fn toggle(&mut self) {
        if self.is_open {
            self.close();
        } else {
            self.open();
        }
    }

    /// Renders the unified Chapters & Media Bookmarks drawer if open.
    ///
    /// Clamps cleanly to compact `480×360` viewports, displays chronologically merged chapters
    /// and user bookmarks, emits seek actions on click, supports inline `+ Bookmark HH:MM:SS`
    /// creation, per-bookmark `×` removal, and Markdown `.md` export.
    pub fn show(
        &mut self,
        ctx: &Context,
        media_title: Option<&str>,
        current_ms: u64,
        chapters: &[(u64, u64, &str)],
        bookmarks: &[MediaBookmark],
    ) -> Option<BookmarksChaptersAction> {
        if !self.is_open {
            return None;
        }

        let timeline = build_unified_timeline(chapters, bookmarks);

        let mut is_open = self.is_open;
        let mut close_clicked = false;
        let mut emitted: Option<BookmarksChaptersAction> = None;

        let screen = ctx.content_rect();
        let max_size = modal_max_size(ctx);
        let default_size = Vec2::new(480.0, 410.0).min(max_size);
        let default_pos = screen.center() - default_size * 0.5;
        let current_tc = format_hms_timestamp(current_ms);

        egui::Window::new("📑 Chapters & Bookmarks")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .movable(true)
            .vscroll(false)
            .default_pos(default_pos)
            .default_size(default_size)
            .max_size(max_size)
            .constrain_to(screen)
            .show(ctx, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);

                // Header summary
                ui.horizontal_wrapped(|ui| {
                    let title_txt = media_title.unwrap_or("No media loaded");
                    ui.label(
                        RichText::new(title_txt)
                            .small()
                            .strong()
                            .color(Color32::from_rgb(186, 230, 253)),
                    );
                    ui.label(
                        RichText::new(format!(
                            "· {} chapter{} · {} bookmark{}",
                            chapters.len(),
                            if chapters.len() == 1 { "" } else { "s" },
                            bookmarks.len(),
                            if bookmarks.len() == 1 { "" } else { "s" },
                        ))
                        .small()
                        .color(Color32::from_rgb(148, 163, 184)),
                    );
                });

                ui.add_space(4.0);

                // Inline "+ Bookmark HH:MM:SS" creation bar
                let input_w = (max_size.x - 190.0).clamp(96.0, 260.0);
                ui.horizontal_wrapped(|ui| {
                    let label_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.new_label)
                            .hint_text("Bookmark label...")
                            .desired_width(input_w),
                    );
                    if self.request_focus {
                        label_resp.request_focus();
                        self.request_focus = false;
                    }
                    let submitted_by_enter = label_resp.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let add_btn_label = format!("+ Bookmark {current_tc}");
                    if ui
                        .button(
                            RichText::new(add_btn_label)
                                .small()
                                .strong()
                                .color(Color32::from_rgb(250, 204, 21)),
                        )
                        .on_hover_text("Save persistent bookmark at current playback timestamp")
                        .clicked()
                        || submitted_by_enter
                    {
                        let trimmed = self.new_label.trim();
                        let label = if trimmed.is_empty() {
                            format!("Bookmark at {current_tc}")
                        } else {
                            trimmed.to_string()
                        };
                        self.new_label.clear();
                        self.copy_feedback.trigger("bm_added");
                        emitted = Some(BookmarksChaptersAction::AddBookmark {
                            timestamp_ms: current_ms,
                            label,
                        });
                    }
                    if self.copy_feedback.is_copied("bm_added") {
                        ui.label(
                            RichText::new("✓ Saved")
                                .small()
                                .color(Color32::from_rgb(74, 222, 128)),
                        );
                    }
                });

                ui.add_space(4.0);
                ui.separator();

                // Unified scrollable chronological Chapters + Bookmarks list
                let list_h = (max_size.y - 165.0).clamp(64.0, 240.0);
                egui::ScrollArea::vertical()
                    .id_salt("bookmarks_chapters_unified_scroll")
                    .max_height(list_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if timeline.is_empty() {
                            ui.add_space(10.0);
                            ui.label(
                                RichText::new(
                                    "No chapters or bookmarks yet. Use '+ Bookmark' above to save moments along the timeline.",
                                )
                                .italics()
                                .color(Color32::from_rgb(148, 163, 184)),
                            );
                        } else {
                            for (idx, entry) in timeline.iter().enumerate() {
                                ui.push_id(idx, |ui| {
                                    ui.horizontal(|ui| {
                                        let is_bookmark =
                                            matches!(entry.kind, TimelineEntryKind::Bookmark);

                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if is_bookmark
                                                    && ui
                                                        .small_button(
                                                            RichText::new("×").color(
                                                                Color32::from_rgb(148, 163, 184),
                                                            ),
                                                        )
                                                        .on_hover_text("Delete bookmark")
                                                        .clicked()
                                                {
                                                    emitted = Some(
                                                        BookmarksChaptersAction::RemoveBookmark {
                                                            timestamp_ms: entry.start_ms,
                                                        },
                                                    );
                                                }

                                                ui.with_layout(
                                                    egui::Layout::left_to_right(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        // Timecode pill
                                                        let (tc_bg, tc_fg) = if is_bookmark {
                                                            (
                                                                Color32::from_rgba_unmultiplied(
                                                                    250, 204, 21, 32,
                                                                ),
                                                                Color32::from_rgb(253, 224, 71),
                                                            )
                                                        } else {
                                                            (
                                                                Color32::from_rgba_unmultiplied(
                                                                    56, 189, 248, 28,
                                                                ),
                                                                Color32::from_rgb(125, 211, 252),
                                                            )
                                                        };
                                                        egui::Frame::new()
                                                            .fill(tc_bg)
                                                            .corner_radius(
                                                                egui::CornerRadius::same(4),
                                                            )
                                                            .inner_margin(
                                                                egui::Margin::symmetric(5, 1),
                                                            )
                                                            .show(ui, |ui| {
                                                                ui.label(
                                                                    RichText::new(format!(
                                                                        "[{}]",
                                                                        entry.timecode
                                                                    ))
                                                                    .small()
                                                                    .monospace()
                                                                    .strong()
                                                                    .color(tc_fg),
                                                                );
                                                            });

                                                        // Category pill badge for special chapters, or 🔖 for bookmarks
                                                        match entry.kind {
                                                            TimelineEntryKind::Bookmark => {
                                                                ui.label(
                                                                    RichText::new("🔖").small(),
                                                                );
                                                            }
                                                            TimelineEntryKind::Chapter(cat) => {
                                                                let badge = match cat {
                                                                    ChapterCategory::Intro => {
                                                                        Some((
                                                                            "Intro",
                                                                            Color32::from_rgb(
                                                                                56, 189, 248,
                                                                            ),
                                                                        ))
                                                                    }
                                                                    ChapterCategory::Recap => {
                                                                        Some((
                                                                            "Recap",
                                                                            Color32::from_rgb(
                                                                                167, 139, 250,
                                                                            ),
                                                                        ))
                                                                    }
                                                                    ChapterCategory::Outro => {
                                                                        Some((
                                                                            "Outro",
                                                                            Color32::from_rgb(
                                                                                251, 146, 60,
                                                                            ),
                                                                        ))
                                                                    }
                                                                    ChapterCategory::Preview => {
                                                                        Some((
                                                                            "Preview",
                                                                            Color32::from_rgb(
                                                                                74, 222, 128,
                                                                            ),
                                                                        ))
                                                                    }
                                                                    ChapterCategory::Regular => {
                                                                        None
                                                                    }
                                                                };
                                                                if let Some((tag, color)) = badge {
                                                                    egui::Frame::new()
                                                                        .fill(
                                                                            Color32::from_rgba_unmultiplied(
                                                                                color.r(),
                                                                                color.g(),
                                                                                color.b(),
                                                                                32,
                                                                            ),
                                                                        )
                                                                        .corner_radius(
                                                                            egui::CornerRadius::same(
                                                                                4,
                                                                            ),
                                                                        )
                                                                        .inner_margin(
                                                                            egui::Margin::symmetric(
                                                                                4, 1,
                                                                            ),
                                                                        )
                                                                        .show(ui, |ui| {
                                                                            ui.label(
                                                                                RichText::new(tag)
                                                                                    .small()
                                                                                    .strong()
                                                                                    .color(color),
                                                                            );
                                                                        });
                                                                }
                                                            }
                                                        }

                                                        // Clickable title row to seek
                                                        let btn = egui::Button::new(
                                                            RichText::new(&entry.title)
                                                                .small()
                                                                .color(Color32::from_rgb(
                                                                    226, 232, 240,
                                                                )),
                                                        )
                                                        .wrap_mode(egui::TextWrapMode::Truncate)
                                                        .min_size(Vec2::new(
                                                            ui.available_width().max(60.0),
                                                            22.0,
                                                        ));
                                                        if ui
                                                            .add(btn)
                                                            .on_hover_text(format!(
                                                                "Seek to [{}] — {}",
                                                                entry.timecode, entry.title
                                                            ))
                                                            .clicked()
                                                        {
                                                            emitted = Some(
                                                                BookmarksChaptersAction::SeekTo {
                                                                    start_ms: entry.start_ms,
                                                                    title: entry.title.clone(),
                                                                    timecode: entry
                                                                        .timecode
                                                                        .clone(),
                                                                },
                                                            );
                                                        }
                                                    },
                                                );
                                            },
                                        );
                                    });
                                });
                            }
                        }
                    });

                ui.separator();

                // Footer actions: Export .MD + Close
                ui.horizontal_wrapped(|ui| {
                    let export_resp = ui
                        .add_enabled_ui(!bookmarks.is_empty(), |ui| {
                            self.copy_feedback
                                .button_with_labels(ui, "bm_export", "💾 Export .MD", "✓ Exported")
                        })
                        .inner
                        .on_hover_text("Export saved bookmarks for this media to a Markdown file")
                        .on_disabled_hover_text("Add at least one bookmark to export Markdown");
                    if export_resp.clicked() && !bookmarks.is_empty() {
                        self.copy_feedback.trigger("bm_export");
                        emitted = Some(BookmarksChaptersAction::ExportMarkdown);
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Close").clicked() {
                            close_clicked = true;
                        }
                    });
                });
            });

        self.is_open = is_open && !close_clicked;
        emitted
    }
}

/// Zero-allocation mapping from an [`egui::Key`] to Syncverse's framework-agnostic [`LogicalKey`].
#[inline]
pub const fn egui_key_to_logical_key(key: egui::Key) -> Option<LogicalKey> {
    match key {
        egui::Key::Space => Some(LogicalKey::Space),
        egui::Key::Enter => Some(LogicalKey::Enter),
        egui::Key::Escape => Some(LogicalKey::Escape),
        egui::Key::Tab => Some(LogicalKey::Tab),
        egui::Key::Backspace => Some(LogicalKey::Backspace),
        egui::Key::ArrowLeft => Some(LogicalKey::ArrowLeft),
        egui::Key::ArrowRight => Some(LogicalKey::ArrowRight),
        egui::Key::ArrowUp => Some(LogicalKey::ArrowUp),
        egui::Key::ArrowDown => Some(LogicalKey::ArrowDown),
        egui::Key::Home => Some(LogicalKey::Home),
        egui::Key::End => Some(LogicalKey::End),
        egui::Key::PageUp => Some(LogicalKey::PageUp),
        egui::Key::PageDown => Some(LogicalKey::PageDown),
        egui::Key::Plus => Some(LogicalKey::Plus),
        egui::Key::Equals => Some(LogicalKey::Equals),
        egui::Key::Minus => Some(LogicalKey::Minus),
        egui::Key::OpenBracket => Some(LogicalKey::BracketLeft),
        egui::Key::CloseBracket => Some(LogicalKey::BracketRight),
        egui::Key::Comma => Some(LogicalKey::Comma),
        egui::Key::Period => Some(LogicalKey::Period),
        egui::Key::Slash => Some(LogicalKey::Slash),
        egui::Key::Semicolon => Some(LogicalKey::Semicolon),
        egui::Key::Quote => Some(LogicalKey::Quote),
        egui::Key::Backslash => Some(LogicalKey::Backslash),
        egui::Key::F1 => Some(LogicalKey::F1),
        egui::Key::F2 => Some(LogicalKey::F2),
        egui::Key::F3 => Some(LogicalKey::F3),
        egui::Key::F4 => Some(LogicalKey::F4),
        egui::Key::F5 => Some(LogicalKey::F5),
        egui::Key::F6 => Some(LogicalKey::F6),
        egui::Key::F7 => Some(LogicalKey::F7),
        egui::Key::F8 => Some(LogicalKey::F8),
        egui::Key::F9 => Some(LogicalKey::F9),
        egui::Key::F10 => Some(LogicalKey::F10),
        egui::Key::F11 => Some(LogicalKey::F11),
        egui::Key::F12 => Some(LogicalKey::F12),
        egui::Key::Num0 => Some(LogicalKey::Digit0),
        egui::Key::Num1 => Some(LogicalKey::Digit1),
        egui::Key::Num2 => Some(LogicalKey::Digit2),
        egui::Key::Num3 => Some(LogicalKey::Digit3),
        egui::Key::Num4 => Some(LogicalKey::Digit4),
        egui::Key::Num5 => Some(LogicalKey::Digit5),
        egui::Key::Num6 => Some(LogicalKey::Digit6),
        egui::Key::Num7 => Some(LogicalKey::Digit7),
        egui::Key::Num8 => Some(LogicalKey::Digit8),
        egui::Key::Num9 => Some(LogicalKey::Digit9),
        egui::Key::A => Some(LogicalKey::A),
        egui::Key::B => Some(LogicalKey::B),
        egui::Key::C => Some(LogicalKey::C),
        egui::Key::D => Some(LogicalKey::D),
        egui::Key::E => Some(LogicalKey::E),
        egui::Key::F => Some(LogicalKey::F),
        egui::Key::G => Some(LogicalKey::G),
        egui::Key::H => Some(LogicalKey::H),
        egui::Key::I => Some(LogicalKey::I),
        egui::Key::J => Some(LogicalKey::J),
        egui::Key::K => Some(LogicalKey::K),
        egui::Key::L => Some(LogicalKey::L),
        egui::Key::M => Some(LogicalKey::M),
        egui::Key::N => Some(LogicalKey::N),
        egui::Key::O => Some(LogicalKey::O),
        egui::Key::P => Some(LogicalKey::P),
        egui::Key::Q => Some(LogicalKey::Q),
        egui::Key::R => Some(LogicalKey::R),
        egui::Key::S => Some(LogicalKey::S),
        egui::Key::T => Some(LogicalKey::T),
        egui::Key::U => Some(LogicalKey::U),
        egui::Key::V => Some(LogicalKey::V),
        egui::Key::W => Some(LogicalKey::W),
        egui::Key::X => Some(LogicalKey::X),
        egui::Key::Y => Some(LogicalKey::Y),
        egui::Key::Z => Some(LogicalKey::Z),
        _ => None,
    }
}

/// Outcome emitted by [`ShortcutsDialog::show_with_bindings`] on a frame.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShortcutsDialogResult {
    /// `true` when the active [`KeyBindings`] table changed and should be persisted to `Settings`.
    pub changed: bool,
    /// Optional transient OSD toast describing a preset switch, rebind, displacement, or reset.
    pub toast: Option<String>,
}

/// Modal dialog displaying and customizing keyboard shortcuts, keymap presets, and slash commands.
#[derive(Debug, Clone)]
pub struct ShortcutsDialog {
    /// Whether the shortcuts dialog window is open.
    pub is_open: bool,
    /// Currently targeted keymap preset used for preset pills and Reset-to-Preset.
    pub active_preset: KeybindPreset,
    /// Action currently waiting for interactive key-combination capture, if any.
    pub capturing_action: Option<KeyAction>,
    /// Inline feedback banner for the latest preset switch or rebind conflict displacement.
    pub status_message: Option<String>,
}

impl Default for ShortcutsDialog {
    fn default() -> Self {
        Self {
            is_open: false,
            active_preset: KeybindPreset::SyncverseDefault,
            capturing_action: None,
            status_message: None,
        }
    }
}

impl ShortcutsDialog {
    /// Opens the keyboard shortcuts dialog and cancels any stale rebind capture.
    pub fn open(&mut self) {
        self.is_open = true;
        self.capturing_action = None;
    }

    /// Returns `true` while the dialog is actively capturing a key press for rebinding.
    #[inline]
    pub fn is_capturing(&self) -> bool {
        self.capturing_action.is_some()
    }

    /// Cancels any active interactive key capture without closing the dialog.
    pub fn cancel_capture(&mut self) {
        self.capturing_action = None;
    }

    /// Applies a built-in [`KeybindPreset`] directly to `keybindings` and returns the dialog result.
    pub fn apply_preset(
        &mut self,
        preset: KeybindPreset,
        keybindings: &mut KeyBindings,
    ) -> ShortcutsDialogResult {
        self.active_preset = preset;
        *keybindings = KeyBindings::from_preset(preset);
        self.capturing_action = None;
        let msg = format!("Keymap preset applied: {}", preset.label());
        self.status_message = Some(msg.clone());
        ShortcutsDialogResult {
            changed: true,
            toast: Some(msg),
        }
    }

    /// Renders the keyboard shortcuts modal window against a temporary preset table.
    ///
    /// Prefer [`Self::show_with_bindings`] when wiring live customizable keybindings.
    pub fn show(&mut self, ctx: &Context) {
        let mut temp = KeyBindings::from_preset(self.active_preset);
        let _ = self.show_with_bindings(ctx, &mut temp);
    }

    /// Renders the interactive keyboard shortcuts & keymap preset dialog bound to `keybindings`.
    pub fn show_with_bindings(
        &mut self,
        ctx: &Context,
        keybindings: &mut KeyBindings,
    ) -> ShortcutsDialogResult {
        if !self.is_open {
            self.capturing_action = None;
            return ShortcutsDialogResult::default();
        }

        let mut result = ShortcutsDialogResult::default();

        if let Some(matched_preset) = keybindings.preset() {
            self.active_preset = matched_preset;
        }

        // Interactive rebind key capture
        if let Some(action) = self.capturing_action {
            let captured: Option<KeyCombo> = ctx.input(|i| {
                for ev in &i.events {
                    if let egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } = ev
                    {
                        if let Some(logical) = egui_key_to_logical_key(*key) {
                            let ctrl = modifiers.ctrl || i.modifiers.ctrl;
                            let alt = modifiers.alt || i.modifiers.alt;
                            let shift = modifiers.shift || i.modifiers.shift;
                            return Some(KeyCombo::new(ctrl, alt, shift, logical));
                        }
                    }
                }
                None
            });
            if let Some(combo) = captured {
                if combo == KeyCombo::plain(LogicalKey::Escape) {
                    self.capturing_action = None;
                    self.status_message = Some("Rebind cancelled".to_string());
                } else {
                    let displaced = keybindings.rebind(action, combo);
                    self.capturing_action = None;
                    result.changed = true;
                    let msg = if let Some(old_action) = displaced {
                        format!(
                            "Bound '{}' → {} (cleared conflict on '{}')",
                            action.label(),
                            combo,
                            old_action.label()
                        )
                    } else {
                        format!("Bound '{}' → {}", action.label(), combo)
                    };
                    self.status_message = Some(msg.clone());
                    result.toast = Some(msg);
                }
            }
        }

        let mut is_open = self.is_open;
        let screen = ctx.content_rect();
        let max_size = modal_max_size(ctx);
        egui::Window::new("⌨ Keyboard Shortcuts & Controls Guide")
            .open(&mut is_open)
            .resizable(true)
            .vscroll(true)
            .hscroll(true)
            .default_size(Vec2::new(600.0, 520.0).min(max_size))
            .max_size(max_size)
            .constrain_to(screen)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);

                // Keymap Preset Selector Bar + Reset-to-Preset
                let current_preset = keybindings.preset();
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Keymap Preset:").strong());
                    for &preset in KeybindPreset::ALL {
                        let is_selected = current_preset == Some(preset);
                        if ui.selectable_label(is_selected, preset.label()).clicked()
                            && !is_selected
                        {
                            result = self.apply_preset(preset, keybindings);
                        }
                    }
                    if current_preset.is_none() {
                        ui.label(
                            RichText::new("(Custom)")
                                .small()
                                .italics()
                                .color(Color32::from_rgb(250, 204, 21)),
                        );
                    }
                    if ui
                        .small_button("↺ Reset to Preset")
                        .on_hover_text(format!(
                            "Restore all bindings to {} defaults",
                            self.active_preset.label()
                        ))
                        .clicked()
                    {
                        *keybindings = KeyBindings::from_preset(self.active_preset);
                        self.capturing_action = None;
                        let msg = format!(
                            "Reset shortcuts to {} defaults",
                            self.active_preset.label()
                        );
                        self.status_message = Some(msg.clone());
                        result.changed = true;
                        result.toast = Some(msg);
                    }
                });

                if let Some(action) = self.capturing_action {
                    ui.add_space(4.0);
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(56, 189, 248, 28))
                        .stroke(egui::Stroke::new(1.0, Color32::from_rgb(56, 189, 248)))
                        .corner_radius(egui::CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "🎹 Press any key combination for '{}' (Esc to cancel)...",
                                        action.label()
                                    ))
                                    .strong()
                                    .color(Color32::from_rgb(125, 211, 252)),
                                );
                                if ui.small_button("Cancel").clicked() {
                                    self.capturing_action = None;
                                }
                            });
                        });
                } else if let Some(ref status) = self.status_message {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(status)
                            .small()
                            .color(Color32::from_rgb(74, 222, 128)),
                    );
                }

                ui.add_space(6.0);
                ui.separator();

                // Interactive Customizable Keybindings Table
                ui.heading("Customizable Shortcuts");
                egui::Grid::new("customizable_keybindings_grid")
                    .num_columns(3)
                    .spacing([14.0, 5.0])
                    .striped(true)
                    .show(ui, |ui| {
                        ui.label(RichText::new("Action").strong());
                        ui.label(RichText::new("Binding").strong());
                        ui.label(RichText::new("Edit").strong());
                        ui.end_row();

                        for &action in KeyAction::ALL {
                            ui.label(format!("{} · {}", action.category(), action.label()));

                            let is_waiting = self.capturing_action == Some(action);
                            if is_waiting {
                                ui.label(
                                    RichText::new("Press key...")
                                        .monospace()
                                        .strong()
                                        .color(Color32::from_rgb(56, 189, 248)),
                                );
                            } else if let Some(combo) = keybindings.binding_for(action) {
                                ui.label(
                                    RichText::new(combo.to_string())
                                        .monospace()
                                        .strong()
                                        .color(Color32::from_rgb(226, 232, 240)),
                                );
                            } else {
                                ui.label(
                                    RichText::new("Unbound")
                                        .monospace()
                                        .italics()
                                        .color(Color32::from_rgb(148, 163, 184)),
                                );
                            }

                            ui.horizontal(|ui| {
                                let btn_text = if is_waiting { "Cancel" } else { "Rebind" };
                                if ui.small_button(btn_text).clicked() {
                                    if is_waiting {
                                        self.capturing_action = None;
                                    } else {
                                        self.capturing_action = Some(action);
                                    }
                                }
                                if keybindings.binding_for(action).is_some()
                                    && ui
                                        .small_button("✖")
                                        .on_hover_text("Clear shortcut")
                                        .clicked()
                                {
                                    keybindings.unbind(action);
                                    let msg = format!("Unbound '{}'", action.label());
                                    self.status_message = Some(msg.clone());
                                    result.changed = true;
                                    result.toast = Some(msg);
                                }
                            });
                            ui.end_row();
                        }
                    });

                ui.add_space(10.0);
                egui::CollapsingHeader::new(RichText::new("Mouse & Additional Controls").strong())
                    .default_open(false)
                    .show(ui, |ui| {
                        egui::Grid::new("additional_controls_grid")
                            .num_columns(2)
                            .spacing([16.0, 6.0])
                            .striped(true)
                            .show(ui, |ui| {
                                ui.label(RichText::new("Click / Double-Click Viewport").monospace().strong());
                                ui.label("Play / Pause · Toggle Fullscreen");
                                ui.end_row();
                                ui.label(RichText::new("Mouse Wheel (Viewport / Seekbar)").monospace().strong());
                                ui.label("Volume (±5%) · Seek (±5s)");
                                ui.end_row();
                                ui.label(RichText::new("Middle Click Viewport").monospace().strong());
                                ui.label("Toggle Audio Mute");
                                ui.end_row();
                                ui.label(RichText::new("Ctrl+K / Ctrl+Shift+P").monospace().strong());
                                ui.label("Command Palette (Fuzzy Action Launcher)");
                                ui.end_row();
                                ui.label(RichText::new("Ctrl+Shift+F").monospace().strong());
                                ui.label("Search Subtitle Dialogue & Export (.srt / .vtt / .txt)");
                                ui.end_row();
                                ui.label(RichText::new("Ctrl+Shift+B").monospace().strong());
                                ui.label("Chapters & Persistent Media Bookmarks Drawer");
                                ui.end_row();
                                ui.label(RichText::new("Shift+W").monospace().strong());
                                ui.label("Toggle Live Luma / RGB Video Histogram Overlay");
                                ui.end_row();
                                ui.label(RichText::new("Ctrl+E / Ctrl+T / Ctrl+L / Ctrl+J").monospace().strong());
                                ui.label("Effects · Jump Time · Playlist · Media Info");
                                ui.end_row();
                                ui.label(RichText::new("Ctrl+Shift+M / Ctrl+V / Ctrl+Q").monospace().strong());
                                ui.label("Mini-Player PiP · Open Clipboard · Quit");
                                ui.end_row();
                                ui.label(RichText::new("J/K (Shift+J) · G/H (Shift+G)").monospace().strong());
                                ui.label("Audio Delay ±50ms · Subtitle Delay ±50ms");
                                ui.end_row();
                                ui.label(RichText::new("A · Z / Shift+Z · P / N · 1–6").monospace().strong());
                                ui.label("Aspect Ratio · Zoom · Prev/Next · Reactions");
                                ui.end_row();
                            });
                    });

                ui.add_space(10.0);
                ui.heading("Watch Party Chat Slash Commands");
                ui.label(
                    RichText::new("Type these commands into the chat bar to orchestrate watch parties:")
                        .small()
                        .italics()
                        .color(Color32::from_rgb(148, 163, 184)),
                );

                egui::Grid::new("slash_commands_grid")
                    .num_columns(2)
                    .spacing([16.0, 6.0])
                    .striped(true)
                    .show(ui, |ui| {
                        ui.label(RichText::new("/seek <time>").monospace().strong().color(Color32::from_rgb(56, 189, 248)));
                        ui.label("Synchronize all peers to timestamp (e.g. /seek 01:23:45 or /seek 450s)");
                        ui.end_row();

                        ui.label(RichText::new("/bookmark <label>").monospace().strong().color(Color32::from_rgb(56, 189, 248)));
                        ui.label("Save current timestamp bookmark with description");
                        ui.end_row();

                        ui.label(RichText::new("/clip <duration_sec>").monospace().strong().color(Color32::from_rgb(56, 189, 248)));
                        ui.label("Share a highlight clip segment with party members");
                        ui.end_row();

                        ui.label(RichText::new("/poll \"Question\" \"Opt1\" \"Opt2\"").monospace().strong().color(Color32::from_rgb(56, 189, 248)));
                        ui.label("Create an interactive real-time vote poll card in chat");
                        ui.end_row();

                        ui.label(RichText::new("/sync-status").monospace().strong().color(Color32::from_rgb(56, 189, 248)));
                        ui.label("Print peer RTT, clock offset (θ), and PLL micro-steering health");
                        ui.end_row();

                        ui.label(RichText::new("/kick | /ban | /unban <user>").monospace().strong().color(Color32::from_rgb(56, 189, 248)));
                        ui.label("Host moderation: kick, ban (online/offline), or unban a peer");
                        ui.end_row();

                        ui.label(RichText::new("/lock | /unlock").monospace().strong().color(Color32::from_rgb(56, 189, 248)));
                        ui.label("Host moderation: lock or unlock room against new joiners");
                        ui.end_row();

                        ui.label(RichText::new("/export-chat [md|txt|jsonl|bookmarks]").monospace().strong().color(Color32::from_rgb(56, 189, 248)));
                        ui.label("Export chat transcript or bookmark cue sheet to disk");
                        ui.end_row();
                    });
            });

        self.is_open = is_open;
        if !self.is_open {
            self.capturing_action = None;
        }
        result
    }
}

/// Modal dialog displaying architecture, version, optional update checksum metadata, and invariants.
#[derive(Debug, Default, Clone)]
pub struct AboutDialog {
    /// Whether the about modal is open.
    pub is_open: bool,
    /// Optional discovered remote update metadata (used to surface SHA-256 checksum verification status).
    pub update_info: Option<crate::gui::updater::UpdateInfo>,
}

impl AboutDialog {
    /// Opens the about modal.
    pub fn open(&mut self) {
        self.is_open = true;
    }

    /// Updates the discovered remote [`crate::gui::updater::UpdateInfo`] displayed in the dialog.
    pub fn set_update_info(&mut self, info: Option<crate::gui::updater::UpdateInfo>) {
        self.update_info = info;
    }

    /// Returns `true` when the discovered update includes a published `SHA256SUMS.txt` manifest or
    /// resolved expected SHA-256 digest.
    #[inline]
    pub fn has_published_sha256(&self) -> bool {
        self.update_info
            .as_ref()
            .is_some_and(|info| info.checksums_url.is_some() || info.expected_sha256.is_some())
    }

    /// Renders the About Syncverse modal dialog.
    pub fn show(&mut self, ctx: &Context) {
        if !self.is_open {
            return;
        }

        let mut is_open = self.is_open;
        let mut close_clicked = false;
        let screen = ctx.content_rect();
        let max_size = modal_max_size(ctx);
        egui::Window::new("ℹ About Syncverse")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .vscroll(true)
            .default_width(460.0f32.min(max_size.x))
            .max_size(max_size)
            .constrain_to(screen)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.heading("Syncverse");
                    ui.label(RichText::new(format!("v{}", env!("CARGO_PKG_VERSION"))).color(Color32::from_rgb(96, 165, 250)));
                });
                ui.label(RichText::new("Pure-Rust Standalone Media Player & High-Precision Watch Party Engine").italics().color(Color32::from_rgb(156, 163, 175)));

                if let Some(ref info) = self.update_info {
                    ui.add_space(6.0);
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(14, 165, 233, 22))
                        .stroke(egui::Stroke::new(1.0, Color32::from_rgb(56, 189, 248)))
                        .corner_radius(egui::CornerRadius::same(6))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!("🚀 Update Available: v{}", info.latest_version))
                                        .strong()
                                        .color(Color32::from_rgb(125, 211, 252)),
                                );
                                if info.checksums_url.is_some() || info.expected_sha256.is_some() {
                                    let tip = if let Some(ref sha) = info.expected_sha256 {
                                        format!("Expected SHA-256: {sha}")
                                    } else if let Some(ref url) = info.checksums_url {
                                        format!("Published checksums manifest: {url}")
                                    } else {
                                        "Release publishes SHA-256 integrity checksums".to_string()
                                    };
                                    egui::Frame::new()
                                        .fill(Color32::from_rgba_unmultiplied(34, 197, 94, 28))
                                        .stroke(egui::Stroke::new(1.0, Color32::from_rgb(74, 222, 128)))
                                        .corner_radius(egui::CornerRadius::same(4))
                                        .inner_margin(egui::Margin::symmetric(6, 2))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new("🔒 SHA-256 checksums published")
                                                    .small()
                                                    .strong()
                                                    .color(Color32::from_rgb(134, 239, 172)),
                                            )
                                            .on_hover_text(tip);
                                        });
                                }
                            });
                        });
                }

                ui.separator();

                ui.label("• Standalone Architecture: Universal container demuxing (MKV, MP4, WebM, AVI, MOV, TS, FLV) and bitstream decoding (HEVC 10-bit, H.264, VP9, AV1; DTS-HD MA, AAC, Opus, FLAC, AC3) running entirely inside its own process space without external player wrappers.");
                ui.add_space(4.0);
                ui.label("• Mathematical Clock Phase Sync: RFC 5905 NTP 4-timestamp exchange, sliding-window min-RTT filter, discrete PI PLL micro-speed steering, and two-phase barrier unpause (< 10ms cross-peer alignment).");
                ui.add_space(4.0);
                ui.label("• Lock-Free Threading: Decoupled UI, demuxing, video decoding, and audio output running on isolated OS threads connected by 128B cache-line aligned SPSC ring buffers.");
                ui.add_space(4.0);
                ui.label("• Native Desktop Graphics: Hardware-accelerated presentation natively supporting Linux (Wayland & X11) and Windows via wgpu.");
                ui.add_space(4.0);
                ui.label("• In-Tree Binary Log & FTS: Crash-resilient 0xAA55 binary log with CRC32 verification and pure-Rust inverted index full-text search.");

                ui.separator();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        close_clicked = true;
                    }
                });
            });

        self.is_open = is_open && !close_clicked;
    }
}

/// Metadata representation of an audio track for UI display.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioTrackItem {
    /// Unique track identifier.
    pub id: u64,
    /// Human-readable title / description tag.
    pub title: String,
    /// Language code or tag (e.g. "eng", "jpn", "spa").
    pub language: Option<String>,
    /// Codec identifier string (e.g. "aac", "opus", "flac").
    pub codec: String,
    /// Number of audio channels (1 = Mono, 2 = Stereo, 6 = 5.1).
    pub channels: Option<u32>,
    /// Audio sample rate in Hz (e.g. 48000.0).
    pub sample_rate: Option<f64>,
}

impl AudioTrackItem {
    /// Constructs a new `AudioTrackItem`.
    pub fn new(id: u64, title: impl Into<String>, codec: impl Into<String>) -> Self {
        Self {
            id,
            title: title.into(),
            language: None,
            codec: codec.into(),
            channels: None,
            sample_rate: None,
        }
    }

    /// Formats a comprehensive descriptive label for UI menus and lists.
    pub fn display_label(&self) -> String {
        let mut parts = Vec::new();
        if !self.title.is_empty() {
            parts.push(self.title.clone());
        } else {
            parts.push(format!("Track {}", self.id));
        }
        if let Some(ref lang) = self.language {
            parts.push(format!("[{}]", lang.to_uppercase()));
        }
        if !self.codec.is_empty() {
            parts.push(self.codec.to_uppercase());
        }
        if let Some(ch) = self.channels {
            parts.push(match ch {
                1 => "Mono".to_string(),
                2 => "Stereo".to_string(),
                6 => "5.1 Surround".to_string(),
                8 => "7.1 Surround".to_string(),
                _ => format!("{} ch", ch),
            });
        }
        if let Some(sr) = self.sample_rate {
            if sr >= 1000.0 {
                parts.push(format!("{:.1} kHz", sr / 1000.0));
            } else {
                parts.push(format!("{} Hz", sr as u64));
            }
        }
        parts.join(" • ")
    }
}

/// Action emitted by audio configuration dialog upon user interaction.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioConfigAction {
    /// Switch active audio track to specified track ID.
    SelectTrack(u64),
    /// Set normalized audio volume [0.0, 2.0].
    SetVolume(f32),
    /// Toggle audio mute state.
    ToggleMute,
    /// Set audio delay sync offset in milliseconds [-5000, 5000].
    SetDelayMs(i64),
    /// Select audio output device (`None` = system default).
    SelectOutputDevice(Option<String>),
    /// Set ReplayGain normalization mode (`"off"`, `"track"`, or `"album"`).
    SetReplayGainMode(String),
}

/// Modal dialog for configuring audio tracks, volume/mute, output device, ReplayGain, and audio delay sync offset.
#[derive(Debug, Clone)]
pub struct AudioConfigDialog {
    /// Whether the dialog window is open.
    pub is_open: bool,
    /// List of available audio tracks discovered from media container.
    pub tracks: Vec<AudioTrackItem>,
    /// Currently selected audio track ID.
    pub selected_track_id: Option<u64>,
    /// Normalized volume in range [0.0, 2.0] (up to 200% boost).
    pub volume: f32,
    /// Whether audio output is currently muted.
    pub is_muted: bool,
    /// Audio synchronization delay / offset in milliseconds [-5000, 5000].
    pub delay_ms: i64,
    /// Enumerated audio output devices available on the host system.
    pub available_output_devices: Vec<String>,
    /// Currently selected audio output device (`None` = system default).
    pub selected_output_device: Option<String>,
    /// ReplayGain mode (`"off"`, `"track"`, or `"album"`).
    pub replay_gain_mode: String,
}

impl Default for AudioConfigDialog {
    fn default() -> Self {
        Self {
            is_open: false,
            tracks: Vec::new(),
            selected_track_id: None,
            volume: 1.0,
            is_muted: false,
            delay_ms: 0,
            available_output_devices: Vec::new(),
            selected_output_device: None,
            replay_gain_mode: "off".to_string(),
        }
    }
}

impl AudioConfigDialog {
    /// Constructs a new `AudioConfigDialog`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the audio configuration dialog.
    pub fn open(&mut self) {
        self.is_open = true;
    }

    /// Closes the audio configuration dialog.
    pub fn close(&mut self) {
        self.is_open = false;
    }

    /// Sets discovered audio tracks.
    pub fn set_tracks(&mut self, tracks: Vec<AudioTrackItem>) {
        if self.selected_track_id.is_none() && !tracks.is_empty() {
            self.selected_track_id = Some(tracks[0].id);
        }
        self.tracks = tracks;
    }

    /// Selects an audio track by ID.
    pub fn select_track(&mut self, track_id: u64) {
        self.selected_track_id = Some(track_id);
    }

    /// Sets volume normalized [0.0, 2.0] (0% to 200% boost).
    pub fn set_volume(&mut self, vol: f32) {
        self.volume = vol.clamp(0.0, 2.0);
        if self.volume > 0.0 {
            self.is_muted = false;
        }
    }

    /// Sets mute state.
    pub fn set_muted(&mut self, muted: bool) {
        self.is_muted = muted;
    }

    /// Sets audio sync delay in milliseconds clamped to [-5000, 5000].
    pub fn set_delay_ms(&mut self, delay: i64) {
        self.delay_ms = delay.clamp(-5000, 5000);
    }

    /// Resets audio delay to 0 ms (synchronized).
    pub fn reset_delay(&mut self) {
        self.delay_ms = 0;
    }

    /// Returns effective volume (0.0 if muted, else volume).
    pub fn effective_volume(&self) -> f32 {
        if self.is_muted {
            0.0
        } else {
            self.volume
        }
    }

    /// Renders the Audio Configuration modal dialog if open.
    pub fn show(&mut self, ctx: &Context) -> Vec<AudioConfigAction> {
        let mut actions = Vec::new();
        if !self.is_open {
            return actions;
        }

        let mut is_open = self.is_open;
        let mut close_clicked = false;
        let screen = ctx.content_rect();
        let max_size = modal_max_size(ctx);
        egui::Window::new("🔊 Audio Settings")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .vscroll(true)
            .default_width(450.0f32.min(max_size.x))
            .max_size(max_size)
            .constrain_to(screen)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Configure audio streams, output volume, and sync calibration.")
                        .italics()
                        .color(Color32::from_rgb(156, 163, 175)),
                );
                ui.separator();

                // 1. Audio Track Selection
                ui.heading("Audio Streams & Tracks");
                if self.tracks.is_empty() {
                    ui.group(|ui| {
                        ui.label(
                            RichText::new("Default Audio Stream (1 track detected)")
                                .color(Color32::from_rgb(226, 232, 240)),
                        );
                    });
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("audio_tracks_scroll")
                        .max_height(140.0)
                        .show(ui, |ui| {
                            for track in &self.tracks {
                                let is_selected = self.selected_track_id == Some(track.id);
                                let label = track.display_label();
                                ui.horizontal(|ui| {
                                    let radio_resp = ui.radio(is_selected, "");
                                    let label_resp = ui
                                        .add(
                                            egui::Label::new(&label)
                                                .truncate()
                                                .sense(egui::Sense::click()),
                                        )
                                        .on_hover_text(&label);
                                    if radio_resp.clicked() || label_resp.clicked() {
                                        self.selected_track_id = Some(track.id);
                                        actions.push(AudioConfigAction::SelectTrack(track.id));
                                    }
                                });
                            }
                        });
                }

                ui.add_space(8.0);
                ui.separator();

                // 2. Volume & Quick Mute (0..=200% parity with ControlsBar)
                ui.heading("Volume & Output Gain");
                ui.horizontal_wrapped(|ui| {
                    let mute_label = if self.is_muted { "🔇 Muted" } else { "🔊 Mute" };
                    let mute_btn = egui::Button::new(
                        RichText::new(mute_label)
                            .strong()
                            .color(if self.is_muted {
                                Color32::from_rgb(239, 68, 68)
                            } else {
                                Color32::from_rgb(226, 232, 240)
                            }),
                    );
                    if ui.add(mute_btn).clicked() {
                        self.is_muted = !self.is_muted;
                        actions.push(AudioConfigAction::ToggleMute);
                    }

                    let eff_vol = self.effective_volume();
                    let pct = (eff_vol * 100.0).round() as u32;
                    let pct_color = if eff_vol > 1.0 {
                        Color32::from_rgb(250, 204, 21)
                    } else {
                        Color32::from_rgb(226, 232, 240)
                    };
                    ui.label(
                        RichText::new(format!("{:3}%", pct))
                            .monospace()
                            .strong()
                            .color(pct_color),
                    );
                    if eff_vol > 1.0 {
                        ui.label(
                            RichText::new("[Boost]")
                                .small()
                                .strong()
                                .color(Color32::from_rgb(250, 204, 21)),
                        );
                    }

                    let mut vol = self.volume;
                    let slider = egui::Slider::new(&mut vol, 0.0..=2.0)
                        .show_value(false)
                        .trailing_fill(true);
                    if ui.add(slider).changed() {
                        self.set_volume(vol);
                        actions.push(AudioConfigAction::SetVolume(self.effective_volume()));
                    }
                });

                ui.add_space(8.0);
                ui.separator();

                // 3. Audio Delay / Sync Offset
                ui.heading("Audio Sync / Latency Offset");
                ui.label(
                    RichText::new("Shift audio earlier or later to compensate for Bluetooth/HDMI delay.")
                        .small()
                        .color(Color32::from_rgb(148, 163, 184)),
                );

                let delay_status = if self.delay_ms == 0 {
                    "0 ms (Synchronized)".to_string()
                } else if self.delay_ms > 0 {
                    format!("+{} ms (Audio Ahead of Video)", self.delay_ms)
                } else {
                    format!("{} ms (Audio Delayed behind Video)", self.delay_ms)
                };

                ui.label(
                    RichText::new(delay_status)
                        .monospace()
                        .strong()
                        .color(if self.delay_ms == 0 {
                            Color32::from_rgb(74, 222, 128)
                        } else {
                            Color32::from_rgb(250, 204, 21)
                        }),
                );

                let prev_delay = self.delay_ms;
                let slider = egui::Slider::new(&mut self.delay_ms, -5000..=5000)
                    .suffix(" ms");
                if ui.add(slider).changed() {
                    actions.push(AudioConfigAction::SetDelayMs(self.delay_ms));
                }

                ui.horizontal_wrapped(|ui| {
                    if ui.button("-250 ms").clicked() {
                        self.set_delay_ms(self.delay_ms - 250);
                    }
                    if ui.button("-50 ms").clicked() {
                        self.set_delay_ms(self.delay_ms - 50);
                    }
                    if ui.button("⟲ Reset (0 ms)").on_hover_text("Reset audio sync offset to 0 ms").clicked() {
                        self.reset_delay();
                    }
                    if ui.button("+50 ms").clicked() {
                        self.set_delay_ms(self.delay_ms + 50);
                    }
                    if ui.button("+250 ms").clicked() {
                        self.set_delay_ms(self.delay_ms + 250);
                    }
                });
                if self.delay_ms != prev_delay && !actions.iter().any(|a| matches!(a, AudioConfigAction::SetDelayMs(_))) {
                    actions.push(AudioConfigAction::SetDelayMs(self.delay_ms));
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(6.0);

                ui.label(egui::RichText::new("Output Device & ReplayGain").strong());
                ui.add_space(4.0);

                let current_device_label = self
                    .selected_output_device
                    .as_deref()
                    .unwrap_or("System Default");
                egui::ComboBox::from_id_salt("audio_output_device_combo")
                    .selected_text(current_device_label)
                    .width(260.0)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(self.selected_output_device.is_none(), "System Default")
                            .clicked()
                            && self.selected_output_device.is_some()
                        {
                            self.selected_output_device = None;
                            actions.push(AudioConfigAction::SelectOutputDevice(None));
                        }
                        for dev in &self.available_output_devices {
                            let is_sel = self.selected_output_device.as_deref() == Some(dev.as_str());
                            if ui.selectable_label(is_sel, dev).clicked() && !is_sel {
                                self.selected_output_device = Some(dev.clone());
                                actions.push(AudioConfigAction::SelectOutputDevice(Some(dev.clone())));
                            }
                        }
                    });

                ui.add_space(4.0);
                let current_rg_label = match self.replay_gain_mode.as_str() {
                    "track" => "ReplayGain: Track",
                    "album" => "ReplayGain: Album",
                    _ => "ReplayGain: Off",
                };
                egui::ComboBox::from_id_salt("audio_replay_gain_combo")
                    .selected_text(current_rg_label)
                    .width(260.0)
                    .show_ui(ui, |ui| {
                        for (mode, label) in [
                            ("off", "Off"),
                            ("track", "Track"),
                            ("album", "Album"),
                        ] {
                            let is_sel = self.replay_gain_mode == mode;
                            if ui.selectable_label(is_sel, label).clicked() && !is_sel {
                                self.replay_gain_mode = mode.to_string();
                                actions.push(AudioConfigAction::SetReplayGainMode(mode.to_string()));
                            }
                        }
                    });

                ui.add_space(10.0);
                ui.separator();

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        close_clicked = true;
                    }
                });
            });

        self.is_open = is_open && !close_clicked;
        actions
    }
}

/// Video stream metadata tags for player information display.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoStreamMetadata {
    /// Video frame width in pixels.
    pub width: Option<u32>,
    /// Video frame height in pixels.
    pub height: Option<u32>,
    /// Video codec identifier string (e.g. "h264", "hevc", "vp9", "av1").
    pub codec: Option<String>,
    /// Video frame rate in frames per second (fps).
    pub frame_rate: Option<f64>,
    /// Color bit depth (e.g. 8, 10, 12).
    pub bit_depth: Option<u32>,
    /// Pixel format description (e.g. "yuv420p", "yuv420p10le").
    pub pixel_format: Option<String>,
    /// Container or video timescale base in ticks per second.
    pub timescale: Option<u64>,
    /// Sample aspect ratio `(numerator, denominator)` for anamorphic video display scaling.
    pub sample_aspect_ratio: Option<(u32, u32)>,
    /// Clockwise display rotation angle in degrees (`0`, `90`, `180`, `270`).
    pub rotation_degrees: Option<i32>,
}

impl VideoStreamMetadata {
    /// Formatted resolution description string.
    pub fn resolution_str(&self) -> String {
        match (self.width, self.height) {
            (Some(w), Some(h)) => {
                let tag = if w >= 3840 || h >= 2160 {
                    " (4K UHD)"
                } else if w >= 2560 || h >= 1440 {
                    " (1440p QHD)"
                } else if w >= 1920 || h >= 1080 {
                    " (1080p FHD)"
                } else if w >= 1280 || h >= 720 {
                    " (720p HD)"
                } else {
                    ""
                };
                format!("{} × {}{}", w, h, tag)
            }
            _ => "Unknown".to_string(),
        }
    }

    /// Calculated aspect ratio string.
    pub fn aspect_ratio_str(&self) -> String {
        match (self.width, self.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => {
                let ratio = w as f64 / h as f64;
                if (ratio - 16.0 / 9.0).abs() < 0.05 {
                    format!("16:9 ({:.2}:1)", ratio)
                } else if (ratio - 4.0 / 3.0).abs() < 0.05 {
                    format!("4:3 ({:.2}:1)", ratio)
                } else if (ratio - 21.0 / 9.0).abs() < 0.05 {
                    format!("21:9 ({:.2}:1)", ratio)
                } else if (ratio - 1.0).abs() < 0.05 {
                    format!("1:1 ({:.2}:1)", ratio)
                } else {
                    format!("{:.2}:1", ratio)
                }
            }
            _ => "Unknown".to_string(),
        }
    }

    /// Formatted frame rate string.
    pub fn frame_rate_str(&self) -> String {
        match self.frame_rate {
            Some(fps) if fps > 0.0 => format!("{:.2} fps", fps),
            _ => "Variable / Unknown".to_string(),
        }
    }

    /// Formatted codec and pixel format string.
    pub fn codec_str(&self) -> String {
        let mut parts = Vec::new();
        if let Some(ref c) = self.codec {
            parts.push(c.to_uppercase());
        }
        if let Some(ref pf) = self.pixel_format {
            parts.push(pf.clone());
        }
        if let Some(bd) = self.bit_depth {
            parts.push(format!("{}-bit", bd));
        }
        if parts.is_empty() {
            "Unknown".to_string()
        } else {
            parts.join(" • ")
        }
    }
}

/// Action emitted by video configuration dialog upon user interaction.
#[derive(Debug, Clone, PartialEq)]
pub enum VideoConfigAction {
    /// Set video aspect ratio override.
    SetAspectRatio(AspectRatioOverride),
    /// Set playback speed ratio.
    SetSpeed(f64),
    /// Set hardware decoding mode (`"off"`, `"auto"`, `"vaapi"`).
    SetHwdecMode(String),
}

/// Modal dialog for configuring aspect ratio, playback speed, and viewing video stream metadata.
#[derive(Debug, Clone)]
pub struct VideoConfigDialog {
    /// Whether the dialog window is open.
    pub is_open: bool,
    /// Selected aspect ratio mode.
    pub aspect_ratio: AspectRatioOverride,
    /// Current playback speed multiplier.
    pub speed: f64,
    /// Selected hardware decoding mode (`"off"`, `"auto"`, `"vaapi"`).
    pub hwdec_mode: String,
    /// Active hardware/software decode backend currently in use (e.g. `"VA-API"` vs `"Software"`).
    pub active_hwdec_backend: String,
    /// Active video stream metadata.
    pub metadata: VideoStreamMetadata,
}

impl Default for VideoConfigDialog {
    fn default() -> Self {
        Self {
            is_open: false,
            aspect_ratio: AspectRatioOverride::Original,
            speed: 1.0,
            hwdec_mode: "off".to_string(),
            active_hwdec_backend: "Software".to_string(),
            metadata: VideoStreamMetadata::default(),
        }
    }
}

impl VideoConfigDialog {
    /// Constructs a new `VideoConfigDialog`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the active hardware decoding backend label (e.g. `"VA-API"` or `"Software"`).
    pub fn set_active_hwdec_backend(&mut self, backend: impl Into<String>) {
        self.active_hwdec_backend = backend.into();
    }

    /// Opens the video configuration dialog.
    pub fn open(&mut self) {
        self.is_open = true;
    }

    /// Closes the video configuration dialog.
    pub fn close(&mut self) {
        self.is_open = false;
    }

    /// Sets the video stream metadata.
    pub fn set_metadata(&mut self, metadata: VideoStreamMetadata) {
        self.metadata = metadata;
    }

    /// Sets the aspect ratio override.
    pub fn set_aspect_ratio(&mut self, aspect: AspectRatioOverride) {
        self.aspect_ratio = aspect;
    }

    /// Sets the playback speed.
    pub fn set_speed(&mut self, speed: f64) {
        self.speed = speed.clamp(0.25, 4.0);
    }

    /// Renders the Video Configuration modal dialog if open.
    pub fn show(&mut self, ctx: &Context) -> Vec<VideoConfigAction> {
        let mut actions = Vec::new();
        if !self.is_open {
            return actions;
        }

        let mut is_open = self.is_open;
        let mut close_clicked = false;
        let screen = ctx.content_rect();
        let max_size = modal_max_size(ctx);
        egui::Window::new("🎬 Video Settings")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .vscroll(true)
            .default_width(460.0f32.min(max_size.x))
            .max_size(max_size)
            .constrain_to(screen)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Configure aspect ratio framing, playback speed, and stream properties.")
                        .italics()
                        .color(Color32::from_rgb(156, 163, 175)),
                );
                ui.separator();

                // 1. Aspect Ratio Override
                ui.heading("Aspect Ratio Override");
                ui.horizontal_wrapped(|ui| {
                    for &mode in &AspectRatioOverride::ALL {
                        let is_selected = self.aspect_ratio == mode;
                        if ui.selectable_label(is_selected, mode.display_name()).clicked() {
                            self.aspect_ratio = mode;
                            actions.push(VideoConfigAction::SetAspectRatio(mode));
                        }
                    }
                });

                ui.add_space(8.0);
                ui.separator();

                // 2. Playback Speed Control
                ui.heading("Playback Speed");
                ui.horizontal_wrapped(|ui| {
                    for &spd in &[0.5, 0.75, 1.0, 1.25, 1.5, 2.0] {
                        let label = format!("{:.2}x", spd);
                        let is_selected = (self.speed - spd).abs() < 0.01;
                        if ui.selectable_label(is_selected, label).clicked() {
                            self.speed = spd;
                            actions.push(VideoConfigAction::SetSpeed(spd));
                        }
                    }
                });

                ui.horizontal_wrapped(|ui| {
                    let mut spd = self.speed;
                    let slider = egui::Slider::new(&mut spd, 0.25..=4.0)
                        .step_by(0.05)
                        .custom_formatter(|v, _| format!("{:.2}x", v))
                        .text("Custom");
                    if ui.add(slider).changed() {
                        self.speed = spd;
                        actions.push(VideoConfigAction::SetSpeed(spd));
                    }

                    if ui.button("Reset (1.0x)").clicked() {
                        self.speed = 1.0;
                        actions.push(VideoConfigAction::SetSpeed(1.0));
                    }
                });

                ui.add_space(8.0);
                ui.separator();

                // 2b. Hardware Decoding (VA-API)
                ui.heading("Hardware Decoding (VA-API)");
                let hwdec_modes = [
                    ("off", "Off (Software)"),
                    ("auto", "Auto (VA-API + fallback)"),
                    ("vaapi", "VA-API"),
                ];
                let mut hwdec_changed = false;
                ui.horizontal_wrapped(|ui| {
                    for (val, label) in hwdec_modes {
                        if ui
                            .radio_value(&mut self.hwdec_mode, val.to_string(), label)
                            .changed()
                        {
                            hwdec_changed = true;
                        }
                    }
                });
                if hwdec_changed {
                    actions.push(VideoConfigAction::SetHwdecMode(self.hwdec_mode.clone()));
                }
                ui.horizontal_wrapped(|ui| {
                    let is_vaapi = self
                        .active_hwdec_backend
                        .to_ascii_lowercase()
                        .contains("va-api")
                        || self
                            .active_hwdec_backend
                            .to_ascii_lowercase()
                            .contains("vaapi");
                    let badge_color = if is_vaapi {
                        Color32::from_rgb(74, 222, 128)
                    } else {
                        Color32::from_rgb(148, 163, 184)
                    };
                    ui.label(
                        RichText::new(format!(
                            "Active Backend: {}",
                            self.active_hwdec_backend
                        ))
                        .small()
                        .strong()
                        .color(badge_color),
                    );
                    ui.label(
                        RichText::new("(mode changes apply on next file open)")
                            .small()
                            .italics()
                            .color(Color32::from_rgb(148, 163, 184)),
                    );
                });

                ui.add_space(8.0);
                ui.separator();

                // 3. Video Stream Metadata Display
                ui.heading("Video Stream Details");
                egui::Grid::new("video_stream_metadata_grid")
                    .num_columns(2)
                    .spacing([16.0, 6.0])
                    .striped(true)
                    .show(ui, |ui| {
                        ui.label(RichText::new("Resolution:").strong());
                        ui.label(self.metadata.resolution_str());
                        ui.end_row();

                        ui.label(RichText::new("Aspect Ratio:").strong());
                        ui.label(self.metadata.aspect_ratio_str());
                        ui.end_row();

                        ui.label(RichText::new("Frame Rate:").strong());
                        ui.label(self.metadata.frame_rate_str());
                        ui.end_row();

                        ui.label(RichText::new("Codec / Format:").strong());
                        ui.label(self.metadata.codec_str());
                        ui.end_row();

                        if let Some(ts) = self.metadata.timescale {
                            ui.label(RichText::new("Timescale:").strong());
                            ui.label(format!("{} ticks/sec", ts));
                            ui.end_row();
                        }
                    });

                ui.add_space(10.0);
                ui.separator();

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        close_clicked = true;
                    }
                });
            });

        self.is_open = is_open && !close_clicked;
        actions
    }
}

/// Metadata representation of a detected or loaded subtitle track.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitleTrackItem {
    /// Track index / identifier.
    pub id: usize,
    /// Descriptive title or filename.
    pub title: String,
    /// Subtitle language code (e.g. "eng", "spa", "fra", "jpn").
    pub language: Option<String>,
    /// Format identifier (e.g. "SRT", "VTT", "ASS", "SSA").
    pub format: String,
    /// Whether this track was loaded from an external file.
    pub is_external: bool,
    /// Filesystem path if loaded from external file.
    pub file_path: Option<PathBuf>,
}

impl SubtitleTrackItem {
    /// Constructs a new `SubtitleTrackItem`.
    pub fn new(id: usize, title: impl Into<String>, format: impl Into<String>) -> Self {
        Self {
            id,
            title: title.into(),
            language: None,
            format: format.into(),
            is_external: false,
            file_path: None,
        }
    }

    /// Formats a descriptive label for UI display.
    pub fn display_label(&self) -> String {
        let mut parts = Vec::new();
        if self.is_external {
            parts.push("[External]".to_string());
        } else {
            parts.push("[Embedded]".to_string());
        }
        if !self.title.is_empty() {
            parts.push(self.title.clone());
        } else {
            parts.push(format!("Track {}", self.id + 1));
        }
        if let Some(ref lang) = self.language {
            parts.push(format!("[{}]", lang.to_uppercase()));
        }
        if !self.format.is_empty() {
            parts.push(format!("({})", self.format.to_uppercase()));
        }
        parts.join(" ")
    }
}

/// Action emitted by subtitle configuration dialog upon user interaction.
#[derive(Debug, Clone, PartialEq)]
pub enum SubtitleConfigAction {
    /// Select active subtitle track (`None` = disabled/off, `Some(id)` = active track).
    SelectTrack(Option<usize>),
    /// Request loading an external subtitle file from filesystem path.
    LoadExternal(PathBuf),
    /// Set subtitle presentation delay offset in milliseconds [-5000, 5000].
    SetDelayMs(i64),
    /// Update subtitle styling and appearance configuration.
    UpdateConfig(crate::gui::subtitle_overlay::SubtitleOverlayConfig),
}

/// Modal dialog for subtitle track selection, external file loading, and sync timing.
pub struct SubtitleConfigDialog {
    /// Whether the dialog window is open.
    pub is_open: bool,
    /// List of detected subtitle tracks (embedded container tracks and loaded external files).
    pub tracks: Vec<SubtitleTrackItem>,
    /// Currently selected track ID (`None` = Off/Disabled).
    pub selected_track_id: Option<usize>,
    /// Subtitle synchronization delay / offset in milliseconds [-5000, 5000].
    pub delay_ms: i64,
    /// Receiver for asynchronous file dialog picker thread.
    file_dialog_rx: Option<Receiver<PathBuf>>,
    /// Whether file picker dialog is currently open in background.
    is_file_dialog_active: bool,
    /// Last directory used in the external subtitle file picker.
    last_dir: Option<PathBuf>,
    /// Transient status message (e.g. "Loaded external subtitle: movie.en.srt").
    pub status_message: Option<String>,
    /// True while an external subtitle file is currently being parsed in the background.
    pub is_loading_external: bool,
    /// True when `status_message` represents an error rather than a success/info state.
    pub status_is_error: bool,
    /// Subtitle appearance and overlay styling configuration.
    pub overlay_config: crate::gui::subtitle_overlay::SubtitleOverlayConfig,
    /// Font scaling percentage [50.0, 200.0] relative to default baseline (100% = 0.035).
    pub font_scale_percent: f32,
    /// Background pill fill opacity percentage [0.0, 100.0].
    pub background_opacity_percent: f32,
    /// Recorded PTS (ms) from step 1 of the interactive 2-tap "Tap to Sync" wizard.
    pub tap_sync_heard_pts_ms: Option<i64>,
    /// Latest playback PTS (ms) fed by the application coordinator for 2-tap sync.
    pub current_pts_ms: i64,
}

impl Default for SubtitleConfigDialog {
    fn default() -> Self {
        let overlay_config = crate::gui::subtitle_overlay::SubtitleOverlayConfig::default();
        let background_opacity_percent =
            (overlay_config.pill_background_color.a() as f32 / 255.0) * 100.0;
        Self {
            is_open: false,
            tracks: Vec::new(),
            selected_track_id: None,
            delay_ms: 0,
            file_dialog_rx: None,
            is_file_dialog_active: false,
            last_dir: None,
            status_message: None,
            is_loading_external: false,
            status_is_error: false,
            overlay_config,
            font_scale_percent: 100.0,
            background_opacity_percent,
            tap_sync_heard_pts_ms: None,
            current_pts_ms: 0,
        }
    }
}

impl std::fmt::Debug for SubtitleConfigDialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubtitleConfigDialog")
            .field("is_open", &self.is_open)
            .field("tracks", &self.tracks)
            .field("selected_track_id", &self.selected_track_id)
            .field("delay_ms", &self.delay_ms)
            .field("is_file_dialog_active", &self.is_file_dialog_active)
            .field("status_message", &self.status_message)
            .field("overlay_config", &self.overlay_config)
            .field("font_scale_percent", &self.font_scale_percent)
            .field("background_opacity_percent", &self.background_opacity_percent)
            .finish()
    }
}

impl SubtitleConfigDialog {
    /// Sets the subtitle overlay configuration and synchronizes internal slider percentages.
    pub fn set_overlay_config(
        &mut self,
        config: crate::gui::subtitle_overlay::SubtitleOverlayConfig,
    ) {
        self.font_scale_percent =
            (config.font_scale_ratio / 0.035 * 100.0).clamp(50.0, 200.0);
        self.background_opacity_percent =
            (config.pill_background_color.a() as f32 / 255.0 * 100.0).clamp(0.0, 100.0);
        self.overlay_config = config;
    }

    /// Returns a reference to the active subtitle overlay configuration.
    pub fn overlay_config(&self) -> &crate::gui::subtitle_overlay::SubtitleOverlayConfig {
        &self.overlay_config
    }

    /// Returns a mutable reference to the active subtitle overlay configuration.
    pub fn overlay_config_mut(
        &mut self,
    ) -> &mut crate::gui::subtitle_overlay::SubtitleOverlayConfig {
        &mut self.overlay_config
    }
    /// Constructs a new `SubtitleConfigDialog`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the subtitle configuration dialog.
    pub fn open(&mut self) {
        self.is_open = true;
    }

    /// Closes the subtitle configuration dialog.
    pub fn close(&mut self) {
        self.is_open = false;
    }

    /// Sets discovered subtitle tracks.
    pub fn set_tracks(&mut self, tracks: Vec<SubtitleTrackItem>) {
        self.tracks = tracks;
    }

    /// Adds a subtitle track to the inventory.
    pub fn add_track(&mut self, track: SubtitleTrackItem) {
        self.tracks.push(track);
    }

    /// Selects a subtitle track by index (`None` = disable subtitles).
    pub fn select_track(&mut self, track_id: Option<usize>) {
        self.selected_track_id = track_id;
    }

    /// Sets subtitle sync delay in milliseconds [-5000, 5000].
    pub fn set_delay_ms(&mut self, delay: i64) {
        self.delay_ms = delay.clamp(-5000, 5000);
    }

    /// Resets subtitle delay to 0 ms (synchronized).
    pub fn reset_delay(&mut self) {
        self.delay_ms = 0;
    }

    /// Advances the 2-tap "Tap to Sync" subtitle delay wizard.
    ///
    /// - 1st tap: stores `current_pts_ms` as the moment dialogue was heard and returns `None`.
    /// - 2nd tap: computes `delay_ms = (seen - heard).clamp(-5000, 5000)`, applies it, and returns `Some(delay_ms)`.
    pub fn tap_sync_mark(&mut self, current_pts_ms: i64) -> Option<i64> {
        if let Some(heard_ms) = self.tap_sync_heard_pts_ms.take() {
            let computed = (current_pts_ms - heard_ms).clamp(-5000, 5000);
            self.set_delay_ms(computed);
            Some(self.delay_ms)
        } else {
            self.tap_sync_heard_pts_ms = Some(current_pts_ms);
            None
        }
    }

    /// Cancels an in-progress 2-tap "Tap to Sync" measurement.
    pub fn cancel_tap_sync(&mut self) {
        self.tap_sync_heard_pts_ms = None;
    }

    /// Returns the last directory remembered by the subtitle file picker.
    pub fn last_dir(&self) -> Option<&std::path::Path> {
        self.last_dir.as_deref()
    }

    /// Explicitly sets the initial directory used by the subtitle file picker.
    pub fn set_last_dir(&mut self, dir: impl Into<PathBuf>) {
        self.last_dir = Some(dir.into());
    }

    /// Spawns native asynchronous non-blocking file picker for subtitle files.
    pub fn open_file_picker(&mut self) {
        if self.is_file_dialog_active {
            return;
        }

        let (tx, rx) = channel();
        self.file_dialog_rx = Some(rx);
        self.is_file_dialog_active = true;
        let initial_dir = self.last_dir.clone();

        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new()
                .set_title("Open Subtitle File — Syncverse")
                .add_filter(
                    "All Supported Subtitles (*.srt, *.vtt, *.ass, *.ssa, *.sub)",
                    &["srt", "vtt", "ass", "ssa", "sub"],
                )
                .add_filter("SubRip Subtitles (*.srt)", &["srt"])
                .add_filter("WebVTT Subtitles (*.vtt)", &["vtt"])
                .add_filter("Advanced SubStation Alpha (*.ass, *.ssa)", &["ass", "ssa"])
                .add_filter("MicroDVD / SubViewer (*.sub)", &["sub"])
                .add_filter("All Files (*)", &["*"]);

            if let Some(dir) = initial_dir {
                dialog = dialog.set_directory(dir);
            }

            if let Some(path) = dialog.pick_file() {
                let _ = tx.send(path);
            }
        });
    }

    /// Polls background file picker for completed selection.
    pub fn poll_file_dialog(&mut self) -> Option<PathBuf> {
        let rx = self.file_dialog_rx.as_ref()?;
        match rx.try_recv() {
            Ok(path) => {
                self.file_dialog_rx = None;
                self.is_file_dialog_active = false;
                if let Some(parent) = path.parent() {
                    if !parent.as_os_str().is_empty() {
                        self.last_dir = Some(parent.to_path_buf());
                    }
                }
                Some(path)
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.file_dialog_rx = None;
                self.is_file_dialog_active = false;
                None
            }
        }
    }

    /// Renders the Subtitle Configuration modal dialog if open.
    pub fn show(&mut self, ctx: &Context) -> Vec<SubtitleConfigAction> {
        let mut actions = Vec::new();

        // Check if an external subtitle file was selected via background thread.
        // Do NOT pre-insert into `self.tracks` here: `app.rs` inserts the parsed track once
        // background loading finishes, preventing duplicate entries and track-ID desync.
        if let Some(path) = self.poll_file_dialog() {
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("external.srt")
                .to_string();
            self.is_loading_external = true;
            self.status_is_error = false;
            self.status_message = Some(format!("Loading external subtitle: {}", filename));

            actions.push(SubtitleConfigAction::LoadExternal(path));
        }

        if !self.is_open {
            return actions;
        }

        let mut is_open = self.is_open;
        let mut close_clicked = false;
        let screen = ctx.content_rect();
        let max_size = modal_max_size(ctx);
        egui::Window::new("💬 Subtitle Settings")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .vscroll(true)
            .default_width(480.0f32.min(max_size.x))
            .max_size(max_size)
            .constrain_to(screen)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Select embedded or external subtitles and calibrate display timing.")
                        .italics()
                        .color(Color32::from_rgb(156, 163, 175)),
                );
                ui.separator();

                // 1. Subtitle Track Selection
                ui.heading("Active Subtitle Track");

                // Off / Disable Option
                let is_off = self.selected_track_id.is_none();
                if ui.radio(is_off, "🚫 Off (Disable Subtitles)").clicked() {
                    self.selected_track_id = None;
                    actions.push(SubtitleConfigAction::SelectTrack(None));
                }

                ui.separator();

                if self.tracks.is_empty() {
                    ui.label(
                        RichText::new("No subtitle tracks detected. Load an external .srt, .vtt, .ass, .ssa, or .sub file below.")
                            .italics()
                            .color(Color32::from_rgb(156, 163, 175)),
                    );
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("subtitle_tracks_scroll")
                        .max_height(140.0)
                        .show(ui, |ui| {
                            for track in &self.tracks {
                                let is_selected = self.selected_track_id == Some(track.id);
                                let label = track.display_label();
                                ui.horizontal(|ui| {
                                    let radio_resp = ui.radio(is_selected, "");
                                    let label_resp = ui
                                        .add(
                                            egui::Label::new(&label)
                                                .truncate()
                                                .sense(egui::Sense::click()),
                                        )
                                        .on_hover_text(&label);
                                    if radio_resp.clicked() || label_resp.clicked() {
                                        self.selected_track_id = Some(track.id);
                                        actions.push(SubtitleConfigAction::SelectTrack(Some(track.id)));
                                    }
                                });
                            }
                        });
                }

                ui.add_space(8.0);
                ui.separator();

                // 2. Load External Subtitle File
                ui.heading("External Subtitles");
                ui.horizontal_wrapped(|ui| {
                    let picker_btn_text = if self.is_file_dialog_active {
                        "⏳ Opening File Picker..."
                    } else {
                        "📂 Load External Subtitle..."
                    };

                    if ui.add_enabled(!self.is_file_dialog_active, egui::Button::new(picker_btn_text)).clicked() {
                        self.open_file_picker();
                    }

                    ui.label(
                        RichText::new("(.srt, .vtt, .ass, .ssa, .sub)")
                            .small()
                            .color(Color32::from_rgb(148, 163, 184)),
                    );
                });

                if self.is_loading_external {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spinner();
                        let msg = self
                            .status_message
                            .as_deref()
                            .unwrap_or("Loading external subtitle...");
                        ui.label(RichText::new(msg).color(Color32::from_rgb(250, 204, 21)));
                    });
                } else if let Some(ref msg) = self.status_message {
                    ui.add_space(4.0);
                    let color = if self.status_is_error {
                        Color32::from_rgb(248, 113, 113)
                    } else {
                        Color32::from_rgb(74, 222, 128)
                    };
                    ui.label(RichText::new(msg).color(color));
                }

                ui.add_space(8.0);
                ui.separator();

                // 3. Subtitle Delay / Sync Offset
                ui.heading("Subtitle Sync / Delay Offset");
                ui.label(
                    RichText::new("Shift subtitle display earlier or later to match spoken dialogue.")
                        .small()
                        .color(Color32::from_rgb(148, 163, 184)),
                );

                let delay_status = if self.delay_ms == 0 {
                    "0 ms (Synchronized)".to_string()
                } else if self.delay_ms > 0 {
                    format!("+{} ms (Subtitles Delayed / Later)", self.delay_ms)
                } else {
                    format!("{} ms (Subtitles Early / Earlier)", self.delay_ms)
                };

                ui.label(
                    RichText::new(delay_status)
                        .monospace()
                        .strong()
                        .color(if self.delay_ms == 0 {
                            Color32::from_rgb(74, 222, 128)
                        } else {
                            Color32::from_rgb(250, 204, 21)
                        }),
                );

                let prev_delay = self.delay_ms;
                let slider = egui::Slider::new(&mut self.delay_ms, -5000..=5000)
                    .suffix(" ms");
                if ui.add(slider).changed() {
                    actions.push(SubtitleConfigAction::SetDelayMs(self.delay_ms));
                }

                ui.horizontal_wrapped(|ui| {
                    if ui.button("-250 ms").clicked() {
                        self.set_delay_ms(self.delay_ms - 250);
                    }
                    if ui.button("-50 ms").clicked() {
                        self.set_delay_ms(self.delay_ms - 50);
                    }
                    if ui.button("⟲ Reset (0 ms)").on_hover_text("Reset subtitle sync offset to 0 ms").clicked() {
                        self.reset_delay();
                    }
                    if ui.button("+50 ms").clicked() {
                        self.set_delay_ms(self.delay_ms + 50);
                    }
                    if ui.button("+250 ms").clicked() {
                        self.set_delay_ms(self.delay_ms + 250);
                    }
                });
                if self.delay_ms != prev_delay && !actions.iter().any(|a| matches!(a, SubtitleConfigAction::SetDelayMs(_))) {
                    actions.push(SubtitleConfigAction::SetDelayMs(self.delay_ms));
                }

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    let btn_label = if let Some(heard_ms) = self.tap_sync_heard_pts_ms {
                        format!("2. Mark seen subtitle (heard @ {} ms)", heard_ms)
                    } else {
                        "1. Mark heard dialogue".to_string()
                    };
                    if ui
                        .button(btn_label)
                        .on_hover_text("Tap once when you hear a line, then again when its subtitle appears to compute the exact sync offset.")
                        .clicked()
                    {
                        if let Some(computed_ms) = self.tap_sync_mark(self.current_pts_ms) {
                            actions.push(SubtitleConfigAction::SetDelayMs(computed_ms));
                        }
                    }
                    if self.tap_sync_heard_pts_ms.is_some() && ui.button("Cancel").clicked() {
                        self.cancel_tap_sync();
                    }
                });

                ui.add_space(8.0);
                ui.separator();

                // 4. Subtitle Typography & Appearance Styling Controls
                ui.heading("Subtitle Appearance & Styling");
                ui.label(
                    RichText::new("Customize subtitle font scaling, color, translucent pill opacity, and drop shadow.")
                        .small()
                        .color(Color32::from_rgb(148, 163, 184)),
                );

                let mut config_changed = false;

                // One-click subtitle appearance presets
                ui.horizontal_wrapped(|ui| {
                    ui.label("Presets:");
                    for preset in crate::gui::subtitle_overlay::SubtitlePreset::ALL {
                        if ui.button(preset.name()).clicked() {
                            self.set_overlay_config(
                                crate::gui::subtitle_overlay::SubtitleOverlayConfig::from_preset(preset),
                            );
                            config_changed = true;
                        }
                    }
                });

                // Font scale slider (50% to 200%)
                ui.horizontal_wrapped(|ui| {
                    ui.label("Font Scale:");
                    let prev_scale = self.font_scale_percent;
                    let scale_slider = egui::Slider::new(&mut self.font_scale_percent, 50.0..=200.0)
                        .suffix("%")
                        .custom_formatter(|n, _| format!("{:.0}%", n));
                    if ui.add(scale_slider).changed() || (self.font_scale_percent - prev_scale).abs() > 0.01 {
                        let factor = self.font_scale_percent / 100.0;
                        self.overlay_config.font_scale_ratio = 0.035 * factor;
                        self.overlay_config.min_font_size = 14.0 * factor;
                        self.overlay_config.max_font_size = 36.0 * factor;
                        config_changed = true;
                    }
                });

                // Text color edit button & Outline shadow toggle
                ui.horizontal_wrapped(|ui| {
                    ui.label("Text Color:");
                    if ui.color_edit_button_srgba(&mut self.overlay_config.text_color).changed() {
                        config_changed = true;
                    }

                    ui.add_space(16.0);

                    if ui.checkbox(&mut self.overlay_config.enable_shadow, "Outline / Drop Shadow").changed() {
                        config_changed = true;
                    }
                });

                // Background fill opacity slider (0% to 100%)
                ui.horizontal_wrapped(|ui| {
                    ui.label("Background Fill Opacity:");
                    let opacity_slider = egui::Slider::new(&mut self.background_opacity_percent, 0.0..=100.0)
                        .suffix("%")
                        .custom_formatter(|n, _| format!("{:.0}%", n));
                    if ui.add(opacity_slider).changed() {
                        let alpha_u8 = ((self.background_opacity_percent / 100.0) * 255.0).round().clamp(0.0, 255.0) as u8;
                        let [r, g, b, _] = self.overlay_config.pill_background_color.to_array();
                        self.overlay_config.pill_background_color = Color32::from_rgba_unmultiplied(r, g, b, alpha_u8);
                        config_changed = true;
                    }
                });

                if config_changed {
                    actions.push(SubtitleConfigAction::UpdateConfig(self.overlay_config.clone()));
                }

                ui.add_space(10.0);
                ui.separator();

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        close_clicked = true;
                    }
                });
            });

        self.is_open = is_open && !close_clicked;
        actions
    }
}

/// Actions emitted by [`PreferencesDialog`] when user preferences are modified.
#[derive(Debug, Clone, PartialEq)]
pub enum PreferencesAction {
    /// Resume policy changed (`"ask"`, `"always"`, `"never"`).
    SetResumePolicy(String),
    /// Per-file audio/subtitle/delay/aspect memory toggled.
    SetRememberPerFile(bool),
    /// Global settings persistence toggled.
    SetRememberSettings(bool),
    /// UI zoom scale factor changed (`0.75..=2.0`).
    SetUiZoom(f32),
    /// Mute-on-minimize preference toggled.
    SetMuteOnMinimize(bool),
    /// Application color theme mode changed.
    SetThemeMode(crate::gui::theme::ThemeMode),
    /// Application accent color changed.
    SetAccentColor(crate::gui::theme::AccentColor),
}

/// Preferences dialog for persistence, resume-playback policy, and general settings.
#[derive(Debug, Clone)]
pub struct PreferencesDialog {
    /// Whether the preferences dialog window is currently open.
    pub is_open: bool,
    /// Selected resume policy (`"ask"`, `"always"`, or `"never"`).
    pub resume_policy: String,
    /// Whether per-file audio/subtitle track, delay, and aspect are remembered.
    pub remember_per_file: bool,
    /// Whether global settings (volume, sidebar, username, port) are remembered.
    pub remember_settings: bool,
    /// Global UI zoom scale factor clamped to `[0.75, 2.0]` (default `1.0`).
    pub ui_zoom: f32,
    /// Whether audio should automatically mute when the window is minimized and restore on unminimize.
    pub mute_on_minimize: bool,
    /// Selected theme mode (`Dark`, `OledBlack`, `Light`).
    pub theme_mode: crate::gui::theme::ThemeMode,
    /// Selected UI accent color.
    pub accent_color: crate::gui::theme::AccentColor,
}

impl Default for PreferencesDialog {
    fn default() -> Self {
        Self {
            is_open: false,
            resume_policy: "ask".to_string(),
            remember_per_file: true,
            remember_settings: true,
            ui_zoom: 1.0,
            mute_on_minimize: false,
            theme_mode: crate::gui::theme::ThemeMode::Dark,
            accent_color: crate::gui::theme::AccentColor::Sky,
        }
    }
}

impl PreferencesDialog {
    /// Minimum allowed UI zoom scale factor (75%).
    pub const MIN_UI_ZOOM: f32 = 0.75;
    /// Maximum allowed UI zoom scale factor (200%).
    pub const MAX_UI_ZOOM: f32 = 2.0;

    /// Clamps and updates the UI zoom scale factor into `[0.75, 2.0]`.
    pub fn set_ui_zoom(&mut self, zoom: f32) -> f32 {
        let clamped = if zoom.is_finite() {
            zoom.clamp(Self::MIN_UI_ZOOM, Self::MAX_UI_ZOOM)
        } else {
            1.0
        };
        self.ui_zoom = (clamped * 100.0).round() / 100.0;
        self.ui_zoom
    }

    /// Opens the preferences dialog.
    pub fn open(&mut self) {
        self.is_open = true;
    }

    /// Toggles the preferences dialog visibility.
    pub fn toggle(&mut self) {
        self.is_open = !self.is_open;
    }

    /// Renders the preferences dialog and returns any emitted [`PreferencesAction`] items.
    pub fn show(&mut self, ctx: &egui::Context) -> Vec<PreferencesAction> {
        let mut actions = Vec::new();
        if !self.is_open {
            return actions;
        }

        let mut is_open = self.is_open;
        let mut close_clicked = false;
        let screen = ctx.content_rect();
        let max_size = modal_max_size(ctx);

        egui::Window::new("⚙ Preferences")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .vscroll(true)
            .default_width(380.0f32.min(max_size.x))
            .max_size(max_size)
            .constrain_to(screen)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                ui.heading("Playback & Persistence");
                ui.add_space(6.0);

                ui.label("Resume playback position:");
                let policies = [
                    ("ask", "Ask (show banner)"),
                    ("always", "Always resume"),
                    ("never", "Never resume"),
                ];
                let mut policy_changed = false;
                ui.horizontal_wrapped(|ui| {
                    for (val, label) in policies {
                        if ui
                            .radio_value(&mut self.resume_policy, val.to_string(), label)
                            .changed()
                        {
                            policy_changed = true;
                        }
                    }
                });
                if policy_changed {
                    actions.push(PreferencesAction::SetResumePolicy(
                        self.resume_policy.clone(),
                    ));
                }

                ui.add_space(8.0);
                if ui
                    .checkbox(
                        &mut self.remember_per_file,
                        "Remember audio/subtitle track, delay & aspect per file",
                    )
                    .changed()
                {
                    actions.push(PreferencesAction::SetRememberPerFile(
                        self.remember_per_file,
                    ));
                }

                if ui
                    .checkbox(
                        &mut self.remember_settings,
                        "Remember global settings (volume, sidebar, username, port)",
                    )
                    .changed()
                {
                    actions.push(PreferencesAction::SetRememberSettings(
                        self.remember_settings,
                    ));
                }

                if ui
                    .checkbox(
                        &mut self.mute_on_minimize,
                        "Mute audio when minimized (restore on unminimize)",
                    )
                    .changed()
                {
                    actions.push(PreferencesAction::SetMuteOnMinimize(self.mute_on_minimize));
                }

                ui.add_space(10.0);
                ui.separator();
                ui.heading("Appearance & Accessibility");
                ui.add_space(6.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label("UI Scale / Zoom:");
                    let zoom_slider = egui::Slider::new(
                        &mut self.ui_zoom,
                        Self::MIN_UI_ZOOM..=Self::MAX_UI_ZOOM,
                    )
                    .step_by(0.05)
                    .custom_formatter(|v, _| format!("{:.0}%", v * 100.0));
                    if ui.add(zoom_slider).changed() {
                        let clamped = self.set_ui_zoom(self.ui_zoom);
                        actions.push(PreferencesAction::SetUiZoom(clamped));
                    }
                    if ui.button("Reset (100%)").clicked() {
                        let clamped = self.set_ui_zoom(1.0);
                        actions.push(PreferencesAction::SetUiZoom(clamped));
                    }
                });

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Theme:");
                    for mode in crate::gui::theme::ThemeMode::ALL {
                        if ui
                            .radio_value(&mut self.theme_mode, mode, mode.name())
                            .changed()
                        {
                            actions.push(PreferencesAction::SetThemeMode(mode));
                        }
                    }
                });

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Accent:");
                    for accent in crate::gui::theme::AccentColor::ALL {
                        if ui
                            .selectable_label(self.accent_color == accent, accent.name())
                            .clicked()
                            && self.accent_color != accent
                        {
                            self.accent_color = accent;
                            actions.push(PreferencesAction::SetAccentColor(accent));
                        }
                    }
                });

                ui.add_space(10.0);
                ui.separator();

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        close_clicked = true;
                    }
                });
            });

        self.is_open = is_open && !close_clicked;
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_audio_track_item_display_label() {
        let mut item = AudioTrackItem::new(1, "Main English", "aac");
        item.language = Some("eng".to_string());
        item.channels = Some(2);
        item.sample_rate = Some(48000.0);
        assert_eq!(
            item.display_label(),
            "Main English • [ENG] • AAC • Stereo • 48.0 kHz"
        );

        let mut item51 = AudioTrackItem::new(2, "", "ac3");
        item51.channels = Some(6);
        assert_eq!(item51.display_label(), "Track 2 • AC3 • 5.1 Surround");
    }

    #[test]
    fn test_audio_config_dialog_state_transitions() {
        let mut dlg = AudioConfigDialog::new();
        assert!(!dlg.is_open);
        assert_eq!(dlg.volume, 1.0);
        assert_eq!(dlg.effective_volume(), 1.0);
        assert!(!dlg.is_muted);
        assert_eq!(dlg.delay_ms, 0);

        dlg.open();
        assert!(dlg.is_open);

        dlg.set_volume(0.65);
        assert_eq!(dlg.volume, 0.65);
        assert_eq!(dlg.effective_volume(), 0.65);

        dlg.set_muted(true);
        assert!(dlg.is_muted);
        assert_eq!(dlg.effective_volume(), 0.0);

        dlg.set_volume(0.8);
        assert!(!dlg.is_muted);
        assert_eq!(dlg.effective_volume(), 0.8);

        dlg.set_delay_ms(150);
        assert_eq!(dlg.delay_ms, 150);
        dlg.set_delay_ms(-6000);
        assert_eq!(dlg.delay_ms, -5000);
        dlg.reset_delay();
        assert_eq!(dlg.delay_ms, 0);

        let tracks = vec![
            AudioTrackItem::new(1, "Track 1", "aac"),
            AudioTrackItem::new(2, "Track 2", "opus"),
        ];
        dlg.set_tracks(tracks);
        assert_eq!(dlg.selected_track_id, Some(1));
        dlg.select_track(2);
        assert_eq!(dlg.selected_track_id, Some(2));

        dlg.close();
        assert!(!dlg.is_open);
    }

    #[test]
    fn test_video_metadata_formatting() {
        let meta = VideoStreamMetadata {
            width: Some(1920),
            height: Some(1080),
            codec: Some("h264".to_string()),
            frame_rate: Some(59.94),
            bit_depth: Some(8),
            pixel_format: Some("yuv420p".to_string()),
            timescale: Some(1000),
            sample_aspect_ratio: None,
            rotation_degrees: None,
        };

        assert_eq!(meta.resolution_str(), "1920 × 1080 (1080p FHD)");
        assert_eq!(meta.aspect_ratio_str(), "16:9 (1.78:1)");
        assert_eq!(meta.frame_rate_str(), "59.94 fps");
        assert_eq!(meta.codec_str(), "H264 • yuv420p • 8-bit");

        let empty = VideoStreamMetadata::default();
        assert_eq!(empty.resolution_str(), "Unknown");
        assert_eq!(empty.aspect_ratio_str(), "Unknown");
        assert_eq!(empty.frame_rate_str(), "Variable / Unknown");
        assert_eq!(empty.codec_str(), "Unknown");
    }

    #[test]
    fn test_video_config_dialog_state() {
        let mut dlg = VideoConfigDialog::new();
        assert!(!dlg.is_open);
        assert_eq!(dlg.aspect_ratio, AspectRatioOverride::Original);
        assert_eq!(dlg.speed, 1.0);

        dlg.open();
        assert!(dlg.is_open);

        dlg.set_aspect_ratio(AspectRatioOverride::Ratio16_9);
        assert_eq!(dlg.aspect_ratio, AspectRatioOverride::Ratio16_9);

        dlg.set_speed(1.5);
        assert_eq!(dlg.speed, 1.5);
        dlg.set_speed(5.0);
        assert_eq!(dlg.speed, 4.0);

        dlg.close();
        assert!(!dlg.is_open);
    }

    #[test]
    fn test_subtitle_track_item_display_label() {
        let embedded = SubtitleTrackItem {
            id: 0,
            title: "English".to_string(),
            language: Some("eng".to_string()),
            format: "SRT".to_string(),
            is_external: false,
            file_path: None,
        };
        assert_eq!(embedded.display_label(), "[Embedded] English [ENG] (SRT)");

        let external = SubtitleTrackItem {
            id: 1,
            title: "custom_sub.ass".to_string(),
            language: None,
            format: "ASS".to_string(),
            is_external: true,
            file_path: Some(PathBuf::from("/path/to/custom_sub.ass")),
        };
        assert_eq!(external.display_label(), "[External] custom_sub.ass (ASS)");
    }

    #[test]
    fn test_subtitle_config_dialog_state() {
        let mut dlg = SubtitleConfigDialog::new();
        assert!(!dlg.is_open);
        assert_eq!(dlg.selected_track_id, None);
        assert_eq!(dlg.delay_ms, 0);

        dlg.open();
        assert!(dlg.is_open);

        let t0 = SubtitleTrackItem::new(0, "Sub 1", "srt");
        dlg.add_track(t0);
        assert_eq!(dlg.tracks.len(), 1);

        dlg.select_track(Some(0));
        assert_eq!(dlg.selected_track_id, Some(0));

        // Disable / Off
        dlg.select_track(None);
        assert_eq!(dlg.selected_track_id, None);

        dlg.set_delay_ms(-200);
        assert_eq!(dlg.delay_ms, -200);
        dlg.reset_delay();
        assert_eq!(dlg.delay_ms, 0);

        dlg.close();
        assert!(!dlg.is_open);
    }

    #[test]
    fn test_dialog_egui_rendering_headless() {
        let ctx = Context::default();
        let mut audio_dlg = AudioConfigDialog::new();
        audio_dlg.open();
        let mut video_dlg = VideoConfigDialog::new();
        video_dlg.open();
        let mut sub_dlg = SubtitleConfigDialog::new();
        sub_dlg.open();

        let mut output = ctx.run_ui(egui::RawInput::default(), |ctx| {
            let _ = audio_dlg.show(ctx);
            let _ = video_dlg.show(ctx);
            let _ = sub_dlg.show(ctx);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn test_subtitle_styling_controls() {
        let mut dlg = SubtitleConfigDialog::new();
        assert_eq!(dlg.font_scale_percent, 100.0);
        assert!(dlg.overlay_config.enable_shadow);

        let custom = crate::gui::subtitle_overlay::SubtitleOverlayConfig {
            font_scale_ratio: 0.070, // 200%
            enable_shadow: false,
            ..Default::default()
        };
        dlg.set_overlay_config(custom);

        assert!((dlg.font_scale_percent - 200.0).abs() < 1e-2);
        assert!(!dlg.overlay_config.enable_shadow);
        assert_eq!(dlg.overlay_config().font_scale_ratio, 0.070);
    }

    #[test]
    fn test_audio_config_dialog_200_percent_volume_parity() {
        let mut dlg = AudioConfigDialog::new();
        dlg.volume = 1.5; // Opened while ControlsBar is at 150% Boost
        dlg.open();

        let ctx = Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(640.0, 360.0))),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ctx| {
            let _ = dlg.show(ctx);
        });
        out.textures_delta.clear();

        // Must preserve 150% (1.5) instead of snapping down to 100% (1.0)
        assert!((dlg.volume - 1.5).abs() < 1e-6);
        assert!((dlg.effective_volume() - 1.5).abs() < 1e-6);

        dlg.set_volume(2.0);
        assert!((dlg.volume - 2.0).abs() < 1e-6);
        dlg.set_volume(2.5);
        assert!((dlg.volume - 2.0).abs() < 1e-6);
    }

    #[test]
    fn test_subtitle_config_dialog_external_load_no_duplicate_track() {
        let mut dlg = SubtitleConfigDialog::new();
        dlg.open();

        let (tx, rx) = channel();
        dlg.file_dialog_rx = Some(rx);
        dlg.is_file_dialog_active = true;

        let ext_path = PathBuf::from("/tmp/movie.en.sub");
        tx.send(ext_path.clone()).unwrap();

        let ctx = Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ctx| {
            let actions = dlg.show(ctx);
            assert_eq!(actions, vec![SubtitleConfigAction::LoadExternal(ext_path.clone())]);
        });
        out.textures_delta.clear();

        // Must NOT pre-insert into `dlg.tracks`; `app.rs` inserts once background parse finishes
        assert!(dlg.tracks.is_empty());
        assert_eq!(dlg.selected_track_id, None);
    }

    #[test]
    fn test_all_dialogs_viewport_clamped_on_640x360() {
        let ctx = Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(640.0, 360.0));
        let raw = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };

        let mut host = HostPartyDialog::default();
        host.open();
        let mut connect = ConnectPartyDialog::default();
        connect.open();
        let mut shortcuts = ShortcutsDialog::default();
        shortcuts.open();
        let mut about = AboutDialog::default();
        about.open();
        let mut audio = AudioConfigDialog::new();
        audio.set_tracks(vec![AudioTrackItem::new(
            0,
            "Very Long Audio Track Title That Should Truncate Cleanly Without Blowing Up Modal Width",
            "dts-hd ma",
        )]);
        audio.open();
        let mut video = VideoConfigDialog::new();
        video.open();
        let mut sub = SubtitleConfigDialog::new();
        sub.add_track(SubtitleTrackItem::new(
            0,
            "Very Long External Subtitle Filename That Should Truncate Cleanly In The Radio List.srt",
            "srt",
        ));
        sub.open();
        let mut prefs = PreferencesDialog::default();
        prefs.open();

        let mut sidebar = SidebarState::default();
        let (tx, _rx) = channel();

        for _ in 0..2 {
            let mut out = ctx.run_ui(raw.clone(), |ctx| {
                host.show(ctx, &mut sidebar, &tx);
                connect.show(ctx, &mut sidebar, &tx);
                shortcuts.show(ctx);
                about.show(ctx);
                let _ = audio.show(ctx);
                let _ = video.show(ctx);
                let _ = sub.show(ctx);
                let _ = prefs.show(ctx);
            });
            out.textures_delta.clear();
        }

        for title in [
            "🌐 Host Watch Party Room",
            "🔗 Connect to Watch Party",
            "⌨ Keyboard Shortcuts & Controls Guide",
            "ℹ About Syncverse",
            "🔊 Audio Settings",
            "🎬 Video Settings",
            "💬 Subtitle Settings",
            "⚙ Preferences",
        ] {
            let rect = ctx
                .memory(|m| m.area_rect(egui::Id::unique(Some(title))))
                .unwrap_or_else(|| panic!("Missing area_rect for {}", title));
            assert!(
                screen.contains_rect(rect),
                "Dialog '{}' rect {:?} overflowed 640x360 {:?}",
                title,
                rect,
                screen
            );
        }
    }

    #[test]
    fn test_connect_party_emits_connect_before_punch_peer() {
        let mut connect = ConnectPartyDialog {
            host_addr: "203.0.113.10:18242".to_string(),
            use_hole_punch: true,
            ..Default::default()
        };
        let mut sidebar = SidebarState::default();
        let (tx, rx) = channel();

        assert!(connect.submit_connect(&mut sidebar, &tx));
        let first = rx.try_recv().expect("first command");
        let second = rx.try_recv().expect("second command");
        assert!(
            matches!(first, PlayerCommand::ConnectParty { .. }),
            "ConnectParty MUST be emitted before PunchPeer, got {:?}",
            first
        );
        assert!(
            matches!(second, PlayerCommand::PunchPeer(ref addr) if addr == "203.0.113.10:18242"),
            "PunchPeer MUST follow ConnectParty, got {:?}",
            second
        );
        assert_eq!(
            sidebar.party_connection_state,
            Some(crate::event::PartyConnectionState::Connecting)
        );
    }

    #[test]
    fn test_modal_max_size_never_exceeds_screen_including_zero() {
        for (w, h) in [(0.0, 0.0), (32.0, 32.0), (360.0, 240.0), (1920.0, 1080.0)] {
            let ctx = Context::default();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(w, h));
            let mut max_sz = Vec2::ZERO;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    max_sz = modal_max_size(ui.ctx());
                },
            );
            out.textures_delta.clear();
            assert!(
                max_sz.x <= w + 1e-4 && max_sz.y <= h + 1e-4,
                "modal_max_size {:?} exceeded screen {}x{}",
                max_sz,
                w,
                h
            );
            assert!(max_sz.x.is_finite() && max_sz.y.is_finite());
        }
    }
}
