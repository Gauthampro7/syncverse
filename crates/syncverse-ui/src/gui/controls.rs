//! Modern sleek dark desktop playback controls bar, interactive seekbar, volume slider, HUD, and speed selector.

use std::time::Instant;
use egui::{Color32, Context, FontId, Layout, RichText, Stroke, Ui, Vec2};
use crate::debouncer::SeekDebouncer;
use crate::gui::ab_loop::AbRepeatState;
use crate::gui::aspect_ratio::AspectRatioOverride;
use crate::gui::dialogs::{AudioConfigDialog, SubtitleConfigDialog, VideoConfigDialog};
use crate::gui::theme::{self, ControlAccent, ControlButtonState};
use crate::overlay::format_timecode_hud;
use crate::snapshot::{
    PlayerUiSnapshot, PLAYBACK_STATE_BUFFERING, PLAYBACK_STATE_PAUSED, PLAYBACK_STATE_PLAYING,
    PLAYBACK_STATE_SEEKING,
};

/// Supported playback speeds in the speed selector.
pub const SUPPORTED_SPEEDS: [f64; 8] = [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

/// Minimum controls bar width threshold in logical pixels below which secondary combo boxes
/// (playback speed and aspect ratio) are collapsed to prevent visual overflow on compact viewports.
pub const COMPACT_LAYOUT_THRESHOLD_PX: f32 = 700.0;

/// Minimum controls bar width threshold in logical pixels below which secondary buttons and chapters
/// are collapsed to preserve core transport and HUD clarity on narrow or split viewports.
pub const ULTRA_COMPACT_LAYOUT_THRESHOLD_PX: f32 = 560.0;

/// State of audio volume and mute controls.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VolumeControlState {
    /// Audio gain [0.0, 2.0], where > 1.0 enables soft-knee over-amplification boost.
    pub volume: f32,
    /// Whether audio output is currently muted.
    pub is_muted: bool,
    /// Cached volume prior to muting, used for volume restoration upon unmuting.
    pub unmuted_volume: f32,
}

impl Default for VolumeControlState {
    fn default() -> Self {
        Self {
            volume: 1.0,
            is_muted: false,
            unmuted_volume: 1.0,
        }
    }
}

impl VolumeControlState {
    /// Maximum allowable audio gain multiplier (2.0 = 200% volume boost).
    pub const MAX_VOLUME: f32 = 2.0;

    /// Constructs a new `VolumeControlState` with initial volume clamped to [0.0, MAX_VOLUME].
    pub fn new(initial_volume: f32) -> Self {
        let v = initial_volume.clamp(0.0, Self::MAX_VOLUME);
        Self {
            volume: v,
            is_muted: v == 0.0,
            unmuted_volume: if v > 0.0 { v } else { 0.5 },
        }
    }

    /// Computes the effective audio volume to send to audio sink (0.0 if muted, else volume).
    pub fn effective_volume(&self) -> f32 {
        if self.is_muted {
            0.0
        } else {
            self.volume
        }
    }

    /// Updates volume from user slider adjustment, automatically unmuting if positive.
    pub fn set_volume(&mut self, vol: f32) {
        let v = vol.clamp(0.0, Self::MAX_VOLUME);
        self.volume = v;
        if v > 0.0 {
            self.is_muted = false;
            self.unmuted_volume = v;
        } else {
            self.is_muted = true;
        }
    }

    /// Toggles mute state, restoring previous non-zero volume upon unmuting.
    pub fn toggle_mute(&mut self) {
        self.is_muted = !self.is_muted;
        if !self.is_muted && self.volume == 0.0 {
            self.volume = if self.unmuted_volume > 0.0 {
                self.unmuted_volume
            } else {
                0.5
            };
        }
    }

    /// Formats the current volume as an integer percentage string: `"80%"`.
    pub fn formatted_percentage(&self) -> String {
        format!("{}%", (self.effective_volume() * 100.0).round() as u32)
    }

    /// Returns the appropriate volume icon glyph based on state.
    pub fn glyph(&self) -> &'static str {
        if self.is_muted || self.volume == 0.0 {
            "🔇"
        } else if self.volume < 0.5 {
            "🔉"
        } else {
            "🔊"
        }
    }
}

/// Comprehensive state for bottom docked playback controls bar.
#[derive(Debug)]
pub struct ControlsBarState {
    /// 10 Hz rate-limiting seek debouncer.
    pub debouncer: SeekDebouncer,
    /// Volume and mute controller.
    pub volume: VolumeControlState,
    /// Currently selected playback speed multiplier.
    pub speed: f64,
    /// Active aspect ratio override preset.
    pub aspect_ratio: AspectRatioOverride,
    /// Active drag scrub position in milliseconds (if user is actively dragging the seekbar).
    pub drag_pts_ms: Option<u64>,
    /// Pending seek target in milliseconds and emission instant to avoid rubber-band jitter before snapshot updates.
    pub pending_seek_ms: Option<(u64, Instant)>,
    /// Hover preview timestamp in milliseconds (if mouse is hovering over seekbar).
    pub hover_pts_ms: Option<u64>,
    /// Timestamp of last user mouse activity (for fullscreen auto-hide).
    pub last_mouse_activity: Instant,
    /// Whether fullscreen mode is active.
    pub is_fullscreen: bool,
    /// Whether Mini-Player / Always-On-Top PiP mode is active (auto-hides bottom controls on idle).
    pub is_mini_player: bool,
    /// Auto-hide timeout duration (default 2.5s).
    pub autohide_delay_secs: f64,
    /// Audio configuration modal dialog.
    pub audio_dialog: AudioConfigDialog,
    /// Subtitle configuration modal dialog.
    pub subtitle_dialog: SubtitleConfigDialog,
    /// Video configuration modal dialog.
    pub video_dialog: VideoConfigDialog,
    /// Discovered container chapter markers.
    pub chapters: Vec<syncverse_demux::MediaChapter>,
    /// Active A-B repeat playback looping state.
    pub ab_repeat: AbRepeatState,
    /// Whether A-B loop handles on the seekbar are interactively draggable (disabled for watch-party clients).
    pub ab_loop_editable: bool,
    /// Whether the watch-party sidebar panel is currently expanded (lights up `💬`).
    pub sidebar_open: bool,
    /// Whether the playlist queue dialog is currently open (lights up `🎶`).
    pub playlist_open: bool,
    /// Whether the media info & codec stats dialog is currently open (lights up `ℹ️`).
    pub media_info_open: bool,
    /// Whether fullscreen presentation is active (lights up `⛶`, mirrors `is_fullscreen`).
    pub fullscreen_active: bool,
    /// Whether a subtitle track is currently active (lights up `CC` with status dot).
    pub subtitles_active: bool,
    /// Whether audio EQ, compressor, or sync delay is currently active (lights up `🎚` with status dot).
    pub audio_fx_active: bool,
    /// Whether a two-phase watch-party barrier unpause or play request is pending (shows Play spinner).
    pub barrier_pending: bool,
    /// Whether playback unpause is currently blocked by unready peers (shows amber Play tint).
    pub gate_blocked: bool,
    /// Normalized `[0.0, 1.0]` bookmark / chat timeline marker fractions rendered on the seekbar.
    pub timeline_markers: Vec<f32>,
    /// Number of tracks currently loaded in the playlist queue (controls Prev/Next enable state).
    pub playlist_len: usize,
    /// Optional hover preview thumbnail texture (`TextureId` and native dimensions) rendered above the seekbar tooltip.
    pub hover_thumbnail: Option<(egui::TextureId, egui::Vec2)>,
    /// Presentation timestamp in milliseconds corresponding to `hover_thumbnail`.
    pub hover_thumbnail_pts_ms: Option<u64>,
    /// Normalized `[0.0, 1.0]` bookmark positions and descriptive labels rendered as gold/amber pins on the seekbar.
    pub bookmark_markers: Vec<(f32, String)>,
    /// Output hovered seekbar timestamp in milliseconds so callers can request preview thumbnails asynchronously.
    pub hovered_seek_pts_ms: Option<u64>,
    /// Active background smart clip export progress `(percent 0..=100, frame_accurate)`, or `None` when idle.
    pub clip_export_progress: Option<(u8, bool)>,
    /// Compact live sleep timer readout badge (e.g. `"🌙 14:52"` or `"🌙 EOF"`), or `None` when off.
    pub sleep_timer_badge: Option<String>,
}

impl Default for ControlsBarState {
    fn default() -> Self {
        Self {
            debouncer: SeekDebouncer::default(),
            volume: VolumeControlState::default(),
            speed: 1.0,
            aspect_ratio: AspectRatioOverride::Original,
            drag_pts_ms: None,
            pending_seek_ms: None,
            hover_pts_ms: None,
            last_mouse_activity: Instant::now(),
            is_fullscreen: false,
            is_mini_player: false,
            autohide_delay_secs: 2.5,
            audio_dialog: AudioConfigDialog::default(),
            subtitle_dialog: SubtitleConfigDialog::default(),
            video_dialog: VideoConfigDialog::default(),
            chapters: Vec::new(),
            ab_repeat: AbRepeatState::default(),
            ab_loop_editable: true,
            sidebar_open: false,
            playlist_open: false,
            media_info_open: false,
            fullscreen_active: false,
            subtitles_active: false,
            audio_fx_active: false,
            barrier_pending: false,
            gate_blocked: false,
            timeline_markers: Vec::new(),
            playlist_len: 0,
            hover_thumbnail: None,
            hover_thumbnail_pts_ms: None,
            bookmark_markers: Vec::new(),
            hovered_seek_pts_ms: None,
            clip_export_progress: None,
            sleep_timer_badge: None,
        }
    }
}

impl ControlsBarState {
    /// Constructs a new `ControlsBarState`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records user interaction to reset fullscreen auto-hide timer.
    pub fn on_user_activity(&mut self, now: Instant) {
        self.last_mouse_activity = now;
    }

    /// Returns whether playback controls bar should be visible.
    ///
    /// In windowed mode: always visible.
    /// In fullscreen or Mini-Player PiP mode: visible only if recent mouse activity occurred within `autohide_delay_secs`.
    pub fn is_visible(&self, now: Instant) -> bool {
        if !self.is_fullscreen && !self.is_mini_player {
            true
        } else {
            now.saturating_duration_since(self.last_mouse_activity).as_secs_f64() < self.autohide_delay_secs
        }
    }

    /// Formats single timestamp in milliseconds to `"HH:MM:SS"`.
    pub fn format_timestamp(ms: u64) -> String {
        let sec = ms / 1000;
        let h = sec / 3600;
        let m = (sec % 3600) / 60;
        let s = sec % 60;
        format!("{:02}:{:02}:{:02}", h, m, s)
    }

    /// Opens the audio configuration dialog, synchronizing volume and mute state.
    pub fn open_audio_dialog(&mut self) {
        self.audio_dialog.volume = self.volume.volume;
        self.audio_dialog.is_muted = self.volume.is_muted;
        self.audio_dialog.open();
    }

    /// Opens the subtitle configuration dialog.
    pub fn open_subtitle_dialog(&mut self) {
        self.subtitle_dialog.open();
    }

    /// Opens the video configuration dialog, synchronizing aspect ratio and speed.
    pub fn open_video_dialog(&mut self) {
        self.video_dialog.speed = self.speed;
        self.video_dialog.aspect_ratio = self.aspect_ratio;
        self.video_dialog.open();
    }

    /// Returns true if the controls bar width is below `COMPACT_LAYOUT_THRESHOLD_PX` (< 700px).
    pub fn is_compact_layout(width: f32) -> bool {
        width < COMPACT_LAYOUT_THRESHOLD_PX
    }

    /// Returns true if the controls bar width is below `ULTRA_COMPACT_LAYOUT_THRESHOLD_PX` (< 560px).
    pub fn is_ultra_compact_layout(width: f32) -> bool {
        width < ULTRA_COMPACT_LAYOUT_THRESHOLD_PX
    }

