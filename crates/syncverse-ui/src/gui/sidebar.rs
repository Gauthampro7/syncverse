//! Watch-party sidebar panel featuring room members, RTT, sync health badge,
//! real-time dual-timestamp chat history, and slash-command dispatching.

use std::sync::mpsc::Sender;

use egui::{
    Align2, Color32, Context, CornerRadius, FontId, ScrollArea, Stroke, StrokeKind,
    TextEdit, Ui, Vec2,
};
use syncverse_chat::{
    ActivePoll, ChatRecord, DispatchAction, InvertedIndexFts, SlashCommandDispatcher, SyncDiagnostics,
};

use crate::command::PlayerCommand;
use crate::overlay::{evaluate_sync_health, SyncBadgeColor};
use crate::snapshot::PlayerUiSnapshot;

/// Minimum window width (in logical pixels) required to dock the watch-party sidebar as a side panel.
///
/// Below this width, the expanded sidebar automatically renders as a right-anchored overlay drawer
/// so the video viewport and playback controls bar keep 100% width and never crush.
pub const SIDEBAR_DOCK_MIN_WINDOW_W: f32 = 720.0;

/// Room member in active watch-party session with media & readiness metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct RoomMember {
    /// Member username.
    pub username: String,
    /// Whether this is the local user.
    pub is_local: bool,
    /// Whether this user is the room host.
    pub is_host: bool,
    /// Round-trip time in milliseconds.
    pub rtt_ms: f64,
    /// Loaded media file name (base name without full path). None if no file loaded.
    pub file_name: Option<String>,
    /// Media container duration in milliseconds. None if no file loaded.
    pub duration_ms: Option<u64>,
    /// Media file size in bytes. None if no file loaded.
    pub file_size_bytes: Option<u64>,
    /// Readiness state ("Ready to Watch" vs "Not Ready").
    pub is_ready: bool,
    /// Fast SHA-256 fingerprint hash of media container chunks. None if no hash or file loaded.
    pub media_hash: Option<[u8; 32]>,
}

impl RoomMember {
    /// Constructs a basic room member without media info.
    pub fn new(username: String, is_local: bool, is_host: bool, rtt_ms: f64) -> Self {
        Self {
            username,
            is_local,
            is_host,
            rtt_ms,
            file_name: None,
            duration_ms: None,
            file_size_bytes: None,
            is_ready: false,
            media_hash: None,
        }
    }

    /// Constructs a room member with full media and readiness metadata.
    #[allow(clippy::too_many_arguments)]
    pub fn with_media(
        username: String,
        is_local: bool,
        is_host: bool,
        rtt_ms: f64,
        file_name: Option<String>,
        duration_ms: Option<u64>,
        file_size_bytes: Option<u64>,
        is_ready: bool,
    ) -> Self {
        Self {
            username,
            is_local,
            is_host,
            rtt_ms,
            file_name,
            duration_ms,
            file_size_bytes,
            is_ready,
            media_hash: None,
        }
    }

    /// Constructs a room member with full media, readiness metadata, and cryptographic fingerprint hash.
    #[allow(clippy::too_many_arguments)]
    pub fn with_media_and_hash(
        username: String,
        is_local: bool,
        is_host: bool,
        rtt_ms: f64,
        file_name: Option<String>,
        duration_ms: Option<u64>,
        file_size_bytes: Option<u64>,
        is_ready: bool,
        media_hash: Option<[u8; 32]>,
    ) -> Self {
        Self {
            username,
            is_local,
            is_host,
            rtt_ms,
            file_name,
            duration_ms,
            file_size_bytes,
            is_ready,
            media_hash,
        }
    }
}

/// Formats millisecond duration into standard `HH:MM:SS` timecode.
#[inline]
pub fn format_duration_hms(duration_ms: u64) -> String {
    let total_sec = duration_ms / 1000;
    let h = total_sec / 3600;
    let m = (total_sec % 3600) / 60;
    let s = total_sec % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

/// Evaluation result for comparing peer media against local media.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileMatchStatus {
    /// Files match within ±2000ms duration or identical case-insensitive filename.
    Match,
    /// Files differ significantly in duration and filename.
    Mismatch,
    /// Peer has no media loaded.
    NoFileLoaded,
    /// Exact match with identical cryptographic SHA-256 media fingerprint.
    ExactMatch,
    /// Duration matches within ±2000ms but different encode/remux hash.
    Variation,
    /// Duration differs significantly (>2s cut difference) or different media entirely.
    DesyncAlert,
}

impl FileMatchStatus {
    /// Returns the UI display badge label for this match status.
    pub fn label(&self) -> &'static str {
        match self {
            Self::ExactMatch => "[Exact Match ✔]",
            Self::Variation => "[⚠️ Variation]",
            Self::DesyncAlert => "[❌ Desync Alert]",
            Self::Match => "[Match ✔]",
            Self::Mismatch => "[⚠️ Mismatch]",
            Self::NoFileLoaded => "[⏳ No file loaded]",
        }
    }
}

/// Helper extracting filename basename across both Unix and Windows separators.
#[inline]
pub fn extract_basename(path_str: &str) -> &str {
    let s = path_str.rsplit('/').next().unwrap_or(path_str);
    s.rsplit('\\').next().unwrap_or(s)
}

/// Evaluates file match diagnostics between local and peer media.
///
/// Rules:
/// - If peer has no file name or empty string: `NoFileLoaded`.
/// - If local has no file, returns `Mismatch`.
/// - If duration matches within ±2000ms OR filename matches (case-insensitive basename): `Match`.
/// - Otherwise: `Mismatch`.
pub fn evaluate_file_match(
    local_file: Option<&str>,
    local_duration_ms: Option<u64>,
    peer_file: Option<&str>,
    peer_duration_ms: Option<u64>,
) -> FileMatchStatus {
    let peer_file = match peer_file {
        Some(f) if !f.trim().is_empty() => f.trim(),
        _ => return FileMatchStatus::NoFileLoaded,
    };

    let local_file = match local_file {
        Some(f) if !f.trim().is_empty() => f.trim(),
        _ => return FileMatchStatus::Mismatch,
    };

    let local_base = extract_basename(local_file);
    let peer_base = extract_basename(peer_file);

    let filename_match = local_base.eq_ignore_ascii_case(peer_base);

    let duration_match = match (local_duration_ms, peer_duration_ms) {
        (Some(loc), Some(peer)) => loc.abs_diff(peer) <= 2000,
        _ => false,
    };

    if filename_match || duration_match {
        FileMatchStatus::Match
    } else {
        FileMatchStatus::Mismatch
    }
}

/// Evaluates file match diagnostics utilizing cryptographic fingerprint hashes where available.
pub fn evaluate_file_match_with_hash(
    local_file: Option<&str>,
    local_duration_ms: Option<u64>,
    local_hash: Option<[u8; 32]>,
    peer_file: Option<&str>,
    peer_duration_ms: Option<u64>,
    peer_hash: Option<[u8; 32]>,
) -> FileMatchStatus {
    let peer_file = match peer_file {
        Some(f) if !f.trim().is_empty() => f.trim(),
        _ => return FileMatchStatus::NoFileLoaded,
    };

    let local_file = match local_file {
        Some(f) if !f.trim().is_empty() => f.trim(),
        _ => return FileMatchStatus::Mismatch,
    };

    // If both peers have non-zero SHA-256 fingerprints, perform instant cryptographic match
    if let (Some(lh), Some(ph)) = (local_hash, peer_hash) {
        if lh != [0u8; 32] && ph != [0u8; 32] {
            if lh == ph {
                return FileMatchStatus::ExactMatch;
            } else if let (Some(ld), Some(pd)) = (local_duration_ms, peer_duration_ms) {
                if ld.abs_diff(pd) <= 2000 {
                    return FileMatchStatus::Variation;
                } else {
                    return FileMatchStatus::DesyncAlert;
                }
            }
        }
    }

    // Fallback to name/duration heuristic
    evaluate_file_match(Some(local_file), local_duration_ms, Some(peer_file), peer_duration_ms)
}

/// Persistent state for the watch-party sidebar panel.
#[derive(Debug)]
pub struct SidebarState {
    /// Whether the sidebar panel is currently expanded.
    pub is_expanded: bool,
    /// Panel width in logical pixels.
    pub panel_width: f32,
    /// Chat and slash command text input buffer.
    pub input_text: String,
    /// Auto-scroll to bottom of chat history.
    pub autoscroll: bool,
    /// Active room poll if running.
    pub active_poll: Option<ActivePoll>,
    /// Slash command dispatcher.
    pub dispatcher: SlashCommandDispatcher,
    /// List of room members.
    pub members: Vec<RoomMember>,
    /// Local username.
    pub local_username: String,
    /// Request opening Host Party dialog.
    pub request_open_host_dialog: bool,
    /// Request opening Connect Party dialog.
    pub request_open_connect_dialog: bool,
    /// Request one-click rejoin to the last watch-party room after disconnect/failure.
    pub request_rejoin: bool,
    /// Shareable `syncverse://...` invite link for the active hosted room (if any).
    pub active_invite_link: Option<String>,
    /// Last invite URL string encoded into `cached_invite_qr` (re-encoded only on URL change).
    cached_invite_qr_url: String,
    /// Cached pure-Rust QR code matrix for `active_invite_link` (zero per-frame encoding work).
    cached_invite_qr: Option<crate::qr_code::QrCode>,
    /// Visual confirmation timer for the in-session "Copy Invite" button.
    pub invite_copy_feedback: crate::gui::theme::CopyFeedback,
    /// Local user readiness state ("Ready to Watch" checkbox).
    pub local_ready: bool,
    /// Host force play bypass state.
    pub force_play: bool,
    /// Whether the chat search bar is currently expanded.
    pub show_search: bool,
    /// Real-time search query buffer for chat history.
    pub search_query: String,
    /// In-memory inverted index FTS engine indexing room chat messages.
    pub chat_index: InvertedIndexFts,
    /// Pending local announcement / system messages generated by slash commands (e.g. /help, /who).
    pub pending_local_records: Vec<ChatRecord>,
    /// Flag requesting the parent application to clear local chat history (/clear command).
    pub pending_clear_chat: bool,
    /// Pending seek timestamp (milliseconds) requested via chat `[MM:SS]` link or `/seek` command.
    pub pending_seek_ms: Option<u64>,
    /// When true, suppresses rendering the collapsed floating toggle handle (e.g., behind modals or hidden fullscreen controls).
    pub suppress_floating_handle: bool,
    /// Verified client-side watch-party connection state (WP3).
    pub party_connection_state: Option<crate::event::PartyConnectionState>,
    /// True when the expanded sidebar is currently rendering in right-anchored overlay drawer mode (`window_w < 720px`).
    pub is_overlay_active: bool,
    /// Count of unread incoming chat messages received while the sidebar was collapsed.
    pub unread_count: usize,
    /// Measured available height (logical px) allocated to the chat `ScrollArea` on the last rendered frame.
    pub last_chat_scroll_height: f32,
    /// Active barrier unpause countdown state: `(eta_ms, ready_peers, total_peers)`.
    pub barrier_countdown: Option<(u64, usize, usize)>,
    /// Usernames of peers currently stalling / buffering playback.
    pub buffering_peers: Vec<String>,
    /// Optional amber alert message when local media mismatches peers in the room.
    pub media_mismatch_warning: Option<String>,
    /// Zero-based option index voted by the local user on the current active poll.
    pub voted_poll_option: Option<usize>,
    /// True when Host DJ Mode is active (playback controls locked to the room host).
    pub host_locked: bool,
    /// True when the Host has locked the room against new joiners (`/lock`).
    pub room_locked: bool,
    /// Shared room playlist queue items: `(title, duration_ms, found_locally)`.
    pub shared_queue_items: Vec<(String, u64, bool)>,
    /// Zero-allocation 60-sample watch-party RTT, drift, and PI-PLL telemetry ring buffer.
    pub sync_telemetry_history: crate::sync_graph::SyncTelemetryHistory,
    /// Human-readable transport path label for the telemetry graph (e.g. `"Direct P2P"`, `"Relay (SVREL1)"`).
    pub sync_transport_label: String,
    /// Human-readable PI-PLL operating zone label for the telemetry graph (e.g. `"Deadband"`, `"Micro-Speed"`).
    pub sync_pll_zone_label: String,
}