    /// Evaluates the effective presentation timestamp in milliseconds, taking into account
    /// active dragging and pending seek smoothing with a 400ms grace period.
    pub fn effective_position_ms(&mut self, snapshot_ms: u64, now: Instant) -> u64 {
        if let Some(drag_pts) = self.drag_pts_ms {
            drag_pts
        } else if let Some((seek_target, seek_time)) = self.pending_seek_ms {
            if now.saturating_duration_since(seek_time) < std::time::Duration::from_millis(400)
                && snapshot_ms.abs_diff(seek_target) > 500
            {
                seek_target
            } else {
                self.pending_seek_ms = None;
                snapshot_ms
            }
        } else {
            snapshot_ms
        }
    }

    /// Renders any active modal dialogs (Audio, Video, Subtitle) to the UI context.
    pub fn show_dialogs(&mut self, ctx: &Context) {
        self.audio_dialog.show(ctx);
        self.subtitle_dialog.show(ctx);
        self.video_dialog.show(ctx);
    }
}

/// Actions emitted by the playback controls bar to the application coordinator.
#[derive(Debug, Clone, PartialEq)]
pub enum ControlsBarAction {
    /// Toggle Play/Pause state.
    TogglePause,
    /// Stop playback and return to PTS 0.
    Stop,
    /// Seek to target timestamp in milliseconds.
    Seek(u64),
    /// Set audio volume [0.0, 2.0].
    SetVolume(f32),
    /// Toggle audio mute.
    ToggleMute,
    /// Set playback speed ratio.
    SetSpeed(f64),
    /// Set aspect ratio override.
    SetAspectRatio(AspectRatioOverride),
    /// Cycle to next aspect ratio preset.
    CycleAspectRatio,
    /// Toggle watch-party sidebar open/closed.
    ToggleSidebar,
    /// Toggle fullscreen mode (F11).
    ToggleFullscreen,
    /// Open audio configuration modal dialog.
    OpenAudioSettings,
    /// Open subtitle configuration modal dialog.
    OpenSubtitleSettings,
    /// Open video configuration modal dialog.
    OpenVideoSettings,
    /// Jump forward to the start of the next chapter.
    NextChapter,
    /// Jump backward to the start of the current or previous chapter.
    PreviousChapter,
    /// Capture a lossless PNG screenshot of the current video frame.
    TakeScreenshot,
    /// Advance A-B repeat playback looping state machine.
    CycleAbRepeat,
    /// Clear A-B repeat playback looping immediately.
    ClearAbRepeat,
    /// Update A-B loop Point A directly from dragging the seekbar handle (ms).
    SetAbPointA(u64),
    /// Update A-B loop Point B directly from dragging the seekbar handle (ms).
    SetAbPointB(u64),
    /// Toggle playlist queue dialog window.
    TogglePlaylist,
    /// Toggle technical media and codec statistics dialog window.
    ToggleMediaInfo,
    /// Jump to previous track in playlist/folder.
    PreviousTrack,
    /// Jump to next track in playlist/folder.
    NextTrack,
    /// Export the active A-B loop interval `[start_ms, end_ms]` as a smart media clip.
    ExportAbClip {
        /// Loop start timestamp in milliseconds.
        start_ms: u64,
        /// Loop end timestamp in milliseconds.
        end_ms: u64,
        /// Whether to use frame-accurate re-encoding (`true`) or lossless keyframe stream copy (`false`).
        frame_accurate: bool,
    },
    /// Cancel an active background smart clip export immediately.
    CancelClipExport,
    /// Cancel the active sleep timer immediately (restoring volume if fading).
    CancelSleepTimer,
}

/// Modern sleek dark aesthetics palette for player controls bar.
pub mod style {
    use egui::Color32;

    /// Controls bar container background (#141417).
    pub const BAR_BACKGROUND: Color32 = Color32::from_rgb(20, 20, 23);
    /// Top border separator (#27272A).
    pub const BAR_BORDER: Color32 = Color32::from_rgb(39, 39, 42);

    /// Seekbar track background (#3F3F46).
    pub const SEEKBAR_TRACK: Color32 = Color32::from_rgb(63, 63, 70);
    /// Seekbar played progress fill (#38BDF8 Sky Blue).
    pub const SEEKBAR_PLAYED: Color32 = Color32::from_rgb(56, 189, 248);
    /// Seekbar seekhead thumb (#FFFFFF).
    pub const SEEKBAR_THUMB: Color32 = Color32::from_rgb(255, 255, 255);
    /// Seekbar seekhead outer glow.
    pub const SEEKBAR_THUMB_GLOW: Color32 = Color32::from_rgba_premultiplied(56, 189, 248, 120);

    /// Button background normal (#27272A).
    pub const BUTTON_BG: Color32 = Color32::from_rgb(39, 39, 42);

    /// Play button accent background (#0EA5E9).
    pub const PLAY_ACCENT_BG: Color32 = Color32::from_rgb(14, 165, 233);

    /// Primary foreground text (#F4F4F5).
    pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(244, 244, 245);
    /// Secondary muted text (#A1A1AA).
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(161, 161, 170);

    /// Tooltip background (#18181B with 95% opacity).
    pub const TOOLTIP_BG: Color32 = Color32::from_rgba_premultiplied(24, 24, 27, 245);
    /// Tooltip border stroke (#52525B).
    pub const TOOLTIP_BORDER: Color32 = Color32::from_rgb(82, 82, 91);
}

/// Computes the interactive drag hit-rect centered around an A-B loop marker at `ms` on `track_rect`.
pub fn compute_ab_handle_rect(track_rect: egui::Rect, ms: u64, duration_ms: u64) -> egui::Rect {
    let frac = if duration_ms > 0 {
        (ms as f64 / duration_ms as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let x = track_rect.min.x + (frac as f32 * track_rect.width());
    egui::Rect::from_center_size(
        egui::pos2(x, track_rect.center().y),
        egui::vec2(12.0, track_rect.height().max(16.0) + 4.0),
    )
}

/// Renderer for bottom docked playback controls bar.
pub struct PlaybackControlsBar;

impl PlaybackControlsBar {
    /// Renders the complete bottom docked controls bar into the given `egui::Ui`.
    pub fn show(
        ui: &mut Ui,
        snapshot: &PlayerUiSnapshot,
        state: &mut ControlsBarState,
        now: Instant,
    ) -> Vec<ControlsBarAction> {
        let mut actions = Vec::new();

        // 1. Container frame with sleek dark styling (compact horizontal margin for narrow viewports)
        egui::Frame::new()
            .fill(style::BAR_BACKGROUND)
            .stroke(Stroke::new(1.0, style::BAR_BORDER))
            .inner_margin(egui::Margin::symmetric(6, 6))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    let snapshot_ms = snapshot.media_position_pts / 1_000_000;
                    let current_ms = state.effective_position_ms(snapshot_ms, now);

                    // Top: Interactive Seekbar spanning available width
                    actions.extend(Self::render_seekbar(ui, snapshot, state, current_ms, now));

                    ui.add_space(6.0);

                    // Bottom: Transport buttons, Timecode HUD, Volume, Speed, and Toggles
                    actions.extend(Self::render_controls_row(ui, snapshot, state, current_ms));
                });
            });

        actions
    }

    /// Renders the interactive seekbar track with hover preview tooltip and debounced scrubbing.
    pub fn render_seekbar(
        ui: &mut Ui,
        snapshot: &PlayerUiSnapshot,
        state: &mut ControlsBarState,
        current_ms: u64,
        now: Instant,
    ) -> Vec<ControlsBarAction> {
        let mut actions = Vec::new();

        let duration_ms = snapshot.media_duration_pts / 1_000_000;
        let has_seekable_media = duration_ms > 0;
        let raw_playback = snapshot.playback_state & 0xFF;
        let is_seeking_or_buffering =
            raw_playback == PLAYBACK_STATE_SEEKING || raw_playback == PLAYBACK_STATE_BUFFERING;

        let sense = if has_seekable_media {
            egui::Sense::click_and_drag()
        } else {
            egui::Sense::hover()
        };
        let (rect, mut response) =
            ui.allocate_exact_size(egui::vec2(ui.available_width().max(0.0), 16.0), sense);

        if has_seekable_media {
            response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
        } else {
            response = response.on_hover_text("Load a media file to seek");
        }

        let safe_width = rect.width().max(1.0);
        let is_active = has_seekable_media && (response.hovered() || response.dragged());
        let track_height = if is_active { 8.0 } else { 4.0 };
        let y_center = rect.center().y;

        let progress_fraction = if duration_ms > 0 {
            (current_ms as f64 / duration_ms as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        response.widget_info(|| {
            egui::WidgetInfo::slider(has_seekable_media, progress_fraction, "Playback seekbar")
        });

        let painter = ui.painter();

        // Background track line (dimmed slightly when no media is loaded)
        let track_color = if has_seekable_media {
            style::SEEKBAR_TRACK
        } else {
            Color32::from_rgba_unmultiplied(63, 63, 70, 110)
        };
        painter.line_segment(
            [
                egui::pos2(rect.min.x, y_center),
                egui::pos2(rect.max.x, y_center),
            ],
            Stroke::new(track_height, track_color),
        );

        // Played progress line
        let played_x = rect.min.x + (progress_fraction as f32 * rect.width());
        if has_seekable_media && played_x > rect.min.x {
            painter.line_segment(
                [
                    egui::pos2(rect.min.x, y_center),
                    egui::pos2(played_x, y_center),
                ],
                Stroke::new(track_height, style::SEEKBAR_PLAYED),
            );
        }

        // Chapter, bookmark/chat timeline markers, and A-B repeat ticks
        if duration_ms > 0 {
            for &marker_frac in &state.timeline_markers {
                if marker_frac.is_finite() && (0.0..=1.0).contains(&marker_frac) {
                    let m_x = rect.min.x + (marker_frac * rect.width());
                    painter.line_segment(
                        [
                            egui::pos2(m_x, y_center - (track_height * 0.9)),
                            egui::pos2(m_x, y_center + (track_height * 0.9)),
                        ],
                        Stroke::new(1.5, Color32::from_rgba_unmultiplied(125, 211, 252, 210)),
                    );
                }
            }

            for chapter in &state.chapters {
                if chapter.start_ms > 0 && chapter.start_ms < duration_ms {
                    let ch_fraction = (chapter.start_ms as f64 / duration_ms as f64).clamp(0.0, 1.0);
                    let ch_x = rect.min.x + (ch_fraction as f32 * rect.width());
                    painter.line_segment(
                        [
                            egui::pos2(ch_x, y_center - (track_height * 0.85)),
                            egui::pos2(ch_x, y_center + (track_height * 0.85)),
                        ],
                        Stroke::new(1.5, egui::Color32::from_rgb(250, 204, 21)),
                    );
                }
            }

            // Gold/amber bookmark pins
            for (bm_frac, _label) in &state.bookmark_markers {
                if bm_frac.is_finite() && (0.0..=1.0).contains(bm_frac) {
                    let bm_x = rect.min.x + (*bm_frac * rect.width());
                    let stem_top = y_center - (track_height * 0.95);
                    let stem_bottom = y_center + (track_height * 0.95);
                    painter.line_segment(
                        [egui::pos2(bm_x, stem_top), egui::pos2(bm_x, stem_bottom)],
                        Stroke::new(2.0, Color32::from_rgb(245, 158, 11)),
                    );
                    let head_center = egui::pos2(bm_x, stem_top - 2.0);
                    painter.circle_filled(head_center, 3.0, Color32::from_rgb(251, 191, 36));
                    painter.circle_stroke(
                        head_center,
                        3.0,
                        Stroke::new(1.0, Color32::from_rgb(180, 83, 9)),
                    );
                }
            }

            // A-B Repeat segment and marker ticks
            if let Some(a_ms) = state.ab_repeat.point_a() {
                let a_frac = (a_ms as f64 / duration_ms as f64).clamp(0.0, 1.0);
                let a_x = rect.min.x + (a_frac as f32 * rect.width());

                // Looping span and Point B marker if active
                if let Some(b_ms) = state.ab_repeat.point_b() {
                    let b_frac = (b_ms as f64 / duration_ms as f64).clamp(0.0, 1.0);
                    let b_x = rect.min.x + (b_frac as f32 * rect.width());
                    let min_x = a_x.min(b_x);
                    let max_x = a_x.max(b_x);

                    painter.line_segment(
                        [egui::pos2(min_x, y_center), egui::pos2(max_x, y_center)],
                        Stroke::new(track_height * 1.5, Color32::from_rgb(168, 85, 247)),
                    );

                    painter.line_segment(
                        [
                            egui::pos2(b_x, y_center - (track_height * 1.3)),
                            egui::pos2(b_x, y_center + (track_height * 1.3)),
                        ],
                        Stroke::new(2.5, Color32::from_rgb(236, 72, 153)),
                    );
                }

                // Point A marker tick
                painter.line_segment(
                    [
                        egui::pos2(a_x, y_center - (track_height * 1.3)),
                        egui::pos2(a_x, y_center + (track_height * 1.3)),
                    ],
                    Stroke::new(2.5, Color32::from_rgb(74, 222, 128)),
                );

                // Interactive draggable A-B loop handles (gated by ab_loop_editable)
                if state.ab_loop_editable {
                    let a_rect = compute_ab_handle_rect(rect, a_ms, duration_ms);
                    let a_resp = ui
                        .interact(
                            a_rect,
                            ui.make_persistent_id("ab_loop_handle_a"),
                            egui::Sense::drag(),
                        )
                        .on_hover_cursor(egui::CursorIcon::ResizeHorizontal)
                        .on_hover_text(format!(
                            "A: {} (drag to adjust)",
                            ControlsBarState::format_timestamp(a_ms)
                        ));
                    if a_resp.dragged() {
                        state.on_user_activity(now);
                        if let Some(pos) = a_resp.interact_pointer_pos() {
                            let rel = ((pos.x - rect.min.x) / safe_width).clamp(0.0, 1.0);
                            let mut new_a = (rel as f64 * duration_ms as f64).round() as u64;
                            if let Some(b_ms) = state.ab_repeat.point_b() {
                                if new_a + 100 >= b_ms {
                                    new_a = b_ms.saturating_sub(100);
                                }
                            }
                            state.ab_repeat.set_point_a(new_a);
                            actions.push(ControlsBarAction::SetAbPointA(new_a));
                            a_resp.show_tooltip_text(format!(
                                "A: {}",
                                ControlsBarState::format_timestamp(new_a)
                            ));
                        }
                    }

                    if let Some(b_ms) = state.ab_repeat.point_b() {
                        let b_rect = compute_ab_handle_rect(rect, b_ms, duration_ms);
                        let b_resp = ui
                            .interact(
                                b_rect,
                                ui.make_persistent_id("ab_loop_handle_b"),
                                egui::Sense::drag(),
                            )
                            .on_hover_cursor(egui::CursorIcon::ResizeHorizontal)
                            .on_hover_text(format!(
                                "B: {} (drag to adjust)",
                                ControlsBarState::format_timestamp(b_ms)
                            ));
                        if b_resp.dragged() {
                            state.on_user_activity(now);
                            if let Some(pos) = b_resp.interact_pointer_pos() {
                                let rel = ((pos.x - rect.min.x) / safe_width).clamp(0.0, 1.0);
                                let mut new_b = (rel as f64 * duration_ms as f64).round() as u64;
                                if new_b <= a_ms + 100 {
                                    new_b = (a_ms + 100).min(duration_ms);
                                }
                                state.ab_repeat.set_point_b(new_b);
                                actions.push(ControlsBarAction::SetAbPointB(new_b));
                                b_resp.show_tooltip_text(format!(
                                    "B: {}",
                                    ControlsBarState::format_timestamp(new_b)
                                ));
                            }
                        }
                    }
                }
            }
        }

        // Seekhead thumb rendering (plus subtle pulse ring when seeking/buffering)
        if has_seekable_media {
            if is_seeking_or_buffering {
                let pulse = (ui.input(|i| i.time) * 6.0).sin().abs() as f32;
                let pulse_radius = 6.0 + pulse * 4.5;
                let pulse_alpha = (180.0 * (1.0 - pulse * 0.6)) as u8;
                painter.circle_stroke(
                    egui::pos2(played_x, y_center),
                    pulse_radius,
                    Stroke::new(1.5, Color32::from_rgba_unmultiplied(56, 189, 248, pulse_alpha)),
                );
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
            }

            if is_active {
                painter.circle_filled(
                    egui::pos2(played_x, y_center),
                    8.0,
                    style::SEEKBAR_THUMB_GLOW,
                );
                painter.circle_filled(
                    egui::pos2(played_x, y_center),
                    5.5,
                    style::SEEKBAR_THUMB,
                );
            } else {
                painter.circle_filled(
                    egui::pos2(played_x, y_center),
                    4.0,
                    style::SEEKBAR_THUMB,
                );
            }
        }

        // Hover tooltip preview (HH:MM:SS with Chapter title) & mouse wheel seek
        if response.hovered() && has_seekable_media {
            // Mouse wheel scroll to seek (±5s) - ignored if actively dragging to prevent conflicts
            let is_dragging = response.dragged() || state.drag_pts_ms.is_some();
            if !is_dragging {
                let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
                if scroll_y.abs() >= 2.0 {
                    state.on_user_activity(now);
                    let step_ms: i64 = if scroll_y > 0.0 { 5_000 } else { -5_000 };
                    let target_pts = (current_ms as i64 + step_ms).clamp(0, duration_ms as i64) as u64;
                    state.pending_seek_ms = Some((target_pts, now));
                    actions.push(ControlsBarAction::Seek(target_pts));
                }
            }

            if let Some(mouse_pos) = response.hover_pos() {
                let rel_x = ((mouse_pos.x - rect.min.x) / safe_width).clamp(0.0, 1.0);
                let hover_pts = (rel_x as f64 * duration_ms as f64).round() as u64;
                state.hover_pts_ms = Some(hover_pts);
                state.hovered_seek_pts_ms = Some(hover_pts);

                let active_chapter = state
                    .chapters
                    .iter()
                    .find(|c| hover_pts >= c.start_ms && hover_pts <= c.end_ms);

                // Detect nearby gold/amber bookmark pin within ~8px (clamped fraction)
                let pin_hit_threshold = (8.0 / safe_width).clamp(0.004, 0.025);
                let nearby_bookmark = state
                    .bookmark_markers
                    .iter()
                    .filter(|(frac, _)| frac.is_finite() && (0.0..=1.0).contains(frac))
                    .filter_map(|(frac, label)| {
                        let dist = (*frac - rel_x).abs();
                        if dist <= pin_hit_threshold {
                            let display = if label.trim().is_empty() {
                                "Bookmark"
                            } else {
                                label.trim()
                            };
                            Some((dist, display))
                        } else {
                            None
                        }
                    })
                    .min_by(|a, b| a.0.total_cmp(&b.0))
                    .map(|(_, label)| label);

                let ts_str = ControlsBarState::format_timestamp(hover_pts);
                let tooltip_text = match (active_chapter, nearby_bookmark) {
                    (Some(ch), Some(bm)) => format!("{ts_str} — 📌 {}\n🔖 {bm}", ch.title),
                    (Some(ch), None) => format!("{ts_str} — 📌 {}", ch.title),
                    (None, Some(bm)) => format!("{ts_str} — 🔖 {bm}"),
                    (None, None) => ts_str,
                };

                const PREVIEW_THUMB_W: f32 = 160.0;
                const PREVIEW_THUMB_H: f32 = 90.0;

                let has_thumb = state.hover_thumbnail.is_some();
                let tooltip_font = FontId::monospace(12.0);
                let max_tooltip_text_w = (rect.width() - 24.0).max(PREVIEW_THUMB_W);
                let galley = ui.painter().layout(
                    tooltip_text.clone(),
                    tooltip_font.clone(),
                    style::TEXT_PRIMARY,
                    max_tooltip_text_w,
                );
                let pad = egui::vec2(8.0, 5.0);
                let text_box_size = galley.size() + pad * 2.0;
                let popup_size = if has_thumb {
                    egui::vec2(
                        text_box_size.x.max(PREVIEW_THUMB_W + 12.0),
                        text_box_size.y + PREVIEW_THUMB_H + 10.0,
                    )
                } else {
                    text_box_size
                };

                // Clamp tooltip horizontally within [rect.left(), rect.right()] so 00:00:00 and EOF never clip.
                let min_x = rect.left();
                let max_x = (rect.right() - popup_size.x).max(min_x);
                let clamped_x = (mouse_pos.x - popup_size.x * 0.5).clamp(min_x, max_x);
                let content_rect = ui.ctx().content_rect();
                let clamped_y = (rect.top() - popup_size.y - 6.0).max(content_rect.top() + 4.0);

                egui::Area::new(ui.make_persistent_id("seekbar_hover_tooltip"))
                    .order(egui::Order::Tooltip)
                    .fixed_pos(egui::pos2(clamped_x, clamped_y))
                    .constrain_to(content_rect)
                    .interactable(false)
                    .show(ui.ctx(), |ui| {
                        ui.vertical_centered(|ui| {
                            if let Some((tex_id, tex_size)) = state.hover_thumbnail {
                                egui::Frame::new()
                                    .fill(Color32::from_rgb(9, 9, 11))
                                    .stroke(Stroke::new(1.0, style::TOOLTIP_BORDER))
                                    .corner_radius(egui::CornerRadius::same(6))
                                    .inner_margin(egui::Margin::same(2))
                                    .show(ui, |ui| {
                                        let frame_size = egui::vec2(PREVIEW_THUMB_W, PREVIEW_THUMB_H);
                                        let (thumb_rect, _) =
                                            ui.allocate_exact_size(frame_size, egui::Sense::hover());
                                        let img_rect = if tex_size.x > 0.0
                                            && tex_size.y > 0.0
                                            && tex_size.x.is_finite()
                                            && tex_size.y.is_finite()
                                        {
                                            let src_aspect = tex_size.x / tex_size.y;
                                            let dst_aspect = PREVIEW_THUMB_W / PREVIEW_THUMB_H;
                                            let fitted = if src_aspect > dst_aspect {
                                                egui::vec2(PREVIEW_THUMB_W, PREVIEW_THUMB_W / src_aspect)
                                            } else {
                                                egui::vec2(PREVIEW_THUMB_H * src_aspect, PREVIEW_THUMB_H)
                                            };
                                            egui::Rect::from_center_size(thumb_rect.center(), fitted)
                                        } else {
                                            thumb_rect
                                        };
                                        ui.painter().rect_filled(
                                            thumb_rect,
                                            egui::CornerRadius::same(4),
                                            Color32::from_rgb(9, 9, 11),
                                        );
                                        ui.painter().image(
                                            tex_id,
                                            img_rect,
                                            egui::Rect::from_min_max(
                                                egui::pos2(0.0, 0.0),
                                                egui::pos2(1.0, 1.0),
                                            ),
                                            Color32::WHITE,
                                        );
                                    });
                                ui.add_space(4.0);
                            }

                            egui::Frame::new()
                                .fill(style::TOOLTIP_BG)
                                .stroke(Stroke::new(1.0, style::TOOLTIP_BORDER))
                                .corner_radius(egui::CornerRadius::same(4))
                                .inner_margin(egui::Margin::symmetric(8, 5))
                                .show(ui, |ui| {
                                    ui.set_max_width(max_tooltip_text_w);
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(tooltip_text)
                                                .font(tooltip_font)
                                                .color(style::TEXT_PRIMARY),
                                        )
                                        .wrap(),
                                    );
                                });
                        });
                    });
            }
        } else {
            state.hover_pts_ms = None;
            state.hovered_seek_pts_ms = None;
        }

        // Focus-loss seekbar drag guard: if the window loses OS focus (e.g. Alt-Tab)
        // mid-scrub, commit and release the active drag cleanly so it never gets stuck.
        if !ui.ctx().input(|i| i.focused) {
            if let Some(drag_pts) = state.drag_pts_ms.take() {
                if has_seekable_media {
                    let final_pts = state.debouncer.on_release_instant(drag_pts, now);
                    state.pending_seek_ms = Some((final_pts, now));
                    actions.push(ControlsBarAction::Seek(final_pts));
                }
            }
            state.hover_pts_ms = None;
            state.hovered_seek_pts_ms = None;
            return actions;
        }

        // Drag scrubbing (10 Hz debounced)
        if response.dragged() && has_seekable_media {
            state.on_user_activity(now);
            if let Some(mouse_pos) = response.interact_pointer_pos() {
                let rel_x = ((mouse_pos.x - rect.min.x) / safe_width).clamp(0.0, 1.0);
                let target_pts = (rel_x as f64 * duration_ms as f64).round() as u64;
                state.drag_pts_ms = Some(target_pts);

                if let Some(debounced_pts) = state.debouncer.on_drag_instant(target_pts, now) {
                    actions.push(ControlsBarAction::Seek(debounced_pts));
                }
            }
        }

        // Drag release (Authoritative final seek)
        if response.drag_stopped() && has_seekable_media {
            state.on_user_activity(now);
            if let Some(drag_pts) = state.drag_pts_ms.take() {
                let final_pts = state.debouncer.on_release_instant(drag_pts, now);
                state.pending_seek_ms = Some((final_pts, now));
                actions.push(ControlsBarAction::Seek(final_pts));
            }
        } else if response.clicked() && has_seekable_media {
            // Click-to-seek (guarded by else-if so it does not trigger on drag release)
            state.on_user_activity(now);
            if let Some(mouse_pos) = response.interact_pointer_pos() {
                let rel_x = ((mouse_pos.x - rect.min.x) / safe_width).clamp(0.0, 1.0);
                let target_pts = (rel_x as f64 * duration_ms as f64).round() as u64;
                state.pending_seek_ms = Some((target_pts, now));
                actions.push(ControlsBarAction::Seek(target_pts));
            }
        }

        actions
    }

    /// Formats compact current-only timecode (`MM:SS`, or `HH:MM:SS` if >= 1 hour) for ultra-narrow bars.
    fn format_compact_timecode(ms: u64) -> String {
        let total_sec = ms / 1000;
        if total_sec >= 3600 {
            ControlsBarState::format_timestamp(ms)
        } else {
            let m = total_sec / 60;
            let s = total_sec % 60;
            format!("{:02}:{:02}", m, s)
        }
    }

    /// Formats compact dual timecode (`MM:SS / MM:SS`, upgrading to `HH:MM:SS` when >= 1 hour).
    fn format_compact_dual_timecode(current_ms: u64, duration_ms: u64) -> String {
        format!(
            "{} / {}",
            Self::format_compact_timecode(current_ms),
            Self::format_compact_timecode(duration_ms)
        )
    }

    /// Renders a uniform tactile dark icon button via [`theme::control_button_styled`].
    fn icon_button(
        ui: &mut Ui,
        label: RichText,
        state: ControlButtonState,
        accent: ControlAccent,
        indicator_dot: bool,
        hover_text: &str,
    ) -> egui::Response {
        theme::control_button_styled(
            ui,
            label,
            Vec2::new(28.0, 28.0),
            state,
            accent,
            false,
            indicator_dot,
            hover_text,
        )
    }

    /// Renders the horizontal controls row: strictly partitioned left transport group and
    /// width-budgeted right settings group with progressive folding into a `⋯` popover menu.
    fn render_controls_row(
        ui: &mut Ui,
        snapshot: &PlayerUiSnapshot,
        state: &mut ControlsBarState,
        current_ms: u64,
    ) -> Vec<ControlsBarAction> {
        let (actions, _bounds) =
            Self::render_controls_row_with_bounds(ui, snapshot, state, current_ms);
        actions
    }

    /// Renders the controls row and returns layout bounds for deterministic non-overlap verification.
    fn render_controls_row_with_bounds(
        ui: &mut Ui,
        snapshot: &PlayerUiSnapshot,
        state: &mut ControlsBarState,
        current_ms: u64,
    ) -> (Vec<ControlsBarAction>, ControlsRowBounds) {
        let mut actions = Vec::new();
        let bar_width = ui.available_width().max(0.0);
        let is_compact = ControlsBarState::is_compact_layout(bar_width);
        let spacing = if bar_width < 480.0 {
            4.0
        } else if bar_width < 820.0 {
            6.0
        } else {
            8.0
        };

        let row_height = 34.0;
        let (_row_id, row_rect) = ui.allocate_space(Vec2::new(bar_width, row_height));

        // Decode low byte playback state cleanly (0=Paused, 1=Playing, 2=Seeking, 3=Buffering)
        let raw_playback = snapshot.playback_state & 0xFF;
        let is_playing = raw_playback == PLAYBACK_STATE_PLAYING;
        let is_seeking = raw_playback == PLAYBACK_STATE_SEEKING;
        let is_buffering = raw_playback == PLAYBACK_STATE_BUFFERING;
        let is_pending = state.barrier_pending || is_seeking || is_buffering;
        let is_gate_blocked = state.gate_blocked || snapshot.is_gate_blocked();
        let duration_ms = snapshot.media_duration_pts / 1_000_000;
        let has_media = duration_ms > 0 || current_ms > 0 || raw_playback != PLAYBACK_STATE_PAUSED;

        // Always reserve space for the `⋯` overflow button on the right before placing optional left controls.
        let min_right_reserve = if bar_width >= 76.0 { 36.0 } else { 0.0 };
        let left_max_right = (row_rect.right() - min_right_reserve).max(row_rect.left());
        let left_rect = egui::Rect::from_min_max(
            row_rect.min,
            egui::pos2(left_max_right, row_rect.bottom()),
        );

        // 1. Left transport group inside left_rect (clipped so `⋯` is ALWAYS reserved first)
        let mut left_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(left_rect)
                .layout(Layout::left_to_right(egui::Align::Center)),
        );
        left_ui.spacing_mut().item_spacing = egui::vec2(spacing, 0.0);
        left_ui.set_clip_rect(left_rect.intersect(ui.clip_rect()));

        // Play / Pause Button (tactile accent, pending spinner during barrier/seeking/buffering, amber when gate-blocked)
        let (play_label, play_state, play_accent, play_tooltip) = if is_pending {
            let tip = if state.barrier_pending {
                "Syncing start with peers..."
            } else if is_seeking {
                "Seeking..."
            } else {
                "Buffering..."
            };
            ("", ControlButtonState::Pending, ControlAccent::Sky, tip)
        } else if is_gate_blocked && !is_playing {
            (
                "▶",
                ControlButtonState::Active,
                ControlAccent::Amber,
                "Waiting on unready peers (Space / Force Play)",
            )
        } else if is_playing {
            (
                "⏸",
                ControlButtonState::Idle,
                ControlAccent::Sky,
                "Pause (Space)",
            )
        } else {
            (
                "▶",
                ControlButtonState::Idle,
                ControlAccent::PrimarySolid,
                "Play (Space)",
            )
        };

        if theme::control_button_styled(
            &mut left_ui,
            RichText::new(play_label)
                .size(16.0)
                .color(style::TEXT_PRIMARY),
            Vec2::new(36.0, 32.0),
            play_state,
            play_accent,
            is_playing,
            false,
            play_tooltip,
        )
        .clicked()
        {
            actions.push(ControlsBarAction::TogglePause);
        }

        // Stop Button: hidden below 150px so `⋯` is always reserved first; disabled when no media loaded
        if bar_width >= 150.0 {
            let stop_state = if has_media {
                ControlButtonState::Idle
            } else {
                ControlButtonState::Disabled("No media loaded")
            };
            if theme::control_button_styled(
                &mut left_ui,
                RichText::new("⏹")
                    .size(14.0)
                    .color(style::TEXT_PRIMARY),
                Vec2::new(32.0, 32.0),
                stop_state,
                ControlAccent::Sky,
                true,
                false,
                "Stop Playback (returns to 00:00:00)",
            )
            .clicked()
            {
                actions.push(ControlsBarAction::Stop);
            }
        }

        // Previous / Next Track buttons at >= 560px (monotonic progression eliminates the 420px jump)
        let track_disabled_reason = if state.playlist_len == 0 {
            Some("No tracks in playlist")
        } else if state.playlist_len == 1 {
            Some("Only one track in playlist")
        } else {
            None
        };
        if bar_width >= ULTRA_COMPACT_LAYOUT_THRESHOLD_PX {
            let track_state = match track_disabled_reason {
                Some(reason) => ControlButtonState::Disabled(reason),
                None => ControlButtonState::Idle,
            };

            if theme::control_button_styled(
                &mut left_ui,
                RichText::new("⏮")
                    .size(13.0)
                    .color(style::TEXT_PRIMARY),
                Vec2::new(26.0, 32.0),
                track_state,
                ControlAccent::Sky,
                true,
                false,
                "Previous File / Track (P)",
            )
            .clicked()
            {
                actions.push(ControlsBarAction::PreviousTrack);
            }

            if theme::control_button_styled(
                &mut left_ui,
                RichText::new("⏭")
                    .size(13.0)
                    .color(style::TEXT_PRIMARY),
                Vec2::new(26.0, 32.0),
                track_state,
                ControlAccent::Sky,
                true,
                false,
                "Next File / Track (N)",
            )
            .clicked()
            {
                actions.push(ControlsBarAction::NextTrack);
            }
        }

        // Compact A-B Repeat pill on left at >= 700px (!is_compact)
        let ab_inline_on_left = !is_compact;
        if ab_inline_on_left {
            let (ab_label, ab_color, ab_active) = match state.ab_repeat {
                AbRepeatState::Disabled => (
                    if bar_width >= 820.0 { "🔁 A-B" } else { "🔁" },
                    style::TEXT_SECONDARY,
                    false,
                ),
                AbRepeatState::PointASet(_) => ("A➔...", Color32::from_rgb(74, 222, 128), true),
                AbRepeatState::Active { .. } => ("A⇄B", Color32::from_rgb(168, 85, 247), true),
            };
            let ab_min_w = if bar_width >= 820.0 { 44.0 } else { 30.0 };
            let ab_state = if duration_ms == 0 {
                ControlButtonState::Disabled("Load a media file to use A-B repeat")
            } else if ab_active {
                ControlButtonState::Active
            } else {
                ControlButtonState::Idle
            };
            let ab_tip = format!(
                "{} (R / Shift+L — Left-click: cycle, Right-click: clear)",
                state.ab_repeat.status_text()
            );

            let resp = theme::control_button_styled(
                &mut left_ui,
                RichText::new(ab_label)
                    .size(11.0)
                    .strong()
                    .color(ab_color),
                Vec2::new(ab_min_w, 32.0),
                ab_state,
                ControlAccent::Sky,
                true,
                false,
                &ab_tip,
            );
            if resp.clicked() {
                actions.push(ControlsBarAction::CycleAbRepeat);
            } else if resp.secondary_clicked() && duration_ms > 0 {
                actions.push(ControlsBarAction::ClearAbRepeat);
            }

            // 1-Click A-B Loop Clip Export / Live Progress & Cancel pill
            if let Some((pct, accurate)) = state.clip_export_progress {
                let mode_tag = if accurate { "Accurate" } else { "Lossless" };
                let cancel_tip = format!(
                    "Exporting {mode_tag} clip ({pct}%) — click to cancel"
                );
                let cancel_resp = theme::control_button_styled(
                    &mut left_ui,
                    RichText::new(format!("✂ {pct}% ✖"))
                        .size(11.0)
                        .strong()
                        .color(Color32::from_rgb(250, 204, 21)),
                    Vec2::new(68.0, 32.0),
                    ControlButtonState::Active,
                    ControlAccent::Amber,
                    true,
                    false,
                    &cancel_tip,
                );
                if cancel_resp.clicked() {
                    actions.push(ControlsBarAction::CancelClipExport);
                }
            } else if let AbRepeatState::Active { a_ms, b_ms } = state.ab_repeat {
                if duration_ms > 0 && b_ms > a_ms {
                    let clip_tip = format!(
                        "Export A–B loop ({} – {}) as clip\nLeft-click: Instant lossless · Shift+Click / Right-click: Frame-accurate",
                        ControlsBarState::format_timestamp(a_ms),
                        ControlsBarState::format_timestamp(b_ms),
                    );
                    let clip_resp = theme::control_button_styled(
                        &mut left_ui,
                        RichText::new("✂ Clip A–B")
                            .size(11.0)
                            .strong()
                            .color(Color32::from_rgb(125, 211, 252)),
                        Vec2::new(72.0, 32.0),
                        ControlButtonState::Idle,
                        ControlAccent::Sky,
                        false,
                        false,
                        &clip_tip,
                    );
                    if clip_resp.clicked() {
                        let shift_held = left_ui.input(|i| i.modifiers.shift);
                        actions.push(ControlsBarAction::ExportAbClip {
                            start_ms: a_ms,
                            end_ms: b_ms,
                            frame_accurate: shift_held,
                        });
                    } else if clip_resp.secondary_clicked() {
                        actions.push(ControlsBarAction::ExportAbClip {
                            start_ms: a_ms,
                            end_ms: b_ms,
                            frame_accurate: true,
                        });
                    }
                }
            }
        }

        // Monotonic Timecode HUD: hidden < 115px, MM:SS < 360px, MM:SS / MM:SS < 560px, full HH:MM:SS >= 560px
        if bar_width >= 115.0 {
            let (timecode_str, tc_size) = if bar_width < 360.0 {
                (Self::format_compact_timecode(current_ms), 12.0)
            } else if bar_width < ULTRA_COMPACT_LAYOUT_THRESHOLD_PX {
                (
                    Self::format_compact_dual_timecode(current_ms, duration_ms),
                    12.0,
                )
            } else {
                (format_timecode_hud(current_ms, duration_ms), 13.0)
            };

            left_ui.add(egui::Label::new(
                RichText::new(timecode_str)
                    .monospace()
                    .size(tc_size)
                    .color(style::TEXT_PRIMARY),
            ));
        }

        if !state.chapters.is_empty() && !is_compact {
            let active_idx = state.chapters.iter().enumerate().rev().find(|(_, ch)| current_ms >= ch.start_ms).map(|(i, _)| i);
            let menu_resp = left_ui.menu_button(
                RichText::new("📑").size(13.0).color(style::TEXT_PRIMARY),
                |ui| {
                    ui.set_min_width(220.0);
                    ui.label(RichText::new("Chapters").strong().small().color(style::TEXT_SECONDARY));
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("controls_chapters_popup_scroll")
                        .max_height(260.0)
                        .show(ui, |ui| {
                            for (idx, ch) in state.chapters.iter().enumerate() {
                                let is_active = active_idx == Some(idx);
                                let ts = ControlsBarState::format_timestamp(ch.start_ms);
                                let label = format!("{ts}  {}", ch.title);
                                if ui.selectable_label(is_active, label).clicked() {
                                    state.pending_seek_ms = Some((ch.start_ms, Instant::now()));
                                    actions.push(ControlsBarAction::Seek(ch.start_ms));
                                    ui.close();
                                }
                            }
                        });
                },
            );
            menu_resp.response.on_hover_text("Select Chapter");
        }

        if let Some(ref badge) = state.sleep_timer_badge {
            if bar_width >= 420.0 && left_ui.available_width() >= 76.0 {
                let badge_resp = theme::control_button_styled(
                    &mut left_ui,
                    RichText::new(badge)
                        .monospace()
                        .size(11.0)
                        .strong()
                        .color(Color32::from_rgb(199, 210, 254)),
                    Vec2::new(66.0, 28.0),
                    ControlButtonState::Active,
                    ControlAccent::Sky,
                    true,
                    false,
                    "Sleep Timer active — click to cancel",
                );
                if badge_resp.clicked() {
                    actions.push(ControlsBarAction::CancelSleepTimer);
                }
            }
        }

        // 2. Measure exact left boundary and allocate strictly bounded right sub-UI
        let left_end_x = left_ui.min_rect().right().min(left_max_right);
        let gap = if bar_width < 180.0 { 4.0 } else { 8.0 };
        let right_start_x = (left_end_x + gap).min(row_rect.right());
        let remaining_w = (row_rect.right() - right_start_x).max(0.0);

        let right_rect = egui::Rect::from_min_max(
            egui::pos2(right_start_x, row_rect.top()),
            egui::pos2(row_rect.right(), row_rect.bottom()),
        );

        let mut right_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(right_rect)
                .layout(Layout::right_to_left(egui::Align::Center)),
        );
        right_ui.spacing_mut().item_spacing = egui::vec2(spacing, 0.0);
        right_ui.set_clip_rect(right_rect.intersect(ui.clip_rect()));

        // 3. Width-budgeted progressive folding for right-side controls
        let plan = RightControlsPlan::compute(bar_width, remaining_w, spacing, is_compact);

        let is_fullscreen_active = state.is_fullscreen || state.fullscreen_active;
        if plan.show_fullscreen {
            let fs_label = if is_fullscreen_active { "🗗" } else { "⛶" };
            let fs_state = if is_fullscreen_active {
                ControlButtonState::Active
            } else {
                ControlButtonState::Idle
            };
            if Self::icon_button(
                &mut right_ui,
                RichText::new(fs_label).size(14.0).color(if is_fullscreen_active {
                    style::SEEKBAR_PLAYED
                } else {
                    style::TEXT_PRIMARY
                }),
                fs_state,
                ControlAccent::Sky,
                false,
                "Toggle Fullscreen (F / F11 / Double-Click)",
            )
            .clicked()
            {
                actions.push(ControlsBarAction::ToggleFullscreen);
            }
        }

        if plan.show_more_menu {
            let has_folded_active = (!plan.show_speed && (state.speed - 1.0).abs() > 0.01)
                || (!plan.show_aspect && state.aspect_ratio != AspectRatioOverride::Original)
                || (!plan.show_mute && (state.volume.is_muted || state.volume.volume == 0.0))
                || (!ab_inline_on_left && !matches!(state.ab_repeat, AbRepeatState::Disabled))
                || (!plan.show_sidebar && state.sidebar_open)
                || (!plan.show_playlist && state.playlist_open)
                || (!plan.show_info_screenshot && state.media_info_open)
                || (!plan.show_fullscreen && is_fullscreen_active)
                || (!plan.show_cc_video
                    && (state.subtitles_active
                        || state.subtitle_dialog.is_open
                        || state.video_dialog.is_open))
                || (!plan.show_audio && (state.audio_fx_active || state.audio_dialog.is_open));

            let content_h = right_ui.ctx().content_rect().height();
            let menu_max_h = (content_h - 100.0).max(120.0);

            let menu_resp = right_ui
                .scope(|ui| {
                    let visuals = ui.visuals_mut();
                    visuals.interact_cursor = Some(egui::CursorIcon::PointingHand);
                    if has_folded_active {
                        visuals.widgets.inactive.weak_bg_fill = theme::ACCENT_SKY_TINT;
                        visuals.widgets.inactive.bg_stroke =
                            Stroke::new(1.0, Color32::from_rgba_unmultiplied(56, 189, 248, 128));
                    } else {
                        visuals.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
                        visuals.widgets.inactive.bg_stroke = Stroke::NONE;
                    }
                    visuals.widgets.hovered.weak_bg_fill = theme::SURFACE_HOVERED;
                    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, theme::BORDER_HOVERED);
                    visuals.widgets.active.weak_bg_fill = theme::SURFACE_PRESSED;
                    visuals.widgets.active.bg_stroke = Stroke::new(1.0, theme::ACCENT_SKY);

                    ui.menu_button(
                        RichText::new("⋯")
                            .size(15.0)
                            .strong()
                            .color(if has_folded_active {
                                style::SEEKBAR_PLAYED
                            } else {
                                style::TEXT_PRIMARY
                            }),
                        |ui| {
                            ui.set_min_width(215.0);
                            egui::ScrollArea::vertical()
                                .id_salt("controls_overflow_menu_scroll")
                                .max_height(menu_max_h)
                                .show(ui, |ui| {
                                    Self::render_overflow_menu(
                                        ui,
                                        state,
                                        &plan,
                                        has_media,
                                        duration_ms,
                                        track_disabled_reason,
                                        &mut actions,
                                    );
                                });
                        },
                    )
                })
                .inner;

            if has_folded_active {
                let dot_pos = egui::pos2(
                    menu_resp.response.rect.right() - 4.0,
                    menu_resp.response.rect.top() + 4.0,
                );
                right_ui.painter().circle_filled(dot_pos, 2.5, theme::ACCENT_SKY);
            }
            menu_resp.response.on_hover_text(if has_folded_active {
                "More Controls (active settings inside)"
            } else {
                "More Controls"
            });
        }

        if plan.show_info_screenshot {
            let shot_state = if has_media {
                ControlButtonState::Idle
            } else {
                ControlButtonState::Disabled("Load a media file to take a screenshot")
            };
            if Self::icon_button(
                &mut right_ui,
                RichText::new("📸").size(14.0).color(style::TEXT_PRIMARY),
                shot_state,
                ControlAccent::Sky,
                false,
                "Take Lossless Screenshot (F8 / Ctrl+S)",
            )
            .clicked()
            {
                actions.push(ControlsBarAction::TakeScreenshot);
            }
        }

        if plan.show_sidebar {
            let sb_state = if state.sidebar_open {
                ControlButtonState::Active
            } else {
                ControlButtonState::Idle
            };
            if Self::icon_button(
                &mut right_ui,
                RichText::new("💬").size(14.0).color(if state.sidebar_open {
                    style::SEEKBAR_PLAYED
                } else {
                    style::TEXT_PRIMARY
                }),
                sb_state,
                ControlAccent::Sky,
                false,
                "Toggle Watch-Party Chat & Member Panel",
            )
            .clicked()
            {
                actions.push(ControlsBarAction::ToggleSidebar);
            }
        }

        if plan.show_playlist {
            let pl_state = if state.playlist_open {
                ControlButtonState::Active
            } else {
                ControlButtonState::Idle
            };
            if Self::icon_button(
                &mut right_ui,
                RichText::new("🎶").size(14.0).color(if state.playlist_open {
                    style::SEEKBAR_PLAYED
                } else {
                    style::TEXT_PRIMARY
                }),
                pl_state,
                ControlAccent::Sky,
                false,
                "Playlist Queue (Ctrl+L)",
            )
            .clicked()
            {
                actions.push(ControlsBarAction::TogglePlaylist);
            }
        }

        if plan.show_info_screenshot {
            let info_state = if state.media_info_open {
                ControlButtonState::Active
            } else {
                ControlButtonState::Idle
            };
            if Self::icon_button(
                &mut right_ui,
                RichText::new("ℹ️").size(14.0).color(if state.media_info_open {
                    style::SEEKBAR_PLAYED
                } else {
                    style::TEXT_PRIMARY
                }),
                info_state,
                ControlAccent::Sky,
                false,
                "Media Information & Codec Statistics (Ctrl+J)",
            )
            .clicked()
            {
                actions.push(ControlsBarAction::ToggleMediaInfo);
            }
        }

        if plan.show_cc_video {
            right_ui.separator();

            let video_active = state.video_dialog.is_open;
            if Self::icon_button(
                &mut right_ui,
                RichText::new("🎬").size(13.0).color(if video_active {
                    style::SEEKBAR_PLAYED
                } else {
                    style::TEXT_PRIMARY
                }),
                if video_active {
                    ControlButtonState::Active
                } else {
                    ControlButtonState::Idle
                },
                ControlAccent::Sky,
                false,
                "Video Settings (Aspect Ratio, Playback Speed, Stream Info)",
            )
            .clicked()
            {
                state.video_dialog.is_open = !state.video_dialog.is_open;
                if state.video_dialog.is_open {
                    state.video_dialog.speed = state.speed;
                    state.video_dialog.aspect_ratio = state.aspect_ratio;
                }
                actions.push(ControlsBarAction::OpenVideoSettings);
            }

            let sub_highlighted = state.subtitle_dialog.is_open || state.subtitles_active;
            if Self::icon_button(
                &mut right_ui,
                RichText::new("CC")
                    .strong()
                    .size(12.0)
                    .color(if sub_highlighted {
                        style::SEEKBAR_PLAYED
                    } else {
                        style::TEXT_PRIMARY
                    }),
                if sub_highlighted {
                    ControlButtonState::Active
                } else {
                    ControlButtonState::Idle
                },
                ControlAccent::Sky,
                state.subtitles_active,
                "Subtitle Settings (Tracks, External Subtitles, Sync Offset)",
            )
            .clicked()
            {
                state.subtitle_dialog.is_open = !state.subtitle_dialog.is_open;
                actions.push(ControlsBarAction::OpenSubtitleSettings);
            }
        }

        if plan.show_audio {
            let audio_highlighted = state.audio_dialog.is_open || state.audio_fx_active;
            if Self::icon_button(
                &mut right_ui,
                RichText::new("🎚").size(13.0).color(if audio_highlighted {
                    style::SEEKBAR_PLAYED
                } else {
                    style::TEXT_PRIMARY
                }),
                if audio_highlighted {
                    ControlButtonState::Active
                } else {
                    ControlButtonState::Idle
                },
                ControlAccent::Sky,
                state.audio_fx_active,
                "Audio Settings (Track Selection, Volume, Sync Delay)",
            )
            .clicked()
            {
                state.audio_dialog.is_open = !state.audio_dialog.is_open;
                if state.audio_dialog.is_open {
                    state.audio_dialog.volume = state.volume.volume;
                    state.audio_dialog.is_muted = state.volume.is_muted;
                }
                actions.push(ControlsBarAction::OpenAudioSettings);
            }
        }

        if plan.show_aspect {
            right_ui.separator();

            let aspect_short = match state.aspect_ratio {
                AspectRatioOverride::FillStretch => "Fill",
                other => other.display_name(),
            };
            let aspect_non_default = state.aspect_ratio != AspectRatioOverride::Original;
            let aspect_label = format!("📐 {}", aspect_short);
            egui::ComboBox::from_id_salt("aspect_ratio_selector")
                .selected_text(RichText::new(aspect_label).size(12.0).color(
                    if aspect_non_default {
                        style::SEEKBAR_PLAYED
                    } else {
                        style::TEXT_PRIMARY
                    },
                ))
                .width(88.0)
                .show_ui(&mut right_ui, |ui| {
                    for &ar in &AspectRatioOverride::ALL {
                        let is_selected = state.aspect_ratio == ar;
                        if ui.selectable_label(is_selected, ar.display_name()).clicked() {
                            state.aspect_ratio = ar;
                            actions.push(ControlsBarAction::SetAspectRatio(ar));
                        }
                    }
                });
        }

        if plan.show_speed {
            right_ui.separator();

            let speed_non_default = (state.speed - 1.0).abs() > 0.01;
            let speed_label = format!("{:.2}x", state.speed);
            egui::ComboBox::from_id_salt("playback_speed_selector")
                .selected_text(
                    RichText::new(speed_label)
                        .monospace()
                        .size(12.0)
                        .color(if speed_non_default {
                            style::SEEKBAR_PLAYED
                        } else {
                            style::TEXT_PRIMARY
                        }),
                )
                .width(68.0)
                .show_ui(&mut right_ui, |ui| {
                    for &spd in &SUPPORTED_SPEEDS {
                        let label = format!("{:.2}x", spd);
                        let is_selected = (state.speed - spd).abs() < 0.01;
                        if ui.selectable_label(is_selected, label).clicked() {
                            state.speed = spd;
                            actions.push(ControlsBarAction::SetSpeed(spd));
                        }
                    }
                });
        }

        if plan.show_volume_slider {
            if plan.show_volume_separator {
                right_ui.separator();
            }

            if plan.show_volume_pct {
                let vol_color = if state.volume.volume > 1.0 {
                    Color32::from_rgb(251, 146, 60)
                } else {
                    style::TEXT_SECONDARY
                };
                right_ui.add(
                    egui::Label::new(
                        RichText::new(state.volume.formatted_percentage())
                            .monospace()
                            .size(12.0)
                            .color(vol_color),
                    ),
                );
            }

            let mut vol = state.volume.volume;
            let slider = egui::Slider::new(&mut vol, 0.0..=VolumeControlState::MAX_VOLUME)
                .show_value(false)
                .trailing_fill(true);
            let mut slider_resp = right_ui.add_sized(Vec2::new(plan.slider_width, 16.0), slider);
            if !plan.show_volume_pct {
                slider_resp = slider_resp
                    .on_hover_text(format!("Volume: {}", state.volume.formatted_percentage()));
            }
            if slider_resp.changed() {
                state.volume.set_volume(vol);
                actions.push(ControlsBarAction::SetVolume(state.volume.effective_volume()));
            } else if slider_resp.hovered() {
                let scroll_y = right_ui.input(|i| i.smooth_scroll_delta.y);
                if scroll_y >= 2.0 {
                    let new_vol = (state.volume.volume + 0.05).min(VolumeControlState::MAX_VOLUME);
                    state.volume.set_volume(new_vol);
                    actions.push(ControlsBarAction::SetVolume(state.volume.effective_volume()));
                } else if scroll_y <= -2.0 {
                    let new_vol = (state.volume.volume - 0.05).max(0.0);
                    state.volume.set_volume(new_vol);
                    actions.push(ControlsBarAction::SetVolume(state.volume.effective_volume()));
                }
            }
        }

        if plan.show_mute {
            let is_muted = state.volume.is_muted || state.volume.volume == 0.0;
            if Self::icon_button(
                &mut right_ui,
                RichText::new(state.volume.glyph())
                    .font(FontId::proportional(14.0))
                    .color(if is_muted {
                        theme::ACCENT_RED
                    } else {
                        style::TEXT_PRIMARY
                    }),
                if is_muted {
                    ControlButtonState::Active
                } else {
                    ControlButtonState::Idle
                },
                if is_muted {
                    ControlAccent::Crimson
                } else {
                    ControlAccent::Sky
                },
                false,
                if is_muted {
                    "Unmute (M)"
                } else {
                    "Mute (M)"
                },
            )
            .clicked()
            {
                state.volume.toggle_mute();
                actions.push(ControlsBarAction::ToggleMute);
            }
        }

        let right_min = right_ui.min_rect();
        let bounds = ControlsRowBounds {
            row_rect,
            left_end_x,
            right_rect,
            right_widgets_min_x: if right_min.width() > 0.0 {
                right_min.left()
            } else {
                right_rect.right()
            },
            right_widgets_max_x: if right_min.width() > 0.0 {
                right_min.right()
            } else {
                right_rect.right()
            },
        };

        (actions, bounds)
    }

    /// Renders the compact `⋯` ("More Controls") popover menu containing all folded controls.
    fn render_overflow_menu(
        ui: &mut Ui,
        state: &mut ControlsBarState,
        plan: &RightControlsPlan,
        has_media: bool,
        duration_ms: u64,
        track_disabled_reason: Option<&'static str>,
        actions: &mut Vec<ControlsBarAction>,
    ) {
        if !plan.show_fullscreen && ui.button("⛶ Toggle Fullscreen (F)").clicked() {
            actions.push(ControlsBarAction::ToggleFullscreen);
            ui.close();
        }

        if !plan.show_sidebar && ui.button("💬 Toggle Watch-Party Panel").clicked() {
            actions.push(ControlsBarAction::ToggleSidebar);
            ui.close();
        }

        if !plan.show_volume_slider {
            ui.horizontal(|ui| {
                if ui
                    .button(RichText::new(state.volume.glyph()).size(13.0))
                    .on_hover_text("Toggle Mute (M)")
                    .clicked()
                {
                    state.volume.toggle_mute();
                    actions.push(ControlsBarAction::ToggleMute);
                }

                let mut vol = state.volume.volume;
                let slider = egui::Slider::new(&mut vol, 0.0..=VolumeControlState::MAX_VOLUME)
                    .show_value(false)
                    .trailing_fill(true);
                if ui.add_sized(Vec2::new(115.0, 16.0), slider).changed() {
                    state.volume.set_volume(vol);
                    actions.push(ControlsBarAction::SetVolume(state.volume.effective_volume()));
                }

                ui.label(
                    RichText::new(state.volume.formatted_percentage())
                        .monospace()
                        .size(11.0),
                );
            });
            ui.separator();
        }

        ui.menu_button("⏩ Playback Speed", |ui| {
            for &spd in &SUPPORTED_SPEEDS {
                let label = format!("{:.2}x", spd);
                let is_selected = (state.speed - spd).abs() < 0.01;
                if ui.selectable_label(is_selected, label).clicked() {
                    state.speed = spd;
                    actions.push(ControlsBarAction::SetSpeed(spd));
                    ui.close();
                }
            }
        });

        ui.menu_button("📐 Aspect Ratio", |ui| {
            for &ar in &AspectRatioOverride::ALL {
                let is_selected = state.aspect_ratio == ar;
                if ui.selectable_label(is_selected, ar.display_name()).clicked() {
                    state.aspect_ratio = ar;
                    actions.push(ControlsBarAction::SetAspectRatio(ar));
                    ui.close();
                }
            }
        });

        ui.menu_button("🔁 A-B Repeat", |ui| {
            ui.label(
                RichText::new(state.ab_repeat.status_text())
                    .size(11.0)
                    .color(style::TEXT_SECONDARY),
            );
            ui.separator();
            let ab_enabled = duration_ms > 0;
            if ui
                .add_enabled(ab_enabled, egui::Button::new("Cycle A-B Point (R / Shift+L)"))
                .on_disabled_hover_text("Load a media file to use A-B repeat")
                .clicked()
            {
                actions.push(ControlsBarAction::CycleAbRepeat);
                ui.close();
            }
            let clear_enabled = !matches!(state.ab_repeat, AbRepeatState::Disabled);
            if ui
                .add_enabled(clear_enabled, egui::Button::new("Clear A-B Loop"))
                .on_disabled_hover_text("A-B repeat is not active")
                .clicked()
            {
                actions.push(ControlsBarAction::ClearAbRepeat);
                ui.close();
            }
            if let Some((pct, _)) = state.clip_export_progress {
                if ui.button(format!("✂ Cancel Clip Export ({pct}%)")).clicked() {
                    actions.push(ControlsBarAction::CancelClipExport);
                    ui.close();
                }
            } else if let AbRepeatState::Active { a_ms, b_ms } = state.ab_repeat {
                if duration_ms > 0 && b_ms > a_ms {
                    ui.separator();
                    if ui.button("✂ Clip A–B (Lossless)").clicked() {
                        actions.push(ControlsBarAction::ExportAbClip {
                            start_ms: a_ms,
                            end_ms: b_ms,
                            frame_accurate: false,
                        });
                        ui.close();
                    }
                    if ui.button("✂ Clip A–B (Frame-Accurate)").clicked() {
                        actions.push(ControlsBarAction::ExportAbClip {
                            start_ms: a_ms,
                            end_ms: b_ms,
                            frame_accurate: true,
                        });
                        ui.close();
                    }
                }
            }
        });

        ui.separator();

        if ui.button("🎚 Audio Settings...").clicked() {
            state.audio_dialog.is_open = !state.audio_dialog.is_open;
            if state.audio_dialog.is_open {
                state.audio_dialog.volume = state.volume.volume;
                state.audio_dialog.is_muted = state.volume.is_muted;
            }
            actions.push(ControlsBarAction::OpenAudioSettings);
            ui.close();
        }

        if ui.button("💬 Subtitle Settings...").clicked() {
            state.subtitle_dialog.is_open = !state.subtitle_dialog.is_open;
            actions.push(ControlsBarAction::OpenSubtitleSettings);
            ui.close();
        }

        if ui.button("🎬 Video Settings...").clicked() {
            state.video_dialog.is_open = !state.video_dialog.is_open;
            if state.video_dialog.is_open {
                state.video_dialog.speed = state.speed;
                state.video_dialog.aspect_ratio = state.aspect_ratio;
            }
            actions.push(ControlsBarAction::OpenVideoSettings);
            ui.close();
        }

        ui.separator();

        if ui.button("🎶 Playlist Queue").clicked() {
            actions.push(ControlsBarAction::TogglePlaylist);
            ui.close();
        }
        if ui.button("ℹ️ Media Info & Stats").clicked() {
            actions.push(ControlsBarAction::ToggleMediaInfo);
            ui.close();
        }
        if ui
            .add_enabled(has_media, egui::Button::new("📸 Take Screenshot"))
            .on_disabled_hover_text("Load a media file to take a screenshot")
            .clicked()
        {
            actions.push(ControlsBarAction::TakeScreenshot);
            ui.close();
        }

        ui.separator();

        let tracks_enabled = track_disabled_reason.is_none();
        let track_tip = track_disabled_reason.unwrap_or("No tracks in playlist");
        if ui
            .add_enabled(tracks_enabled, egui::Button::new("⏮ Previous Track"))
            .on_disabled_hover_text(track_tip)
            .clicked()
        {
            actions.push(ControlsBarAction::PreviousTrack);
            ui.close();
        }
        if ui
            .add_enabled(tracks_enabled, egui::Button::new("⏭ Next Track"))
            .on_disabled_hover_text(track_tip)
            .clicked()
        {
            actions.push(ControlsBarAction::NextTrack);
            ui.close();
        }

        let has_chapters = !state.chapters.is_empty();
        if has_chapters {
            ui.menu_button("📑 Chapters", |ui| {
                ui.set_min_width(200.0);
                egui::ScrollArea::vertical()
                    .id_salt("overflow_chapters_popup_scroll")
                    .max_height(220.0)
                    .show(ui, |ui| {
                        for ch in &state.chapters {
                            let ts = ControlsBarState::format_timestamp(ch.start_ms);
                            if ui.button(format!("{ts}  {}", ch.title)).clicked() {
                                actions.push(ControlsBarAction::Seek(ch.start_ms));
                                ui.close();
                            }
                        }
                    });
            });
        }
        if ui
            .add_enabled(has_chapters, egui::Button::new("⏪ Previous Chapter"))
            .on_disabled_hover_text("No chapters in this media")
            .clicked()
        {
            actions.push(ControlsBarAction::PreviousChapter);
            ui.close();
        }
        if ui
            .add_enabled(has_chapters, egui::Button::new("⏩ Next Chapter"))
            .on_disabled_hover_text("No chapters in this media")
            .clicked()
        {
            actions.push(ControlsBarAction::NextChapter);
            ui.close();
        }
    }
}