impl Default for SidebarState {
    fn default() -> Self {
        let default_user = std::env::var("USER").unwrap_or_else(|_| "You".to_string());
        Self {
            is_expanded: false,
            panel_width: 300.0,
            input_text: String::new(),
            autoscroll: true,
            active_poll: None,
            dispatcher: SlashCommandDispatcher::new(),
            // Solo startup MUST NOT mark the local user as hosting a room; Host/Join actions stay visible.
            members: vec![RoomMember::new(default_user.clone(), true, false, 0.0)],
            local_username: default_user,
            request_open_host_dialog: false,
            request_open_connect_dialog: false,
            request_rejoin: false,
            active_invite_link: None,
            cached_invite_qr_url: String::new(),
            cached_invite_qr: None,
            invite_copy_feedback: crate::gui::theme::CopyFeedback::new(),
            local_ready: false,
            force_play: false,
            show_search: false,
            search_query: String::new(),
            chat_index: InvertedIndexFts::new(),
            pending_local_records: Vec::new(),
            pending_clear_chat: false,
            pending_seek_ms: None,
            suppress_floating_handle: false,
            party_connection_state: None,
            is_overlay_active: false,
            unread_count: 0,
            last_chat_scroll_height: 0.0,
            barrier_countdown: None,
            buffering_peers: Vec::new(),
            media_mismatch_warning: None,
            voted_poll_option: None,
            host_locked: false,
            room_locked: false,
            shared_queue_items: Vec::new(),
            sync_telemetry_history: crate::sync_graph::SyncTelemetryHistory::new(),
            sync_transport_label: "Direct P2P".to_string(),
            sync_pll_zone_label: "Deadband".to_string(),
        }
    }
}

impl SidebarState {
    /// Constructs a new sidebar state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Toggles sidebar expanded state, clearing the unread badge when expanding.
    pub fn toggle(&mut self) {
        self.is_expanded = !self.is_expanded;
        if self.is_expanded {
            self.unread_count = 0;
        }
    }

    /// Returns the cached invite QR code for `invite_uri`, re-encoding only when the URL changes.
    fn ensure_invite_qr_cached(&mut self, invite_uri: &str) -> Option<&crate::qr_code::QrCode> {
        if self.cached_invite_qr_url != invite_uri {
            self.cached_invite_qr_url.clear();
            self.cached_invite_qr_url.push_str(invite_uri);
            self.cached_invite_qr = crate::qr_code::QrCode::encode_str(invite_uri).ok();
        }
        self.cached_invite_qr.as_ref()
    }

    /// Returns `true` when the local user is currently hosting, connected to a room, or actively connecting/reconnecting.
    pub fn is_in_room_or_connecting(&self) -> bool {
        let is_host = self.members.iter().any(|m| m.is_local && m.is_host);
        let conn_active = matches!(
            self.party_connection_state,
            Some(
                crate::event::PartyConnectionState::Connecting
                    | crate::event::PartyConnectionState::Connected
                    | crate::event::PartyConnectionState::Reconnecting { .. }
            )
        );
        self.members.len() > 1 || is_host || conn_active
    }