/// Measured horizontal bounds of the left and right regions of a rendered controls row.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
struct ControlsRowBounds {
    row_rect: egui::Rect,
    left_end_x: f32,
    right_rect: egui::Rect,
    right_widgets_min_x: f32,
    right_widgets_max_x: f32,
}

/// Width-budgeted visibility plan for right-side playback controls.
#[derive(Debug, Clone, Copy)]
struct RightControlsPlan {
    show_fullscreen: bool,
    show_more_menu: bool,
    show_sidebar: bool,
    show_mute: bool,
    show_volume_slider: bool,
    show_volume_pct: bool,
    show_volume_separator: bool,
    slider_width: f32,
    show_speed: bool,
    show_aspect: bool,
    show_audio: bool,
    show_cc_video: bool,
    show_playlist: bool,
    show_info_screenshot: bool,
}

impl RightControlsPlan {
    /// Computes which right-side controls fit cleanly inside `remaining_w` without crossing `left_end_x`.
    fn compute(bar_width: f32, remaining_w: f32, spacing: f32, is_compact: bool) -> Self {
        let btn_w = 30.0_f32;
        let sep_cost = 10.0 + spacing;
        let slider_width = if bar_width < 820.0 { 56.0 } else { 80.0 };
        let slider_cost = slider_width + 12.0 + spacing;
        let vol_pct_cost = 40.0 + spacing;
        let speed_cost = 72.0 + spacing + sep_cost;
        let aspect_cost = 92.0 + spacing + sep_cost;
        let cc_video_cost = (btn_w + spacing) * 2.0 + sep_cost;
        let info_screenshot_cost = (btn_w + spacing) * 2.0;

        // Total width if every single control is shown inline without the `⋯` overflow menu.
        let full_inline_cost = btn_w
            + (btn_w + spacing) * 7.0
            + sep_cost * 3.0
            + (72.0 + spacing)
            + (92.0 + spacing)
            + vol_pct_cost
            + slider_cost;

        if !is_compact && bar_width >= 980.0 && remaining_w >= full_inline_cost {
            return Self {
                show_fullscreen: true,
                show_more_menu: false,
                show_sidebar: true,
                show_mute: true,
                show_volume_slider: true,
                show_volume_pct: true,
                show_volume_separator: true,
                slider_width,
                show_speed: true,
                show_aspect: true,
                show_audio: true,
                show_cc_video: true,
                show_playlist: true,
                show_info_screenshot: true,
            };
        }

        // At least one control is folded; reserve `⋯` button first if any room exists.
        if remaining_w < 26.0 {
            return Self {
                show_fullscreen: false,
                show_more_menu: false,
                show_sidebar: false,
                show_mute: false,
                show_volume_slider: false,
                show_volume_pct: false,
                show_volume_separator: false,
                slider_width,
                show_speed: false,
                show_aspect: false,
                show_audio: false,
                show_cc_video: false,
                show_playlist: false,
                show_info_screenshot: false,
            };
        }

        // Account for `⋯` button plus trailing spacing accurately.
        let mut budget = (remaining_w - (30.0 + spacing)).max(0.0);
        let btn_step = btn_w + spacing;

        let show_fullscreen = if budget >= btn_step {
            budget -= btn_step;
            true
        } else {
            false
        };

        let show_sidebar = if budget >= btn_step {
            budget -= btn_step;
            true
        } else {
            false
        };

        let show_mute = if budget >= btn_step {
            budget -= btn_step;
            true
        } else {
            false
        };

        let show_volume_slider = if remaining_w >= 170.0 && budget >= slider_cost {
            budget -= slider_cost;
            true
        } else {
            false
        };

        let show_volume_pct =
            if show_volume_slider && bar_width >= 560.0 && budget >= vol_pct_cost {
                budget -= vol_pct_cost;
                true
            } else {
                false
            };

        // Charge the optional volume separator at most once when the first left-of-volume group fits.
        let mut vol_sep_charged = !show_volume_slider;
        let extra_sep = |charged: bool| if charged { 0.0 } else { sep_cost };

        let show_speed = if !is_compact && budget >= speed_cost + extra_sep(vol_sep_charged) {
            budget -= speed_cost + extra_sep(vol_sep_charged);
            vol_sep_charged = true;
            true
        } else {
            false
        };

        let show_aspect = if !is_compact && budget >= aspect_cost + extra_sep(vol_sep_charged) {
            budget -= aspect_cost + extra_sep(vol_sep_charged);
            vol_sep_charged = true;
            true
        } else {
            false
        };

        let show_audio = if budget >= btn_step + extra_sep(vol_sep_charged) {
            budget -= btn_step + extra_sep(vol_sep_charged);
            vol_sep_charged = true;
            true
        } else {
            false
        };

        let show_cc_video =
            if bar_width >= 560.0 && budget >= cc_video_cost + extra_sep(vol_sep_charged) {
                budget -= cc_video_cost + extra_sep(vol_sep_charged);
                true
            } else {
                false
            };

        let show_playlist = if budget >= btn_step {
            budget -= btn_step;
            true
        } else {
            false
        };

        let show_info_screenshot = !is_compact && budget >= info_screenshot_cost;

        let any_left_of_vol = show_speed || show_aspect || show_audio || show_cc_video;
        let show_volume_separator = show_volume_slider && any_left_of_vol;

        Self {
            show_fullscreen,
            show_more_menu: true,
            show_sidebar,
            show_mute,
            show_volume_slider,
            show_volume_pct,
            show_volume_separator,
            slider_width,
            show_speed,
            show_aspect,
            show_audio,
            show_cc_video,
            show_playlist,
            show_info_screenshot,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_volume_control_state_transitions() {
        let mut state = VolumeControlState::new(0.8);
        assert_eq!(state.volume, 0.8);
        assert!(!state.is_muted);
        assert_eq!(state.effective_volume(), 0.8);
        assert_eq!(state.formatted_percentage(), "80%");
        assert_eq!(state.glyph(), "🔊");

        // Toggle mute
        state.toggle_mute();
        assert!(state.is_muted);
        assert_eq!(state.effective_volume(), 0.0);
        assert_eq!(state.formatted_percentage(), "0%");
        assert_eq!(state.glyph(), "🔇");

        // Toggle unmute restores 0.8
        state.toggle_mute();
        assert!(!state.is_muted);
        assert_eq!(state.effective_volume(), 0.8);
        assert_eq!(state.formatted_percentage(), "80%");

        // Set volume to 0.3
        state.set_volume(0.3);
        assert_eq!(state.effective_volume(), 0.3);
        assert_eq!(state.glyph(), "🔉");

        // Setting to 0.0 mutes
        state.set_volume(0.0);
        assert!(state.is_muted);
        assert_eq!(state.glyph(), "🔇");
    }

    #[test]
    fn test_controls_bar_autohide_state_machine() {
        let mut state = ControlsBarState::new();
        let t0 = Instant::now();

        // In windowed mode: always visible
        state.is_fullscreen = false;
        assert!(state.is_visible(t0 + Duration::from_secs(10)));

        // In fullscreen mode: visible within 2.5s, hidden after 2.5s
        state.is_fullscreen = true;
        state.on_user_activity(t0);
        assert!(state.is_visible(t0 + Duration::from_millis(1000)));
        assert!(state.is_visible(t0 + Duration::from_millis(2490)));
        assert!(!state.is_visible(t0 + Duration::from_millis(2600)));

        // User activity revives visibility
        state.on_user_activity(t0 + Duration::from_millis(3000));
        assert!(state.is_visible(t0 + Duration::from_millis(3100)));
    }

    #[test]
    fn test_supported_speeds_inventory() {
        assert_eq!(SUPPORTED_SPEEDS.len(), 8);
        assert_eq!(
            SUPPORTED_SPEEDS,
            [0.25, 0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0]
        );
        for window in SUPPORTED_SPEEDS.windows(2) {
            assert!(window[0] < window[1], "Speeds must be in strictly ascending order");
        }
    }

    #[test]
    fn test_controls_bar_aspect_ratio_state() {
        let mut state = ControlsBarState::new();
        assert_eq!(state.aspect_ratio, AspectRatioOverride::Original);

        state.aspect_ratio = AspectRatioOverride::Ratio16_9;
        assert_eq!(state.aspect_ratio, AspectRatioOverride::Ratio16_9);

        state.aspect_ratio = AspectRatioOverride::FillStretch;
        assert_eq!(state.aspect_ratio, AspectRatioOverride::FillStretch);
    }

    #[test]
    fn test_controls_bar_dialog_interactions() {
        let mut state = ControlsBarState::new();
        assert!(!state.audio_dialog.is_open);
        assert!(!state.subtitle_dialog.is_open);
        assert!(!state.video_dialog.is_open);

        state.open_audio_dialog();
        assert!(state.audio_dialog.is_open);
        assert_eq!(state.audio_dialog.volume, state.volume.volume);

        state.open_subtitle_dialog();
        assert!(state.subtitle_dialog.is_open);

        state.open_video_dialog();
        assert!(state.video_dialog.is_open);
        assert_eq!(state.video_dialog.speed, state.speed);
        assert_eq!(state.video_dialog.aspect_ratio, state.aspect_ratio);
    }

    #[test]
    fn test_responsive_compact_layout_guard() {
        assert_eq!(COMPACT_LAYOUT_THRESHOLD_PX, 700.0);
        assert!(ControlsBarState::is_compact_layout(699.9));
        assert!(ControlsBarState::is_compact_layout(500.0));
        assert!(!ControlsBarState::is_compact_layout(700.0));
        assert!(!ControlsBarState::is_compact_layout(1280.0));
    }

    #[test]
    fn test_responsive_ultra_compact_layout_guard() {
        assert_eq!(ULTRA_COMPACT_LAYOUT_THRESHOLD_PX, 560.0);
        assert!(ControlsBarState::is_ultra_compact_layout(360.0));
        assert!(ControlsBarState::is_ultra_compact_layout(480.0));
        assert!(ControlsBarState::is_ultra_compact_layout(559.9));
        assert!(!ControlsBarState::is_ultra_compact_layout(560.0));
        assert!(!ControlsBarState::is_ultra_compact_layout(640.0));
        assert!(!ControlsBarState::is_ultra_compact_layout(1920.0));
    }

    #[test]
    fn test_pending_seek_smoothing_lifecycle() {
        let mut state = ControlsBarState::new();
        assert_eq!(state.pending_seek_ms, None);

        let now = Instant::now();
        state.pending_seek_ms = Some((45_000, now));
        assert_eq!(state.pending_seek_ms, Some((45_000, now)));

        // Clearing pending seek resets smoothly
        state.pending_seek_ms = None;
        assert_eq!(state.pending_seek_ms, None);
    }

    #[test]
    fn test_effective_position_ms_lifecycle() {
        let mut state = ControlsBarState::new();
        let now = Instant::now();

        // 1. Without dragging or pending seek: returns snapshot position
        assert_eq!(state.effective_position_ms(10_000, now), 10_000);

        // 2. While actively dragging: returns drag PTS irrespective of snapshot
        state.drag_pts_ms = Some(25_000);
        assert_eq!(state.effective_position_ms(10_000, now), 25_000);
        state.drag_pts_ms = None;

        // 3. With pending seek within 400ms grace period: returns seek target if snapshot lags (> 500ms diff)
        state.pending_seek_ms = Some((30_000, now));
        assert_eq!(state.effective_position_ms(10_000, now), 30_000);
        assert!(state.pending_seek_ms.is_some());

        // 4. When snapshot catches up (within 500ms of seek target): resets pending seek and returns snapshot
        assert_eq!(state.effective_position_ms(29_800, now), 29_800);
        assert_eq!(state.pending_seek_ms, None);

        // 5. When grace period expires (> 400ms): clears pending seek and returns snapshot
        state.pending_seek_ms = Some((50_000, now - Duration::from_millis(500)));
        assert_eq!(state.effective_position_ms(12_000, now), 12_000);
        assert_eq!(state.pending_seek_ms, None);
    }

    #[test]
    fn test_controls_clear_ab_repeat_action() {
        let action = ControlsBarAction::ClearAbRepeat;
        assert!(matches!(action, ControlsBarAction::ClearAbRepeat));
    }

    #[test]
    fn test_controls_bar_non_overlapping_across_widths_and_dpi() {
        let widths = [
            200.0, 320.0, 480.0, 560.0, 640.0, 700.0, 800.0, 930.0, 1024.0, 1280.0, 1920.0,
        ];
        let dpis = [1.0_f32, 1.5, 2.0];

        let snapshot = PlayerUiSnapshot {
            media_position_pts: 125_000_000_000,   // 00:02:05
            media_duration_pts: 3_600_000_000_000, // 01:00:00
            playback_state: 1,
            ..Default::default()
        };
        let now = Instant::now();

        for &ppp in &dpis {
            for &w in &widths {
                let ctx = egui::Context::default();
                ctx.set_pixels_per_point(ppp);
                let mut state = ControlsBarState::default();

                // 1. Full PlaybackControlsBar::show must never panic at any width/DPI
                let raw_input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(w, 400.0),
                    )),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(raw_input.clone(), |ui| {
                    ui.set_width(w);
                    ui.set_height(120.0);
                    let _actions = PlaybackControlsBar::show(ui, &snapshot, &mut state, now);
                });
                output.textures_delta.clear();

                // 2. Direct bounds check on render_controls_row_with_bounds
                let mut captured_bounds: Option<ControlsRowBounds> = None;
                let mut output2 = ctx.run_ui(raw_input, |ui| {
                    ui.set_width(w);
                    ui.set_height(60.0);
                    let (_actions, bounds) = PlaybackControlsBar::render_controls_row_with_bounds(
                        ui, &snapshot, &mut state, 125_000,
                    );
                    captured_bounds = Some(bounds);
                });
                output2.textures_delta.clear();

                let bounds = captured_bounds.expect("bounds must be captured");
                assert!(
                    bounds.right_rect.left() >= bounds.left_end_x - 0.01,
                    "width={w} ppp={ppp}: right_rect.left() ({}) crossed left_end_x ({})",
                    bounds.right_rect.left(),
                    bounds.left_end_x
                );
                assert!(
                    bounds.right_widgets_min_x >= bounds.left_end_x - 0.01,
                    "width={w} ppp={ppp}: right_widgets_min_x ({}) overlapped left_end_x ({})",
                    bounds.right_widgets_min_x,
                    bounds.left_end_x
                );
                assert!(
                    bounds.right_widgets_max_x <= bounds.row_rect.right() + 0.5,
                    "width={w} ppp={ppp}: right_widgets_max_x ({}) overflowed row_rect.right() ({})",
                    bounds.right_widgets_max_x,
                    bounds.row_rect.right()
                );
            }
        }
    }