    /// Renders the sidebar panel (docked `>= 720px`, right overlay drawer `< 720px`) or collapsed toggle handle.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        snapshot: &PlayerUiSnapshot,
        chat_records: &[ChatRecord],
        command_tx: &Sender<PlayerCommand>,
    ) {
        if !self.is_expanded {
            self.is_overlay_active = false;
            if !self.suppress_floating_handle {
                let ctx = ui.ctx().clone();
                self.render_collapsed_handle(&ctx);
            }
            return;
        }

        self.unread_count = 0;

        let content_rect = ui.ctx().content_rect();
        let window_w = content_rect.width().max(1.0);

        if window_w >= SIDEBAR_DOCK_MIN_WINDOW_W {
            self.is_overlay_active = false;
            let max_w = (window_w * 0.38).clamp(240.0, 420.0);
            let min_w = 240.0_f32.min(max_w);
            let default_w = self.panel_width.clamp(min_w, max_w);

            egui::Panel::right("watch_party_sidebar")
                .resizable(true)
                .default_size(default_w)
                .size_range(min_w..=max_w)
                .show(ui, |ui| {
                    self.show_content(ui, snapshot, chat_records, command_tx);
                });
        } else {
            // Narrow window (< 720px): render as a right-anchored overlay drawer so CentralPanel
            // and PlaybackControlsBar keep 100% width and never crush.
            self.is_overlay_active = true;
            let avail = ui.available_rect_before_wrap();
            let drawer_w = (window_w - 16.0)
                .clamp(180.0, 300.0)
                .min(avail.width().max(64.0));
            let drawer_h = avail.height().max(64.0);
            let drawer_min = egui::pos2((avail.right() - drawer_w).max(avail.left()), avail.top());
            let drawer_rect = egui::Rect::from_min_size(drawer_min, Vec2::new(drawer_w, drawer_h))
                .intersect(content_rect);

            let ctx = ui.ctx().clone();
            egui::Area::new(egui::Id::unique("watch_party_sidebar_overlay"))
                .order(egui::Order::Foreground)
                .fixed_pos(drawer_rect.min)
                .constrain_to(content_rect)
                .show(&ctx, |ui| {
                    let frame = egui::Frame::side_top_panel(ui.style())
                        .fill(ui.style().visuals.panel_fill)
                        .stroke(Stroke::new(1.0, Color32::from_rgb(51, 65, 85)))
                        .inner_margin(egui::Margin::symmetric(8, 4));
                    frame.show(ui, |ui| {
                        let inner_w = (drawer_rect.width() - 16.0).max(48.0);
                        let inner_h = (drawer_rect.height() - 8.0).max(48.0);
                        ui.set_min_size(Vec2::new(inner_w, inner_h));
                        ui.set_max_size(Vec2::new(inner_w, inner_h));
                        ui.shrink_clip_rect(drawer_rect);
                        self.show_content(ui, snapshot, chat_records, command_tx);
                    });
                });
        }
    }

    /// Renders the inner content of the watch-party sidebar panel.
    pub fn show_content(
        &mut self,
        ui: &mut Ui,
        snapshot: &PlayerUiSnapshot,
        chat_records: &[ChatRecord],
        command_tx: &Sender<PlayerCommand>,
    ) {
        let sidebar_total_h = ui.available_height().max(0.0);
        let compact_height = sidebar_total_h < 420.0;
        let ultra_short = sidebar_total_h < 300.0;

        // --- 0. DOCK CHAT INPUT & QUICK REACTION FOOTER FIRST AT BOTTOM ---
        let ctx = ui.ctx().clone();
        let footer_frame = egui::Frame::new()
            .fill(ui.style().visuals.panel_fill)
            .inner_margin(egui::Margin {
                left: 0,
                right: 0,
                top: if ultra_short { 3 } else { 6 },
                bottom: 2,
            });
        egui::Panel::bottom("watch_party_sidebar_footer")
            .show_separator_line(true)
            .frame(footer_frame)
            .show(ui, |ui| {
                self.render_input_bar(ui, &ctx, snapshot, command_tx, !ultra_short);
            });

        // Prevent upper/chat widgets from ever painting over the docked footer on extreme heights.
        let body_bounds = ui.available_rect_before_wrap();
        ui.shrink_clip_rect(body_bounds);

        ui.add_space(if ultra_short { 2.0 } else { 4.0 });

        // --- 1. HEADER & COLLAPSE BUTTON (collapse button right-aligned first so it NEVER clips) ---
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("▶")
                    .on_hover_text("Collapse sidebar (Tab)")
                    .clicked()
                {
                    self.is_expanded = false;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let heading_size = if ultra_short { 14.0 } else { 18.0 };
                    ui.label(
                        egui::RichText::new(format!("Watch Party ({})", self.members.len()))
                            .size(heading_size)
                            .strong(),
                    );
                });
            });
        });

        // Connection status badge placed on its own wrapped sub-row so long strings never push "▶" off-screen.
        if let Some(ref conn_state) = self.party_connection_state {
            let (label, color) = match conn_state {
                crate::event::PartyConnectionState::Connecting => {
                    ("🟡 Connecting...".to_string(), Color32::from_rgb(250, 204, 21))
                }
                crate::event::PartyConnectionState::Connected => {
                    ("🟢 Connected".to_string(), Color32::from_rgb(74, 222, 128))
                }
                crate::event::PartyConnectionState::Reconnecting { attempt } => (
                    format!("🟠 Reconnecting... (attempt {})", attempt),
                    Color32::from_rgb(251, 146, 60),
                ),
                crate::event::PartyConnectionState::Failed { reason } => (
                    format!("🔴 Failed: {}", reason),
                    Color32::from_rgb(248, 113, 113),
                ),
                crate::event::PartyConnectionState::Closed => {
                    ("⚪ Disconnected".to_string(), Color32::from_rgb(148, 163, 184))
                }
            };
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(label).small().strong().color(color));
                if matches!(
                    conn_state,
                    crate::event::PartyConnectionState::Failed { .. }
                        | crate::event::PartyConnectionState::Closed
                ) && ui
                    .small_button("🔄 Rejoin")
                    .on_hover_text("Reconnect to the last watch-party room")
                    .clicked()
                {
                    self.request_rejoin = true;
                }
            });
        }

        // --- 1b..4. BOUNDED UPPER CHROME SECTION ---
        // Cap upper non-chat chrome height to <= 45% of remaining height AND always reserve
        // enough space for Smart Chat header (+ optional search bar/count) + >= 100px Chat ScrollArea
        // even at 1280x300 / 480x270.
        let after_header_h = ui.available_height().max(0.0);
        let search_extra_h = if self.show_search {
            if self.search_query.trim().is_empty() {
                34.0
            } else {
                56.0
            }
        } else {
            0.0
        };
        let min_chat_section_h = 140.0 + search_extra_h;
        let upper_max_h = (after_header_h * 0.45)
            .min((after_header_h - min_chat_section_h).max(0.0));

        if upper_max_h >= 24.0 {
            ScrollArea::vertical()
                .id_salt("watch_party_upper_chrome_scroll")
                .max_height(upper_max_h)
                .min_scrolled_height(0.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let is_host = self.members.iter().any(|m| m.is_local && m.is_host);
                    let is_in_room = self.members.len() > 1 || is_host;

                    if !is_in_room {
                        ui.add_space(2.0);
                        ui.horizontal_wrapped(|ui| {
                            if ui
                                .button(
                                    egui::RichText::new("🌐 Host Room")
                                        .strong()
                                        .color(Color32::from_rgb(74, 222, 128)),
                                )
                                .on_hover_text(
                                    "Host a synchronized watch party room on this computer",
                                )
                                .clicked()
                            {
                                self.request_open_host_dialog = true;
                            }

                            if ui
                                .button(
                                    egui::RichText::new("🔗 Join Room")
                                        .strong()
                                        .color(Color32::from_rgb(96, 165, 250)),
                                )
                                .on_hover_text(
                                    "Connect to a friend's watch party room via IP address",
                                )
                                .clicked()
                            {
                                self.request_open_connect_dialog = true;
                            }
                        });

                        // Collapse explanatory blurb on short windows (< 420px) to protect chat scroll height
                        if !compact_height {
                            ui.add_space(2.0);
                            ui.group(|ui| {
                                ui.label(
                                    egui::RichText::new("Synchronize playback across WAN links with < 10ms alignment using RFC 5905 NTP & PI PLL speed steering.")
                                        .small()
                                        .color(Color32::from_rgb(148, 163, 184)),
                                );
                            });
                        }
                    } else {
                        ui.add_space(2.0);
                        ui.horizontal_wrapped(|ui| {
                            if is_host {
                                ui.label(
                                    egui::RichText::new("★ HOSTING ROOM")
                                        .strong()
                                        .color(Color32::from_rgb(250, 204, 21)),
                                );
                                if let Some(ref invite_uri) = self.active_invite_link {
                                    if self
                                        .invite_copy_feedback
                                        .copy_button(ui, "sidebar_copy_invite", "🔗 Copy Invite")
                                        .on_hover_text("Copy shareable syncverse:// invite link")
                                        .clicked()
                                    {
                                        ui.ctx().copy_text(invite_uri.clone());
                                        self.invite_copy_feedback.trigger("sidebar_copy_invite");
                                    }
                                }
                            } else {
                                ui.label(
                                    egui::RichText::new("● CONNECTED")
                                        .strong()
                                        .color(Color32::from_rgb(34, 197, 94)),
                                );
                            }

                            if ui
                                .button("Disconnect")
                                .on_hover_text("Leave the watch party room")
                                .clicked()
                            {
                                let _ = command_tx.send(PlayerCommand::DisconnectParty);
                                self.party_connection_state = None;
                                self.active_invite_link = None;
                                self.cached_invite_qr_url.clear();
                                self.cached_invite_qr = None;
                                self.host_locked = false;
                                self.room_locked = false;
                                self.sync_telemetry_history.clear();
                                self.members = vec![RoomMember::new(
                                    self.local_username.clone(),
                                    true,
                                    false,
                                    0.0,
                                )];
                            }
                        });

                        // Compact collapsible scannable QR code for the active host invite link
                        if is_host {
                            if let Some(invite_uri) = self.active_invite_link.clone() {
                                self.ensure_invite_qr_cached(&invite_uri);
                                egui::CollapsingHeader::new(
                                    egui::RichText::new("📱 Invite QR").small().strong(),
                                )
                                .id_salt("sidebar_invite_qr_collapse")
                                .default_open(false)
                                .show(ui, |ui| {
                                    let qr_size =
                                        (ui.available_width() - 8.0).clamp(80.0, 152.0);
                                    if let Some(ref qr) = self.cached_invite_qr {
                                        ui.vertical_centered(|ui| {
                                            crate::qr_code::render_qr_code(ui, qr, qr_size);
                                        });
                                    } else {
                                        ui.label(
                                            egui::RichText::new(
                                                "Invite link too long for QR code",
                                            )
                                            .small()
                                            .italics()
                                            .color(Color32::from_rgb(148, 163, 184)),
                                        );
                                    }
                                });
                            }
                        }

                        // DJ Mode & Room Lock badges + Host 1-click toggles
                        if self.host_locked || self.room_locked || is_host {
                            ui.add_space(2.0);
                            ui.horizontal_wrapped(|ui| {
                                if self.host_locked {
                                    egui::Frame::new()
                                        .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 38))
                                        .stroke(Stroke::new(1.0, Color32::from_rgb(245, 158, 11)))
                                        .corner_radius(CornerRadius::same(10))
                                        .inner_margin(egui::Margin::symmetric(8, 2))
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new("🔒 DJ Mode")
                                                    .small()
                                                    .strong()
                                                    .color(Color32::from_rgb(251, 191, 36)),
                                            );
                                        });
                                }
                                if self.room_locked {
                                    egui::Frame::new()
                                        .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 38))
                                        .stroke(Stroke::new(1.0, Color32::from_rgb(248, 113, 113)))
                                        .corner_radius(CornerRadius::same(10))
                                        .inner_margin(egui::Margin::symmetric(8, 2))
                                        .show(ui, |ui| {
                                            ui.label(
                                                egui::RichText::new("🔐 Room Locked")
                                                    .small()
                                                    .strong()
                                                    .color(Color32::from_rgb(252, 165, 165)),
                                            );
                                        });
                                }
                                if is_host {
                                    let (btn_label, slash_cmd, tip) = if self.host_locked {
                                        (
                                            "🔓 Unlock Controls",
                                            "/dj off",
                                            "Allow all room members to control playback",
                                        )
                                    } else {
                                        (
                                            "🔒 Lock Controls",
                                            "/dj on",
                                            "Enable DJ Mode (restrict playback controls to host)",
                                        )
                                    };
                                    if ui
                                        .small_button(btn_label)
                                        .on_hover_text(tip)
                                        .clicked()
                                    {
                                        let _ = command_tx.send(
                                            PlayerCommand::ExecuteSlashCommand(
                                                slash_cmd.to_string(),
                                            ),
                                        );
                                    }

                                    let (lock_label, lock_cmd, lock_tip) = if self.room_locked {
                                        (
                                            "🔓 Unlock Room",
                                            "/unlock",
                                            "Unlock the room so new participants can join",
                                        )
                                    } else {
                                        (
                                            "🔐 Lock Room",
                                            "/lock",
                                            "Lock the room against new joiners",
                                        )
                                    };
                                    if ui
                                        .small_button(lock_label)
                                        .on_hover_text(lock_tip)
                                        .clicked()
                                    {
                                        let _ = command_tx.send(
                                            PlayerCommand::ExecuteSlashCommand(
                                                lock_cmd.to_string(),
                                            ),
                                        );
                                    }
                                }
                            });
                        }
                    }

                    ui.separator();

                    // --- 2. SYNC HEALTH & DIAGNOSTICS HUD ---
                    self.render_sync_health_hud(ui, snapshot);

                    // --- 2a. LIVE NETWORK & SYNC TELEMETRY GRAPH ---
                    if is_in_room || !self.sync_telemetry_history.is_empty() {
                        ui.add_space(2.0);
                        egui::CollapsingHeader::new(
                            egui::RichText::new("📈 Sync Telemetry Graph").strong(),
                        )
                        .id_salt("watch_party_sync_telemetry_graph")
                        .default_open(!compact_height)
                        .show(ui, |ui| {
                            crate::sync_graph::render_sync_telemetry_graph(
                                ui,
                                &self.sync_telemetry_history,
                                &self.sync_transport_label,
                                &self.sync_pll_zone_label,
                            );
                        });
                    }

                    // --- 2b. LIVE WATCH-PARTY STATUS BANNERS (COUNTDOWN / BUFFERING / MISMATCH) ---
                    self.render_party_status_banners(ui, command_tx);

                    ui.separator();

                    // --- 3. ROOM MEMBERS LIST ---
                    self.render_members_list(ui, command_tx);

                    // --- 3b. SHARED ROOM QUEUE (IF NON-EMPTY) ---
                    if !self.shared_queue_items.is_empty() {
                        ui.separator();
                        let queue_header =
                            format!("🌐 Room Queue ({})", self.shared_queue_items.len());
                        egui::CollapsingHeader::new(
                            egui::RichText::new(queue_header).strong(),
                        )
                        .id_salt("watch_party_shared_room_queue")
                        .default_open(true)
                        .show(ui, |ui| {
                            for (idx, (title, duration_ms, found_locally)) in
                                self.shared_queue_items.iter().enumerate()
                            {
                                ui.horizontal_wrapped(|ui| {
                                    let dur_suffix = if *duration_ms > 0 {
                                        format!(" [{}]", format_duration_hms(*duration_ms))
                                    } else {
                                        String::new()
                                    };
                                    let text_color = if *found_locally {
                                        Color32::from_rgb(226, 232, 240)
                                    } else {
                                        Color32::from_rgb(251, 191, 36)
                                    };
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{}. {}{}",
                                            idx + 1,
                                            title,
                                            dur_suffix
                                        ))
                                        .small()
                                        .color(text_color),
                                    );
                                    if !*found_locally {
                                        ui.label(
                                            egui::RichText::new("⚠ Missing locally")
                                                .small()
                                                .strong()
                                                .color(Color32::from_rgb(245, 158, 11)),
                                        );
                                    }
                                });
                            }
                        });
                    }

                    // --- 4. ACTIVE POLL CARD (IF RUNNING) ---
                    if let Some(poll) = self.active_poll.clone() {
                        ui.separator();
                        self.render_poll_card(ui, &poll, command_tx);
                    }
                });

            ui.separator();
        }

        // --- 5. CHAT MESSAGE HISTORY (SCROLL AREA) ---
        // Sync incoming chat records into the in-memory inverted index FTS engine
        if chat_records.len() < self.chat_index.all_records().len() {
            self.chat_index = InvertedIndexFts::new();
        }
        let current_indexed = self.chat_index.all_records().len();
        if chat_records.len() > current_indexed {
            for record in &chat_records[current_indexed..] {
                self.chat_index.insert(record.clone());
            }
        }

        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Smart Chat").strong());
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let search_btn = if self.show_search { "✖ Search" } else { "🔍 Search" };
                if ui
                    .small_button(search_btn)
                    .on_hover_text("Toggle chat full-text search filter")
                    .clicked()
                {
                    self.show_search = !self.show_search;
                    if !self.show_search {
                        self.search_query.clear();
                    }
                }
                if ui
                    .small_button("💾 Export Chat")
                    .on_hover_text("Export chat transcript to Markdown (/export-chat md)")
                    .clicked()
                {
                    let _ = command_tx.send(PlayerCommand::ExecuteSlashCommand(
                        "/export-chat md".to_string(),
                    ));
                }
            });
        });

        // Collapsible Search Bar at top of chat area (DPI-safe right-to-left layout)
        if self.show_search {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("🔍").small());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if !self.search_query.is_empty() && ui.small_button("Clear").clicked() {
                        self.search_query.clear();
                    }
                    ui.add(
                        TextEdit::singleline(&mut self.search_query)
                            .hint_text("Filter chat messages...")
                            .desired_width(ui.available_width().max(40.0)),
                    );
                });
            });
            ui.add_space(2.0);
        }

        let query_trimmed = self.search_query.trim();
        let is_filtering = self.show_search && !query_trimmed.is_empty();
        let (display_records, hidden_older_count): (Vec<&ChatRecord>, usize) = if is_filtering {
            let fts_hits = self.chat_index.search(query_trimmed);
            if !fts_hits.is_empty() {
                (fts_hits, 0)
            } else {
                // Immediate prefix/substring fallback while typing partial tokens
                let needle = query_trimmed.to_lowercase();
                let matches: Vec<&ChatRecord> = chat_records
                    .iter()
                    .filter(|r| {
                        r.sender_name.to_lowercase().contains(&needle)
                            || String::from_utf8_lossy(&r.payload)
                                .to_lowercase()
                                .contains(&needle)
                    })
                    .collect();
                (matches, 0)
            }
        } else {
            const MAX_CHAT_RENDER_WINDOW: usize = 250;
            let total = chat_records.len();
            if total > MAX_CHAT_RENDER_WINDOW {
                let start = total - MAX_CHAT_RENDER_WINDOW;
                (chat_records[start..].iter().collect(), start)
            } else {
                (chat_records.iter().collect(), 0)
            }
        };

        if is_filtering {
            ui.label(
                egui::RichText::new(format!("Found {} result(s)", display_records.len()))
                    .small()
                    .color(Color32::from_rgb(56, 189, 248)),
            );
        }

        let mut clicked_seek_ms: Option<u64> = None;
        let remaining_height = ui.available_height().max(0.0);
        self.last_chat_scroll_height = remaining_height;
        ScrollArea::vertical()
            .id_salt("watch_party_chat_scroll")
            .max_height(remaining_height)
            .min_scrolled_height(0.0)
            .auto_shrink([false, false])
            .stick_to_bottom(self.autoscroll && !is_filtering)
            .show(ui, |ui| {
                if display_records.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(8.0);
                        if is_filtering {
                            ui.label(
                                egui::RichText::new("No matching messages found.")
                                    .italics()
                                    .color(Color32::GRAY),
                            );
                        } else {
                            ui.label(egui::RichText::new("No messages yet.").italics().color(Color32::GRAY));
                            ui.label("Type a message or /command below.");
                        }
                    });
                } else {
                    if hidden_older_count > 0 {
                        ui.label(
                            egui::RichText::new(format!(
                                "Showing latest {} of {} messages — use 🔍 Search to find older history.",
                                display_records.len(),
                                chat_records.len()
                            ))
                            .small()
                            .italics()
                            .color(Color32::from_rgb(148, 163, 184)),
                        );
                        ui.add_space(4.0);
                    }
                    for record in display_records {
                        if let Some(target_ms) = self.render_chat_message(ui, record, command_tx) {
                            clicked_seek_ms = Some(target_ms);
                        }
                        ui.add_space(4.0);
                    }
                }
            });

        if let Some(target_ms) = clicked_seek_ms {
            self.pending_seek_ms = Some(target_ms);
        }
    }

    /// Renders a sleek floating collapsed toggle button docked on the right window edge
    /// with hover tooltip, unread chat badge, and watch-party status dot.
    pub fn render_collapsed_handle(&mut self, ctx: &Context) {
        if self.suppress_floating_handle {
            return;
        }

        let status_dot_color = match &self.party_connection_state {
            Some(crate::event::PartyConnectionState::Connecting)
            | Some(crate::event::PartyConnectionState::Reconnecting { .. }) => {
                Some(Color32::from_rgb(250, 204, 21))
            }
            Some(crate::event::PartyConnectionState::Connected) => {
                Some(Color32::from_rgb(34, 197, 94))
            }
            Some(crate::event::PartyConnectionState::Failed { .. }) => {
                Some(Color32::from_rgb(239, 68, 68))
            }
            _ => {
                let is_host = self.members.iter().any(|m| m.is_local && m.is_host);
                if self.members.len() > 1 || is_host {
                    Some(Color32::from_rgb(34, 197, 94))
                } else {
                    None
                }
            }
        };

        let tooltip = if self.unread_count > 0 {
            format!(
                "Expand Watch-Party Sidebar & Chat (Tab) — {} unread",
                self.unread_count
            )
        } else if self.is_in_room_or_connecting() {
            format!(
                "Expand Watch-Party Sidebar (Tab) — {} in room",
                self.members.len()
            )
        } else {
            "Expand Watch-Party Sidebar & Chat (Tab)".to_string()
        };

        egui::Area::new(egui::Id::unique("sidebar_collapsed_floating_handle"))
            .anchor(Align2::RIGHT_CENTER, [-4.0, 0.0])
            .order(egui::Order::Middle)
            .show(ctx, |ui| {
                let button_size = Vec2::new(32.0, 88.0);
                let (rect, response) = ui.allocate_exact_size(button_size, egui::Sense::click());
                let is_hovered = response.hovered();
                let is_pressed = response.is_pointer_button_down_on();
                if is_hovered {
                    ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                }
                let bg_color = if is_pressed {
                    Color32::from_rgb(30, 41, 59)
                } else if is_hovered {
                    Color32::from_rgb(50, 50, 65)
                } else {
                    Color32::from_rgba_premultiplied(25, 25, 35, 195)
                };

                let painter = ui.painter();
                painter.rect_filled(rect, CornerRadius::same(6), bg_color);
                painter.rect_stroke(
                    rect,
                    CornerRadius::same(6),
                    Stroke::new(
                        1.0,
                        if is_hovered {
                            Color32::from_rgb(56, 189, 248)
                        } else {
                            Color32::from_rgb(70, 70, 90)
                        },
                    ),
                    StrokeKind::Inside,
                );

                painter.text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "◀\n👥",
                    FontId::proportional(13.0),
                    if is_hovered {
                        Color32::WHITE
                    } else {
                        Color32::from_rgb(180, 180, 200)
                    },
                );

                // Watch-party status dot (bottom-center of handle)
                if let Some(dot_color) = status_dot_color {
                    let dot_center = egui::pos2(rect.center().x, rect.bottom() - 10.0);
                    painter.circle_filled(dot_center, 4.0, dot_color);
                }

                // Unread count badge pill (top-center of handle)
                if self.unread_count > 0 {
                    let badge_text = if self.unread_count > 9 {
                        "9+".to_string()
                    } else {
                        self.unread_count.to_string()
                    };
                    let badge_rect = egui::Rect::from_center_size(
                        egui::pos2(rect.center().x, rect.top() + 10.0),
                        Vec2::new(22.0, 15.0),
                    );
                    painter.rect_filled(
                        badge_rect,
                        CornerRadius::same(7),
                        Color32::from_rgb(14, 165, 233),
                    );
                    painter.text(
                        badge_rect.center(),
                        Align2::CENTER_CENTER,
                        badge_text,
                        FontId::proportional(10.0),
                        Color32::WHITE,
                    );
                }

                if response.on_hover_text(tooltip).clicked() {
                    self.is_expanded = true;
                    self.unread_count = 0;
                }
            });
    }

    /// Renders synchronization health badge, phase error, and RTT diagnostics.
    fn render_sync_health_hud(&self, ui: &mut Ui, snapshot: &PlayerUiSnapshot) {
        let phase_err_ms = snapshot.phase_error_nanos as f64 / 1_000_000.0;
        let rtt_ms = snapshot.network_rtt_nanos as f64 / 1_000_000.0;
        let speed_ratio = snapshot.pll_speed_ratio_q16 as f64 / 65536.0;

        let badge = evaluate_sync_health(phase_err_ms, 0.0);
        let (badge_text, badge_color) = match badge {
            SyncBadgeColor::Green => ("● SYNCED", Color32::from_rgb(34, 197, 94)),
            SyncBadgeColor::Amber => ("● DRIFT", Color32::from_rgb(245, 158, 11)),
            SyncBadgeColor::Red => ("● DESYNC", Color32::from_rgb(239, 68, 68)),
        };

        ui.horizontal_wrapped(|ui| {
            ui.label(egui::RichText::new(badge_text).strong().color(badge_color));
            ui.label(format!("| RTT: {:.1}ms", rtt_ms));
            ui.label(format!("| e(t): {:+.1}ms", phase_err_ms));
        });

        if (speed_ratio - 1.0).abs() > 0.001 {
            ui.label(egui::RichText::new(format!("Micro-speed steering: {:.4}x", speed_ratio)).italics().color(Color32::from_rgb(245, 158, 11)));
        }
    }

    /// Renders live watch-party status banners: animated barrier countdown, buffering peers pill,
    /// and amber media mismatch alert bar with a `"Force Ready"` action button.
    fn render_party_status_banners(&mut self, ui: &mut Ui, command_tx: &Sender<PlayerCommand>) {
        // 1. Animated barrier countdown banner: "⏳ Resuming in X.Xs — R/T ready"
        if let Some((eta_ms, ready, total)) = self.barrier_countdown {
            let eta_secs = eta_ms as f64 / 1000.0;
            let pulse = ((ui.input(|i| i.time) * 5.0).sin() * 0.5 + 0.5) as f32;
            let border_alpha = (130.0 + pulse * 125.0).round() as u8;

            ui.add_space(4.0);
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(14, 165, 233, 30))
                .stroke(Stroke::new(
                    1.0,
                    Color32::from_rgba_unmultiplied(56, 189, 248, border_alpha),
                ))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "⏳ Resuming in {:.1}s — {}/{} ready",
                                eta_secs, ready, total
                            ))
                            .small()
                            .strong()
                            .color(Color32::from_rgb(125, 211, 252)),
                        );
                    });
                });
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
        }

        // 2. Buffering peers pill: "⏳ Buffering: <names>"
        if !self.buffering_peers.is_empty() {
            let names = self.buffering_peers.join(", ");
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(245, 158, 11, 26))
                .stroke(Stroke::new(1.0, Color32::from_rgb(245, 158, 11)))
                .corner_radius(CornerRadius::same(10))
                .inner_margin(egui::Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(format!("⏳ Buffering: {}", names))
                                .small()
                                .strong()
                                .color(Color32::from_rgb(252, 211, 77)),
                        );
                    });
                });
        }

        // 3. Amber Media Mismatch alert bar with "Force Ready" button
        if let Some(warning) = self.media_mismatch_warning.clone() {
            ui.add_space(4.0);
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(217, 119, 6, 36))
                .stroke(Stroke::new(1.0, Color32::from_rgb(245, 158, 11)))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(8, 5))
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(format!("⚠ {}", warning))
                                .small()
                                .strong()
                                .color(Color32::from_rgb(253, 224, 71)),
                        );
                        if ui
                            .small_button(
                                egui::RichText::new("Force Ready")
                                    .strong()
                                    .color(Color32::from_rgb(254, 243, 199)),
                            )
                            .on_hover_text("Acknowledge mismatch and mark yourself ready")
                            .clicked()
                        {
                            self.local_ready = true;
                            self.media_mismatch_warning = None;
                            let _ = command_tx.send(PlayerCommand::SetReady(true));
                        }
                    });
                });
        }
    }

    /// Renders list of room members with host/local user highlighting, readiness badges,
    /// loaded media metadata, file matching diagnostics, and host force play controls.
    fn render_members_list(&mut self, ui: &mut Ui, command_tx: &Sender<PlayerCommand>) {
        let is_host = self.members.iter().any(|m| m.is_local && m.is_host);

        ui.collapsing(format!("Members ({})", self.members.len()), |ui| {
            // 1. Interactive readiness toggle and Host bypass controls
            ui.horizontal_wrapped(|ui| {
                if ui
                    .checkbox(&mut self.local_ready, "Ready to Watch")
                    .on_hover_text("Signal to room peers that you are ready to watch")
                    .changed()
                {
                    let _ = command_tx.send(PlayerCommand::SetReady(self.local_ready));
                }

                if is_host
                    && ui
                        .checkbox(&mut self.force_play, "⚡ Force Play")
                        .on_hover_text("Bypass unpause gate if peers are idle or unready")
                        .changed()
                {
                    let _ = command_tx.send(PlayerCommand::SetForcePlay(self.force_play));
                }
            });

            ui.add_space(4.0);

            // Find local member to compare against
            let local_member = self.members.iter().find(|m| m.is_local).cloned();
            let members_max_h = (ui.available_height() * 0.30).clamp(0.0, 140.0);

            ScrollArea::vertical()
                .id_salt("watch_party_members_scroll")
                .max_height(members_max_h)
                .min_scrolled_height(0.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for member in &self.members {
                        ui.group(|ui| {
                            // Row 1: RTT & Readiness badge right-aligned, icon + truncated username left-aligned
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if member.rtt_ms > 0.0 {
                                    ui.label(
                                        egui::RichText::new(format!("{:.0}ms", member.rtt_ms))
                                            .small()
                                            .color(Color32::GRAY),
                                    );
                                }

                                if member.is_ready {
                                    ui.label(
                                        egui::RichText::new("[✓ Ready]")
                                            .color(Color32::from_rgb(34, 197, 94))
                                            .small(),
                                    );
                                } else {
                                    ui.label(
                                        egui::RichText::new("[⏳ Not Ready]")
                                            .color(Color32::from_rgb(245, 158, 11))
                                            .small(),
                                    );
                                }

                                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                    if member.is_host {
                                        ui.label(egui::RichText::new("★").color(Color32::from_rgb(250, 204, 21)));
                                    } else {
                                        ui.label("👤");
                                    }

                                    let name_rich = if member.is_local {
                                        egui::RichText::new(format!("{} (You)", member.username))
                                            .strong()
                                            .color(Color32::from_rgb(96, 165, 250))
                                    } else {
                                        egui::RichText::new(&member.username)
                                    };
                                    ui.add(egui::Label::new(name_rich).truncate())
                                        .on_hover_text(&member.username);
                                });
                            });

                            // Row 2: Media status & diagnostic badge (match badge R-to-L, truncated filename L-to-R)
                            if let Some(ref fname) = member.file_name {
                                let dur_str = member
                                    .duration_ms
                                    .map(format_duration_hms)
                                    .unwrap_or_else(|| "--:--:--".to_string());
                                let file_display = format!("📄 {} ({})", fname, dur_str);

                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if !member.is_local {
                                        if let Some(ref local) = local_member {
                                            let match_st = evaluate_file_match_with_hash(
                                                local.file_name.as_deref(),
                                                local.duration_ms,
                                                local.media_hash,
                                                Some(fname.as_str()),
                                                member.duration_ms,
                                                member.media_hash,
                                            );
                                            let (badge_color, strong) = match match_st {
                                                FileMatchStatus::ExactMatch | FileMatchStatus::Match => {
                                                    (Color32::from_rgb(34, 197, 94), true)
                                                }
                                                FileMatchStatus::Variation | FileMatchStatus::Mismatch => {
                                                    (Color32::from_rgb(245, 158, 11), true)
                                                }
                                                FileMatchStatus::DesyncAlert => {
                                                    (Color32::from_rgb(239, 68, 68), true)
                                                }
                                                FileMatchStatus::NoFileLoaded => {
                                                    (Color32::from_rgb(148, 163, 184), false)
                                                }
                                            };
                                            let mut badge_rich = egui::RichText::new(match_st.label())
                                                .small()
                                                .color(badge_color);
                                            if strong {
                                                badge_rich = badge_rich.strong();
                                            }
                                            ui.label(badge_rich);
                                        }
                                    }

                                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&file_display)
                                                    .small()
                                                    .color(Color32::from_rgb(203, 213, 225)),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(&file_display);
                                    });
                                });
                            } else {
                                ui.label(
                                    egui::RichText::new("[⏳ No file loaded]")
                                        .small()
                                        .color(Color32::from_rgb(148, 163, 184)),
                                );
                            }
                        });
                    }
                });
        });
    }

    /// Casts a vote for `option_idx` on the active poll if the local user has not voted yet.
    ///
    /// Updates optimistic local vote counts, records `voted_poll_option`, and emits
    /// `PlayerCommand::ExecuteSlashCommand("/vote <1-based>")` so room peers receive the vote.
    pub fn cast_poll_vote(&mut self, option_idx: usize, command_tx: &Sender<PlayerCommand>) -> bool {
        if self.voted_poll_option.is_some() {
            return false;
        }
        let Some(poll) = self.active_poll.as_mut() else {
            return false;
        };
        if option_idx >= poll.options.len() {
            return false;
        }
        if let Some(v) = poll.votes.get_mut(option_idx) {
            *v = v.saturating_add(1);
        }
        self.voted_poll_option = Some(option_idx);
        let _ = command_tx.send(PlayerCommand::ExecuteSlashCommand(format!(
            "/vote {}",
            option_idx + 1
        )));
        true
    }

    /// Renders an active voting poll card with interactive progress/tally bars,
    /// `"✓ Voted"` highlight, and disabled repeat-click after voting.
    fn render_poll_card(
        &mut self,
        ui: &mut Ui,
        poll: &ActivePoll,
        command_tx: &Sender<PlayerCommand>,
    ) {
        let total_votes: u32 = poll.votes.iter().copied().sum();
        let already_voted = self.voted_poll_option.is_some();
        let mut clicked_option: Option<usize> = None;

        ui.group(|ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("📊 Active Poll")
                        .strong()
                        .color(Color32::from_rgb(56, 189, 248)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(format!("{} vote(s)", total_votes))
                            .small()
                            .color(Color32::from_rgb(148, 163, 184)),
                    );
                });
            });
            ui.label(egui::RichText::new(&poll.question).strong());
            ui.add_space(4.0);

            let poll_max_h = (ui.available_height() * 0.30).clamp(0.0, 140.0);
            ScrollArea::vertical()
                .id_salt("watch_party_poll_scroll")
                .max_height(poll_max_h)
                .min_scrolled_height(0.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (idx, opt) in poll.options.iter().enumerate() {
                        let votes = poll.votes.get(idx).copied().unwrap_or(0);
                        let frac = if total_votes > 0 {
                            (votes as f32 / total_votes as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        let pct = (frac * 100.0).round() as u32;
                        let is_my_vote = self.voted_poll_option == Some(idx);

                        let sense = if already_voted {
                            egui::Sense::hover()
                        } else {
                            egui::Sense::click()
                        };
                        let row_w = ui.available_width().max(80.0);
                        let (rect, mut response) =
                            ui.allocate_exact_size(Vec2::new(row_w, 26.0), sense);

                        if !already_voted && response.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if is_my_vote {
                            response = response.on_hover_text("✓ Your vote");
                        } else if already_voted {
                            response = response.on_hover_text("You have already voted on this poll");
                        } else {
                            response = response.on_hover_text(format!("Click to vote for \"{}\"", opt));
                        }

                        let bg_color = if is_my_vote {
                            Color32::from_rgb(20, 44, 38)
                        } else if !already_voted && response.hovered() {
                            Color32::from_rgb(40, 50, 68)
                        } else {
                            Color32::from_rgb(28, 34, 46)
                        };
                        let fill_color = if is_my_vote {
                            Color32::from_rgba_unmultiplied(16, 185, 129, 95)
                        } else {
                            Color32::from_rgba_unmultiplied(56, 189, 248, 65)
                        };
                        let stroke_color = if is_my_vote {
                            Color32::from_rgb(52, 211, 153)
                        } else if !already_voted && response.hovered() {
                            Color32::from_rgb(56, 189, 248)
                        } else {
                            Color32::from_rgb(63, 73, 92)
                        };

                        let painter = ui.painter();
                        painter.rect_filled(rect, CornerRadius::same(5), bg_color);

                        if frac > 0.0 {
                            let fill_rect = egui::Rect::from_min_size(
                                rect.min,
                                Vec2::new((rect.width() * frac).max(4.0).min(rect.width()), rect.height()),
                            );
                            painter.rect_filled(fill_rect, CornerRadius::same(5), fill_color);
                        }

                        painter.rect_stroke(
                            rect,
                            CornerRadius::same(5),
                            Stroke::new(1.0, stroke_color),
                            StrokeKind::Inside,
                        );

                        let tally_text = if is_my_vote {
                            format!("✓ Voted · {} ({}%)", votes, pct)
                        } else {
                            format!("{} ({}%)", votes, pct)
                        };
                        let tally_color = if is_my_vote {
                            Color32::from_rgb(110, 231, 183)
                        } else {
                            Color32::from_rgb(203, 213, 225)
                        };
                        let tally_galley = painter.layout_no_wrap(
                            tally_text,
                            FontId::monospace(11.0),
                            tally_color,
                        );
                        let tally_w = tally_galley.size().x;
                        let right_pad = 8.0;
                        let left_pad = 8.0;
                        let tally_pos = egui::pos2(
                            (rect.right() - right_pad - tally_w).max(rect.left() + left_pad),
                            rect.center().y - tally_galley.size().y * 0.5,
                        );

                        let max_label_w = (rect.width() - tally_w - left_pad - right_pad - 8.0).max(20.0);
                        let label_galley = painter.layout(
                            opt.clone(),
                            FontId::proportional(12.0),
                            if is_my_vote {
                                Color32::WHITE
                            } else {
                                Color32::from_rgb(226, 232, 240)
                            },
                            max_label_w,
                        );
                        let label_clip = egui::Rect::from_min_max(
                            rect.min,
                            egui::pos2((tally_pos.x - 4.0).max(rect.left()), rect.bottom()),
                        )
                        .intersect(ui.clip_rect());
                        painter.with_clip_rect(label_clip).galley(
                            egui::pos2(
                                rect.left() + left_pad,
                                rect.center().y - label_galley.size().y * 0.5,
                            ),
                            label_galley,
                            Color32::WHITE,
                        );
                        painter.with_clip_rect(rect.intersect(ui.clip_rect())).galley(
                            tally_pos,
                            tally_galley,
                            tally_color,
                        );

                        if !already_voted && response.clicked() {
                            clicked_option = Some(idx);
                        }
                        ui.add_space(3.0);
                    }
                });
        });

        if let Some(idx) = clicked_option {
            self.cast_poll_vote(idx, command_tx);
        }
    }

    /// Renders an individual chat message record with dual timestamps.
    ///
    /// Returns `Some(target_ms)` if the user clicked an interactive `[MM:SS]` timestamp link.
    fn render_chat_message(
        &self,
        ui: &mut Ui,
        record: &ChatRecord,
        command_tx: &Sender<PlayerCommand>,
    ) -> Option<u64> {
        let mut requested_seek_ms = None;

        ui.horizontal_wrapped(|ui| {
            // 1. Wall-clock timestamp t_wall: HH:MM:SS
            let wall_sec = (record.wall_timestamp_utc_ms / 1000) % 86400;
            let wall_h = wall_sec / 3600;
            let wall_m = (wall_sec % 3600) / 60;
            let wall_s = wall_sec % 60;
            ui.label(
                egui::RichText::new(format!("{:02}:{:02}:{:02}", wall_h, wall_m, wall_s))
                    .small()
                    .monospace()
                    .color(Color32::from_rgb(120, 120, 135)),
            );

            // 2. Media presentation timestamp t_media: [MM:SS] (Interactive button)
            if record.media_timestamp_ms != syncverse_chat::UNANCHORED_MEDIA_PTS {
                let m_sec = record.media_timestamp_ms / 1000;
                let m_min = m_sec / 60;
                let m_s = m_sec % 60;
                let pts_text = format!("[{:02}:{:02}]", m_min, m_s);

                let btn = ui.add(
                    egui::Button::new(
                        egui::RichText::new(pts_text)
                            .small()
                            .monospace()
                            .color(Color32::from_rgb(56, 189, 248)),
                    )
                    .frame(false),
                );
                if btn.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    let r = btn.rect;
                    ui.painter().rect_filled(
                        r.expand(1.5),
                        CornerRadius::same(3),
                        Color32::from_rgba_unmultiplied(56, 189, 248, 36),
                    );
                    ui.painter().line_segment(
                        [
                            egui::pos2(r.left() + 1.0, r.bottom() - 1.0),
                            egui::pos2(r.right() - 1.0, r.bottom() - 1.0),
                        ],
                        Stroke::new(1.0, Color32::from_rgb(125, 211, 252)),
                    );
                }

                if btn.on_hover_text("Click to seek to this timestamp").clicked() {
                    let _ = command_tx.send(PlayerCommand::Seek(record.media_timestamp_ms));
                    requested_seek_ms = Some(record.media_timestamp_ms);
                }
            } else {
                ui.label(
                    egui::RichText::new("[--:--]")
                        .small()
                        .monospace()
                        .color(Color32::from_rgb(90, 90, 100)),
                );
            }

            // 3. Sender username
            let is_me = record.sender_name == self.local_username;
            let name_color = if is_me {
                Color32::from_rgb(96, 165, 250)
            } else {
                Color32::from_rgb(220, 220, 230)
            };
            ui.label(egui::RichText::new(format!("{}:", record.sender_name)).strong().color(name_color));

            // 4. Message payload
            let text = String::from_utf8_lossy(&record.payload);
            match record.record_type {
                1 => {
                    ui.label(egui::RichText::new(text.as_ref()).color(Color32::WHITE));
                }
                2 => {
                    ui.label(egui::RichText::new(text.as_ref()).color(Color32::from_rgb(250, 204, 21)));
                }
                3 => {
                    ui.label(
                        egui::RichText::new(format!("🔖 Bookmark: {}", text))
                            .italics()
                            .color(Color32::from_rgb(52, 211, 153)),
                    );
                }
                _ => {
                    ui.label(egui::RichText::new(text.as_ref()).italics().color(Color32::from_rgb(167, 139, 250)));
                }
            }
        });

        requested_seek_ms
    }

    /// Renders the bottom chat and slash-command input bar.
    fn render_input_bar(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        snapshot: &PlayerUiSnapshot,
        command_tx: &Sender<PlayerCommand>,
        show_reactions: bool,
    ) {
        if show_reactions {
            // Quick reaction bar (wrapped with compact spacing so it never overflows narrow sidebars)
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.horizontal_wrapped(|ui| {
                    for &(emoji, name) in crate::gui::reactions::REACTION_PRESETS {
                        if ui
                            .small_button(emoji)
                            .on_hover_text(format!("React: {} (Hotkey 1-6)", name))
                            .clicked()
                        {
                            let _ = command_tx.send(PlayerCommand::SendReaction(emoji.to_string()));
                        }
                    }
                });
            });
            ui.add_space(2.0);
        }

        // DPI-safe right-to-left layout: allocate Send button first, then TextEdit fills remaining width.
        let can_send = !self.input_text.trim().is_empty();
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let send_resp = ui
                .add_enabled(can_send, egui::Button::new("Send"))
                .on_disabled_hover_text("Type a message or /command to send");
            let send_clicked = send_resp.clicked();
            let input_response = ui.add(
                TextEdit::singleline(&mut self.input_text)
                    .hint_text("Type chat or /command...")
                    .font(egui::TextStyle::Body)
                    .desired_width(ui.available_width().max(40.0)),
            );

            let enter_pressed =
                input_response.lost_focus() && ctx.input(|i| i.key_pressed(egui::Key::Enter));

            if (enter_pressed || send_clicked) && !self.input_text.trim().is_empty() {
                let msg = self.input_text.trim().to_string();
                self.input_text.clear();
                input_response.request_focus();

                self.handle_message_submit(msg, snapshot, command_tx);
            }
        });
    }

    /// Dispatches submitted text as either a slash command or a room chat message.
    fn handle_message_submit(
        &mut self,
        text: String,
        snapshot: &PlayerUiSnapshot,
        command_tx: &Sender<PlayerCommand>,
    ) {
        if text.starts_with('/') {
            let current_pts_ms = snapshot.media_position_pts / 1_000_000;
            self.dispatcher.set_sync_diagnostics(SyncDiagnostics {
                rtt_ms: snapshot.network_rtt_nanos as f64 / 1_000_000.0,
                clock_offset_ms: snapshot.clock_offset_nanos as f64 / 1_000_000.0,
                speed_multiplier: snapshot.pll_speed_ratio_q16 as f64 / 65536.0,
                peer_count: snapshot.peer_count as usize,
                current_pts_ms,
                is_paused: snapshot.playback_state == 0,
                pll_zone: match evaluate_sync_health(snapshot.phase_error_nanos as f64 / 1_000_000.0, 0.0) {
                    SyncBadgeColor::Green => "Deadband".to_string(),
                    SyncBadgeColor::Amber => "MicroSpeed".to_string(),
                    SyncBadgeColor::Red => "HardSeek".to_string(),
                },
            });

            let summaries: Vec<syncverse_chat::RoomMemberSummary> = self
                .members
                .iter()
                .map(|m| syncverse_chat::RoomMemberSummary {
                    username: m.username.clone(),
                    is_local: m.is_local,
                    is_host: m.is_host,
                    rtt_ms: m.rtt_ms,
                    is_ready: m.is_ready,
                    file_name: m.file_name.clone(),
                })
                .collect();
            self.dispatcher.set_room_members(summaries);

            let wall_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);

            match self.dispatcher.dispatch(&text, Some(current_pts_ms)) {
                Ok(action) => match action {
                    DispatchAction::Seek { target_pts_ms } => {
                        self.pending_seek_ms = Some(target_pts_ms);
                        let _ = command_tx.send(PlayerCommand::Seek(target_pts_ms));
                    }
                    DispatchAction::Bookmark(_) | DispatchAction::Clip(_) => {
                        let _ = command_tx.send(PlayerCommand::ExecuteSlashCommand(text));
                    }
                    DispatchAction::Poll(poll) => {
                        let is_new_poll = self
                            .active_poll
                            .as_ref()
                            .map(|prev| prev.poll_id != poll.poll_id)
                            .unwrap_or(true);
                        if is_new_poll {
                            self.voted_poll_option = None;
                        }
                        self.active_poll = Some(poll);
                        let _ = command_tx.send(PlayerCommand::ExecuteSlashCommand(text));
                    }
                    DispatchAction::SyncStatus { report, .. } => {
                        let rec = syncverse_chat::RoomAnnouncement::create_record(
                            wall_ms,
                            current_pts_ms,
                            &report,
                        );
                        self.pending_local_records.push(rec);
                    }
                    DispatchAction::Help { text: help_text } => {
                        let rec = syncverse_chat::RoomAnnouncement::create_record(
                            wall_ms,
                            current_pts_ms,
                            &help_text,
                        );
                        self.pending_local_records.push(rec);
                    }
                    DispatchAction::Who { report } => {
                        let rec = syncverse_chat::RoomAnnouncement::create_record(
                            wall_ms,
                            current_pts_ms,
                            &report,
                        );
                        self.pending_local_records.push(rec);
                    }
                    DispatchAction::ClearChat => {
                        self.pending_clear_chat = true;
                        self.chat_index = InvertedIndexFts::new();
                        let _ = command_tx.send(PlayerCommand::ExecuteSlashCommand(text));
                    }
                    DispatchAction::ToggleLoop { enabled } => match enabled {
                        Some(true) => {
                            let _ = command_tx.send(PlayerCommand::SetLoop(true));
                        }
                        Some(false) => {
                            let _ = command_tx.send(PlayerCommand::SetLoop(false));
                        }
                        None => {
                            let _ = command_tx.send(PlayerCommand::ToggleLoop);
                        }
                    },
                    DispatchAction::ToggleMute { enabled } => match enabled {
                        Some(true) => {
                            if !snapshot.is_muted() {
                                let _ = command_tx.send(PlayerCommand::ToggleMute);
                            }
                        }
                        Some(false) => {
                            if snapshot.is_muted() {
                                let _ = command_tx.send(PlayerCommand::ToggleMute);
                            }
                        }
                        None => {
                            let _ = command_tx.send(PlayerCommand::ToggleMute);
                        }
                    },
                    DispatchAction::SetSpeed { ratio } => {
                        let _ = command_tx.send(PlayerCommand::SetSpeed(ratio));
                    }
                    DispatchAction::SetAudioDelay { delay_ms } => {
                        let _ = command_tx.send(PlayerCommand::SetAudioDelay(delay_ms));
                    }
                    DispatchAction::SetSubtitleDelay { delay_ms } => {
                        let _ = command_tx.send(PlayerCommand::SetSubtitleDelay(delay_ms));
                    }
                },
                Err(err) => {
                    let err_msg = format!("❌ Command Error: {}", err);
                    let rec = syncverse_chat::RoomAnnouncement::create_record(
                        wall_ms,
                        current_pts_ms,
                        &err_msg,
                    );
                    self.pending_local_records.push(rec);
                }
            }
        } else {
            let _ = command_tx.send(PlayerCommand::SendChatMessage(text));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_duration_hms() {
        assert_eq!(format_duration_hms(0), "00:00:00");
        assert_eq!(format_duration_hms(5_000), "00:00:05");
        assert_eq!(format_duration_hms(65_000), "00:01:05");
        assert_eq!(format_duration_hms(3_665_000), "01:01:05");
        assert_eq!(format_duration_hms(36_000_000), "10:00:00");
    }

    #[test]
    fn test_evaluate_file_match_no_peer_file() {
        assert_eq!(
            evaluate_file_match(Some("movie.mkv"), Some(120_000), None, None),
            FileMatchStatus::NoFileLoaded
        );
        assert_eq!(
            evaluate_file_match(Some("movie.mkv"), Some(120_000), Some(""), None),
            FileMatchStatus::NoFileLoaded
        );
        assert_eq!(
            evaluate_file_match(Some("movie.mkv"), Some(120_000), Some("   "), None),
            FileMatchStatus::NoFileLoaded
        );
    }

    #[test]
    fn test_evaluate_file_match_duration_within_tolerance() {
        // Exact match
        assert_eq!(
            evaluate_file_match(
                Some("movie.mkv"),
                Some(120_000),
                Some("other.mkv"),
                Some(120_000)
            ),
            FileMatchStatus::Match
        );

        // Within +2000ms
        assert_eq!(
            evaluate_file_match(
                Some("movie.mkv"),
                Some(120_000),
                Some("different_name.mp4"),
                Some(122_000)
            ),
            FileMatchStatus::Match
        );

        // Within -2000ms
        assert_eq!(
            evaluate_file_match(
                Some("movie.mkv"),
                Some(120_000),
                Some("different_name.mp4"),
                Some(118_000)
            ),
            FileMatchStatus::Match
        );
    }

    #[test]
    fn test_evaluate_file_match_filename_basename_match() {
        // Case-insensitive basename match with different paths and different durations
        assert_eq!(
            evaluate_file_match(
                Some("/home/user/Videos/Big_Buck_Bunny.mkv"),
                Some(600_000),
                Some("C:\\Users\\Friend\\Downloads\\big_buck_bunny.mkv"),
                Some(900_000)
            ),
            FileMatchStatus::Match
        );

        assert_eq!(
            evaluate_file_match(
                Some("EPISODE_01.MP4"),
                None,
                Some("episode_01.mp4"),
                None
            ),
            FileMatchStatus::Match
        );
    }

    #[test]
    fn test_evaluate_file_match_mismatch() {
        // Different filename AND duration diff > 2000ms
        assert_eq!(
            evaluate_file_match(
                Some("movie_a.mkv"),
                Some(120_000),
                Some("movie_b.mkv"),
                Some(125_000)
            ),
            FileMatchStatus::Mismatch
        );

        // Local has no file loaded
        assert_eq!(
            evaluate_file_match(None, None, Some("movie_b.mkv"), Some(125_000)),
            FileMatchStatus::Mismatch
        );
    }

    #[test]
    fn test_evaluate_file_match_overflow_safety() {
        // Extreme duration values must not panic on subtraction and must not falsely match
        assert_eq!(
            evaluate_file_match(
                Some("movie_a.mkv"),
                Some(u64::MAX),
                Some("movie_b.mkv"),
                Some(0)
            ),
            FileMatchStatus::Mismatch
        );

        assert_eq!(
            evaluate_file_match(
                Some("movie_a.mkv"),
                Some(0),
                Some("movie_b.mkv"),
                Some(1u64 << 63)
            ),
            FileMatchStatus::Mismatch
        );
    }

    #[test]
    fn test_room_member_constructors() {
        let member = RoomMember::new("Alice".to_string(), true, true, 12.5);
        assert_eq!(member.username, "Alice");
        assert!(member.is_local);
        assert!(member.is_host);
        assert_eq!(member.rtt_ms, 12.5);
        assert_eq!(member.file_name, None);
        assert_eq!(member.duration_ms, None);
        assert_eq!(member.file_size_bytes, None);
        assert!(!member.is_ready);

        let member_media = RoomMember::with_media(
            "Bob".to_string(),
            false,
            false,
            35.0,
            Some("video.mp4".to_string()),
            Some(600_000),
            Some(1024 * 1024 * 50),
            true,
        );
        assert_eq!(member_media.file_name.as_deref(), Some("video.mp4"));
        assert_eq!(member_media.duration_ms, Some(600_000));
        assert!(member_media.is_ready);
    }

    #[test]
    fn test_sidebar_chat_search_with_fts() {
        let mut state = SidebarState::new();
        assert!(!state.show_search);
        assert!(state.search_query.is_empty());

        let r1 = ChatRecord {
            record_type: 1,
            flags: 0,
            wall_timestamp_utc_ms: 1000,
            media_timestamp_ms: 5000,
            sender_id: [1; 16],
            sender_name: "Alice".to_string(),
            payload: "Watching amazing movie with great soundtrack".as_bytes().to_vec(),
        };
        let r2 = ChatRecord {
            record_type: 1,
            flags: 0,
            wall_timestamp_utc_ms: 2000,
            media_timestamp_ms: 10000,
            sender_id: [2; 16],
            sender_name: "Bob".to_string(),
            payload: "Hello everyone in the sync room".as_bytes().to_vec(),
        };

        state.chat_index.insert(r1);
        state.chat_index.insert(r2);

        let results = state.chat_index.search("soundtrack");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].sender_name, "Alice");

        let results_sync = state.chat_index.search("sync");
        assert_eq!(results_sync.len(), 1);
        assert_eq!(results_sync[0].sender_name, "Bob");

        let results_none = state.chat_index.search("nonexistent");
        assert_eq!(results_none.len(), 0);
    }

    fn make_stress_sidebar_and_records() -> (SidebarState, Vec<ChatRecord>) {
        let mut state = SidebarState::new();
        state.is_expanded = true;
        state.show_search = true;
        state.search_query = "scene".to_string();
        state.active_poll = Some(ActivePoll {
            poll_id: 1,
            question: "Which scene should we rewatch next?".to_string(),
            options: vec![
                "Opening Sequence".to_string(),
                "Climax Duel".to_string(),
                "Post-Credits Teaser".to_string(),
            ],
            votes: vec![3, 7, 2],
            created_at_ms: 1_700_000_000_000,
        });

        let long_filename_180 = format!(
            "{}_4k_2160p_uhd_bluray_remux_hevc_dts_hd_ma_7_1_hdr10plus.mkv",
            "extremely_long_movie_release_title_segment".repeat(3)
        );
        assert!(long_filename_180.len() >= 180);

        state.members = vec![
            RoomMember::with_media_and_hash(
                "VeryLongLocalHostUsername_AlphaBetaGamma".to_string(),
                true,
                true,
                0.0,
                Some(long_filename_180.clone()),
                Some(8_130_000),
                Some(42_000_000_000),
                true,
                Some([7u8; 32]),
            ),
            RoomMember::with_media_and_hash(
                "VeryLongPeerUsername_DeltaEpsilonZeta".to_string(),
                false,
                false,
                48.0,
                Some(long_filename_180),
                Some(8_130_000),
                Some(42_000_000_000),
                true,
                Some([7u8; 32]),
            ),
            RoomMember::with_media_and_hash(
                "PeerThree_WithDifferentCut".to_string(),
                false,
                false,
                142.0,
                Some("another_extremely_long_directors_cut_edition_2026_1080p_web_dl_ddp5_1.mp4".to_string()),
                Some(8_400_000),
                Some(12_000_000_000),
                false,
                Some([9u8; 32]),
            ),
        ];

        let mut records = Vec::with_capacity(50);
        for i in 0..50u64 {
            records.push(ChatRecord {
                record_type: 1,
                flags: 0,
                wall_timestamp_utc_ms: 1_700_000_000_000 + i * 1500,
                media_timestamp_ms: i * 12_000,
                sender_id: [(i % 250) as u8; 16],
                sender_name: if i % 2 == 0 {
                    state.local_username.clone()
                } else {
                    "PeerTwo".to_string()
                },
                payload: format!(
                    "Message #{i}: Great scene transition at timestamp with lots of commentary!"
                )
                .into_bytes(),
            });
        }

        (state, records)
    }

    #[test]
    fn test_sidebar_default_solo_not_host() {
        let state = SidebarState::default();
        assert_eq!(state.members.len(), 1);
        assert!(state.members[0].is_local);
        assert!(
            !state.members[0].is_host,
            "Solo startup must NOT mark local user as hosting a room"
        );
        assert!(!state.is_in_room_or_connecting());
    }

    #[test]
    fn test_sidebar_responsive_layout_no_overflow_headless() {
        let sizes = [
            egui::vec2(640.0, 360.0),
            egui::vec2(480.0, 270.0),
            egui::vec2(360.0, 240.0),
            egui::vec2(1280.0, 300.0),
            egui::vec2(1280.0, 720.0),
        ];
        let dpis = [1.0_f32, 2.0_f32];

        for size in sizes {
            for dpi in dpis {
                let (mut state, records) = make_stress_sidebar_and_records();
                let snapshot = PlayerUiSnapshot::default();
                let (tx, _rx) = std::sync::mpsc::channel();

                let ctx = Context::default();

                let window_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
                let mut remaining_rect = egui::Rect::NOTHING;

                // Run two frames so Panel/ScrollArea memory stabilizes
                for _ in 0..2 {
                    let mut raw_input = egui::RawInput {
                        screen_rect: Some(window_rect),
                        ..Default::default()
                    };
                    if let Some(vp) = raw_input.viewports.get_mut(&egui::ViewportId::ROOT) {
                        vp.native_pixels_per_point = Some(dpi);
                    }
                    let mut output = ctx.run_ui(raw_input, |ui| {
                        state.show(ui, &snapshot, &records, &tx);
                        remaining_rect = ui.available_rect_before_wrap();
                        egui::CentralPanel::default().show(ui, |_ui| {});
                    });
                    output.textures_delta.clear();

                    if size.x >= SIDEBAR_DOCK_MIN_WINDOW_W {
                        assert!(
                            !state.is_overlay_active,
                            "sidebar must dock when window_w={} >= {}",
                            size.x,
                            SIDEBAR_DOCK_MIN_WINDOW_W
                        );
                        let sidebar_panel_rect = egui::Rect::from_min_max(
                            egui::pos2(remaining_rect.right(), window_rect.top()),
                            window_rect.max,
                        );
                        assert!(
                            remaining_rect.width() >= 200.0,
                            "central viewport crushed ({}px) at {:?} dpi={}",
                            remaining_rect.width(),
                            size,
                            dpi
                        );
                        let expected_max_w = (size.x * 0.38).clamp(240.0, 420.0);
                        assert!(
                            sidebar_panel_rect.width() <= expected_max_w + 1.0,
                            "sidebar width {} exceeded expected max {} at {:?}",
                            sidebar_panel_rect.width(),
                            expected_max_w,
                            size
                        );
                    } else {
                        assert!(
                            state.is_overlay_active,
                            "sidebar must activate overlay drawer mode when window_w={} < {}",
                            size.x,
                            SIDEBAR_DOCK_MIN_WINDOW_W
                        );
                        // In overlay mode, CentralPanel keeps 100% of window width!
                        assert!(
                            (remaining_rect.width() - size.x).abs() <= 1.0,
                            "overlay sidebar must not shrink CentralPanel (got {}, expected {}) at {:?}",
                            remaining_rect.width(),
                            size.x,
                            size
                        );
                    }

                    // Guaranteed chat scroll height >= 100px at 1280x300 and 480x270 (and taller)
                    if size.y >= 270.0 {
                        assert!(
                            state.last_chat_scroll_height >= 98.0,
                            "chat scroll height {} fell below 100px floor at {:?} dpi={}",
                            state.last_chat_scroll_height,
                            size,
                            dpi
                        );
                    }

                    // Ensure every painted clip_rect stays strictly within the window rect
                    for clipped in &output.shapes {
                        assert!(
                            clipped.clip_rect.left() >= window_rect.left() - 1.0
                                && clipped.clip_rect.right() <= window_rect.right() + 1.0
                                && clipped.clip_rect.top() >= window_rect.top() - 1.0
                                && clipped.clip_rect.bottom() <= window_rect.bottom() + 1.0,
                            "shape clip_rect {:?} escaped window_rect {:?} at dpi={}",
                            clipped.clip_rect,
                            window_rect,
                            dpi
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_sidebar_collapsed_handle_suppression_and_pending_seek() {
        let mut state = SidebarState::new();
        assert!(!state.is_expanded);
        assert!(!state.suppress_floating_handle);
        assert_eq!(state.pending_seek_ms, None);

        let snapshot = PlayerUiSnapshot::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = Context::default();
        let window_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));

        // 1. Collapsed handle renders when not suppressed
        let mut out_visible = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(window_rect),
                ..Default::default()
            },
            |ui| {
                state.show(ui, &snapshot, &[], &tx);
            },
        );
        out_visible.textures_delta.clear();
        assert!(
            !out_visible.shapes.is_empty(),
            "collapsed handle should render when suppress_floating_handle is false"
        );

        // 2. Collapsed handle is suppressed when suppress_floating_handle is true
        state.suppress_floating_handle = true;
        let mut out_suppressed = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(window_rect),
                ..Default::default()
            },
            |ui| {
                state.show(ui, &snapshot, &[], &tx);
            },
        );
        out_suppressed.textures_delta.clear();
        assert!(
            out_suppressed.shapes.is_empty(),
            "collapsed handle must emit zero shapes when suppress_floating_handle is true"
        );

        // 3. Submitting /seek sets pending_seek_ms AND emits PlayerCommand::Seek
        state.handle_message_submit("/seek 01:30".to_string(), &snapshot, &tx);
        assert_eq!(state.pending_seek_ms, Some(90_000));
        let cmd = rx.try_recv().expect("expected PlayerCommand::Seek");
        assert!(matches!(cmd, PlayerCommand::Seek(90_000)));
    }

    #[test]
    fn test_sidebar_watch_party_banners_and_poll_tally_voting() {
        let mut state = SidebarState::new();
        assert_eq!(state.barrier_countdown, None);
        assert!(state.buffering_peers.is_empty());
        assert_eq!(state.media_mismatch_warning, None);
        assert_eq!(state.voted_poll_option, None);

        state.is_expanded = true;
        state.barrier_countdown = Some((1_500, 2, 3));
        state.buffering_peers = vec!["Alice".to_string(), "Bob".to_string()];
        state.media_mismatch_warning = Some("Duration differs from host by 12s".to_string());
        state.active_poll = Some(ActivePoll {
            poll_id: 7,
            question: "Next episode?".to_string(),
            options: vec!["Yes!".to_string(), "Take 5 min break".to_string()],
            votes: vec![2, 1],
            created_at_ms: 0,
        });

        let snapshot = PlayerUiSnapshot::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = Context::default();
        let window_rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0));

        // Render before voting
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(window_rect),
                ..Default::default()
            },
            |ui| {
                state.show(ui, &snapshot, &[], &tx);
            },
        );
        out.textures_delta.clear();
        assert!(state.last_chat_scroll_height >= 100.0);

        // Cast vote on option 0 -> emits /vote 1 and increments local tally
        assert!(state.cast_poll_vote(0, &tx));
        assert_eq!(state.voted_poll_option, Some(0));
        assert_eq!(state.active_poll.as_ref().unwrap().votes, vec![3, 1]);
        let cmd = rx.try_recv().expect("expected /vote command");
        assert_eq!(cmd, PlayerCommand::ExecuteSlashCommand("/vote 1".to_string()));

        // Repeat vote is blocked
        assert!(!state.cast_poll_vote(1, &tx));
        assert_eq!(state.voted_poll_option, Some(0));
        assert!(rx.try_recv().is_err());

        // Render after voting with "✓ Voted" highlight
        let mut out2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(window_rect),
                ..Default::default()
            },
            |ui| {
                state.show(ui, &snapshot, &[], &tx);
            },
        );
        out2.textures_delta.clear();
    }
}