    #[test]
    fn test_right_controls_plan_progressive_folding_rules() {
        // Ultra-narrow remaining_w < 170 hides volume slider into overflow menu
        let plan_narrow = RightControlsPlan::compute(480.0, 140.0, 6.0, true);
        assert!(plan_narrow.show_more_menu);
        assert!(!plan_narrow.show_volume_slider);
        assert!(plan_narrow.show_fullscreen);

        // Width < 820 shrinks slider to 56px
        let plan_mid = RightControlsPlan::compute(760.0, 360.0, 6.0, false);
        assert!(plan_mid.show_more_menu);
        assert!(plan_mid.show_volume_slider);
        assert_eq!(plan_mid.slider_width, 56.0);

        // Wide >= 980 with ample remaining_w shows all controls inline without overflow menu
        let plan_wide = RightControlsPlan::compute(1280.0, 880.0, 8.0, false);
        assert!(!plan_wide.show_more_menu);
        assert!(plan_wide.show_speed);
        assert!(plan_wide.show_aspect);
        assert!(plan_wide.show_cc_video);
        assert!(plan_wide.show_info_screenshot);
        assert_eq!(plan_wide.slider_width, 80.0);
    }

    #[test]
    fn test_controls_bar_zero_viewport_states_and_monotonic_breakpoints() {
        let now = Instant::now();
        let ctx = egui::Context::default();

        // 1. 0x0 viewport with active markers, seeking/buffering, and barrier/gate flags must never panic or produce NaN
        for playback_state in [
            PLAYBACK_STATE_PAUSED,
            PLAYBACK_STATE_PLAYING,
            PLAYBACK_STATE_SEEKING,
            PLAYBACK_STATE_BUFFERING,
            PLAYBACK_STATE_PAUSED | crate::snapshot::SNAPSHOT_FLAG_GATE_BLOCKED,
        ] {
            let snapshot = PlayerUiSnapshot {
                media_position_pts: 45_000_000_000,
                media_duration_pts: 300_000_000_000,
                playback_state,
                ..Default::default()
            };
            let mut state = ControlsBarState {
                sidebar_open: true,
                playlist_open: true,
                media_info_open: true,
                fullscreen_active: true,
                subtitles_active: true,
                audio_fx_active: true,
                barrier_pending: playback_state == PLAYBACK_STATE_PAUSED,
                gate_blocked: snapshot.is_gate_blocked(),
                timeline_markers: vec![0.1, 0.5, 0.9, f32::NAN],
                playlist_len: 3,
                ..Default::default()
            };
            state.volume.is_muted = true;
            state.aspect_ratio = AspectRatioOverride::FillStretch;

            let raw_zero = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::ZERO)),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw_zero, |ui| {
                let _ = PlaybackControlsBar::show(ui, &snapshot, &mut state, now);
            });
            out.textures_delta.clear();
        }

        // 2. Monotonic breakpoint check: `⋯` is always reserved at 100px..560px and 420px has no discontinuity
        let snapshot = PlayerUiSnapshot {
            media_position_pts: 65_000_000_000,
            media_duration_pts: 600_000_000_000,
            playback_state: PLAYBACK_STATE_PLAYING,
            ..Default::default()
        };
        let mut rem_419 = 0.0_f32;
        let mut rem_420 = 0.0_f32;
        for &w in &[100.0_f32, 160.0, 320.0, 419.0, 420.0, 480.0, 560.0] {
            let mut state = ControlsBarState::default();
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(w, 80.0))),
                ..Default::default()
            };
            let mut bounds_out = None;
            let mut out = ctx.run_ui(raw, |ui| {
                ui.set_width(w);
                ui.set_height(60.0);
                let (_, b) = PlaybackControlsBar::render_controls_row_with_bounds(
                    ui, &snapshot, &mut state, 65_000,
                );
                bounds_out = Some(b);
            });
            out.textures_delta.clear();
            let b = bounds_out.expect("bounds captured");
            assert!(
                b.right_rect.width() >= 26.0,
                "width={w}: overflow `⋯` must stay reserved (remaining_w={})",
                b.right_rect.width()
            );
            if (w - 419.0).abs() < 0.1 {
                rem_419 = b.right_rect.width();
            } else if (w - 420.0).abs() < 0.1 {
                rem_420 = b.right_rect.width();
            }
        }
        assert!(
            rem_420 >= rem_419,
            "420px must not drop remaining width below 419px ({rem_420} < {rem_419})"
        );
    }

    #[test]
    fn test_seekbar_hover_thumbnail_and_bookmark_pins() {
        let now = Instant::now();
        let ctx = egui::Context::default();
        let snapshot = PlayerUiSnapshot {
            media_position_pts: 30_000_000_000,
            media_duration_pts: 100_000_000_000, // 100s
            playback_state: PLAYBACK_STATE_PLAYING,
            ..Default::default()
        };

        let mut state = ControlsBarState::default();
        assert!(state.hover_thumbnail.is_none());
        assert!(state.hover_thumbnail_pts_ms.is_none());
        assert!(state.bookmark_markers.is_empty());
        assert!(state.hovered_seek_pts_ms.is_none());

        state.bookmark_markers = vec![
            (0.25, "Opening Scene".to_string()),
            (0.50, "Plot Twist".to_string()),
            (f32::NAN, "Invalid".to_string()),
        ];
        state.hover_thumbnail = Some((egui::TextureId::Managed(42), Vec2::new(320.0, 180.0)));
        state.hover_thumbnail_pts_ms = Some(50_000);

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 200.0));
        // Hover right over the seekbar at 50% (x = 400, y = 14 inside top seekbar)
        let mut raw_hover = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        raw_hover
            .events
            .push(egui::Event::PointerMoved(egui::pos2(400.0, 14.0)));

        // Run two frames so egui pointer hover registers cleanly on the allocated seekbar rect
        for _ in 0..2 {
            let mut out = ctx.run_ui(raw_hover.clone(), |ui| {
                ui.set_width(800.0);
                let _ = PlaybackControlsBar::show(ui, &snapshot, &mut state, now);
            });
            out.textures_delta.clear();
        }

        let hovered = state
            .hovered_seek_pts_ms
            .expect("hovered_seek_pts_ms should be populated when hovering seekbar");
        assert!(
            hovered.abs_diff(50_000) <= 2_500,
            "expected hover near 50_000ms, got {hovered}ms"
        );
        assert_eq!(state.hover_pts_ms, state.hovered_seek_pts_ms);

        // Moving pointer away clears hovered_seek_pts_ms
        let mut raw_away = egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        raw_away
            .events
            .push(egui::Event::PointerMoved(egui::pos2(400.0, 180.0)));
        let mut out = ctx.run_ui(raw_away, |ui| {
            ui.set_width(800.0);
            let _ = PlaybackControlsBar::show(ui, &snapshot, &mut state, now);
        });
        out.textures_delta.clear();
        assert_eq!(state.hovered_seek_pts_ms, None);
        assert_eq!(state.hover_pts_ms, None);
    }
}

