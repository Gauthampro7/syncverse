//! Main desktop graphical player application and eframe lifecycle coordinator.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Align2, Color32, Context, CornerRadius, Stroke, ViewportBuilder, ViewportCommand};
use syncverse_chat::ChatRecord;
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::{SpectrumSnapshot, VideoFramePlanar, VideoFrameRGBA};

use crate::command::PlayerCommand;
use crate::command_palette::{CommandPalette, PaletteAction};
use crate::event::{SubtitleBitmapCue, TrackSubtitleEvent, UiEvent};
use crate::gui::contact_sheet::{
    export_contact_sheet_png, ContactSheetConfig, ContactSheetError, ContactSheetResult,
};
use crate::gui::controls::{ControlsBarAction, ControlsBarState, PlaybackControlsBar};
use crate::gui::dialogs::{
    egui_key_to_logical_key, ui_cues_to_common, validate_stream_url, AboutDialog,
    BookmarksChaptersAction, BookmarksChaptersDialog, ConnectPartyDialog, HostPartyDialog,
    OpenUrlDialog, ShortcutsDialog, SubtitleSearchAction, SubtitleSearchDialog,
};
use crate::gui::recent_rooms::RecentRoomStore;
use crate::gui::stream_bookmarks::StreamBookmarkStore;
use crate::histogram::{render_video_histogram, HistogramMode, VideoHistogram};
use crate::gui::video_effects::VideoDeinterlaceMode;
use syncverse_common::keybindings::{KeyAction, KeyBindings, KeyCombo, KeybindPreset};
use crate::gui::drag_drop::{DragDropHandler, DroppedFileAction};
use crate::gui::file_dialog::FileDialogManager;
use crate::gui::recent_files::RecentFilesManager;
use crate::gui::sidebar::{format_duration_hms, SidebarState};
use crate::gui::subtitle_overlay::{
    find_active_cues, SubtitleCue, SubtitleOverlay, SubtitleTrack,
};
use crate::gui::theme::{apply_syncverse_theme, OptimisticToggle};
use crate::gui::viewport::{
    AudioNowPlayingContext, VideoRingSource, VideoViewport, WelcomeHubContext,
};
use crate::osd::OsdOverlay;
use crate::overlay::{ShutterFlash, TransportGlyph, TransportGlyphKind};
use crate::snapshot::{PlayerUiSnapshot, TripleBufferSnapshotExchange};

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedSubtitleLookup {
    track_index: usize,
    subtitle_delay_ms: i64,
    valid_start_ms: i64,
    valid_end_ms: i64,
    text: Option<String>,
}

/// Cache key for the top media mismatch banner so the formatted banner string
/// is only allocated when the host/local file pair or durations actually change.
#[derive(Debug, Clone, PartialEq, Eq)]
struct MismatchBannerKey {
    host_file: Option<String>,
    host_duration_ms: Option<u64>,
    local_file: Option<String>,
    local_duration_ms: Option<u64>,
}

impl MismatchBannerKey {
    #[inline]
    fn matches(
        &self,
        host_file: Option<&str>,
        host_duration_ms: Option<u64>,
        local_file: Option<&str>,
        local_duration_ms: Option<u64>,
    ) -> bool {
        self.host_file.as_deref() == host_file
            && self.host_duration_ms == host_duration_ms
            && self.local_file.as_deref() == local_file
            && self.local_duration_ms == local_duration_ms
    }
}

/// Preset aspect ratio modes for sequential cycling.
pub const ASPECT_RATIO_PRESETS: [&str; 8] = [
    "Original",
    "16:9",
    "4:3",
    "16:10",
    "21:9",
    "2.35:1",
    "1:1",
    "Fill / Stretch",
];

/// Information for rendering the update notification banner.
#[derive(Debug, Clone)]
pub struct UpdateBannerInfo {
    /// Latest remote version string.
    pub latest_version: String,
    /// Web URL to the GitHub release page.
    pub release_url: String,
    /// Direct download URL for the target installer or binary.
    pub download_url: Option<String>,
    /// Direct download URL for the release `SHA256SUMS.txt` manifest, if published.
    pub checksums_url: Option<String>,
    /// Resolved expected SHA-256 hex digest for the selected platform asset, if available.
    pub expected_sha256: Option<String>,
}

/// Information for rendering the unpause gate blocked on-screen alert banner.
#[derive(Debug, Clone)]
pub struct UnpauseBlockedBanner {
    /// List of unready usernames.
    pub unready_peers: Vec<String>,
    /// Alert announcement message.
    pub message: String,
    /// Alert emission instant.
    pub timestamp: Instant,
}

/// Active resume-playback prompt banner state (auto-hides after 8 seconds).
#[derive(Debug, Clone)]
pub struct ResumeBannerState {
    /// Offered resume position in milliseconds.
    pub pos_ms: u64,
    /// Media duration in milliseconds (`0` if unknown).
    pub duration_ms: u64,
    /// Instant when the banner was shown.
    pub shown_at: Instant,
}

/// State tracking an in-flight asynchronous video contact sheet PNG export thread.
struct ActiveContactSheetExport {
    cancel_flag: Arc<AtomicBool>,
    progress_pct: Arc<AtomicU8>,
    result_rx: Receiver<Result<ContactSheetResult, ContactSheetError>>,
    last_toast_pct: u8,
}

/// Canonical desktop player graphical application state implementing `eframe::App`.
pub struct SyncverseApp {
    viewport: VideoViewport,
    controls_state: ControlsBarState,
    sidebar_state: SidebarState,
    file_dialog: FileDialogManager,
    recent_files: RecentFilesManager,
    host_dialog: HostPartyDialog,
    connect_dialog: ConnectPartyDialog,
    open_url_dialog: OpenUrlDialog,
    shortcuts_dialog: ShortcutsDialog,
    keybindings: KeyBindings,
    about_dialog: AboutDialog,
    exchange: Arc<TripleBufferSnapshotExchange>,
    video_ring: VideoRingSource,
    clock: Arc<MasterClock>,
    command_tx: Sender<PlayerCommand>,
    event_rx: Receiver<UiEvent>,
    local_event_tx: Sender<UiEvent>,
    local_event_rx: Receiver<UiEvent>,
    chat_records: Vec<ChatRecord>,
    current_file: Option<PathBuf>,
    update_info: Option<UpdateBannerInfo>,
    is_update_banner_dismissed: bool,
    update_status_toast: Option<(String, Instant)>,
    unpause_blocked_banner: Option<UnpauseBlockedBanner>,
    osd_overlay: OsdOverlay,
    audio_delay_ms: i64,
    subtitle_delay_ms: i64,
    audio_track_index: usize,
    audio_tracks: Vec<String>,
    subtitle_track_index: Option<usize>,
    secondary_subtitle_track_index: Option<usize>,
    subtitle_tracks: Vec<String>,
    subtitle_overlay: SubtitleOverlay,
    active_subtitle_cues: Vec<SubtitleCue>,
    active_secondary_subtitle_cues: Vec<SubtitleCue>,
    subtitle_track_data: Vec<SubtitleTrack>,
    bitmap_subtitle_cues: BTreeMap<usize, Vec<(u64, SubtitleBitmapCue)>>,
    bitmap_cue_seq: u64,
    bg_subtitle_tx: Sender<(u64, PathBuf, Result<SubtitleTrack, String>)>,
    bg_subtitle_rx: Receiver<(u64, PathBuf, Result<SubtitleTrack, String>)>,
    bg_folder_scan_tx: Sender<(u64, PathBuf, Vec<PathBuf>)>,
    bg_folder_scan_rx: Receiver<(u64, PathBuf, Vec<PathBuf>)>,
    folder_scan_gen: u64,
    sub_loader_gen: u64,
    embedded_sub_index_gen: u64,
    embedded_sub_index_in_flight: Option<(u64, usize)>,
    bg_embedded_sub_tx: Sender<(u64, usize, Result<Vec<SubtitleCue>, String>)>,
    bg_embedded_sub_rx: Receiver<(u64, usize, Result<Vec<SubtitleCue>, String>)>,
    stream_cancel: Arc<AtomicBool>,
    is_live_stream: bool,
    preferred_audio_langs: String,
    preferred_sub_langs: String,
    cached_subtitle: RefCell<Option<CachedSubtitleLookup>>,
    aspect_ratio_index: usize,
    current_window_title: String,
    reaction_system: crate::gui::reactions::ReactionSystem,
    idle_inhibitor: crate::gui::inhibit::IdleInhibitor,
    mpris_manager: crate::gui::mpris::MprisManager,
    windows_media: crate::gui::win_media::WindowsMediaController,
    taskbar_progress: crate::gui::taskbar::TaskbarProgressController,
    loop_enabled: bool,
    cached_clipboard: Option<String>,
    last_sent_window_title: Option<String>,
    was_minimized: bool,
    muted_before_minimize: Option<bool>,
    ab_repeat: crate::gui::ab_loop::AbRepeatState,
    playlist_manager: crate::gui::playlist::PlaylistManager,
    playlist_dialog: crate::gui::playlist::PlaylistDialog,
    media_info_dialog: crate::gui::media_info::MediaInfoDialog,
    effects_dialog: crate::gui::effects_dialog::EffectsDialog,
    jump_time_dialog: crate::gui::jump_time::JumpToTimeDialog,
    preferences_dialog: crate::gui::PreferencesDialog,
    resume_banner: Option<ResumeBannerState>,
    persist_user_settings: bool,
    pending_queue_play_next: bool,
    last_queue_sig: u64,
    is_loading_file: Option<(String, Instant)>,
    show_stats_overlay: bool,
    stats_overlay: crate::stats_overlay::StatsOverlay,
    last_frame_instant: Option<Instant>,
    hw_transfer_avg_us: u32,
    active_transport_glyph: Option<TransportGlyph>,
    active_transport_glyph_caption: Option<String>,
    shutter_flash: ShutterFlash,
    muted_toggle: OptimisticToggle<bool>,
    loop_toggle: OptimisticToggle<bool>,
    theme_applied: bool,
    last_snapshot_local_ready: bool,
    last_snapshot_force_play: bool,
    app_start_instant: Instant,
    thumbnail_worker: Option<syncverse_codecs::thumbnail::ThumbnailWorker>,
    thumbnail_texture: Option<egui::TextureHandle>,
    last_uploaded_thumbnail_pts_ms: Option<u64>,
    last_requested_thumbnail_bucket: Option<u64>,
    bookmarks: Vec<syncverse_chat::BookmarkEntry>,
    ipc_server: Option<crate::gui::SingleInstanceServer>,
    cached_host_watching_key: Option<(String, Option<u64>)>,
    cached_host_watching_label: String,
    cached_mismatch_key: Option<MismatchBannerKey>,
    cached_mismatch_label: String,
    mismatch_banner_dismissed_key: Option<MismatchBannerKey>,
    cached_audio_spec_key: Option<(String, Option<u32>, Option<u64>)>,
    cached_audio_spec_label: String,
    pending_cover_art: Option<Arc<[u8]>>,
    cover_art_texture: Option<egui::TextureHandle>,
    loaded_embedded_font_names: Vec<String>,
    cached_recent_progress: Vec<Option<(u64, u64)>>,
    is_mini_player: bool,
    pre_mini_window_size: Option<egui::Vec2>,
    active_external_audio_label: Option<String>,
    discovered_external_audio: Vec<(PathBuf, String)>,
    chapter_skip_tracker: syncverse_common::ChapterSkipTracker,
    chapter_skip_policy: syncverse_common::ChapterSkipPolicy,
    active_chapter_skip_prompt: Option<syncverse_common::SkippableChapterHit>,
    sleep_timer: syncverse_common::SleepTimer,
    sleep_timer_base_volume: Option<f32>,
    sleep_timer_last_sent_volume: Option<f32>,
    last_sync_telemetry_sample_at: Option<Instant>,
    last_cube_lut_label: Option<String>,
    command_palette: CommandPalette,
    subtitle_search_dialog: SubtitleSearchDialog,
    stream_bookmarks: StreamBookmarkStore,
    video_histogram: VideoHistogram,
    histogram_visible: bool,
    histogram_mode: HistogramMode,
    last_histogram_frame_seq: Option<u64>,
    recent_rooms: RecentRoomStore,
    media_bookmarks: syncverse_common::MediaBookmarkStore,
    active_media_bookmark_key: Option<String>,
    bookmarks_chapters_dialog: BookmarksChaptersDialog,
    audio_visualizer_enabled: bool,
    active_contact_sheet_export: Option<ActiveContactSheetExport>,
    last_preloaded_next_path: Option<PathBuf>,
    media_profiles: syncverse_common::userdata::MediaProfileStore,
    active_media_profile_key: Option<String>,
    media_profiles_dirty: bool,
    pending_profile_audio_track: Option<usize>,
    pending_profile_sub_track: Option<usize>,
}

/// Backwards-compatible type alias for [`SyncverseApp`].
pub type SyncplayApp = SyncverseApp;

impl Default for SyncverseApp {
    fn default() -> Self {
        let exchange = Arc::new(TripleBufferSnapshotExchange::new());
        let video_ring =
            VideoRingSource::from_rgba(Arc::new(SpscRingBuffer::<VideoFrameRGBA, 32>::new()));
        let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
        let (command_tx, _command_rx) = channel::<PlayerCommand>();
        let (_event_tx, event_rx) = channel::<UiEvent>();
        let (local_event_tx, local_event_rx) = channel::<UiEvent>();
        let (bg_subtitle_tx, bg_subtitle_rx) =
            channel::<(u64, PathBuf, Result<SubtitleTrack, String>)>();
        let (bg_folder_scan_tx, bg_folder_scan_rx) = channel::<(u64, PathBuf, Vec<PathBuf>)>();
        let (bg_embedded_sub_tx, bg_embedded_sub_rx) =
            channel::<(u64, usize, Result<Vec<SubtitleCue>, String>)>();

        let mut app = Self {
            viewport: VideoViewport::new(),
            controls_state: ControlsBarState::default(),
            sidebar_state: SidebarState::default(),
            file_dialog: FileDialogManager::new(),
            recent_files: RecentFilesManager::load(),
            host_dialog: HostPartyDialog::default(),
            connect_dialog: ConnectPartyDialog::default(),
            open_url_dialog: OpenUrlDialog::default(),
            shortcuts_dialog: ShortcutsDialog::default(),
            keybindings: KeyBindings::from_preset(KeybindPreset::SyncverseDefault),
            about_dialog: AboutDialog::default(),
            exchange,
            video_ring,
            clock,
            command_tx: command_tx.clone(),
            event_rx,
            local_event_tx,
            local_event_rx,
            chat_records: Vec::new(),
            current_file: None,
            update_info: None,
            is_update_banner_dismissed: false,
            update_status_toast: None,
            unpause_blocked_banner: None,
            osd_overlay: OsdOverlay::new(),
            audio_delay_ms: 0,
            subtitle_delay_ms: 0,
            audio_track_index: 0,
            audio_tracks: Vec::new(),
            subtitle_track_index: None,
            secondary_subtitle_track_index: None,
            subtitle_tracks: Vec::new(),
            subtitle_overlay: SubtitleOverlay::new(),
            active_subtitle_cues: Vec::new(),
            active_secondary_subtitle_cues: Vec::new(),
            subtitle_track_data: Vec::new(),
            bitmap_subtitle_cues: BTreeMap::new(),
            bitmap_cue_seq: 0,
            bg_subtitle_tx,
            bg_subtitle_rx,
            bg_folder_scan_tx,
            bg_folder_scan_rx,
            folder_scan_gen: 0,
            sub_loader_gen: 0,
            embedded_sub_index_gen: 0,
            embedded_sub_index_in_flight: None,
            bg_embedded_sub_tx,
            bg_embedded_sub_rx,
            stream_cancel: Arc::new(AtomicBool::new(false)),
            is_live_stream: false,
            preferred_audio_langs: syncverse_common::userdata::DEFAULT_PREFERRED_AUDIO_LANGS
                .to_string(),
            preferred_sub_langs: syncverse_common::userdata::DEFAULT_PREFERRED_SUB_LANGS
                .to_string(),
            cached_subtitle: RefCell::new(None),
            aspect_ratio_index: 0,
            current_window_title: "Syncverse — Desktop Media Player".to_string(),
            reaction_system: crate::gui::reactions::ReactionSystem::new(),
            idle_inhibitor: crate::gui::inhibit::IdleInhibitor::new(),
            mpris_manager: crate::gui::mpris::MprisManager::start(command_tx.clone()),
            windows_media: crate::gui::win_media::WindowsMediaController::noop(),
            taskbar_progress: crate::gui::taskbar::TaskbarProgressController::noop(),
            loop_enabled: false,
            cached_clipboard: None,
            last_sent_window_title: None,
            was_minimized: bool::default(),
            muted_before_minimize: None,
            ab_repeat: crate::gui::ab_loop::AbRepeatState::default(),
            playlist_manager: crate::gui::playlist::PlaylistManager::new(),
            playlist_dialog: crate::gui::playlist::PlaylistDialog::new(),
            media_info_dialog: crate::gui::media_info::MediaInfoDialog::new(),
            effects_dialog: crate::gui::effects_dialog::EffectsDialog::new(),
            jump_time_dialog: crate::gui::jump_time::JumpToTimeDialog::new(),
            preferences_dialog: crate::gui::PreferencesDialog::default(),
            resume_banner: None,
            persist_user_settings: false,
            pending_queue_play_next: false,
            last_queue_sig: 0,
            is_loading_file: None,
            show_stats_overlay: false,
            stats_overlay: crate::stats_overlay::StatsOverlay::new(),
            last_frame_instant: None,
            hw_transfer_avg_us: 0,
            active_transport_glyph: None,
            active_transport_glyph_caption: None,
            shutter_flash: ShutterFlash::new(),
            muted_toggle: OptimisticToggle::new(false),
            loop_toggle: OptimisticToggle::new(false),
            theme_applied: false,
            last_snapshot_local_ready: false,
            last_snapshot_force_play: false,
            app_start_instant: Instant::now(),
            thumbnail_worker: None,
            thumbnail_texture: None,
            last_uploaded_thumbnail_pts_ms: None,
            last_requested_thumbnail_bucket: None,
            bookmarks: Vec::new(),
            ipc_server: None,
            cached_host_watching_key: None,
            cached_host_watching_label: String::new(),
            cached_mismatch_key: None,
            cached_mismatch_label: String::new(),
            mismatch_banner_dismissed_key: None,
            cached_audio_spec_key: None,
            cached_audio_spec_label: String::new(),
            pending_cover_art: None,
            cover_art_texture: None,
            loaded_embedded_font_names: Vec::new(),
            cached_recent_progress: Vec::new(),
            is_mini_player: false,
            pre_mini_window_size: None,
            active_external_audio_label: None,
            discovered_external_audio: Vec::new(),
            chapter_skip_tracker: syncverse_common::ChapterSkipTracker::new(),
            chapter_skip_policy: syncverse_common::ChapterSkipPolicy::ManualPrompt,
            active_chapter_skip_prompt: None,
            sleep_timer: syncverse_common::SleepTimer::new(),
            sleep_timer_base_volume: None,
            sleep_timer_last_sent_volume: None,
            last_sync_telemetry_sample_at: None,
            last_cube_lut_label: None,
            command_palette: CommandPalette::new(),
            subtitle_search_dialog: SubtitleSearchDialog::new(),
            stream_bookmarks: StreamBookmarkStore::new(),
            video_histogram: VideoHistogram::new(),
            histogram_visible: false,
            histogram_mode: HistogramMode::Luma,
            last_histogram_frame_seq: None,
            recent_rooms: RecentRoomStore::new(),
            media_bookmarks: syncverse_common::MediaBookmarkStore::default(),
            active_media_bookmark_key: None,
            bookmarks_chapters_dialog: BookmarksChaptersDialog::new(),
            audio_visualizer_enabled: false,
            active_contact_sheet_export: None,
            last_preloaded_next_path: None,
            media_profiles: syncverse_common::userdata::MediaProfileStore::new(),
            active_media_profile_key: None,
            media_profiles_dirty: false,
            pending_profile_audio_track: None,
            pending_profile_sub_track: None,
        };
        app.controls_state
            .subtitle_dialog
            .set_overlay_config(app.subtitle_overlay.config().clone());
        app
    }
}

impl SyncverseApp {
    /// Constructs a new standalone or headless `SyncverseApp` instance with default channels.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns true if repeat / loop playback mode is currently enabled.
    pub fn is_loop_enabled(&self) -> bool {
        self.loop_enabled
    }

    /// Sets repeat / loop playback mode, syncing `PlaylistRepeatMode::Track` and optimistic state.
    pub fn set_loop_enabled(&mut self, enabled: bool) {
        self.set_loop_enabled_at(enabled, Instant::now());
    }

    fn set_loop_enabled_at(&mut self, enabled: bool, now: Instant) {
        self.loop_enabled = enabled;
        self.loop_toggle.set_optimistic_at(enabled, now);
        self.sync_playlist_repeat_from_loop(enabled);
        let _ = self.command_tx.send(PlayerCommand::SetLoop(enabled));
    }

    fn sync_playlist_repeat_from_loop(&mut self, enabled: bool) {
        if enabled {
            self.playlist_manager.repeat_mode = crate::gui::playlist::PlaylistRepeatMode::Track;
        } else if self.playlist_manager.repeat_mode == crate::gui::playlist::PlaylistRepeatMode::Track {
            self.playlist_manager.repeat_mode = crate::gui::playlist::PlaylistRepeatMode::Off;
        }
    }

    fn toggle_loop_optimistic(&mut self, now: Instant) {
        let next = !self.loop_enabled;
        self.loop_enabled = next;
        self.loop_toggle.set_optimistic_at(next, now);
        self.sync_playlist_repeat_from_loop(next);
        if self.command_tx.send(PlayerCommand::SetLoop(next)).is_err() {
            let msg = if next { "Repeat: On" } else { "Repeat: Off" };
            self.osd_overlay.show_notification(msg.to_string(), now);
        }
    }

    fn toggle_mute_optimistic(&mut self, now: Instant) {
        self.controls_state.volume.toggle_mute();
        let muted = self.controls_state.volume.is_muted;
        self.muted_toggle.set_optimistic_at(muted, now);
        let glyph = if muted {
            TransportGlyphKind::Mute
        } else {
            TransportGlyphKind::Unmute
        };
        let caption = if muted {
            Some("Muted".to_string())
        } else {
            Some(self.controls_state.volume.formatted_percentage())
        };
        self.trigger_transport_glyph_with_caption(glyph, caption, now);
        if self.command_tx.send(PlayerCommand::ToggleMute).is_err() {
            let toast = if muted { "Muted" } else { "Unmuted" };
            self.osd_overlay.show_notification(toast.to_string(), now);
        }
    }

    fn set_volume_optimistic(&mut self, new_vol: f32, now: Instant, show_osd: bool) {
        self.controls_state.volume.set_volume(new_vol);
        if self.sleep_timer.is_active() && self.sleep_timer_base_volume.is_some() {
            self.sleep_timer_base_volume = Some(self.controls_state.volume.volume);
        }
        let muted = self.controls_state.volume.is_muted;
        self.muted_toggle.set_optimistic_at(muted, now);
        let pct = (self.controls_state.volume.effective_volume() * 100.0).round() as u32;
        let glyph = if muted {
            TransportGlyphKind::Mute
        } else {
            TransportGlyphKind::Volume
        };
        self.trigger_transport_glyph_with_caption(glyph, Some(format!("{pct}%")), now);
        let send_res = self.command_tx.send(PlayerCommand::SetVolume(new_vol));
        if show_osd || send_res.is_err() {
            let boost_str = if new_vol > 1.0 { " [Boost]" } else { "" };
            self.osd_overlay
                .show_notification(format!("Volume: {}%{}", pct, boost_str), now);
        }
    }

    /// Returns cached clipboard text if present.
    pub fn cached_clipboard(&self) -> Option<&str> {
        self.cached_clipboard.as_deref()
    }

    /// Manually sets or injects cached clipboard text (used in automated tests and URI opening).
    pub fn set_cached_clipboard(&mut self, text: impl Into<String>) {
        self.cached_clipboard = Some(text.into());
    }

    /// Constructs a `SyncverseApp` with explicit packed-RGBA presentation subsystems and eframe context.
    pub fn with_subsystems<const N: usize>(
        cc: &eframe::CreationContext<'_>,
        exchange: Arc<TripleBufferSnapshotExchange>,
        video_ring: Arc<SpscRingBuffer<VideoFrameRGBA, N>>,
        clock: Arc<MasterClock>,
        command_tx: Sender<PlayerCommand>,
        event_rx: Receiver<UiEvent>,
        initial_file: Option<PathBuf>,
    ) -> Self {
        Self::with_subsystems_source(
            cc,
            exchange,
            VideoRingSource::from_rgba(video_ring),
            clock,
            command_tx,
            event_rx,
            initial_file,
        )
    }

    /// Constructs a `SyncverseApp` backed by a GPU-native planar YUV/NV12/P010LE frame ring buffer
    /// and eframe creation context.
    pub fn with_planar_subsystems<const N: usize>(
        cc: &eframe::CreationContext<'_>,
        exchange: Arc<TripleBufferSnapshotExchange>,
        video_ring: Arc<SpscRingBuffer<VideoFramePlanar, N>>,
        clock: Arc<MasterClock>,
        command_tx: Sender<PlayerCommand>,
        event_rx: Receiver<UiEvent>,
        initial_file: Option<PathBuf>,
    ) -> Self {
        Self::with_subsystems_source(
            cc,
            exchange,
            VideoRingSource::from_planar(video_ring),
            clock,
            command_tx,
            event_rx,
            initial_file,
        )
    }

    fn with_subsystems_source(
        cc: &eframe::CreationContext<'_>,
        exchange: Arc<TripleBufferSnapshotExchange>,
        video_ring: VideoRingSource,
        clock: Arc<MasterClock>,
        command_tx: Sender<PlayerCommand>,
        event_rx: Receiver<UiEvent>,
        initial_file: Option<PathBuf>,
    ) -> Self {
        apply_syncverse_theme(&cc.egui_ctx);

        let mut viewport = VideoViewport::new();
        if let Some(ref render_state) = cc.wgpu_render_state {
            crate::gui::gpu_video::init_gpu_video_resources(render_state);
            viewport.set_wgpu_enabled(true);
        }

        let (local_event_tx, local_event_rx) = channel::<UiEvent>();
        let (bg_subtitle_tx, bg_subtitle_rx) =
            channel::<(u64, PathBuf, Result<SubtitleTrack, String>)>();
        let (bg_folder_scan_tx, bg_folder_scan_rx) = channel::<(u64, PathBuf, Vec<PathBuf>)>();
        let (bg_embedded_sub_tx, bg_embedded_sub_rx) =
            channel::<(u64, usize, Result<Vec<SubtitleCue>, String>)>();

        // Trigger asynchronous background update check on startup
        crate::gui::updater::spawn_update_check(
            env!("CARGO_PKG_VERSION"),
            local_event_tx.clone(),
            cc.egui_ctx.clone(),
        );

        let mut app = Self {
            viewport,
            controls_state: ControlsBarState::default(),
            sidebar_state: SidebarState::default(),
            file_dialog: FileDialogManager::new(),
            recent_files: RecentFilesManager::load(),
            host_dialog: HostPartyDialog::default(),
            connect_dialog: ConnectPartyDialog::default(),
            open_url_dialog: OpenUrlDialog::default(),
            shortcuts_dialog: ShortcutsDialog::default(),
            keybindings: KeyBindings::from_preset(KeybindPreset::SyncverseDefault),
            about_dialog: AboutDialog::default(),
            exchange,
            video_ring,
            clock,
            command_tx: command_tx.clone(),
            event_rx,
            local_event_tx,
            local_event_rx,
            chat_records: Vec::new(),
            current_file: None,
            update_info: None,
            is_update_banner_dismissed: false,
            update_status_toast: None,
            unpause_blocked_banner: None,
            osd_overlay: OsdOverlay::new(),
            audio_delay_ms: 0,
            subtitle_delay_ms: 0,
            audio_track_index: 0,
            audio_tracks: Vec::new(),
            subtitle_track_index: None,
            secondary_subtitle_track_index: None,
            subtitle_tracks: Vec::new(),
            subtitle_overlay: SubtitleOverlay::new(),
            active_subtitle_cues: Vec::new(),
            active_secondary_subtitle_cues: Vec::new(),
            subtitle_track_data: Vec::new(),
            bitmap_subtitle_cues: BTreeMap::new(),
            bitmap_cue_seq: 0,
            bg_subtitle_tx,
            bg_subtitle_rx,
            bg_folder_scan_tx,
            bg_folder_scan_rx,
            folder_scan_gen: 0,
            sub_loader_gen: 0,
            embedded_sub_index_gen: 0,
            embedded_sub_index_in_flight: None,
            bg_embedded_sub_tx,
            bg_embedded_sub_rx,
            stream_cancel: Arc::new(AtomicBool::new(false)),
            is_live_stream: false,
            preferred_audio_langs: syncverse_common::userdata::DEFAULT_PREFERRED_AUDIO_LANGS
                .to_string(),
            preferred_sub_langs: syncverse_common::userdata::DEFAULT_PREFERRED_SUB_LANGS
                .to_string(),
            cached_subtitle: RefCell::new(None),
            aspect_ratio_index: 0,
            current_window_title: "Syncverse — Desktop Media Player".to_string(),
            reaction_system: crate::gui::reactions::ReactionSystem::new(),
            idle_inhibitor: crate::gui::inhibit::IdleInhibitor::new(),
            mpris_manager: crate::gui::mpris::MprisManager::start(command_tx.clone()),
            windows_media: crate::gui::win_media::WindowsMediaController::start(command_tx.clone()),
            taskbar_progress: crate::gui::taskbar::TaskbarProgressController::new(),
            loop_enabled: false,
            cached_clipboard: None,
            last_sent_window_title: None,
            was_minimized: bool::default(),
            muted_before_minimize: None,
            ab_repeat: crate::gui::ab_loop::AbRepeatState::default(),
            playlist_manager: crate::gui::playlist::PlaylistManager::new(),
            playlist_dialog: crate::gui::playlist::PlaylistDialog::new(),
            media_info_dialog: crate::gui::media_info::MediaInfoDialog::new(),
            effects_dialog: crate::gui::effects_dialog::EffectsDialog::new(),
            jump_time_dialog: crate::gui::jump_time::JumpToTimeDialog::new(),
            preferences_dialog: crate::gui::PreferencesDialog::default(),
            resume_banner: None,
            persist_user_settings: true,
            pending_queue_play_next: false,
            last_queue_sig: 0,
            is_loading_file: None,
            show_stats_overlay: false,
            stats_overlay: crate::stats_overlay::StatsOverlay::new(),
            last_frame_instant: None,
            hw_transfer_avg_us: 0,
            active_transport_glyph: None,
            active_transport_glyph_caption: None,
            shutter_flash: ShutterFlash::new(),
            muted_toggle: OptimisticToggle::new(false),
            loop_toggle: OptimisticToggle::new(false),
            theme_applied: true,
            last_snapshot_local_ready: false,
            last_snapshot_force_play: false,
            app_start_instant: Instant::now(),
            thumbnail_worker: None,
            thumbnail_texture: None,
            last_uploaded_thumbnail_pts_ms: None,
            last_requested_thumbnail_bucket: None,
            bookmarks: Vec::new(),
            ipc_server: crate::gui::SingleInstanceServer::bind().ok(),
            cached_host_watching_key: None,
            cached_host_watching_label: String::new(),
            cached_mismatch_key: None,
            cached_mismatch_label: String::new(),
            mismatch_banner_dismissed_key: None,
            cached_audio_spec_key: None,
            cached_audio_spec_label: String::new(),
            pending_cover_art: None,
            cover_art_texture: None,
            loaded_embedded_font_names: Vec::new(),
            cached_recent_progress: Vec::new(),
            is_mini_player: false,
            pre_mini_window_size: None,
            active_external_audio_label: None,
            discovered_external_audio: Vec::new(),
            chapter_skip_tracker: syncverse_common::ChapterSkipTracker::new(),
            chapter_skip_policy: syncverse_common::ChapterSkipPolicy::ManualPrompt,
            active_chapter_skip_prompt: None,
            sleep_timer: syncverse_common::SleepTimer::new(),
            sleep_timer_base_volume: None,
            sleep_timer_last_sent_volume: None,
            last_sync_telemetry_sample_at: None,
            last_cube_lut_label: None,
            command_palette: CommandPalette::new(),
            subtitle_search_dialog: SubtitleSearchDialog::new(),
            stream_bookmarks: StreamBookmarkStore::default_path()
                .map(|p| StreamBookmarkStore::load(&p))
                .unwrap_or_default(),
            video_histogram: VideoHistogram::new(),
            histogram_visible: false,
            histogram_mode: HistogramMode::Luma,
            last_histogram_frame_seq: None,
            recent_rooms: RecentRoomStore::default_path()
                .map(|p| RecentRoomStore::load(&p))
                .unwrap_or_default(),
            media_bookmarks: syncverse_common::MediaBookmarkStore::default_path()
                .map(|p| syncverse_common::MediaBookmarkStore::load(&p))
                .unwrap_or_default(),
            active_media_bookmark_key: None,
            bookmarks_chapters_dialog: BookmarksChaptersDialog::new(),
            audio_visualizer_enabled: false,
            active_contact_sheet_export: None,
            last_preloaded_next_path: None,
            media_profiles: syncverse_common::userdata::MediaProfileStore::new(),
            active_media_profile_key: None,
            media_profiles_dirty: false,
            pending_profile_audio_track: None,
            pending_profile_sub_track: None,
        };
        app.controls_state
            .subtitle_dialog
            .set_overlay_config(app.subtitle_overlay.config().clone());
        if let Ok(dirs) = syncverse_common::userdata::UserDirs::from_env() {
            app.load_settings_from_dirs(&dirs);
        }
        app.refresh_recent_resume_progress();
        if let Some(qpath) = crate::gui::playlist::default_queue_path() {
            let _ = app.playlist_manager.restore_queue(&qpath);
        }
        app.last_queue_sig = app.playlist_manager.queue_signature();

        if let Some(path) = initial_file {
            app.load_file(path);
        }

        app
    }

    /// Constructs a `SyncverseApp` with explicit packed-RGBA subsystems for headless integration
    /// testing without requiring an `eframe::CreationContext` or spawning network update checks.
    pub fn with_headless_subsystems<const N: usize>(
        exchange: Arc<TripleBufferSnapshotExchange>,
        video_ring: Arc<SpscRingBuffer<VideoFrameRGBA, N>>,
        clock: Arc<MasterClock>,
        command_tx: Sender<PlayerCommand>,
        event_rx: Receiver<UiEvent>,
    ) -> Self {
        Self::with_headless_subsystems_source(
            exchange,
            VideoRingSource::from_rgba(video_ring),
            clock,
            command_tx,
            event_rx,
        )
    }

    /// Constructs a `SyncverseApp` with a planar YUV/NV12/P010LE video frame ring buffer for
    /// headless integration testing without requiring an `eframe::CreationContext`.
    pub fn with_headless_planar_subsystems<const N: usize>(
        exchange: Arc<TripleBufferSnapshotExchange>,
        video_ring: Arc<SpscRingBuffer<VideoFramePlanar, N>>,
        clock: Arc<MasterClock>,
        command_tx: Sender<PlayerCommand>,
        event_rx: Receiver<UiEvent>,
    ) -> Self {
        Self::with_headless_subsystems_source(
            exchange,
            VideoRingSource::from_planar(video_ring),
            clock,
            command_tx,
            event_rx,
        )
    }

    fn with_headless_subsystems_source(
        exchange: Arc<TripleBufferSnapshotExchange>,
        video_ring: VideoRingSource,
        clock: Arc<MasterClock>,
        command_tx: Sender<PlayerCommand>,
        event_rx: Receiver<UiEvent>,
    ) -> Self {
        let (local_event_tx, local_event_rx) = channel::<UiEvent>();
        let (bg_subtitle_tx, bg_subtitle_rx) =
            channel::<(u64, PathBuf, Result<SubtitleTrack, String>)>();
        let (bg_folder_scan_tx, bg_folder_scan_rx) = channel::<(u64, PathBuf, Vec<PathBuf>)>();
        let (bg_embedded_sub_tx, bg_embedded_sub_rx) =
            channel::<(u64, usize, Result<Vec<SubtitleCue>, String>)>();

        let mut app = Self {
            viewport: VideoViewport::new(),
            controls_state: ControlsBarState::default(),
            sidebar_state: SidebarState::default(),
            file_dialog: FileDialogManager::new(),
            recent_files: RecentFilesManager::load(),
            host_dialog: HostPartyDialog::default(),
            connect_dialog: ConnectPartyDialog::default(),
            open_url_dialog: OpenUrlDialog::default(),
            shortcuts_dialog: ShortcutsDialog::default(),
            keybindings: KeyBindings::from_preset(KeybindPreset::SyncverseDefault),
            about_dialog: AboutDialog::default(),
            exchange,
            video_ring,
            clock,
            command_tx: command_tx.clone(),
            event_rx,
            local_event_tx,
            local_event_rx,
            chat_records: Vec::new(),
            current_file: None,
            update_info: None,
            is_update_banner_dismissed: false,
            update_status_toast: None,
            unpause_blocked_banner: None,
            osd_overlay: OsdOverlay::new(),
            audio_delay_ms: 0,
            subtitle_delay_ms: 0,
            audio_track_index: 0,
            audio_tracks: Vec::new(),
            subtitle_track_index: None,
            secondary_subtitle_track_index: None,
            subtitle_tracks: Vec::new(),
            subtitle_overlay: SubtitleOverlay::new(),
            active_subtitle_cues: Vec::new(),
            active_secondary_subtitle_cues: Vec::new(),
            subtitle_track_data: Vec::new(),
            bitmap_subtitle_cues: BTreeMap::new(),
            bitmap_cue_seq: 0,
            bg_subtitle_tx,
            bg_subtitle_rx,
            bg_folder_scan_tx,
            bg_folder_scan_rx,
            folder_scan_gen: 0,
            sub_loader_gen: 0,
            embedded_sub_index_gen: 0,
            embedded_sub_index_in_flight: None,
            bg_embedded_sub_tx,
            bg_embedded_sub_rx,
            stream_cancel: Arc::new(AtomicBool::new(false)),
            is_live_stream: false,
            preferred_audio_langs: syncverse_common::userdata::DEFAULT_PREFERRED_AUDIO_LANGS
                .to_string(),
            preferred_sub_langs: syncverse_common::userdata::DEFAULT_PREFERRED_SUB_LANGS
                .to_string(),
            cached_subtitle: RefCell::new(None),
            aspect_ratio_index: 0,
            current_window_title: "Syncverse — Desktop Media Player".to_string(),
            reaction_system: crate::gui::reactions::ReactionSystem::new(),
            idle_inhibitor: crate::gui::inhibit::IdleInhibitor::new(),
            mpris_manager: crate::gui::mpris::MprisManager::start(command_tx),
            windows_media: crate::gui::win_media::WindowsMediaController::noop(),
            taskbar_progress: crate::gui::taskbar::TaskbarProgressController::noop(),
            loop_enabled: false,
            cached_clipboard: None,
            last_sent_window_title: None,
            was_minimized: bool::default(),
            muted_before_minimize: None,
            ab_repeat: crate::gui::ab_loop::AbRepeatState::default(),
            playlist_manager: crate::gui::playlist::PlaylistManager::new(),
            playlist_dialog: crate::gui::playlist::PlaylistDialog::new(),
            media_info_dialog: crate::gui::media_info::MediaInfoDialog::new(),
            effects_dialog: crate::gui::effects_dialog::EffectsDialog::new(),
            jump_time_dialog: crate::gui::jump_time::JumpToTimeDialog::new(),
            preferences_dialog: crate::gui::PreferencesDialog::default(),
            resume_banner: None,
            persist_user_settings: false,
            pending_queue_play_next: false,
            last_queue_sig: 0,
            is_loading_file: None,
            show_stats_overlay: false,
            stats_overlay: crate::stats_overlay::StatsOverlay::new(),
            last_frame_instant: None,
            hw_transfer_avg_us: 0,
            active_transport_glyph: None,
            active_transport_glyph_caption: None,
            shutter_flash: ShutterFlash::new(),
            muted_toggle: OptimisticToggle::new(false),
            loop_toggle: OptimisticToggle::new(false),
            theme_applied: false,
            last_snapshot_local_ready: false,
            last_snapshot_force_play: false,
            app_start_instant: Instant::now(),
            thumbnail_worker: None,
            thumbnail_texture: None,
            last_uploaded_thumbnail_pts_ms: None,
            last_requested_thumbnail_bucket: None,
            bookmarks: Vec::new(),
            ipc_server: None,
            cached_host_watching_key: None,
            cached_host_watching_label: String::new(),
            cached_mismatch_key: None,
            cached_mismatch_label: String::new(),
            mismatch_banner_dismissed_key: None,
            cached_audio_spec_key: None,
            cached_audio_spec_label: String::new(),
            pending_cover_art: None,
            cover_art_texture: None,
            loaded_embedded_font_names: Vec::new(),
            cached_recent_progress: Vec::new(),
            is_mini_player: false,
            pre_mini_window_size: None,
            active_external_audio_label: None,
            discovered_external_audio: Vec::new(),
            chapter_skip_tracker: syncverse_common::ChapterSkipTracker::new(),
            chapter_skip_policy: syncverse_common::ChapterSkipPolicy::ManualPrompt,
            active_chapter_skip_prompt: None,
            sleep_timer: syncverse_common::SleepTimer::new(),
            sleep_timer_base_volume: None,
            sleep_timer_last_sent_volume: None,
            last_sync_telemetry_sample_at: None,
            last_cube_lut_label: None,
            command_palette: CommandPalette::new(),
            subtitle_search_dialog: SubtitleSearchDialog::new(),
            stream_bookmarks: StreamBookmarkStore::new(),
            video_histogram: VideoHistogram::new(),
            histogram_visible: false,
            histogram_mode: HistogramMode::Luma,
            last_histogram_frame_seq: None,
            recent_rooms: RecentRoomStore::new(),
            media_bookmarks: syncverse_common::MediaBookmarkStore::default(),
            active_media_bookmark_key: None,
            bookmarks_chapters_dialog: BookmarksChaptersDialog::new(),
            audio_visualizer_enabled: false,
            active_contact_sheet_export: None,
            last_preloaded_next_path: None,
            media_profiles: syncverse_common::userdata::MediaProfileStore::new(),
            active_media_profile_key: None,
            media_profiles_dirty: false,
            pending_profile_audio_track: None,
            pending_profile_sub_track: None,
        };
        app.controls_state
            .subtitle_dialog
            .set_overlay_config(app.subtitle_overlay.config().clone());
        app
    }

    /// Returns `true` if any of the application's modal configuration/dialog windows are open.
    pub fn is_any_modal_open(&self) -> bool {
        self.command_palette.is_open()
            || self.subtitle_search_dialog.is_open
            || self.bookmarks_chapters_dialog.is_open
            || self.host_dialog.is_open
            || self.connect_dialog.is_open
            || self.open_url_dialog.is_open
            || self.shortcuts_dialog.is_open
            || self.about_dialog.is_open
            || self.controls_state.audio_dialog.is_open
            || self.controls_state.subtitle_dialog.is_open
            || self.controls_state.video_dialog.is_open
            || self.playlist_dialog.is_open
            || self.media_info_dialog.is_open
            || self.effects_dialog.is_open
            || self.jump_time_dialog.is_open
            || self.preferences_dialog.is_open
    }

    /// Returns a reference to the fuzzy Command Palette (`Ctrl+K`).
    pub fn command_palette(&self) -> &CommandPalette {
        &self.command_palette
    }

    /// Returns a mutable reference to the fuzzy Command Palette (`Ctrl+K`).
    pub fn command_palette_mut(&mut self) -> &mut CommandPalette {
        &mut self.command_palette
    }

    /// Returns a reference to the Subtitle Dialogue Search & Export dialog (`Ctrl+Shift+F`).
    pub fn subtitle_search_dialog(&self) -> &SubtitleSearchDialog {
        &self.subtitle_search_dialog
    }

    /// Returns a mutable reference to the Subtitle Dialogue Search & Export dialog (`Ctrl+Shift+F`).
    pub fn subtitle_search_dialog_mut(&mut self) -> &mut SubtitleSearchDialog {
        &mut self.subtitle_search_dialog
    }

    /// Returns a reference to the saved stream bookmarks & recent network URL store.
    pub fn stream_bookmarks(&self) -> &StreamBookmarkStore {
        &self.stream_bookmarks
    }

    /// Returns a mutable reference to the saved stream bookmarks & recent network URL store.
    pub fn stream_bookmarks_mut(&mut self) -> &mut StreamBookmarkStore {
        &mut self.stream_bookmarks
    }

    /// Atomically persists `stream_bookmarks` to disk when running in persistent desktop mode.
    fn persist_stream_bookmarks(&self) {
        if self.persist_user_settings {
            if let Some(path) = StreamBookmarkStore::default_path() {
                let _ = self.stream_bookmarks.save(&path);
            }
        }
    }

    /// Records a played network stream URL in `stream_bookmarks` and atomically saves on desktop.
    fn record_stream_url_played(&mut self, url: &str) {
        let epoch_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if self.stream_bookmarks.record_played(url, None, epoch_secs) {
            self.persist_stream_bookmarks();
        }
    }

    /// Returns a reference to the zero-allocation live video histogram state.
    pub fn video_histogram(&self) -> &VideoHistogram {
        &self.video_histogram
    }

    /// Returns `true` when the live Luma/RGB video histogram corner overlay is visible.
    #[inline]
    pub fn is_histogram_visible(&self) -> bool {
        self.histogram_visible
    }

    /// Shows or hides the live video histogram overlay (zero per-frame analysis cost when hidden).
    pub fn set_histogram_visible(&mut self, visible: bool) {
        self.histogram_visible = visible;
        if visible {
            self.last_histogram_frame_seq = None;
        }
    }

    /// Toggles the live video histogram overlay (`Shift+W`) and emits an OSD toast.
    pub fn toggle_histogram(&mut self, now: Instant) -> bool {
        let next = !self.histogram_visible;
        self.set_histogram_visible(next);
        self.osd_overlay.show_notification(
            if next {
                format!("📊 Video Histogram: On ({})", self.histogram_mode.label())
            } else {
                "📊 Video Histogram: Off".to_string()
            },
            now,
        );
        next
    }

    /// Returns the active display mode (`Luma` or `RgbParade`) for the video histogram HUD.
    #[inline]
    pub fn histogram_mode(&self) -> HistogramMode {
        self.histogram_mode
    }

    /// Sets the video histogram display mode.
    pub fn set_histogram_mode(&mut self, mode: HistogramMode) {
        self.histogram_mode = mode;
    }

    /// Cycles the video histogram display mode between `Luma` and `RGB` and emits an OSD toast.
    pub fn cycle_histogram_mode(&mut self, now: Instant) -> HistogramMode {
        self.histogram_mode = self.histogram_mode.toggle();
        self.osd_overlay.show_notification(
            format!("📊 Histogram Mode: {}", self.histogram_mode.label()),
            now,
        );
        self.histogram_mode
    }

    /// Returns a reference to the saved & recent watch-party rooms store.
    pub fn recent_rooms(&self) -> &RecentRoomStore {
        &self.recent_rooms
    }

    /// Returns a mutable reference to the saved & recent watch-party rooms store.
    pub fn recent_rooms_mut(&mut self) -> &mut RecentRoomStore {
        &mut self.recent_rooms
    }

    /// Atomically persists `recent_rooms` to disk when running in persistent desktop mode.
    fn persist_recent_rooms(&self) {
        if self.persist_user_settings {
            if let Some(path) = RecentRoomStore::default_path() {
                let _ = self.recent_rooms.save(&path);
            }
        }
    }

    /// Records a joined watch-party room (never storing passcodes) and atomically saves on desktop.
    fn record_recent_room_joined(
        &mut self,
        host_addr: &str,
        relay_addr: Option<&str>,
        username: &str,
    ) {
        let epoch_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if self
            .recent_rooms
            .record_joined(host_addr, None, relay_addr, username, epoch_secs)
        {
            self.persist_recent_rooms();
        }
    }

    /// Returns a reference to the persistent per-media bookmark store.
    pub fn media_bookmarks(&self) -> &syncverse_common::MediaBookmarkStore {
        &self.media_bookmarks
    }

    /// Returns a mutable reference to the persistent per-media bookmark store.
    pub fn media_bookmarks_mut(&mut self) -> &mut syncverse_common::MediaBookmarkStore {
        &mut self.media_bookmarks
    }

    /// Returns the canonical bookmark key for the active media (either `FileKey` text or stream URL).
    pub fn active_media_bookmark_key(&self) -> Option<&str> {
        self.active_media_bookmark_key.as_deref()
    }

    /// Explicitly sets the active media bookmark key (primarily for deterministic testing).
    pub fn set_active_media_bookmark_key(&mut self, key: Option<String>) {
        self.active_media_bookmark_key = key;
    }

    /// Returns a reference to the unified Chapters & Persistent Media Bookmarks drawer (`Ctrl+Shift+B`).
    pub fn bookmarks_chapters_dialog(&self) -> &BookmarksChaptersDialog {
        &self.bookmarks_chapters_dialog
    }

    /// Returns a mutable reference to the unified Chapters & Persistent Media Bookmarks drawer (`Ctrl+Shift+B`).
    pub fn bookmarks_chapters_dialog_mut(&mut self) -> &mut BookmarksChaptersDialog {
        &mut self.bookmarks_chapters_dialog
    }

    /// Atomically persists `media_bookmarks` to disk when running in persistent desktop mode.
    fn persist_media_bookmarks(&self) {
        if self.persist_user_settings {
            if let Some(path) = syncverse_common::MediaBookmarkStore::default_path() {
                let _ = self.media_bookmarks.save(&path);
            }
        }
    }

    /// Computes a canonical bookmark key for a local media file (`FileKey::to_text`) or stream URL.
    fn compute_media_bookmark_key(path: &std::path::Path) -> String {
        let raw = path.to_string_lossy();
        let lower = raw.to_ascii_lowercase();
        let is_stream = lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("rtsp://")
            || lower.starts_with("rtmp://");
        if is_stream {
            return raw.into_owned();
        }
        if let Ok(fk) = syncverse_common::FileKey::from_path(path) {
            fk.to_text()
        } else {
            raw.into_owned()
        }
    }

    /// Resolves the active media bookmark key, falling back to `current_file` if needed.
    fn resolve_active_media_bookmark_key(&mut self) -> Option<String> {
        if let Some(ref key) = self.active_media_bookmark_key {
            if !key.trim().is_empty() {
                return Some(key.clone());
            }
        }
        if let Some(ref path) = self.current_file {
            let key = Self::compute_media_bookmark_key(path);
            if !key.trim().is_empty() {
                self.active_media_bookmark_key = Some(key.clone());
                return Some(key);
            }
        }
        None
    }

    /// Adds a persistent media bookmark for the active media at `timestamp_ms` and saves on desktop.
    pub fn add_media_bookmark_at(&mut self, timestamp_ms: u64, label: &str, now: Instant) -> bool {
        let Some(key) = self.resolve_active_media_bookmark_key() else {
            self.osd_overlay
                .show_notification("🔖 Load a media file or stream to add bookmarks".to_string(), now);
            return false;
        };
        let epoch_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let tc = syncverse_common::format_hms_timestamp(timestamp_ms);
        let final_label = if label.trim().is_empty() {
            format!("Bookmark at {tc}")
        } else {
            label.trim().to_string()
        };
        let added = self
            .media_bookmarks
            .add(&key, timestamp_ms, &final_label, epoch_secs);
        if added {
            self.persist_media_bookmarks();
            self.osd_overlay
                .show_notification(format!("🔖 Saved [{tc}] {final_label}"), now);
        }
        added
    }

    /// Removes a persistent media bookmark for the active media at `timestamp_ms` and saves on desktop.
    pub fn remove_media_bookmark_at(&mut self, timestamp_ms: u64, now: Instant) -> bool {
        let Some(key) = self.resolve_active_media_bookmark_key() else {
            return false;
        };
        let removed = self.media_bookmarks.remove(&key, timestamp_ms);
        if removed {
            self.persist_media_bookmarks();
            let tc = syncverse_common::format_hms_timestamp(timestamp_ms);
            self.osd_overlay
                .show_notification(format!("🔖 Removed bookmark [{tc}]"), now);
        }
        removed
    }

    /// Resolves the active subtitle track label and cue slice for dialogue search & export.
    fn active_subtitle_cues_for_search(&self) -> (Option<String>, &[SubtitleCue]) {
        if let Some(idx) = self.subtitle_track_index {
            if let Some(track) = self.subtitle_track_data.get(idx) {
                if !track.cues.is_empty() {
                    return (Some(track.title.clone()), &track.cues);
                }
                if !self.active_subtitle_cues.is_empty() {
                    return (Some(track.title.clone()), &self.active_subtitle_cues);
                }
                return (Some(track.title.clone()), &track.cues);
            }
        }
        if !self.active_subtitle_cues.is_empty() {
            return (Some("Active Subtitles".to_string()), &self.active_subtitle_cues);
        }
        if let Some(track) = self.subtitle_track_data.first() {
            return (Some(track.title.clone()), &track.cues);
        }
        (None, &[])
    }

    /// Exports the active subtitle track's cues to `path` in the requested
    /// [`syncverse_common::SubtitleExportFormat`] using crash-safe atomic write.
    pub fn export_active_subtitles_to_path(
        &self,
        path: &std::path::Path,
        format: syncverse_common::SubtitleExportFormat,
    ) -> Result<usize, syncverse_common::UserDataError> {
        let (_, cues) = self.active_subtitle_cues_for_search();
        let common_cues = ui_cues_to_common(cues);
        syncverse_common::export_subtitles_to_path(path, &common_cues, format)
    }

    /// Returns a reference to the Connect Watch Party dialog.
    pub fn connect_dialog(&self) -> &ConnectPartyDialog {
        &self.connect_dialog
    }

    /// Returns a mutable reference to the Connect Watch Party dialog.
    pub fn connect_dialog_mut(&mut self) -> &mut ConnectPartyDialog {
        &mut self.connect_dialog
    }

    /// Returns `true` when the real-time audio spectrum visualizer is explicitly enabled by the user.
    pub fn is_audio_visualizer_enabled(&self) -> bool {
        self.audio_visualizer_enabled
    }

    /// Enables or disables the real-time zero-allocation FFT audio spectrum visualizer and notifies core.
    pub fn set_audio_visualizer_enabled(&mut self, enabled: bool, now: Instant) {
        self.audio_visualizer_enabled = enabled;
        self.viewport.set_audio_visualizer_enabled(enabled);
        let _ = self
            .command_tx
            .send(PlayerCommand::SetAudioVisualizerEnabled(enabled));
        self.osd_overlay.show_notification(
            if enabled {
                "🎵 Audio Visualizer: On".to_string()
            } else {
                "🎵 Audio Visualizer: Off".to_string()
            },
            now,
        );
    }

    /// Toggles the real-time zero-allocation FFT audio spectrum visualizer.
    pub fn toggle_audio_visualizer(&mut self, now: Instant) {
        let next = !self.audio_visualizer_enabled;
        self.set_audio_visualizer_enabled(next, now);
    }

    /// Returns `true` while an asynchronous video contact sheet PNG export thread is in flight.
    pub fn is_contact_sheet_export_running(&self) -> bool {
        self.active_contact_sheet_export.is_some()
    }

    /// Returns the latest monotonic percentage (`0..=100`) of an active contact sheet export, if any.
    pub fn contact_sheet_export_progress(&self) -> Option<u8> {
        self.active_contact_sheet_export
            .as_ref()
            .map(|e| e.progress_pct.load(Ordering::Acquire).min(100))
    }

    /// Spawns a non-blocking background `"syncverse-contact-sheet"` thread to export a PNG
    /// video contact sheet / storyboard without stalling the GUI loop.
    pub fn start_contact_sheet_export(
        &mut self,
        media_path: PathBuf,
        output_path: PathBuf,
        config: ContactSheetConfig,
        now: Instant,
    ) -> bool {
        if self.active_contact_sheet_export.is_some() {
            self.osd_overlay.show_notification(
                "🖼 Contact sheet export already in progress".to_string(),
                now,
            );
            return false;
        }

        let cancel_flag = Arc::new(AtomicBool::new(false));
        let progress_pct = Arc::new(AtomicU8::new(0));
        let (result_tx, result_rx) = channel();

        let worker_cancel = Arc::clone(&cancel_flag);
        let worker_progress = Arc::clone(&progress_pct);
        match std::thread::Builder::new()
            .name("syncverse-contact-sheet".to_string())
            .spawn(move || {
                let res = export_contact_sheet_png(
                    &media_path,
                    &output_path,
                    &config,
                    Some(&worker_cancel),
                    Some(&worker_progress),
                );
                let _ = result_tx.send(res);
            }) {
            Ok(_) => {
                self.active_contact_sheet_export = Some(ActiveContactSheetExport {
                    cancel_flag,
                    progress_pct,
                    result_rx,
                    last_toast_pct: 0,
                });
                self.osd_overlay
                    .show_notification("🖼 Exporting contact sheet (0%)...".to_string(), now);
                true
            }
            Err(err) => {
                self.osd_overlay.show_notification(
                    format!("❌ Failed to start contact sheet export: {err}"),
                    now,
                );
                false
            }
        }
    }

    /// Cooperatively cancels any currently running background contact sheet export.
    pub fn cancel_contact_sheet_export(&mut self, now: Instant) -> bool {
        if let Some(ref exp) = self.active_contact_sheet_export {
            exp.cancel_flag.store(true, Ordering::Release);
            self.osd_overlay
                .show_notification("🖼 Cancelling contact sheet export...".to_string(), now);
            true
        } else {
            false
        }
    }

    /// Polls any in-flight background contact sheet export non-blockingly and reports live
    /// progress, completion, cancellation, or error toasts.
    pub fn poll_contact_sheet_export(&mut self, ctx: &Context, now: Instant) {
        let Some(ref mut exp) = self.active_contact_sheet_export else {
            return;
        };

        match exp.result_rx.try_recv() {
            Ok(Ok(res)) => {
                self.active_contact_sheet_export = None;
                let fname = res
                    .output_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("contact_sheet.png");
                self.osd_overlay.show_notification(
                    format!(
                        "🖼 Contact sheet saved: {} ({}×{}, {} frames)",
                        fname, res.width, res.height, res.frames_captured
                    ),
                    now,
                );
                ctx.request_repaint();
            }
            Ok(Err(ContactSheetError::Cancelled)) => {
                self.active_contact_sheet_export = None;
                self.osd_overlay
                    .show_notification("🖼 Contact sheet export cancelled".to_string(), now);
                ctx.request_repaint();
            }
            Ok(Err(err)) => {
                self.active_contact_sheet_export = None;
                self.osd_overlay
                    .show_notification(format!("❌ Contact sheet export failed: {err}"), now);
                ctx.request_repaint();
            }
            Err(TryRecvError::Disconnected) => {
                self.active_contact_sheet_export = None;
                self.osd_overlay
                    .show_notification("❌ Contact sheet export interrupted".to_string(), now);
                ctx.request_repaint();
            }
            Err(TryRecvError::Empty) => {
                let pct = exp.progress_pct.load(Ordering::Acquire).min(100);
                if pct >= exp.last_toast_pct.saturating_add(20) || (pct >= 95 && exp.last_toast_pct < 95) {
                    exp.last_toast_pct = pct;
                    self.osd_overlay.show_notification(
                        format!("🖼 Exporting contact sheet ({pct}%)..."),
                        now,
                    );
                }
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
    }

    /// Prompts for a save location via [`FileDialogManager::pick_save_contact_sheet_png`] and
    /// spawns a background contact sheet export for the currently loaded media file.
    fn trigger_export_contact_sheet(&mut self, now: Instant) {
        if self.is_live_stream {
            self.osd_overlay.show_notification(
                "❌ Contact sheet export is not available on live streams".to_string(),
                now,
            );
            return;
        }
        if self.active_contact_sheet_export.is_some() {
            self.osd_overlay.show_notification(
                "🖼 Contact sheet export already in progress".to_string(),
                now,
            );
            return;
        }
        let Some(media_path) = self.current_file.clone() else {
            self.osd_overlay.show_notification(
                "❌ No media file loaded for contact sheet".to_string(),
                now,
            );
            return;
        };
        if syncverse_demux::is_network_stream_url(&media_path.to_string_lossy()) {
            self.osd_overlay.show_notification(
                "❌ Contact sheet export requires a local media file".to_string(),
                now,
            );
            return;
        }
        let stem = media_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("video");
        let default_name = format!("{stem}_contact_sheet.png");
        if let Some(output_path) = self.file_dialog.pick_save_contact_sheet_png(&default_name) {
            self.start_contact_sheet_export(
                media_path,
                output_path,
                ContactSheetConfig::default(),
                now,
            );
        } else {
            self.osd_overlay
                .show_notification("🖼 Contact sheet export cancelled".to_string(), now);
        }
    }

    /// Exhaustively dispatches a [`PaletteAction`] selected from [`CommandPalette`] to its live
    /// application handler with clear OSD micro-feedback.
    pub fn execute_palette_action(
        &mut self,
        action: PaletteAction,
        ctx: &Context,
        snapshot: &PlayerUiSnapshot,
        now: Instant,
    ) {
        match action {
            PaletteAction::OpenFile => {
                self.file_dialog.open_file_dialog();
                self.osd_overlay
                    .show_notification("📂 Open Media File...".to_string(), now);
            }
            PaletteAction::OpenNetworkUrl => {
                self.open_url_dialog.open();
                self.osd_overlay
                    .show_notification("🌐 Open Network Stream URL".to_string(), now);
            }
            PaletteAction::TogglePlayPause => {
                let _ = self.command_tx.send(PlayerCommand::TogglePause);
                let (glyph_kind, label) = if snapshot.is_playing() {
                    (TransportGlyphKind::Pause, "⏸ Paused")
                } else {
                    (TransportGlyphKind::Play, "▶ Playing")
                };
                self.trigger_transport_glyph(glyph_kind, now);
                self.osd_overlay.show_notification(label.to_string(), now);
            }
            PaletteAction::Stop => {
                self.stream_cancel.store(true, Ordering::Release);
                self.is_loading_file = None;
                self.clear_thumbnail_preview();
                self.viewport.set_audio_spectrum(SpectrumSnapshot::default());
                let _ = self.command_tx.send(PlayerCommand::Stop);
                self.trigger_transport_glyph(TransportGlyphKind::Stop, now);
                self.osd_overlay
                    .show_notification("⏹ Stopped".to_string(), now);
            }
            PaletteAction::ToggleMute => {
                self.toggle_mute_optimistic(now);
            }
            PaletteAction::ToggleFullscreen => {
                self.controls_state.is_fullscreen = !self.controls_state.is_fullscreen;
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(
                    self.controls_state.is_fullscreen,
                ));
                self.osd_overlay.show_notification(
                    if self.controls_state.is_fullscreen {
                        "⛶ Fullscreen: On".to_string()
                    } else {
                        "⛶ Fullscreen: Off".to_string()
                    },
                    now,
                );
            }
            PaletteAction::ToggleSidebar => {
                self.sidebar_state.toggle();
                self.osd_overlay.show_notification(
                    if self.sidebar_state.is_expanded {
                        "Watch-Party Sidebar: Shown".to_string()
                    } else {
                        "Watch-Party Sidebar: Hidden".to_string()
                    },
                    now,
                );
            }
            PaletteAction::ToggleStatsHud => {
                let now_visible = self.stats_overlay.toggle();
                if now_visible {
                    self.show_stats_overlay = false;
                }
                self.osd_overlay.show_notification(
                    if now_visible {
                        "⚡ Stats for Nerds HUD: On".to_string()
                    } else {
                        "⚡ Stats for Nerds HUD: Off".to_string()
                    },
                    now,
                );
            }
            PaletteAction::ToggleVideoHistogram => {
                self.toggle_histogram(now);
            }
            PaletteAction::CycleHistogramMode => {
                if !self.histogram_visible {
                    self.set_histogram_visible(true);
                }
                self.cycle_histogram_mode(now);
            }
            PaletteAction::OpenBookmarksChapters => {
                self.bookmarks_chapters_dialog.open();
                self.osd_overlay
                    .show_notification("📑 Chapters & Bookmarks".to_string(), now);
            }
            PaletteAction::AddMediaBookmark => {
                let current_ms = snapshot.media_position_pts / 1_000_000;
                self.add_media_bookmark_at(current_ms, "", now);
            }
            PaletteAction::ToggleAudioVisualizer => {
                self.toggle_audio_visualizer(now);
            }
            PaletteAction::OpenEffectsDialog => {
                self.effects_dialog
                    .open(crate::gui::effects_dialog::EffectsTab::Video);
                self.osd_overlay
                    .show_notification("🎛 Effects & Adjustments".to_string(), now);
            }
            PaletteAction::OpenShortcutsDialog => {
                self.shortcuts_dialog.open();
                self.osd_overlay
                    .show_notification("⌨ Keyboard Shortcuts".to_string(), now);
            }
            PaletteAction::OpenPlaylistDialog => {
                self.playlist_dialog.open();
                self.osd_overlay
                    .show_notification("📑 Playlist Queue".to_string(), now);
            }
            PaletteAction::OpenMediaInfo => {
                self.media_info_dialog.open();
                self.osd_overlay
                    .show_notification("ℹ Media & Codec Information".to_string(), now);
            }
            PaletteAction::OpenJumpToTime => {
                let current_ms = snapshot.media_position_pts / 1_000_000;
                self.jump_time_dialog.open(current_ms);
                self.osd_overlay
                    .show_notification("⏱ Jump to Specific Time".to_string(), now);
            }
            PaletteAction::HostWatchParty => {
                self.host_dialog.open();
                self.osd_overlay
                    .show_notification("🌐 Host Watch Party Room".to_string(), now);
            }
            PaletteAction::JoinWatchParty => {
                self.connect_dialog.open();
                self.osd_overlay
                    .show_notification("🔗 Join Watch Party Room".to_string(), now);
            }
            PaletteAction::DisconnectWatchParty => {
                let _ = self.command_tx.send(PlayerCommand::DisconnectParty);
                self.sidebar_state.party_connection_state = None;
                self.sidebar_state.sync_telemetry_history.clear();
                self.last_sync_telemetry_sample_at = None;
                self.sidebar_state.members = vec![crate::gui::sidebar::RoomMember::new(
                    self.sidebar_state.local_username.clone(),
                    true,
                    false,
                    0.0,
                )];
                self.osd_overlay
                    .show_notification("Disconnected from Watch Party".to_string(), now);
            }
            PaletteAction::ExportChatMarkdown => {
                let _ = self
                    .command_tx
                    .send(PlayerCommand::ExecuteSlashCommand("/export-chat md".to_string()));
                self.osd_overlay.show_notification(
                    "💾 Exporting Chat Transcript (Markdown)...".to_string(),
                    now,
                );
            }
            PaletteAction::ExportContactSheet => {
                self.trigger_export_contact_sheet(now);
            }
            PaletteAction::ExportAbClip => {
                if let (Some(a_ms), Some(b_ms)) =
                    (self.ab_repeat.point_a(), self.ab_repeat.point_b())
                {
                    if b_ms > a_ms {
                        let _ = self.command_tx.send(PlayerCommand::ExportSmartClip {
                            start_ms: a_ms,
                            end_ms: b_ms,
                            frame_accurate: false,
                        });
                        self.osd_overlay.show_notification(
                            format!(
                                "✂ Exporting A-B Clip ({} – {})...",
                                ControlsBarState::format_timestamp(a_ms),
                                ControlsBarState::format_timestamp(b_ms)
                            ),
                            now,
                        );
                    } else {
                        self.osd_overlay.show_notification(
                            "✂ Invalid A-B loop range (B must be after A)".to_string(),
                            now,
                        );
                    }
                } else {
                    let ab_hint = self
                        .keybindings
                        .binding_for(KeyAction::AbLoopToggle)
                        .map(|c| format!(" ({c})"))
                        .unwrap_or_default();
                    self.osd_overlay.show_notification(
                        format!("✂ Set A-B loop points first{ab_hint} to export a clip"),
                        now,
                    );
                }
            }
            PaletteAction::CycleAspectRatio => {
                let new_ar = self.viewport.cycle_aspect_override();
                self.apply_aspect_ratio(new_ar, true);
                self.osd_overlay
                    .show_notification(format!("Aspect Ratio: {}", new_ar.display_name()), now);
            }
            PaletteAction::CycleZoomMode => {
                let zm = self.viewport.cycle_zoom_mode();
                self.osd_overlay
                    .show_notification(format!("Zoom: {}", zm.display_name()), now);
            }
            PaletteAction::RotateVideo90 => {
                self.rotate_video_cw_90(ctx, now);
            }
            PaletteAction::FlipHorizontal => {
                self.toggle_video_flip_horizontal(ctx, now);
            }
            PaletteAction::FlipVertical => {
                self.toggle_video_flip_vertical(ctx, now);
            }
            PaletteAction::ToggleDeinterlace => {
                let next = match self.effects_dialog.video_adjustments.deinterlace {
                    VideoDeinterlaceMode::Off => VideoDeinterlaceMode::BobSpatial,
                    VideoDeinterlaceMode::BobSpatial => VideoDeinterlaceMode::Off,
                };
                self.set_video_deinterlace(ctx, next, now);
            }
            PaletteAction::ToggleBicubicUpscaling => {
                let next = match self.effects_dialog.video_adjustments.scaling_filter {
                    crate::gui::video_effects::VideoScalingFilter::Bilinear => {
                        self.effects_dialog.video_adjustments.enabled = true;
                        crate::gui::video_effects::VideoScalingFilter::BicubicCatmullRom
                    }
                    crate::gui::video_effects::VideoScalingFilter::BicubicCatmullRom => {
                        crate::gui::video_effects::VideoScalingFilter::Bilinear
                    }
                };
                self.effects_dialog.video_adjustments.scaling_filter = next;
                let adj = self.effects_dialog.video_adjustments;
                self.viewport.set_video_adjustments(ctx, adj);
                self.osd_overlay
                    .show_notification(format!("GPU Upscaling: {}", next.label()), now);
            }
            PaletteAction::CycleCubeLutPreset => {
                let all = crate::gui::cube_lut::CubeLutPreset::ALL;
                let cur_idx = all
                    .iter()
                    .position(|&p| p == self.effects_dialog.cube_lut_preset)
                    .unwrap_or(0);
                let next_preset = all[(cur_idx + 1) % all.len()];
                self.effects_dialog.cube_lut_preset = next_preset;
                let lut = next_preset.generate_lut().map(Arc::new);
                let label = if next_preset == crate::gui::cube_lut::CubeLutPreset::None {
                    None
                } else {
                    Some(next_preset.label().to_string())
                };
                self.effects_dialog.active_cube_lut = lut.clone();
                self.effects_dialog.cube_lut_label = label.clone();
                let intensity = self.effects_dialog.cube_lut_intensity.clamp(0.0, 1.0);
                self.viewport.set_cube_lut(ctx, lut, intensity);
                self.last_cube_lut_label = label;
                self.osd_overlay
                    .show_notification(format!("🎨 3D Cube LUT: {}", next_preset.label()), now);
            }
            PaletteAction::ToggleNightMode => {
                let next = !self.effects_dialog.night_mode_enabled;
                self.effects_dialog.night_mode_enabled = next;
                let _ = self.command_tx.send(PlayerCommand::SetNightMode(next));
                self.osd_overlay.show_notification(
                    if next {
                        "🌙 Night Mode: On (Dialogue Boost)".to_string()
                    } else {
                        "🌙 Night Mode: Off".to_string()
                    },
                    now,
                );
            }
            PaletteAction::CycleLoudnessTarget => {
                let all = syncverse_codecs::LoudnessTarget::ALL;
                let cur_idx = all
                    .iter()
                    .position(|&t| t == self.effects_dialog.loudness_target)
                    .unwrap_or(0);
                let next = all[(cur_idx + 1) % all.len()];
                let _ = self.effects_dialog.set_loudness_target(next);
                let _ = self
                    .command_tx
                    .send(PlayerCommand::SetLoudnessTarget(next));
                self.osd_overlay.show_notification(
                    format!("🎚 Auto-Leveler (AGC): {}", next.label()),
                    now,
                );
            }
            PaletteAction::CycleAudioOutputMode => {
                let next = match self.effects_dialog.audio_output_mode {
                    syncverse_codecs::AudioOutputMode::Stereo => {
                        syncverse_codecs::AudioOutputMode::StereoDialogueBoost
                    }
                    syncverse_codecs::AudioOutputMode::StereoDialogueBoost => {
                        syncverse_codecs::AudioOutputMode::SurroundPassthrough
                    }
                    syncverse_codecs::AudioOutputMode::SurroundPassthrough => {
                        syncverse_codecs::AudioOutputMode::Mono
                    }
                    syncverse_codecs::AudioOutputMode::Mono => {
                        syncverse_codecs::AudioOutputMode::Stereo
                    }
                };
                self.effects_dialog.audio_output_mode = next;
                let _ = self
                    .command_tx
                    .send(PlayerCommand::SetAudioOutputMode(next));
                self.osd_overlay.show_notification(
                    format!(
                        "Audio Output: {}",
                        crate::gui::effects_dialog::audio_output_mode_label(next)
                    ),
                    now,
                );
            }
            PaletteAction::ToggleHiResAudio => {
                let next = !self.effects_dialog.preserve_native_sample_rate;
                self.effects_dialog.preserve_native_sample_rate = next;
                let _ = self
                    .command_tx
                    .send(PlayerCommand::SetPreserveNativeSampleRate(next));
                self.osd_overlay.show_notification(
                    if next {
                        "Hi-Res Audio: Preserving Native Sample Rate".to_string()
                    } else {
                        "Hi-Res Audio: Standard 48 kHz".to_string()
                    },
                    now,
                );
            }
            PaletteAction::LoadExternalAudio => {
                if let Some(ext_path) = self.file_dialog.pick_external_audio_file() {
                    let name = ext_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("External Audio")
                        .to_string();
                    let _ = self
                        .command_tx
                        .send(PlayerCommand::LoadExternalAudio(ext_path));
                    self.osd_overlay
                        .show_notification(format!("🔊 Loading External Audio: {name}"), now);
                } else {
                    self.osd_overlay
                        .show_notification("External audio selection cancelled".to_string(), now);
                }
            }
            PaletteAction::CycleSubtitleTrack => {
                let _ = self.command_tx.send(PlayerCommand::CycleSubtitleTrack);
                self.osd_overlay
                    .show_notification("💬 Cycling Subtitle Track...".to_string(), now);
            }
            PaletteAction::OpenSubtitleSearch => {
                self.subtitle_search_dialog.open();
                self.osd_overlay
                    .show_notification("🔍 Search Subtitles".to_string(), now);
            }
            PaletteAction::ToggleChapterSkipPolicy => {
                let next = match self.chapter_skip_policy {
                    syncverse_common::ChapterSkipPolicy::ManualPrompt => {
                        syncverse_common::ChapterSkipPolicy::AutoSkipSolo
                    }
                    syncverse_common::ChapterSkipPolicy::AutoSkipSolo => {
                        syncverse_common::ChapterSkipPolicy::Disabled
                    }
                    syncverse_common::ChapterSkipPolicy::Disabled => {
                        syncverse_common::ChapterSkipPolicy::ManualPrompt
                    }
                };
                self.set_chapter_skip_policy(next);
                let label = match next {
                    syncverse_common::ChapterSkipPolicy::ManualPrompt => "Manual Prompt",
                    syncverse_common::ChapterSkipPolicy::AutoSkipSolo => "Auto-Skip (Solo)",
                    syncverse_common::ChapterSkipPolicy::Disabled => "Disabled",
                };
                self.osd_overlay
                    .show_notification(format!("⏭ Chapter Skip: {label}"), now);
            }
            PaletteAction::SetSleepTimer15m => {
                self.arm_sleep_timer_countdown(Duration::from_secs(15 * 60), now);
            }
            PaletteAction::SetSleepTimer30m => {
                self.arm_sleep_timer_countdown(Duration::from_secs(30 * 60), now);
            }
            PaletteAction::SetSleepTimerEof => {
                self.arm_sleep_timer_eof(now);
            }
            PaletteAction::CancelSleepTimer => {
                let was_active = self.sleep_timer.is_active();
                self.cancel_sleep_timer(now);
                if !was_active {
                    self.osd_overlay
                        .show_notification("⏰ Sleep Timer: Off".to_string(), now);
                }
            }
            PaletteAction::TakeScreenshot => {
                self.take_screenshot(now);
            }
        }
    }

    /// Returns a reference to the Open Network Stream URL dialog.
    pub fn open_url_dialog(&self) -> &OpenUrlDialog {
        &self.open_url_dialog
    }

    /// Returns a mutable reference to the Open Network Stream URL dialog.
    pub fn open_url_dialog_mut(&mut self) -> &mut OpenUrlDialog {
        &mut self.open_url_dialog
    }

    /// Returns `true` if Mini-Player / Always-On-Top PiP mode is currently active.
    pub fn is_mini_player(&self) -> bool {
        self.is_mini_player
    }

    /// Toggles Mini-Player / Always-On-Top compact 16:9 PiP mode (`Ctrl+Shift+M`).
    pub fn toggle_mini_player(&mut self, ctx: &Context) {
        let now = Instant::now();
        if !self.is_mini_player {
            if self.controls_state.is_fullscreen {
                self.controls_state.is_fullscreen = false;
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
            }
            let prev_size = ctx
                .input(|i| i.viewport().inner_rect.map(|r| r.size()))
                .filter(|s| s.x > 0.0 && s.y > 0.0)
                .unwrap_or_else(|| egui::vec2(1280.0, 720.0));
            self.pre_mini_window_size = Some(prev_size);
            self.is_mini_player = true;
            self.controls_state.is_mini_player = true;
            self.controls_state.on_user_activity(now);
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::AlwaysOnTop));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(440.0, 248.0)));
            self.osd_overlay
                .show_notification("Mini-Player (On Top) — Ctrl+Shift+M to exit".to_string(), now);
        } else {
            self.is_mini_player = false;
            self.controls_state.is_mini_player = false;
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::Normal));
            if let Some(prev_size) = self.pre_mini_window_size.take() {
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(prev_size));
            }
            self.osd_overlay
                .show_notification("Standard Window".to_string(), now);
        }
    }

    /// Opens the Connect Watch-Party dialog and populates it from a pasted `syncverse://` invite link.
    pub fn open_connect_with_invite(&mut self, uri: &str, now: Instant) {
        let trimmed = uri.trim();
        self.connect_dialog.invite_link_input = trimmed.to_string();
        let res = self.connect_dialog.try_apply_invite(trimmed);
        self.connect_dialog.open();
        match res {
            Ok(invite) => {
                self.osd_overlay.show_notification(
                    format!("Invite loaded: {}:{} ({})", invite.host, invite.port, invite.room),
                    now,
                );
            }
            Err(_) => {
                self.osd_overlay.show_notification(
                    "Opened Join dialog — check invite link format".to_string(),
                    now,
                );
            }
        }
    }

    /// Loads cached `(pos_ms, dur_ms)` resume progress for each recent file once from disk.
    fn refresh_recent_resume_progress(&mut self) {
        self.cached_recent_progress.clear();
        let Ok(dirs) = syncverse_common::userdata::UserDirs::from_env() else {
            return;
        };
        let store = syncverse_common::userdata::ResumeStore::load(&dirs.resume_path());
        if store.is_empty() {
            self.cached_recent_progress
                .resize(self.recent_files.recent_paths.len(), None);
            return;
        }
        self.cached_recent_progress = self
            .recent_files
            .recent_paths
            .iter()
            .map(|path| {
                let key = syncverse_common::userdata::FileKey::from_path(path).ok()?;
                let entry = store.get(&key)?;
                (entry.dur_ms > 0 && entry.pos_ms > 0).then_some((entry.pos_ms, entry.dur_ms))
            })
            .collect();
    }

    /// Decodes newly discovered cover art bytes once into a cached `egui::TextureHandle`.
    fn upload_pending_cover_art(&mut self, ctx: &Context) {
        let Some(bytes) = self.pending_cover_art.take() else {
            return;
        };
        if let Ok(decoded) = image::load_from_memory(&bytes) {
            let rgba = decoded.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            if size[0] > 0 && size[1] > 0 {
                let color_image = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                self.cover_art_texture = Some(ctx.load_texture(
                    "syncverse_cover_art",
                    color_image,
                    egui::TextureOptions::LINEAR,
                ));
            }
        }
    }

    /// Registers discovered MKV embedded font attachments into `egui::FontDefinitions` as
    /// `FontFamily::Proportional` fallbacks once per file load (zero per-frame cost).
    ///
    /// When a newly opened file has no embedded fonts, restores default font definitions only
    /// if a previously loaded file had registered embedded fonts.
    fn register_embedded_fonts(&mut self, ctx: &Context, fonts: Vec<(String, Arc<[u8]>)>) {
        let non_empty: Vec<(String, Arc<[u8]>)> = fonts
            .into_iter()
            .filter(|(_, bytes)| !bytes.is_empty())
            .collect();

        if non_empty.is_empty() {
            if !self.loaded_embedded_font_names.is_empty() {
                self.loaded_embedded_font_names.clear();
                ctx.set_fonts(egui::FontDefinitions::default());
            }
            return;
        }

        let mut defs = egui::FontDefinitions::default();
        self.loaded_embedded_font_names.clear();
        let proportional = defs
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default();

        for (idx, (raw_name, bytes)) in non_empty.into_iter().enumerate() {
            let base = if raw_name.trim().is_empty() {
                format!("mkv_embedded_{idx}")
            } else {
                format!("mkv_embedded:{raw_name}")
            };
            let key = if defs.font_data.contains_key(&base) {
                format!("{base}#{idx}")
            } else {
                base
            };
            defs.font_data.insert(
                key.clone(),
                Arc::new(egui::FontData::from_owned(bytes.to_vec())),
            );
            proportional.push(key.clone());
            self.loaded_embedded_font_names.push(key);
        }

        ctx.set_fonts(defs);
    }

    /// Returns the list of currently registered MKV embedded font keys in `egui::FontDefinitions`.
    pub fn loaded_embedded_font_names(&self) -> &[String] {
        &self.loaded_embedded_font_names
    }

    /// Returns `true` when playback is solo (neither hosting nor connected to a watch party).
    fn is_solo_playback(&self) -> bool {
        self.sidebar_state.party_connection_state.is_none()
            && self.sidebar_state.members.len() <= 1
            && !self
                .sidebar_state
                .members
                .iter()
                .any(|m| m.is_local && m.is_host)
    }

    /// Returns a reference to the active OSD HUD overlay.
    pub fn osd_overlay(&self) -> &OsdOverlay {
        &self.osd_overlay
    }

    /// Returns a mutable reference to the active OSD HUD overlay.
    pub fn osd_overlay_mut(&mut self) -> &mut OsdOverlay {
        &mut self.osd_overlay
    }

    /// Returns a reference to the controls bar state.
    pub fn controls_state(&self) -> &ControlsBarState {
        &self.controls_state
    }

    /// Returns a mutable reference to the controls bar state.
    pub fn controls_state_mut(&mut self) -> &mut ControlsBarState {
        &mut self.controls_state
    }

    /// Returns a reference to the watch-party sidebar state.
    pub fn sidebar_state(&self) -> &SidebarState {
        &self.sidebar_state
    }

    /// Returns a mutable reference to the watch-party sidebar state.
    pub fn sidebar_state_mut(&mut self) -> &mut SidebarState {
        &mut self.sidebar_state
    }

    /// Returns a reference to the video viewport.
    pub fn viewport(&self) -> &VideoViewport {
        &self.viewport
    }

    /// Returns a mutable reference to the video viewport.
    pub fn viewport_mut(&mut self) -> &mut VideoViewport {
        &mut self.viewport
    }

    /// Returns a reference to the effects and filters dialog.
    pub fn effects_dialog(&self) -> &crate::gui::effects_dialog::EffectsDialog {
        &self.effects_dialog
    }

    /// Returns a mutable reference to the effects and filters dialog.
    pub fn effects_dialog_mut(&mut self) -> &mut crate::gui::effects_dialog::EffectsDialog {
        &mut self.effects_dialog
    }

    /// Returns a reference to the jump-to-time dialog.
    pub fn jump_time_dialog(&self) -> &crate::gui::jump_time::JumpToTimeDialog {
        &self.jump_time_dialog
    }

    /// Returns a mutable reference to the jump-to-time dialog.
    pub fn jump_time_dialog_mut(&mut self) -> &mut crate::gui::jump_time::JumpToTimeDialog {
        &mut self.jump_time_dialog
    }

    /// Returns a reference to the active customizable keyboard shortcuts table.
    pub fn keybindings(&self) -> &KeyBindings {
        &self.keybindings
    }

    /// Returns a mutable reference to the active customizable keyboard shortcuts table.
    pub fn keybindings_mut(&mut self) -> &mut KeyBindings {
        &mut self.keybindings
    }

    /// Returns a reference to the keyboard shortcuts dialog.
    pub fn shortcuts_dialog(&self) -> &ShortcutsDialog {
        &self.shortcuts_dialog
    }

    /// Returns a mutable reference to the keyboard shortcuts dialog.
    pub fn shortcuts_dialog_mut(&mut self) -> &mut ShortcutsDialog {
        &mut self.shortcuts_dialog
    }

    /// Rotates video output 90° clockwise on the GPU, syncing Effects dialog and viewport with OSD feedback.
    fn rotate_video_cw_90(&mut self, ctx: &egui::Context, now: Instant) {
        self.effects_dialog.video_adjustments.rotate_cw_90();
        let adj = self.effects_dialog.video_adjustments;
        self.viewport.set_video_adjustments(ctx, adj);
        self.osd_overlay.show_notification(
            format!("Video Rotation: {}°", self.viewport.effective_rotation_degrees()),
            now,
        );
    }

    /// Toggles GPU horizontal mirror flip, syncing Effects dialog and viewport with OSD feedback.
    fn toggle_video_flip_horizontal(&mut self, ctx: &egui::Context, now: Instant) {
        self.effects_dialog.video_adjustments.flip_horizontal =
            !self.effects_dialog.video_adjustments.flip_horizontal;
        let adj = self.effects_dialog.video_adjustments;
        self.viewport.set_video_adjustments(ctx, adj);
        self.osd_overlay.show_notification(
            if adj.flip_horizontal {
                "Flip Horizontal: On".to_string()
            } else {
                "Flip Horizontal: Off".to_string()
            },
            now,
        );
    }

    /// Toggles GPU vertical mirror flip, syncing Effects dialog and viewport with OSD feedback.
    fn toggle_video_flip_vertical(&mut self, ctx: &egui::Context, now: Instant) {
        self.effects_dialog.video_adjustments.flip_vertical =
            !self.effects_dialog.video_adjustments.flip_vertical;
        let adj = self.effects_dialog.video_adjustments;
        self.viewport.set_video_adjustments(ctx, adj);
        self.osd_overlay.show_notification(
            if adj.flip_vertical {
                "Flip Vertical: On".to_string()
            } else {
                "Flip Vertical: Off".to_string()
            },
            now,
        );
    }

    /// Sets the GPU spatial deinterlacing mode, syncing Effects dialog and viewport with OSD feedback.
    fn set_video_deinterlace(
        &mut self,
        ctx: &egui::Context,
        mode: VideoDeinterlaceMode,
        now: Instant,
    ) {
        self.effects_dialog.video_adjustments.deinterlace = mode;
        let adj = self.effects_dialog.video_adjustments;
        self.viewport.set_video_adjustments(ctx, adj);
        self.osd_overlay
            .show_notification(format!("Deinterlace: {}", mode.label()), now);
    }

    /// Auto-loads a playlist file (`.m3u`, `.m3u8`, `.pls`, `.xspf`) into the active playlist manager.
    fn load_playlist_file(&mut self, path: &std::path::Path, now: Instant) {
        match self.playlist_manager.load_playlist_auto(path) {
            Ok(count) => {
                let name = path
                    .file_name()
                    .and_then(|f| f.to_str())
                    .unwrap_or("playlist");
                self.osd_overlay.show_notification(
                    format!("Playlist: Loaded {} tracks from {}", count, name),
                    now,
                );
                if self.current_file.is_none() && count > 0 {
                    if let Some(first) = self.playlist_manager.select_index(0) {
                        self.load_file(first);
                    }
                }
            }
            Err(e) => {
                self.osd_overlay.show_notification(
                    format!("Failed to load playlist: {}", e),
                    now,
                );
            }
        }
    }

    /// Saves the active playlist using extension-aware format dispatch (`.xspf`, `.pls`, or default `.m3u`).
    fn save_playlist_file(&mut self, path: &std::path::Path, now: Instant) {
        let save_path = if path.extension().is_none() {
            path.with_extension("m3u")
        } else {
            path.to_path_buf()
        };
        let ext_lower = save_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        let save_res = match ext_lower.as_str() {
            "xspf" => self.playlist_manager.save_to_xspf(&save_path),
            "pls" => self.playlist_manager.save_to_pls(&save_path),
            _ => self.playlist_manager.save_to_m3u(&save_path),
        };
        match save_res {
            Ok(()) => {
                self.osd_overlay.show_notification(
                    format!(
                        "Playlist saved: {}",
                        save_path
                            .file_name()
                            .and_then(|f| f.to_str())
                            .unwrap_or("playlist.m3u")
                    ),
                    now,
                );
            }
            Err(e) => {
                self.osd_overlay.show_notification(
                    format!("Failed to save playlist: {}", e),
                    now,
                );
            }
        }
    }

    /// Persists the current [`KeyBindings`] table atomically to `settings.conf` when user settings
    /// persistence is enabled.
    fn persist_keybindings(&self) {
        if !self.persist_user_settings {
            return;
        }
        if let Ok(dirs) = syncverse_common::userdata::UserDirs::from_env() {
            let path = dirs.settings_path();
            let mut settings = syncverse_common::userdata::Settings::load(&path);
            settings.save_keybindings(&self.keybindings);
            let _ = settings.save(&path);
        }
    }

    /// Returns the active unpause blocked banner if displayed.
    pub fn unpause_blocked_banner(&self) -> Option<&UnpauseBlockedBanner> {
        self.unpause_blocked_banner.as_ref()
    }

    /// Replaces the active seekbar thumbnail worker (primarily for integration tests).
    pub fn set_thumbnail_worker(
        &mut self,
        worker: Option<syncverse_codecs::thumbnail::ThumbnailWorker>,
    ) {
        self.thumbnail_worker = worker;
        self.thumbnail_texture = None;
        self.last_uploaded_thumbnail_pts_ms = None;
        self.last_requested_thumbnail_bucket = None;
        self.controls_state.hover_thumbnail = None;
        self.controls_state.hover_thumbnail_pts_ms = None;
    }

    /// Replaces the single-instance Unix socket IPC server (primarily for integration tests).
    pub fn set_ipc_server(&mut self, server: Option<crate::gui::SingleInstanceServer>) {
        self.ipc_server = server;
    }

    /// Drops the active thumbnail worker and clears any uploaded hover preview thumbnail state.
    pub fn clear_thumbnail_preview(&mut self) {
        self.thumbnail_worker = None;
        self.thumbnail_texture = None;
        self.last_uploaded_thumbnail_pts_ms = None;
        self.last_requested_thumbnail_bucket = None;
        self.controls_state.hover_thumbnail = None;
        self.controls_state.hover_thumbnail_pts_ms = None;
    }

    /// Non-blockingly requests and polls seekbar preview thumbnails from [`Self::thumbnail_worker`],
    /// uploading completed [`syncverse_codecs::thumbnail::ThumbnailFrame`]s into the reusable
    /// `egui::TextureHandle` and updating [`ControlsBarState::hover_thumbnail`].
    fn poll_seekbar_thumbnail(&mut self, ctx: &Context) {
        let Some(pts_ms) = self.controls_state.hovered_seek_pts_ms else {
            self.last_requested_thumbnail_bucket = None;
            self.controls_state.hover_thumbnail = None;
            self.controls_state.hover_thumbnail_pts_ms = None;
            return;
        };

        let Some(ref worker) = self.thumbnail_worker else {
            self.controls_state.hover_thumbnail = None;
            self.controls_state.hover_thumbnail_pts_ms = None;
            return;
        };

        let bucket = pts_ms / worker.bucket_ms().max(1);
        if let Some(frame) = worker.get(pts_ms) {
            self.last_requested_thumbnail_bucket = None;
            let expected_len = (frame.width as usize)
                .saturating_mul(frame.height as usize)
                .saturating_mul(4);
            if frame.width > 0 && frame.height > 0 && frame.rgba.len() == expected_len {
                let needs_upload = self.thumbnail_texture.is_none()
                    || self.last_uploaded_thumbnail_pts_ms != Some(frame.pts_ms);
                if needs_upload {
                    let color_image = egui::ColorImage::from_rgba_unmultiplied(
                        [frame.width as usize, frame.height as usize],
                        &frame.rgba,
                    );
                    match self.thumbnail_texture.as_mut() {
                        Some(existing) => {
                            existing.set(color_image, egui::TextureOptions::LINEAR);
                        }
                        None => {
                            self.thumbnail_texture = Some(ctx.load_texture(
                                "syncverse_seekbar_thumbnail",
                                color_image,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                    }
                    self.last_uploaded_thumbnail_pts_ms = Some(frame.pts_ms);
                }
                if let Some(ref tex) = self.thumbnail_texture {
                    self.controls_state.hover_thumbnail = Some((
                        tex.id(),
                        egui::Vec2::new(frame.width as f32, frame.height as f32),
                    ));
                    self.controls_state.hover_thumbnail_pts_ms = Some(frame.pts_ms);
                }
            }
        } else {
            if self.last_requested_thumbnail_bucket != Some(bucket) {
                worker.request(pts_ms);
                self.last_requested_thumbnail_bucket = Some(bucket);
            }
            // Repaint shortly so the UI picks up the thumbnail as soon as the worker finishes.
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }

    /// Opens and/or enqueues media file paths, network streams, playlists, or `syncverse://`
    /// watch-party invite links forwarded from a secondary Syncverse invocation via
    /// [`crate::gui::SingleInstanceServer`].
    pub fn handle_ipc_incoming_paths(&mut self, paths: Vec<PathBuf>, now: Instant) {
        let mut media_paths = Vec::new();
        for p in paths {
            let raw = p.to_string_lossy();
            let trimmed = raw.trim();
            if trimmed.starts_with("syncverse://") {
                self.open_connect_with_invite(trimmed, now);
            } else if !syncverse_demux::is_network_stream_url(trimmed)
                && crate::gui::drag_drop::is_supported_playlist(&p)
            {
                self.load_playlist_file(&p, now);
            } else if !trimmed.is_empty() {
                media_paths.push(p);
            }
        }
        if let Some((first, rest)) = media_paths.split_first() {
            for p in &media_paths {
                if !syncverse_demux::is_network_stream_url(&p.to_string_lossy()) {
                    self.playlist_manager.add_file(p.clone());
                }
            }
            self.load_file(first.clone());
            if !rest.is_empty() {
                self.osd_overlay.show_notification(
                    format!("Queued {} file(s) from external launch", media_paths.len()),
                    now,
                );
            }
        }
    }

    /// Returns a reference to the active resume-playback banner, if any.
    pub fn resume_banner(&self) -> Option<&ResumeBannerState> {
        self.resume_banner.as_ref()
    }

    /// Returns a mutable reference to the preferences dialog.
    pub fn preferences_dialog_mut(&mut self) -> &mut crate::gui::PreferencesDialog {
        &mut self.preferences_dialog
    }

    /// Returns the filename currently loading (between `load_file` and first uploaded frame), if any.
    pub fn is_loading_file(&self) -> Option<&str> {
        self.is_loading_file.as_ref().map(|(name, _)| name.as_str())
    }

    /// Clears the in-progress file loading state (e.g. on first uploaded frame or load failure).
    pub fn clear_loading_file(&mut self) {
        self.is_loading_file = None;
    }

    /// Updates the cached late-joiner host-watching prompt string only when the host's
    /// loaded filename or duration changes, avoiding per-frame allocations.
    fn refresh_host_watching_prompt(&mut self) -> bool {
        let host = self
            .sidebar_state
            .members
            .iter()
            .find(|m| m.is_host && m.file_name.is_some());
        let Some(host) = host else {
            return false;
        };
        let Some(file_name) = host.file_name.as_deref() else {
            return false;
        };
        let dur_ms = host.duration_ms.filter(|&d| d > 0);
        let unchanged = self
            .cached_host_watching_key
            .as_ref()
            .map(|(f, d)| f.as_str() == file_name && *d == dur_ms)
            .unwrap_or(false);
        if !unchanged {
            self.cached_host_watching_label.clear();
            if let Some(dur) = dur_ms {
                use std::fmt::Write;
                let _ = write!(
                    self.cached_host_watching_label,
                    "🎬 Host is watching: {} ({})",
                    file_name,
                    format_duration_hms(dur)
                );
            } else {
                use std::fmt::Write;
                let _ = write!(
                    self.cached_host_watching_label,
                    "🎬 Host is watching: {}",
                    file_name
                );
            }
            self.cached_host_watching_key = Some((file_name.to_string(), dur_ms));
        }
        true
    }

    /// Updates the cached media mismatch top banner string only when the host/local file
    /// pair or durations change. Returns `true` when the banner should be rendered.
    fn refresh_mismatch_banner(&mut self, snapshot: &PlayerUiSnapshot) -> bool {
        if !snapshot.has_media_mismatch() {
            self.mismatch_banner_dismissed_key = None;
            return false;
        }

        let host_member = self
            .sidebar_state
            .members
            .iter()
            .find(|m| m.is_host && !m.is_local)
            .or_else(|| self.sidebar_state.members.iter().find(|m| m.is_host));
        let local_member = self.sidebar_state.members.iter().find(|m| m.is_local);

        let host_file = host_member.and_then(|m| m.file_name.as_deref());
        let host_dur = host_member.and_then(|m| m.duration_ms).filter(|&d| d > 0);
        let local_file = self
            .current_file
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .or_else(|| local_member.and_then(|m| m.file_name.as_deref()));
        let snap_dur = snapshot.media_duration_pts / 1_000_000;
        let local_dur = if snap_dur > 0 {
            Some(snap_dur)
        } else {
            local_member.and_then(|m| m.duration_ms).filter(|&d| d > 0)
        };

        if self
            .mismatch_banner_dismissed_key
            .as_ref()
            .map(|k| k.matches(host_file, host_dur, local_file, local_dur))
            .unwrap_or(false)
        {
            return false;
        }

        let unchanged = self
            .cached_mismatch_key
            .as_ref()
            .map(|k| k.matches(host_file, host_dur, local_file, local_dur))
            .unwrap_or(false);
        if !unchanged {
            use std::fmt::Write;
            self.cached_mismatch_label.clear();
            let host_name = host_file.unwrap_or("None");
            let local_name = local_file.unwrap_or("None");
            let _ = write!(self.cached_mismatch_label, "⚠ File mismatch — Host: {}", host_name);
            if let Some(d) = host_dur {
                let _ = write!(self.cached_mismatch_label, " ({})", format_duration_hms(d));
            }
            let _ = write!(self.cached_mismatch_label, " | Yours: {}", local_name);
            if let Some(d) = local_dur {
                let _ = write!(self.cached_mismatch_label, " ({})", format_duration_hms(d));
            }
            self.cached_mismatch_key = Some(MismatchBannerKey {
                host_file: host_file.map(str::to_string),
                host_duration_ms: host_dur,
                local_file: local_file.map(str::to_string),
                local_duration_ms: local_dur,
            });
        }
        true
    }

    /// Updates the cached audio stream specification label (codec · channels · sample rate)
    /// for the Audio-Only Now-Playing viewport card only when track metadata changes.
    fn refresh_audio_now_playing_spec(&mut self) -> bool {
        let track = self
            .controls_state
            .audio_dialog
            .tracks
            .get(self.audio_track_index)
            .or_else(|| self.controls_state.audio_dialog.tracks.first());
        let Some(track) = track else {
            return false;
        };
        let sr_hz = track
            .sample_rate
            .filter(|&sr| sr.is_finite() && sr > 0.0)
            .map(|sr| sr.round() as u64);
        let unchanged = self
            .cached_audio_spec_key
            .as_ref()
            .map(|(codec, ch, sr)| {
                codec.as_str() == track.codec.as_str() && *ch == track.channels && *sr == sr_hz
            })
            .unwrap_or(false);
        if !unchanged {
            use std::fmt::Write;
            self.cached_audio_spec_label.clear();
            if !track.codec.is_empty() {
                let _ = write!(
                    self.cached_audio_spec_label,
                    "{}",
                    track.codec.to_ascii_uppercase()
                );
            }
            if let Some(ch) = track.channels {
                if !self.cached_audio_spec_label.is_empty() {
                    self.cached_audio_spec_label.push_str(" · ");
                }
                match ch {
                    1 => self.cached_audio_spec_label.push_str("Mono"),
                    2 => self.cached_audio_spec_label.push_str("Stereo"),
                    6 => self.cached_audio_spec_label.push_str("5.1"),
                    8 => self.cached_audio_spec_label.push_str("7.1"),
                    n => {
                        let _ = write!(self.cached_audio_spec_label, "{}ch", n);
                    }
                }
            }
            if let Some(hz) = sr_hz {
                if !self.cached_audio_spec_label.is_empty() {
                    self.cached_audio_spec_label.push_str(" · ");
                }
                let _ = write!(self.cached_audio_spec_label, "{:.1} kHz", hz as f64 / 1000.0);
            }
            self.cached_audio_spec_key = Some((track.codec.clone(), track.channels, sr_hz));
        }
        !self.cached_audio_spec_label.is_empty()
    }

    /// Returns `true` when the live Stats-for-Nerds overlay (`Ctrl+I`) is visible.
    pub fn show_stats_overlay(&self) -> bool {
        self.show_stats_overlay
    }

    /// Toggles visibility of the live Stats-for-Nerds overlay (`Ctrl+I`).
    pub fn toggle_stats_overlay(&mut self) {
        self.show_stats_overlay = !self.show_stats_overlay;
    }

    /// Returns a reference to the zero-allocation mpv-style Pipeline Stats HUD (`Shift+I`).
    pub fn stats_overlay(&self) -> &crate::stats_overlay::StatsOverlay {
        &self.stats_overlay
    }

    /// Returns a mutable reference to the zero-allocation mpv-style Pipeline Stats HUD (`Shift+I`).
    pub fn stats_overlay_mut(&mut self) -> &mut crate::stats_overlay::StatsOverlay {
        &mut self.stats_overlay
    }

    /// Returns a reference to the Windows native global media keys controller.
    pub fn windows_media_controller(&self) -> &crate::gui::win_media::WindowsMediaController {
        &self.windows_media
    }

    /// Returns a reference to the screenshot camera shutter flash overlay state.
    pub fn shutter_flash(&self) -> &ShutterFlash {
        &self.shutter_flash
    }

    /// Returns the currently active transient [`TransportGlyph`], if any.
    pub fn active_transport_glyph(&self) -> Option<TransportGlyph> {
        self.active_transport_glyph
    }

    /// Returns `true` once `theme::apply_syncverse_theme` has been applied to the active `egui::Context`.
    pub fn is_theme_applied(&self) -> bool {
        self.theme_applied
    }

    /// Returns a reference to the active playlist manager.
    pub fn playlist_manager(&self) -> &crate::gui::playlist::PlaylistManager {
        &self.playlist_manager
    }

    /// Returns a mutable reference to the active playlist manager.
    pub fn playlist_manager_mut(&mut self) -> &mut crate::gui::playlist::PlaylistManager {
        &mut self.playlist_manager
    }

    /// Triggers a centered/third-aligned exponential-fade [`TransportGlyph`] in the viewport.
    fn trigger_transport_glyph(&mut self, kind: TransportGlyphKind, now: Instant) {
        self.trigger_transport_glyph_with_caption(kind, None, now);
    }

    /// Triggers a transient [`TransportGlyph`] with an optional short caption (e.g. `"85%"`, `"1.25x"`).
    fn trigger_transport_glyph_with_caption(
        &mut self,
        kind: TransportGlyphKind,
        caption: Option<String>,
        now: Instant,
    ) {
        let t_secs = now
            .saturating_duration_since(self.app_start_instant)
            .as_secs_f64();
        self.active_transport_glyph = Some(TransportGlyph::new(kind, t_secs));
        self.active_transport_glyph_caption = caption;
    }

    /// Loads persisted UI settings from `dirs`.
    pub fn load_settings_from_dirs(&mut self, dirs: &syncverse_common::userdata::UserDirs) {
        use syncverse_common::userdata::{keys, Settings};
        let settings = Settings::load(&dirs.settings_path());
        let remember_settings = settings.get_bool(keys::REMEMBER_SETTINGS).unwrap_or(true);
        let remember_per_file = settings.get_bool(keys::REMEMBER_PER_FILE).unwrap_or(true);
        let resume_policy = settings
            .get(keys::RESUME_POLICY)
            .map(|s| match s.trim().to_ascii_lowercase().as_str() {
                "always" => "always",
                "never" => "never",
                _ => "ask",
            })
            .unwrap_or("ask")
            .to_string();

        self.preferences_dialog.remember_settings = remember_settings;
        self.preferences_dialog.remember_per_file = remember_per_file;
        self.preferences_dialog.resume_policy = resume_policy;

        if remember_settings {
            if let Some(vol) = settings.get_f32(keys::VOLUME) {
                self.controls_state.volume.set_volume(vol);
            }
            if let Some(muted) = settings.get_bool(keys::MUTED) {
                self.controls_state.volume.is_muted = muted;
                self.muted_toggle = OptimisticToggle::new(muted);
            }
            if let Some(sidebar_open) = settings.get_bool(keys::SIDEBAR_OPEN) {
                self.sidebar_state.is_expanded = sidebar_open;
            }
            if let Some(username) = settings.get(keys::USERNAME) {
                let u = username.trim();
                if !u.is_empty() {
                    self.host_dialog.username = u.to_string();
                    self.connect_dialog.username = u.to_string();
                    self.sidebar_state.local_username = u.to_string();
                }
            }
            if let Some(port) = settings.get_u64(keys::LAST_HOST_PORT) {
                if let Ok(p) = u16::try_from(port) {
                    if p > 0 {
                        self.host_dialog.port = p;
                    }
                }
            }
            if let Some(hwdec) = settings.get(keys::HWDEC_MODE) {
                let norm = hwdec.trim().to_ascii_lowercase();
                if matches!(norm.as_str(), "off" | "auto" | "vaapi") {
                    self.controls_state.video_dialog.hwdec_mode = norm;
                }
            }
            if settings.get(keys::REPLAY_GAIN_MODE).is_some() {
                self.controls_state.audio_dialog.replay_gain_mode =
                    settings.replay_gain_mode().to_string();
            }
            if settings.get(keys::SCALING_FILTER).is_some() {
                self.effects_dialog.video_adjustments.scaling_filter =
                    match settings.scaling_filter() {
                        "bicubic" => crate::gui::video_effects::VideoScalingFilter::BicubicCatmullRom,
                        _ => crate::gui::video_effects::VideoScalingFilter::Bilinear,
                    };
            }
            if settings.get(keys::DEINTERLACE_MODE).is_some() {
                self.effects_dialog.video_adjustments.deinterlace =
                    match settings.deinterlace_mode() {
                        "bob" => crate::gui::video_effects::VideoDeinterlaceMode::BobSpatial,
                        _ => crate::gui::video_effects::VideoDeinterlaceMode::Off,
                    };
            }
            if settings.get(keys::CUBE_LUT_PRESET).is_some() {
                self.effects_dialog.cube_lut_preset = match settings.cube_lut_preset() {
                    "warm_cinema" => crate::gui::cube_lut::CubeLutPreset::WarmCinema2383,
                    "teal_orange" => crate::gui::cube_lut::CubeLutPreset::TealAndOrange,
                    "anime_vivid" => crate::gui::cube_lut::CubeLutPreset::AnimeVivid,
                    "noir" => crate::gui::cube_lut::CubeLutPreset::MonochromeNoir,
                    _ => crate::gui::cube_lut::CubeLutPreset::None,
                };
            }
            if settings.get(keys::CUBE_LUT_INTENSITY).is_some() {
                self.effects_dialog.cube_lut_intensity = settings.cube_lut_intensity();
            }
            if settings.get(keys::AUDIO_OUTPUT_MODE).is_some() {
                self.effects_dialog.audio_output_mode = match settings.audio_output_mode() {
                    "dialogue_boost" => syncverse_codecs::AudioOutputMode::StereoDialogueBoost,
                    "surround" => syncverse_codecs::AudioOutputMode::SurroundPassthrough,
                    "mono" => syncverse_codecs::AudioOutputMode::Mono,
                    _ => syncverse_codecs::AudioOutputMode::Stereo,
                };
            }
            if settings.get(keys::PRESERVE_NATIVE_SAMPLE_RATE).is_some() {
                self.effects_dialog.preserve_native_sample_rate =
                    settings.preserve_native_sample_rate();
            }
            if settings.get(keys::LOUDNESS_TARGET).is_some() {
                self.effects_dialog.loudness_target = match settings.loudness_target() {
                    "web" => syncverse_codecs::LoudnessTarget::Web,
                    "cinema" => syncverse_codecs::LoudnessTarget::Cinema,
                    "broadcast" => syncverse_codecs::LoudnessTarget::Broadcast,
                    _ => syncverse_codecs::LoudnessTarget::Off,
                };
            }
            if settings.get(keys::STEREO_WIDTH).is_some() {
                self.effects_dialog.stereo_width = settings.stereo_width();
            }
            if settings.get(keys::THEME_MODE).is_some() {
                self.preferences_dialog.theme_mode = match settings.theme_mode() {
                    "oled" => crate::gui::theme::ThemeMode::OledBlack,
                    "light" => crate::gui::theme::ThemeMode::Light,
                    _ => crate::gui::theme::ThemeMode::Dark,
                };
            }
            if settings.get(keys::ACCENT_COLOR).is_some() {
                self.preferences_dialog.accent_color =
                    match settings.accent_color().trim().to_ascii_lowercase().as_str() {
                        "emerald" => crate::gui::theme::AccentColor::Emerald,
                        "violet" => crate::gui::theme::AccentColor::Violet,
                        "amber" => crate::gui::theme::AccentColor::Amber,
                        "rose" => crate::gui::theme::AccentColor::Rose,
                        _ => crate::gui::theme::AccentColor::Sky,
                    };
            }
            if settings.get(keys::UI_ZOOM).is_some() {
                self.preferences_dialog.set_ui_zoom(settings.ui_zoom());
            }
            if settings.get(keys::MUTE_ON_MINIMIZE).is_some() {
                self.preferences_dialog.mute_on_minimize = settings.mute_on_minimize();
            }
            if settings.get(keys::PREFERRED_AUDIO_LANGS).is_some() {
                self.preferred_audio_langs = settings.preferred_audio_langs().join(",");
            }
            if settings.get(keys::PREFERRED_SUB_LANGS).is_some() {
                self.preferred_sub_langs = settings.preferred_sub_langs().join(",");
            }
            self.keybindings = settings.load_keybindings();
            if let Some(preset) = self.keybindings.preset() {
                self.shortcuts_dialog.active_preset = preset;
            }
            if let Some(skip_policy) = settings.get(keys::CHAPTER_SKIP_POLICY) {
                self.chapter_skip_policy = match skip_policy.trim().to_ascii_lowercase().as_str() {
                    "auto" | "auto_skip_solo" => syncverse_common::ChapterSkipPolicy::AutoSkipSolo,
                    "off" | "disabled" => syncverse_common::ChapterSkipPolicy::Disabled,
                    _ => syncverse_common::ChapterSkipPolicy::ManualPrompt,
                };
            }
            // [U4] Load HDR tone-mapping operator & SDR white nits into EffectsDialog and VideoViewport.
            let tm_op = settings.tonemap_operator();
            let sdr_white = settings.sdr_white_nits();
            self.effects_dialog.set_tonemap_operator(tm_op);
            self.effects_dialog.set_sdr_white_nits(sdr_white);
            let _ = self.effects_dialog.take_hdr_tonemap_change();
            self.viewport
                .set_tonemap_operator(Self::parse_tonemap_operator(tm_op));
            self.viewport.set_sdr_white_nits(sdr_white);
        }
        // [U5] Load per-media profile store from state directory.
        self.media_profiles =
            syncverse_common::userdata::MediaProfileStore::load(&dirs.media_profiles_path());
        self.media_profiles_dirty = false;
    }

    /// Saves UI settings to `dirs` using load-modify-save so unknown keys survive.
    pub fn save_settings_to_dirs(&self, dirs: &syncverse_common::userdata::UserDirs) {
        use syncverse_common::userdata::{keys, Settings};
        let path = dirs.settings_path();
        let mut settings = Settings::load(&path);
        settings.set_bool(
            keys::REMEMBER_SETTINGS,
            self.preferences_dialog.remember_settings,
        );
        settings.set_bool(
            keys::REMEMBER_PER_FILE,
            self.preferences_dialog.remember_per_file,
        );
        settings.set(keys::RESUME_POLICY, &self.preferences_dialog.resume_policy);

        if self.preferences_dialog.remember_settings {
            settings.set(
                keys::VOLUME,
                format!("{:.4}", self.controls_state.volume.volume),
            );
            settings.set_bool(keys::MUTED, self.controls_state.volume.is_muted);
            settings.set_bool(keys::SIDEBAR_OPEN, self.sidebar_state.is_expanded);
            if !self.host_dialog.username.trim().is_empty() {
                settings.set(keys::USERNAME, self.host_dialog.username.trim());
            } else if !self.connect_dialog.username.trim().is_empty() {
                settings.set(keys::USERNAME, self.connect_dialog.username.trim());
            }
            settings.set(keys::LAST_HOST_PORT, self.host_dialog.port.to_string());
            settings.set(keys::HWDEC_MODE, &self.controls_state.video_dialog.hwdec_mode);
            settings.set_replay_gain_mode(&self.controls_state.audio_dialog.replay_gain_mode);
            settings.set_scaling_filter(
                match self.effects_dialog.video_adjustments.scaling_filter {
                    crate::gui::video_effects::VideoScalingFilter::BicubicCatmullRom => "bicubic",
                    crate::gui::video_effects::VideoScalingFilter::Bilinear => "bilinear",
                },
            );
            settings.set_deinterlace_mode(
                match self.effects_dialog.video_adjustments.deinterlace {
                    crate::gui::video_effects::VideoDeinterlaceMode::BobSpatial => "bob",
                    crate::gui::video_effects::VideoDeinterlaceMode::Off => "off",
                },
            );
            settings.set_cube_lut_preset(match self.effects_dialog.cube_lut_preset {
                crate::gui::cube_lut::CubeLutPreset::None => "none",
                crate::gui::cube_lut::CubeLutPreset::WarmCinema2383 => "warm_cinema",
                crate::gui::cube_lut::CubeLutPreset::TealAndOrange => "teal_orange",
                crate::gui::cube_lut::CubeLutPreset::AnimeVivid => "anime_vivid",
                crate::gui::cube_lut::CubeLutPreset::MonochromeNoir => "noir",
            });
            settings.set_cube_lut_intensity(self.effects_dialog.cube_lut_intensity);
            settings.set_audio_output_mode(match self.effects_dialog.audio_output_mode {
                syncverse_codecs::AudioOutputMode::Stereo => "stereo",
                syncverse_codecs::AudioOutputMode::StereoDialogueBoost => "dialogue_boost",
                syncverse_codecs::AudioOutputMode::SurroundPassthrough => "surround",
                syncverse_codecs::AudioOutputMode::Mono => "mono",
            });
            settings.set_preserve_native_sample_rate(
                self.effects_dialog.preserve_native_sample_rate,
            );
            settings.set_loudness_target(match self.effects_dialog.loudness_target {
                syncverse_codecs::LoudnessTarget::Off => "off",
                syncverse_codecs::LoudnessTarget::Web => "web",
                syncverse_codecs::LoudnessTarget::Cinema => "cinema",
                syncverse_codecs::LoudnessTarget::Broadcast => "broadcast",
            });
            settings.set_stereo_width(self.effects_dialog.stereo_width);
            settings.set_theme_mode(match self.preferences_dialog.theme_mode {
                crate::gui::theme::ThemeMode::Dark => "dark",
                crate::gui::theme::ThemeMode::OledBlack => "oled",
                crate::gui::theme::ThemeMode::Light => "light",
            });
            settings.set_accent_color(match self.preferences_dialog.accent_color {
                crate::gui::theme::AccentColor::Sky => "sky",
                crate::gui::theme::AccentColor::Emerald => "emerald",
                crate::gui::theme::AccentColor::Violet => "violet",
                crate::gui::theme::AccentColor::Amber => "amber",
                crate::gui::theme::AccentColor::Rose => "rose",
            });
            settings.set_ui_zoom(self.preferences_dialog.ui_zoom);
            settings.set_mute_on_minimize(self.preferences_dialog.mute_on_minimize);
            settings.set_preferred_audio_langs(&self.preferred_audio_langs);
            settings.set_preferred_sub_langs(&self.preferred_sub_langs);
            settings.save_keybindings(&self.keybindings);
            let skip_str = match self.chapter_skip_policy {
                syncverse_common::ChapterSkipPolicy::ManualPrompt => "manual",
                syncverse_common::ChapterSkipPolicy::AutoSkipSolo => "auto",
                syncverse_common::ChapterSkipPolicy::Disabled => "off",
            };
            settings.set(keys::CHAPTER_SKIP_POLICY, skip_str);
            settings.set_tonemap_operator(&self.effects_dialog.tonemap_operator);
            settings.set_sdr_white_nits(self.effects_dialog.sdr_white_nits);
        }
        let _ = settings.save(&path);
        if self.media_profiles_dirty {
            let _ = self.media_profiles.save(&dirs.media_profiles_path());
        }
    }

    /// Parses a normalized HDR tone-mapping operator string into [`crate::gui::gpu_video::ToneMapOperator`].
    fn parse_tonemap_operator(name: &str) -> crate::gui::gpu_video::ToneMapOperator {
        match name.trim().to_ascii_lowercase().as_str() {
            "aces" => crate::gui::gpu_video::ToneMapOperator::Aces,
            "hable" => crate::gui::gpu_video::ToneMapOperator::Hable,
            "reinhard" => crate::gui::gpu_video::ToneMapOperator::Reinhard,
            "none" | "off" => crate::gui::gpu_video::ToneMapOperator::None,
            _ => crate::gui::gpu_video::ToneMapOperator::Bt2390,
        }
    }

    /// Cancels any active background gapless next-track preload in the playback worker.
    fn clear_preloaded_next_track(&mut self) {
        if self.last_preloaded_next_path.take().is_some() {
            let _ = self.command_tx.send(PlayerCommand::PreloadNextTrack(None));
        }
    }

    /// Non-mutatingly peeks the next track path eligible for solo gapless EOF preloading.
    fn peek_next_solo_track(&self) -> Option<PathBuf> {
        if !self.is_solo_playback()
            || self.ab_repeat.is_active()
            || self.playlist_manager.repeat_mode == crate::gui::playlist::PlaylistRepeatMode::Track
        {
            return None;
        }
        if !self.playlist_manager.items.is_empty() {
            if self.playlist_manager.shuffle_enabled {
                return None;
            }
            if let Some(idx) = self.playlist_manager.current_index {
                if idx + 1 < self.playlist_manager.items.len() {
                    return Some(self.playlist_manager.items[idx + 1].path.clone());
                } else if self.playlist_manager.repeat_mode
                    == crate::gui::playlist::PlaylistRepeatMode::All
                {
                    return Some(self.playlist_manager.items[0].path.clone());
                }
            }
        }
        self.current_file
            .as_deref()
            .and_then(syncverse_common::find_next_episode)
    }

    /// Computes a stable per-media profile key (content `FileKey` if readable, else path string).
    fn compute_media_profile_key(path: &Path) -> String {
        syncverse_common::userdata::FileKey::from_path(path)
            .map(|k| format!("{}-{:08x}-{:08x}", k.size, k.head_crc, k.tail_crc))
            .unwrap_or_else(|_| path.to_string_lossy().into_owned())
    }

    /// Applies any saved per-media profile for `path` without mutating global [`Settings`].
    fn apply_media_profile_for_path(&mut self, path: &Path) {
        let key = Self::compute_media_profile_key(path);
        self.active_media_profile_key = Some(key.clone());
        self.pending_profile_audio_track = None;
        self.pending_profile_sub_track = None;

        if !self.preferences_dialog.remember_per_file {
            return;
        }
        let Some(prof) = self.media_profiles.get(&key).cloned() else {
            return;
        };

        if prof.audio_delay_ms != 0 {
            self.audio_delay_ms = prof.audio_delay_ms;
            self.controls_state
                .audio_dialog
                .set_delay_ms(prof.audio_delay_ms);
            let _ = self
                .command_tx
                .send(PlayerCommand::SetAudioDelay(prof.audio_delay_ms));
        }
        if prof.subtitle_delay_ms != 0 {
            self.subtitle_delay_ms = prof.subtitle_delay_ms;
            self.controls_state
                .subtitle_dialog
                .set_delay_ms(prof.subtitle_delay_ms);
            let _ = self
                .command_tx
                .send(PlayerCommand::SetSubtitleDelay(prof.subtitle_delay_ms));
        }
        if (prof.speed - 1.0).abs() > 1e-3 {
            let spd = (prof.speed as f64).clamp(0.25, 4.0);
            self.controls_state.speed = spd;
            self.controls_state.video_dialog.speed = spd;
            let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
        }
        if let Some(ar) = Self::parse_aspect_ratio(&prof.aspect_mode) {
            if ar != crate::gui::aspect_ratio::AspectRatioOverride::Original {
                self.apply_aspect_ratio(ar, true);
            }
        }
        self.pending_profile_audio_track = prof.audio_track_index;
        self.pending_profile_sub_track = prof.subtitle_track_index;
    }

    /// Snapshots current per-media playback settings into [`Self::media_profiles`] without
    /// mutating global [`Settings`].
    fn record_current_media_profile(&mut self) {
        if !self.preferences_dialog.remember_per_file {
            return;
        }
        let Some(key) = self.active_media_profile_key.clone() else {
            return;
        };
        let aspect_mode = if self.controls_state.aspect_ratio
            == crate::gui::aspect_ratio::AspectRatioOverride::Original
        {
            "auto".to_string()
        } else {
            self.controls_state.aspect_ratio.display_name().to_string()
        };
        let updated_epoch_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.media_profiles.put(
            key,
            syncverse_common::userdata::MediaProfile {
                audio_track_index: (!self.controls_state.audio_dialog.tracks.is_empty())
                    .then_some(self.audio_track_index),
                subtitle_track_index: self.subtitle_track_index,
                audio_delay_ms: self.audio_delay_ms,
                subtitle_delay_ms: self.subtitle_delay_ms,
                speed: self.controls_state.speed as f32,
                aspect_mode,
                updated_epoch_secs,
            },
        );
        self.media_profiles_dirty = true;
    }

    /// Persists [`Self::media_profiles`] to disk if dirty and user-settings persistence is enabled.
    fn persist_media_profiles(&mut self) {
        if self.persist_user_settings && self.media_profiles_dirty {
            if let Ok(dirs) = syncverse_common::userdata::UserDirs::from_env() {
                if self.media_profiles.save(&dirs.media_profiles_path()).is_ok() {
                    self.media_profiles_dirty = false;
                }
            }
        }
    }

    /// Returns the total cached RGBA bitmap subtitle byte size for `track_index`.
    pub fn bitmap_subtitle_track_bytes(&self, track_index: usize) -> usize {
        self.bitmap_subtitle_cues
            .get(&track_index)
            .map(|bmps| bmps.iter().map(|(_, c)| c.rgba.len()).sum())
            .unwrap_or(0)
    }

    fn apply_aspect_ratio(
        &mut self,
        ar: crate::gui::aspect_ratio::AspectRatioOverride,
        notify_core: bool,
    ) {
        self.viewport.set_aspect_override(ar);
        self.controls_state.aspect_ratio = ar;
        self.controls_state.video_dialog.set_aspect_ratio(ar);
        if let Some(pos) = crate::gui::aspect_ratio::AspectRatioOverride::ALL
            .iter()
            .position(|&r| r == ar)
        {
            self.aspect_ratio_index = pos;
        }
        if notify_core {
            let label = if ar == crate::gui::aspect_ratio::AspectRatioOverride::Original {
                "auto".to_string()
            } else {
                ar.display_name().to_string()
            };
            let _ = self.command_tx.send(PlayerCommand::SetAspectRatio(label));
            self.record_current_media_profile();
        }
    }

    fn parse_aspect_ratio(label: &str) -> Option<crate::gui::aspect_ratio::AspectRatioOverride> {
        let trimmed = label.trim();
        if trimmed.eq_ignore_ascii_case("auto") || trimmed.eq_ignore_ascii_case("original") {
            return Some(crate::gui::aspect_ratio::AspectRatioOverride::Original);
        }
        crate::gui::aspect_ratio::AspectRatioOverride::ALL
            .iter()
            .copied()
            .find(|ar| ar.display_name().eq_ignore_ascii_case(trimmed))
    }

    /// Sets the currently displayed media file path without triggering background demuxer commands.
    pub fn set_current_file(&mut self, path: Option<PathBuf>) {
        self.active_media_bookmark_key = path
            .as_deref()
            .map(Self::compute_media_bookmark_key);
        self.current_file = path;
    }

    /// Returns the active smart chapter skip policy.
    pub fn chapter_skip_policy(&self) -> syncverse_common::ChapterSkipPolicy {
        self.chapter_skip_policy
    }

    /// Updates the smart chapter skip policy.
    pub fn set_chapter_skip_policy(&mut self, policy: syncverse_common::ChapterSkipPolicy) {
        self.chapter_skip_policy = policy;
        if policy == syncverse_common::ChapterSkipPolicy::Disabled {
            self.active_chapter_skip_prompt = None;
        }
    }

    /// Returns a reference to the currently displayed skippable chapter prompt, if any.
    pub fn active_chapter_skip_prompt(&self) -> Option<&syncverse_common::SkippableChapterHit> {
        self.active_chapter_skip_prompt.as_ref()
    }

    /// Returns a reference to the active [`syncverse_common::SleepTimer`].
    pub fn sleep_timer(&self) -> &syncverse_common::SleepTimer {
        &self.sleep_timer
    }

    /// Returns a mutable reference to the active [`syncverse_common::SleepTimer`].
    pub fn sleep_timer_mut(&mut self) -> &mut syncverse_common::SleepTimer {
        &mut self.sleep_timer
    }

    /// Restores the pre-fade base volume without accidentally unmuting if audio is currently muted.
    fn restore_sleep_timer_base_volume(&mut self) {
        if let Some(base) = self.sleep_timer_base_volume.take() {
            if self.controls_state.volume.is_muted {
                self.controls_state.volume.volume =
                    base.clamp(0.0, crate::gui::controls::VolumeControlState::MAX_VOLUME);
            } else {
                let _ = self.command_tx.send(PlayerCommand::SetVolume(base));
            }
        }
        self.sleep_timer_last_sent_volume = None;
    }

    /// Arms a countdown sleep timer for `duration` starting at `now`.
    pub fn arm_sleep_timer_countdown(&mut self, duration: Duration, now: Instant) {
        self.restore_sleep_timer_base_volume();
        self.sleep_timer.set_countdown(duration, now);
        self.refresh_sleep_timer_badge(now);
        if let Some(rem) = self.sleep_timer.format_remaining(now) {
            self.osd_overlay
                .show_notification(format!("🌙 Sleep Timer: {rem}"), now);
        }
    }

    /// Arms the sleep timer to pause playback automatically at end-of-file.
    pub fn arm_sleep_timer_eof(&mut self, now: Instant) {
        self.restore_sleep_timer_base_volume();
        self.sleep_timer.set_end_of_file();
        self.refresh_sleep_timer_badge(now);
        self.osd_overlay
            .show_notification("🌙 Sleep Timer: End of File".to_string(), now);
    }

    /// Cancels any active sleep timer and restores base audio volume if a fade-out was in progress.
    pub fn cancel_sleep_timer(&mut self, now: Instant) {
        let was_active = self.sleep_timer.is_active();
        self.sleep_timer.cancel();
        self.restore_sleep_timer_base_volume();
        self.controls_state.sleep_timer_badge = None;
        if was_active {
            self.osd_overlay
                .show_notification("🌙 Sleep Timer: Off".to_string(), now);
        }
    }

    /// Updates [`ControlsBarState::sleep_timer_badge`] from the active sleep timer state.
    fn refresh_sleep_timer_badge(&mut self, now: Instant) {
        self.controls_state.sleep_timer_badge = match self.sleep_timer.mode() {
            syncverse_common::SleepTimerMode::Off => None,
            syncverse_common::SleepTimerMode::EndOfFile => Some("🌙 EOF".to_string()),
            syncverse_common::SleepTimerMode::Countdown { .. } => self
                .sleep_timer
                .format_remaining(now)
                .map(|rem| format!("🌙 {rem}")),
        };
    }

    /// Advances the sleep timer at monotonic timestamp `now`, applying smooth 5-second volume
    /// fade-out before pausing playback and cleanly restoring the base volume afterwards.
    pub fn tick_sleep_timer(&mut self, snapshot: &PlayerUiSnapshot, now: Instant) {
        if !self.sleep_timer.is_active() {
            self.controls_state.sleep_timer_badge = None;
            return;
        }

        let fade_mult = self.sleep_timer.fade_volume_multiplier(now);
        if fade_mult < 1.0 && !self.controls_state.volume.is_muted {
            let base = *self
                .sleep_timer_base_volume
                .get_or_insert(self.controls_state.volume.volume);
            let faded = (base * fade_mult).clamp(0.0, crate::gui::controls::VolumeControlState::MAX_VOLUME);
            let should_send = self
                .sleep_timer_last_sent_volume
                .is_none_or(|prev| (prev - faded).abs() > 0.005);
            if should_send {
                self.sleep_timer_last_sent_volume = Some(faded);
                let _ = self.command_tx.send(PlayerCommand::SetVolume(faded));
            }
        }

        if self.sleep_timer.tick(now) == syncverse_common::SleepTimerEvent::PauseNow {
            if snapshot.is_playing() || self.clock.is_playing() {
                let _ = self.command_tx.send(PlayerCommand::TogglePause);
                self.trigger_transport_glyph(TransportGlyphKind::Pause, now);
            }
            self.restore_sleep_timer_base_volume();
            self.controls_state.sleep_timer_badge = None;
            self.osd_overlay
                .show_notification("🌙 Sleep Timer: Playback Paused".to_string(), now);
            return;
        }

        self.refresh_sleep_timer_badge(now);
    }

    /// Returns the display label of the currently active external audio track, if any.
    pub fn active_external_audio_label(&self) -> Option<&str> {
        self.active_external_audio_label.as_deref()
    }

    /// Returns the auto-discovered sibling external audio tracks `(path, label)`.
    pub fn discovered_external_audio(&self) -> &[(PathBuf, String)] {
        &self.discovered_external_audio
    }

    /// Returns the currently displayed media file path, if any.
    pub fn current_file(&self) -> Option<&std::path::Path> {
        self.current_file.as_deref()
    }

    /// Resolves the container audio stream ID for a 0-based menu index.
    fn resolve_audio_stream_id(&self, menu_idx: usize) -> u64 {
        self.controls_state
            .audio_dialog
            .tracks
            .get(menu_idx)
            .map(|t| t.id)
            .unwrap_or(menu_idx as u64)
    }

    /// Returns the current presentation audio delay in milliseconds.
    pub fn audio_delay_ms(&self) -> i64 {
        self.audio_delay_ms
    }

    /// Returns the current presentation subtitle delay in milliseconds.
    pub fn subtitle_delay_ms(&self) -> i64 {
        self.subtitle_delay_ms
    }

    /// Returns the currently active audio track index.
    pub fn audio_track_index(&self) -> usize {
        self.audio_track_index
    }

    /// Returns the currently active subtitle track index (`None` if disabled/off).
    pub fn subtitle_track_index(&self) -> Option<usize> {
        self.subtitle_track_index
    }

    /// Returns the slice of all discovered and loaded subtitle track labels.
    pub fn subtitle_tracks(&self) -> &[String] {
        &self.subtitle_tracks
    }

    /// Captures the current video frame losslessly to ~/Pictures/Syncverse/ as PNG.
    pub fn take_screenshot(&mut self, now: Instant) {
        let t_secs = now
            .saturating_duration_since(self.app_start_instant)
            .as_secs_f64();
        if let Some(frame) = self.viewport.capture_frame() {
            self.shutter_flash.trigger(t_secs);
            let pictures_dir = std::env::var("HOME")
                .map(|h| PathBuf::from(h).join("Pictures").join("Syncverse"))
                .unwrap_or_else(|_| PathBuf::from("Pictures").join("Syncverse"));

            if let Err(e) = std::fs::create_dir_all(&pictures_dir) {
                self.osd_overlay.show_notification(format!("Screenshot error: {}", e), now);
                return;
            }

            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let filename = format!("Syncverse_Snapshot_{}.png", timestamp);
            let target_path = pictures_dir.join(&filename);

            let packed_bytes: std::borrow::Cow<'_, [u8]> = {
                let w = frame.width as usize;
                let h = frame.height as usize;
                let row_bytes = w.saturating_mul(4);
                if frame.stride == row_bytes {
                    std::borrow::Cow::Borrowed(&frame.data[..row_bytes.saturating_mul(h)])
                } else {
                    let mut packed = Vec::with_capacity(row_bytes.saturating_mul(h));
                    for y in 0..h {
                        let start = y.saturating_mul(frame.stride);
                        let end = start.saturating_add(row_bytes);
                        if end <= frame.data.len() {
                            packed.extend_from_slice(&frame.data[start..end]);
                        }
                    }
                    std::borrow::Cow::Owned(packed)
                }
            };

            match image::save_buffer_with_format(
                &target_path,
                &packed_bytes,
                frame.width,
                frame.height,
                image::ColorType::Rgba8,
                image::ImageFormat::Png,
            ) {
                Ok(_) => {
                    self.osd_overlay.show_notification(format!("📸 Saved snapshot: {}", filename), now);
                }
                Err(e) => {
                    self.osd_overlay.show_notification(format!("Screenshot failed: {}", e), now);
                }
            }
        } else {
            self.osd_overlay.show_notification("No video frame available to capture".to_string(), now);
        }
    }

    /// Dispatches a seek command with smooth presentation tracking and viewport queue invalidation.
    pub fn seek_to(&mut self, target_ms: u64, now: Instant, osd_label: Option<String>) {
        if self.is_live_stream {
            self.osd_overlay.show_notification(
                "Seeking is not available on live streams".to_string(),
                now,
            );
            return;
        }
        self.clear_preloaded_next_track();
        self.viewport.clear_pending();
        self.controls_state.pending_seek_ms = Some((target_ms, now));
        let _ = self.command_tx.send(PlayerCommand::Seek(target_ms));
        self.mpris_manager
            .emit_seeked((target_ms as i64).saturating_mul(1000));
        if let Some(msg) = osd_label {
            self.osd_overlay.show_notification(msg, now);
        }
    }

    /// Navigates to the next chapter if present, seeking to its start timestamp.
    pub fn jump_next_chapter(&mut self, current_ms: u64, now: Instant) {
        if self.controls_state.chapters.is_empty() {
            return;
        }
        let next = self
            .controls_state
            .chapters
            .iter()
            .find(|c| c.start_ms > current_ms + 1000);
        if let Some(ch) = next {
            let title = if ch.title.is_empty() { "Chapter" } else { ch.title.as_str() };
            self.seek_to(
                ch.start_ms,
                now,
                Some(format!("⏭ Next Chapter: {}", title)),
            );
        }
    }

    /// Navigates to the previous chapter if present, or restarts the current chapter.
    pub fn jump_prev_chapter(&mut self, current_ms: u64, now: Instant) {
        if self.controls_state.chapters.is_empty() {
            return;
        }
        let current_idx = self
            .controls_state
            .chapters
            .iter()
            .rposition(|c| current_ms >= c.start_ms);

        if let Some(idx) = current_idx {
            let ch = &self.controls_state.chapters[idx];
            if current_ms > ch.start_ms + 3000 || idx == 0 {
                let title = if ch.title.is_empty() { "Chapter" } else { ch.title.as_str() };
                self.seek_to(
                    ch.start_ms,
                    now,
                    Some(format!("⏮ Restart Chapter: {}", title)),
                );
            } else {
                let prev_ch = &self.controls_state.chapters[idx - 1];
                let title = if prev_ch.title.is_empty() { "Chapter" } else { prev_ch.title.as_str() };
                self.seek_to(
                    prev_ch.start_ms,
                    now,
                    Some(format!("⏮ Previous Chapter: {}", title)),
                );
            }
        }
    }

    /// Truncates any active text cues covering `at_ms` so they end cleanly at `at_ms`.
    fn truncate_active_text_cues(cues: &mut [SubtitleCue], at_ms: i64) {
        let upper = cues.partition_point(|c| c.start_ms < at_ms);
        for cue in &mut cues[..upper] {
            if cue.end_ms > at_ms {
                cue.end_ms = at_ms;
            }
        }
    }

    /// Inserts a text cue in chronological `start_ms` order, skipping exact duplicates from seeks
    /// while upgrading an unstyled duplicate in place if a styled variant arrives.
    fn insert_dedup_text_cue(cues: &mut Vec<SubtitleCue>, cue: SubtitleCue) {
        let start = cues.partition_point(|c| c.start_ms < cue.start_ms);
        let end = cues.partition_point(|c| c.start_ms <= cue.start_ms);
        for existing in &mut cues[start..end] {
            if existing.start_ms == cue.start_ms
                && existing.end_ms == cue.end_ms
                && existing.text == cue.text
            {
                if !existing.is_styled() && cue.is_styled() {
                    *existing = cue;
                }
                return;
            }
        }
        cues.insert(end, cue);
    }

    /// Selects the active subtitle track by index (`None` for Off/Disabled).
    pub fn select_subtitle_track(&mut self, track_idx: Option<usize>) {
        self.subtitle_track_index = track_idx;
        if track_idx.is_some() && self.secondary_subtitle_track_index == track_idx {
            self.secondary_subtitle_track_index = None;
            self.active_secondary_subtitle_cues.clear();
        }
        self.embedded_sub_index_gen = self.embedded_sub_index_gen.wrapping_add(1);
        self.embedded_sub_index_in_flight = None;
        self.controls_state.subtitle_dialog.select_track(track_idx);
        self.active_subtitle_cues.clear();
        self.invalidate_subtitle_cache();
        let _ = self.command_tx.send(PlayerCommand::SelectSubtitleTrack(track_idx));
    }

    /// Selects the optional secondary (dual-subtitle) track by index (`None` for Off/Disabled).
    /// Prevents selecting the same track as the active primary subtitle track.
    pub fn select_secondary_subtitle_track(&mut self, track_idx: Option<usize>) {
        let effective = if track_idx.is_some() && track_idx == self.subtitle_track_index {
            None
        } else {
            track_idx
        };
        self.secondary_subtitle_track_index = effective;
        self.active_secondary_subtitle_cues.clear();
        let _ = self
            .command_tx
            .send(PlayerCommand::SetSecondarySubtitleTrack(effective));
    }

    /// Returns the currently selected secondary (dual-subtitle) track index, if enabled.
    #[inline]
    pub fn secondary_subtitle_track_index(&self) -> Option<usize> {
        self.secondary_subtitle_track_index
    }

    /// Returns a shared reference to the native taskbar/dock progress controller.
    #[inline]
    pub fn taskbar_progress(&self) -> &crate::gui::taskbar::TaskbarProgressController {
        &self.taskbar_progress
    }

    /// Returns a shared reference to the About dialog.
    #[inline]
    pub fn about_dialog(&self) -> &AboutDialog {
        &self.about_dialog
    }

    /// Returns a mutable reference to the About dialog.
    #[inline]
    pub fn about_dialog_mut(&mut self) -> &mut AboutDialog {
        &mut self.about_dialog
    }

    /// Invalidates the active subtitle lookup cache.
    pub fn invalidate_subtitle_cache(&self) {
        if let Ok(mut cache) = self.cached_subtitle.try_borrow_mut() {
            *cache = None;
        }
    }

    /// Returns the current aspect ratio preset label.
    pub fn aspect_ratio_preset(&self) -> &'static str {
        self.viewport.aspect_override().display_name()
    }

    /// Shows a transient OSD HUD notification banner.
    pub fn show_hud_notification(&mut self, text: impl Into<String>, timestamp: Instant) {
        self.osd_overlay.show_notification(text, timestamp);
    }

    /// Returns a reference to the subtitle overlay component.
    pub fn subtitle_overlay(&self) -> &SubtitleOverlay {
        &self.subtitle_overlay
    }

    /// Returns a mutable reference to the subtitle overlay component.
    pub fn subtitle_overlay_mut(&mut self) -> &mut SubtitleOverlay {
        &mut self.subtitle_overlay
    }

    /// Returns the currently active subtitle cues slice.
    pub fn active_subtitle_cues(&self) -> &[SubtitleCue] {
        if let Some(idx) = self.subtitle_track_index {
            if idx < self.subtitle_track_data.len() {
                return &self.subtitle_track_data[idx].cues;
            }
        }
        &self.active_subtitle_cues
    }

    /// Sets the active subtitle cues directly for the currently active track.
    pub fn set_active_subtitle_cues(&mut self, cues: Vec<SubtitleCue>) {
        self.active_subtitle_cues = cues;
        self.invalidate_subtitle_cache();
    }

    /// Appends a new subtitle track with its cues and title.
    pub fn add_subtitle_track(&mut self, track: SubtitleTrack) {
        if !self.subtitle_tracks.contains(&track.title) {
            self.subtitle_tracks.push(track.title.clone());
        }
        self.subtitle_track_data.push(track);
        self.invalidate_subtitle_cache();
    }

    /// Evaluates the currently active subtitle text based on current playback PTS in milliseconds
    /// and subtitle delay.
    ///
    /// Uses an internal interval cache to eliminate redundant $O(\log N)$ cue searching and heap
    /// allocations across frames.
    pub fn current_active_subtitle(&self, pts_ms: u64) -> Option<String> {
        let track_idx = self.subtitle_track_index?;
        let query_ms = (pts_ms as i64).saturating_sub(self.subtitle_delay_ms);

        // 1. Fast-path: Check cached subtitle interval
        if let Ok(cache_ref) = self.cached_subtitle.try_borrow() {
            if let Some(ref cache) = *cache_ref {
                if cache.track_index == track_idx
                    && cache.subtitle_delay_ms == self.subtitle_delay_ms
                    && query_ms >= cache.valid_start_ms
                    && query_ms <= cache.valid_end_ms
                {
                    return cache.text.clone();
                }
            }
        }

        // 2. Cache miss: evaluate active subtitle and determine valid window
        let cues = if track_idx < self.subtitle_track_data.len() {
            &self.subtitle_track_data[track_idx].cues
        } else {
            &self.active_subtitle_cues
        };

        let active_cues = find_active_cues(cues, query_ms);

        let result_text = if active_cues.is_empty() {
            None
        } else {
            Some(
                active_cues
                    .iter()
                    .map(|c| c.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        };

        // 3. Compute mathematically exact validity interval for caching
        let (valid_start, valid_end) = if !active_cues.is_empty() {
            let earliest_end = active_cues.iter().map(|c| c.end_ms).min().unwrap_or(i64::MAX);
            let latest_start = active_cues.iter().map(|c| c.start_ms).max().unwrap_or(i64::MIN);
            let upper = cues.partition_point(|c| c.start_ms <= query_ms);
            let next_start = if upper < cues.len() {
                cues[upper].start_ms
            } else {
                i64::MAX
            };
            (latest_start, earliest_end.min(next_start.saturating_sub(1)))
        } else {
            let upper = cues.partition_point(|cue| cue.start_ms <= query_ms);
            let next_start = if upper < cues.len() {
                cues[upper].start_ms
            } else {
                i64::MAX
            };
            let prev_end = if upper > 0 {
                let candidate_start = upper.saturating_sub(64);
                cues[candidate_start..upper]
                    .iter()
                    .map(|c| c.end_ms)
                    .max()
                    .unwrap_or(i64::MIN)
                    .saturating_add(1)
            } else {
                i64::MIN
            };
            (prev_end, next_start.saturating_sub(1))
        };

        if let Ok(mut cache_mut) = self.cached_subtitle.try_borrow_mut() {
            *cache_mut = Some(CachedSubtitleLookup {
                track_index: track_idx,
                subtitle_delay_ms: self.subtitle_delay_ms,
                valid_start_ms: valid_start,
                valid_end_ms: valid_end,
                text: result_text.clone(),
            });
        }

        result_text
    }

    /// Applies a track-scoped subtitle event (text cue, bitmap cue, clear sentinel, or auto-select).
    pub fn apply_track_subtitle_event(&mut self, event: TrackSubtitleEvent, now: Instant) {
        let _ = now;
        match event {
            TrackSubtitleEvent::TextCue { track_index, cue } => {
                if cue.text.trim().is_empty() {
                    if let Some(track) = self.subtitle_track_data.get_mut(track_index) {
                        Self::truncate_active_text_cues(&mut track.cues, cue.start_ms);
                    }
                } else if let Some(track) = self.subtitle_track_data.get_mut(track_index) {
                    Self::insert_dedup_text_cue(&mut track.cues, cue);
                }
                if self.subtitle_track_index == Some(track_index) {
                    self.invalidate_subtitle_cache();
                }
            }
            TrackSubtitleEvent::BitmapCue { track_index, cue } => {
                let bmps = self.bitmap_subtitle_cues.entry(track_index).or_default();
                let start = bmps.partition_point(|(_, c)| c.start_ms < cue.start_ms);
                let end = bmps.partition_point(|(_, c)| c.start_ms <= cue.start_ms);
                if bmps[start..end].iter().any(|(_, c)| {
                    c.start_ms == cue.start_ms
                        && c.end_ms == cue.end_ms
                        && c.x == cue.x
                        && c.y == cue.y
                        && c.width == cue.width
                        && c.height == cue.height
                }) {
                    return;
                }
                for (_, prior) in &mut bmps[..end] {
                    if prior.start_ms < cue.start_ms && prior.end_ms > cue.start_ms {
                        prior.end_ms = cue.start_ms;
                    }
                }
                self.bitmap_cue_seq = self.bitmap_cue_seq.wrapping_add(1);
                let seq = self.bitmap_cue_seq;
                let cue_start_ms = cue.start_ms;
                bmps.insert(end, (seq, cue));

                // [P0-8] Enforce 32 MiB per-track RGBA byte cap, evicting oldest expired cues
                // first and falling back to oldest entries so memory never grows unboundedly.
                const MAX_BITMAP_SUBTITLE_TRACK_BYTES: usize = 32 * 1024 * 1024;
                let mut total_bytes: usize = bmps.iter().map(|(_, c)| c.rgba.len()).sum();
                while total_bytes > MAX_BITMAP_SUBTITLE_TRACK_BYTES && bmps.len() > 1 {
                    let evict_idx = bmps
                        .iter()
                        .position(|(_, c)| c.end_ms <= cue_start_ms)
                        .unwrap_or(0);
                    let (_, evicted) = bmps.remove(evict_idx);
                    total_bytes = total_bytes.saturating_sub(evicted.rgba.len());
                }
            }
            TrackSubtitleEvent::ClearActive { track_index, at_ms } => {
                if let Some(track) = self.subtitle_track_data.get_mut(track_index) {
                    Self::truncate_active_text_cues(&mut track.cues, at_ms as i64);
                }
                if let Some(bmps) = self.bitmap_subtitle_cues.get_mut(&track_index) {
                    let upper = bmps.partition_point(|(_, c)| c.start_ms < at_ms);
                    for (_, bmp) in &mut bmps[..upper] {
                        if bmp.end_ms > at_ms {
                            bmp.end_ms = at_ms;
                        }
                    }
                }
                if self.subtitle_track_index == Some(track_index) {
                    self.invalidate_subtitle_cache();
                }
            }
            TrackSubtitleEvent::AutoSelectTrack { track_index } => {
                self.subtitle_track_index = track_index;
                self.controls_state.subtitle_dialog.select_track(track_index);
                self.active_subtitle_cues.clear();
                self.invalidate_subtitle_cache();
            }
        }
    }

    /// Disjoint-borrow helper collecting all active RGBA bitmap subtitle cues at `pts_ms`.
    fn collect_active_bitmap_subtitles(
        subtitle_track_index: Option<usize>,
        bitmap_subtitle_cues: &BTreeMap<usize, Vec<(u64, SubtitleBitmapCue)>>,
        subtitle_delay_ms: i64,
        pts_ms: u64,
    ) -> Vec<(u64, &SubtitleBitmapCue)> {
        let Some(track_idx) = subtitle_track_index else {
            return Vec::new();
        };
        let Some(bmps) = bitmap_subtitle_cues.get(&track_idx) else {
            return Vec::new();
        };
        let query_ms = (pts_ms as i64).saturating_sub(subtitle_delay_ms);
        if query_ms < 0 || bmps.is_empty() {
            return Vec::new();
        }
        let query_u64 = query_ms as u64;
        let upper = bmps.partition_point(|(_, c)| c.start_ms <= query_u64);
        let mut active = Vec::new();
        for (seq, bmp) in bmps[..upper].iter().rev() {
            if bmp.start_ms <= query_u64 && query_u64 <= bmp.end_ms {
                active.push((*seq, bmp));
            } else if query_u64.saturating_sub(bmp.start_ms) > 60_000 && bmp.end_ms < query_u64 {
                break;
            }
        }
        active.reverse();
        active
    }

    /// Returns all currently active RGBA bitmap subtitle cues and their monotonic cache keys
    /// at `pts_ms` in chronological order (supporting simultaneous multi-rect PGS/DVB overlays).
    pub fn current_active_bitmap_subtitles(
        &self,
        pts_ms: u64,
    ) -> Vec<(u64, &SubtitleBitmapCue)> {
        Self::collect_active_bitmap_subtitles(
            self.subtitle_track_index,
            &self.bitmap_subtitle_cues,
            self.subtitle_delay_ms,
            pts_ms,
        )
    }

    /// Returns the most recent currently active RGBA bitmap subtitle cue and monotonic cache key
    /// at `pts_ms` (backward-compatible single-cue wrapper over [`Self::current_active_bitmap_subtitles`]).
    pub fn current_active_bitmap_subtitle(
        &self,
        pts_ms: u64,
    ) -> Option<(u64, &SubtitleBitmapCue)> {
        self.current_active_bitmap_subtitles(pts_ms).last().copied()
    }

    /// Synchronizes `subtitle_tracks` and `subtitle_dialog` items from `subtitle_track_data`.
    fn sync_subtitle_tracks_ui(&mut self) {
        self.subtitle_tracks = self
            .subtitle_track_data
            .iter()
            .map(|t| t.title.clone())
            .collect();
        if let Some(i) = self.subtitle_track_index {
            if i >= self.subtitle_track_data.len() {
                self.subtitle_track_index = None;
                self.controls_state.subtitle_dialog.select_track(None);
            }
        }
        let dialog_items: Vec<crate::gui::dialogs::SubtitleTrackItem> = self
            .subtitle_track_data
            .iter()
            .enumerate()
            .map(|(i, t)| crate::gui::dialogs::SubtitleTrackItem {
                id: i,
                title: t.title.clone(),
                language: t.language.clone(),
                format: t.format.clone(),
                is_external: t.is_external,
                file_path: None,
            })
            .collect();
        self.controls_state.subtitle_dialog.set_tracks(dialog_items);
        self.invalidate_subtitle_cache();
    }

    /// Loads and opens a media file without blocking the UI thread on directory or subtitle scans
    /// when a playback worker is connected; falls back to synchronous discovery for standalone callers.
    pub fn load_file(&mut self, path: PathBuf) {
        self.persist_media_profiles();
        self.clear_preloaded_next_track();
        let path_str = path.to_string_lossy();
        let is_stream = syncverse_demux::is_network_stream_url(&path_str);
        // Immediately interrupt any stalled FFmpeg network read before dispatching OpenFile.
        self.stream_cancel.store(true, Ordering::Release);
        self.folder_scan_gen = self.folder_scan_gen.wrapping_add(1);
        self.sub_loader_gen = self.sub_loader_gen.wrapping_add(1);
        self.embedded_sub_index_gen = self.embedded_sub_index_gen.wrapping_add(1);
        self.embedded_sub_index_in_flight = None;
        self.is_live_stream = false;
        self.viewport.reset();
        self.hw_transfer_avg_us = 0;
        self.clear_thumbnail_preview();
        self.thumbnail_worker = if is_stream {
            None
        } else {
            Some(syncverse_codecs::thumbnail::ThumbnailWorker::spawn(
                &path,
                syncverse_codecs::thumbnail::ThumbnailConfig::default(),
            ))
        };
        self.resume_banner = None;
        self.pending_cover_art = None;
        self.cover_art_texture = None;
        self.mpris_manager.set_cover_art_bytes(None);
        if !is_stream {
            self.recent_files.add_file(&path);
            self.refresh_recent_resume_progress();
        } else {
            self.record_stream_url_played(&path_str);
        }
        let worker_connected = self.command_tx.send(PlayerCommand::OpenFile(path.clone())).is_ok();
        self.active_media_bookmark_key = Some(Self::compute_media_bookmark_key(&path));
        self.current_file = if is_stream { None } else { Some(path.clone()) };
        let filename = if is_stream {
            path_str
                .split(['?', '#'])
                .next()
                .and_then(|base| base.rsplit('/').find(|seg| !seg.is_empty()))
                .unwrap_or("Network Stream")
                .to_string()
        } else {
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Media")
                .to_string()
        };
        self.is_loading_file = if worker_connected {
            Some((filename.clone(), Instant::now()))
        } else {
            None
        };
        let hwdec_label = match self.controls_state.video_dialog.hwdec_mode.as_str() {
            "vaapi" => "VA-API",
            "auto" => "Auto (VA-API)",
            _ => "Software",
        };
        self.controls_state
            .video_dialog
            .set_active_hwdec_backend(hwdec_label);
        self.current_window_title = format!("{} — Syncverse", filename);
        self.sidebar_state.local_ready = true;
        self.subtitle_track_index = None;
        self.secondary_subtitle_track_index = None;
        self.subtitle_tracks.clear();
        self.subtitle_track_data.clear();
        self.active_subtitle_cues.clear();
        self.active_secondary_subtitle_cues.clear();
        self.bitmap_subtitle_cues.clear();
        self.controls_state.subtitle_dialog.tracks.clear();
        self.controls_state.subtitle_dialog.is_loading_external = false;
        self.controls_state.subtitle_dialog.status_message = None;
        self.controls_state.subtitle_dialog.status_is_error = false;
        self.invalidate_subtitle_cache();
        self.subtitle_delay_ms = 0;
        self.audio_track_index = 0;
        self.audio_tracks.clear();
        self.active_external_audio_label = None;
        self.discovered_external_audio.clear();
        self.controls_state.audio_dialog.tracks.clear();
        self.controls_state.chapters.clear();
        self.chapter_skip_tracker.reset();
        self.active_chapter_skip_prompt = None;
        self.controls_state.pending_seek_ms = None;
        self.controls_state.drag_pts_ms = None;
        self.ab_repeat.clear();
        self.controls_state.ab_repeat.clear();
        self.viewport.set_audio_spectrum(SpectrumSnapshot::default());
        if is_stream {
            self.active_media_profile_key = None;
            // Network streams must not trigger local disk directory scans or sidecar subtitle probing.
            return;
        }
        self.apply_media_profile_for_path(&path);
        if worker_connected {
            if !self.playlist_manager.set_current_file(&path) {
                let scan_tx = self.bg_folder_scan_tx.clone();
                let scan_path = path;
                let scan_gen = self.folder_scan_gen;
                let _ = std::thread::Builder::new()
                    .name("syncverse-folder-scan".to_string())
                    .spawn(move || {
                        let Some(parent) = scan_path.parent() else {
                            return;
                        };
                        let mut discovered = Vec::new();
                        if let Ok(entries) = std::fs::read_dir(parent) {
                            for entry in entries.flatten() {
                                let p = entry.path();
                                if p.is_file() {
                                    let ext = p
                                        .extension()
                                        .and_then(|e| e.to_str())
                                        .unwrap_or("")
                                        .to_ascii_lowercase();
                                    if crate::gui::playlist::SUPPORTED_PLAYLIST_EXTENSIONS
                                        .contains(&ext.as_str())
                                    {
                                        discovered.push(p);
                                    }
                                }
                            }
                        }
                        discovered.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
                        let _ = scan_tx.send((scan_gen, scan_path, discovered));
                    });
            }
        } else {
            if !self.playlist_manager.set_current_file(&path) {
                self.playlist_manager.scan_folder_of_file(&path);
            }
            let scanned = syncverse_demux::subtitles::scan_external_subtitles(&path);
            for (idx, t) in scanned.into_iter().enumerate() {
                let ui_cues: Vec<crate::gui::subtitle_overlay::SubtitleCue> = t
                    .cues
                    .iter()
                    .map(crate::gui::subtitle_overlay::SubtitleCue::from)
                    .collect();
                let is_ext = t.source == syncverse_common::subtitles::SubtitleSource::External;
                self.subtitle_track_data.push(SubtitleTrack::with_format_and_origin(
                    idx,
                    t.title,
                    t.language,
                    ui_cues,
                    t.format.to_uppercase(),
                    is_ext,
                ));
            }
            self.sync_subtitle_tracks_ui();
        }
    }

    /// Jumps to the previous media file in the active folder or playlist queue.
    pub fn play_previous_file(&mut self, now: Instant) {
        if let Some(prev) = self.playlist_manager.previous_track() {
            let fname = prev.file_name().and_then(|s| s.to_str()).unwrap_or("Media").to_string();
            self.load_file(prev);
            self.osd_overlay.show_notification(format!("Previous: {fname}"), now);
        } else {
            self.osd_overlay.show_notification("Start of Playlist".to_string(), now);
        }
    }

    /// Jumps to the next media file in the active folder or playlist queue.
    pub fn play_next_file(&mut self, now: Instant) {
        if let Some(next) = self.playlist_manager.next_track() {
            let fname = next.file_name().and_then(|s| s.to_str()).unwrap_or("Media").to_string();
            self.load_file(next);
            self.osd_overlay.show_notification(format!("Next: {fname}"), now);
        } else {
            self.osd_overlay.show_notification("End of Playlist".to_string(), now);
        }
    }

    /// Advances the A-B repeat playback looping state machine at current presentation timestamp.
    fn loop_room_role(&self) -> crate::gui::ab_loop::LoopRoomRole {
        if self.sidebar_state.members.len() <= 1 {
            return crate::gui::ab_loop::LoopRoomRole::Solo;
        }
        if let Some(local) = self.sidebar_state.members.iter().find(|m| m.is_local) {
            if local.is_host {
                crate::gui::ab_loop::LoopRoomRole::Host
            } else {
                crate::gui::ab_loop::LoopRoomRole::Client
            }
        } else {
            crate::gui::ab_loop::LoopRoomRole::Solo
        }
    }

    /// Cycles the A-B repeat loop state (disabled when acting as a watch-party client or on live streams).
    pub fn cycle_ab_repeat(&mut self, current_pts_ms: u64, now: Instant) {
        if self.is_live_stream {
            self.osd_overlay.show_notification(
                "A-B Loop is not available on live streams".to_string(),
                now,
            );
            return;
        }
        let role = self.loop_room_role();
        if crate::gui::ab_loop::ab_loop_policy(role) == crate::gui::ab_loop::AbLoopPolicy::Disabled
        {
            self.osd_overlay
                .show_notification(crate::gui::ab_loop::AB_LOOP_CLIENT_DISABLED_HUD, now);
            return;
        }
        self.ab_repeat = self.ab_repeat.cycle(current_pts_ms);
        self.controls_state.ab_repeat = self.ab_repeat;
        self.controls_state.ab_loop_editable =
            crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                != crate::gui::ab_loop::AbLoopPolicy::Disabled;
        self.osd_overlay.show_notification(self.ab_repeat.status_text(), now);
    }

    /// Loads an external subtitle file (.srt, .vtt, .ass, .ssa, .sub) asynchronously in a background
    /// thread, parses its cues without blocking the UI thread, registers it as active, and
    /// dispatches `PlayerCommand::LoadExternalSubtitle` to the core playback runtime.
    pub fn load_external_subtitle_file(&mut self, path: PathBuf, now: Instant) {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("External Subtitle")
            .to_string();

        self.controls_state.subtitle_dialog.is_loading_external = true;
        self.controls_state.subtitle_dialog.status_is_error = false;
        self.controls_state.subtitle_dialog.status_message =
            Some(format!("Loading external subtitle: {}", filename));

        let track_id = self.subtitle_track_data.len();
        let fps = self
            .controls_state
            .video_dialog
            .metadata
            .frame_rate
            .filter(|&r| r > 1.0)
            .unwrap_or(23.976);
        self.sub_loader_gen = self.sub_loader_gen.wrapping_add(1);
        let load_gen = self.sub_loader_gen;
        let path_clone = path.clone();
        let tx = self.bg_subtitle_tx.clone();

        let _ = std::thread::Builder::new()
            .name("syncverse-sub-loader".to_string())
            .spawn(move || {
                let res = (|| -> Result<SubtitleTrack, String> {
                    let raw_content = syncverse_demux::subtitles::read_subtitle_text_lossy(&path_clone)
                        .map_err(|e| e.to_string())?;
                    let parsed_cues = match ext.as_str() {
                        "srt" => syncverse_demux::subtitles::parse_srt(&raw_content).map_err(|e| e.to_string())?,
                        "vtt" => syncverse_demux::subtitles::parse_vtt(&raw_content).map_err(|e| e.to_string())?,
                        "ass" | "ssa" => syncverse_demux::subtitles::parse_ass(&raw_content).map_err(|e| e.to_string())?,
                        "sub" => syncverse_demux::subtitles::parse_microdvd(&raw_content, Some(fps))
                            .map_err(|e| e.to_string())?,
                        other => return Err(format!("Unsupported subtitle format: .{other}")),
                    };
                    let ui_cues: Vec<crate::gui::subtitle_overlay::SubtitleCue> = parsed_cues
                        .iter()
                        .map(crate::gui::subtitle_overlay::SubtitleCue::from)
                        .collect();
                    Ok(SubtitleTrack::with_format_and_origin(
                        track_id,
                        filename,
                        None,
                        ui_cues,
                        ext.to_uppercase(),
                        true,
                    ))
                })();
                let _ = tx.send((load_gen, path_clone, res));
            });

        self.osd_overlay.show_notification(
            "Loading subtitles...".to_string(),
            now,
        );
    }

    /// Attaches a shared stream cancellation trigger that is raised immediately before
    /// dispatching `Stop` or `OpenFile` so FFmpeg's `AVIOInterruptCB` unblocks stalled network I/O.
    pub fn set_stream_cancel_trigger(&mut self, cancel: Arc<AtomicBool>) {
        self.stream_cancel = cancel;
    }

    /// Returns `true` when `format` names a bitmap-only subtitle codec (PGS, VobSub, DVB, XSUB).
    fn is_bitmap_subtitle_format(format: &str) -> bool {
        matches!(
            format.trim().to_ascii_lowercase().as_str(),
            "pgs"
                | "pgssub"
                | "hdmv_pgs_subtitle"
                | "vobsub"
                | "dvdsub"
                | "dvd_subtitle"
                | "dvb"
                | "dvbsub"
                | "dvb_subtitle"
                | "xsub"
                | "bitmap"
        )
    }

    /// Starts a generation-fenced background pass indexing all text cues of the selected embedded
    /// subtitle track from the active local container file when cues have not been populated yet.
    fn maybe_start_embedded_subtitle_index(&mut self) {
        let target_idx = self
            .subtitle_track_index
            .or_else(|| (!self.subtitle_track_data.is_empty()).then_some(0));
        let Some(track_idx) = target_idx else {
            self.subtitle_search_dialog.is_bitmap_track = false;
            self.subtitle_search_dialog.is_indexing = false;
            return;
        };
        let Some(track) = self.subtitle_track_data.get(track_idx) else {
            self.subtitle_search_dialog.is_bitmap_track = false;
            self.subtitle_search_dialog.is_indexing = false;
            return;
        };

        if Self::is_bitmap_subtitle_format(&track.format) {
            self.subtitle_search_dialog.is_bitmap_track = true;
            self.subtitle_search_dialog.is_indexing = false;
            return;
        }
        self.subtitle_search_dialog.is_bitmap_track = false;

        if track.is_external || !track.cues.is_empty() {
            self.subtitle_search_dialog.is_indexing = false;
            return;
        }

        let Some(media_path) = self.current_file.clone() else {
            self.subtitle_search_dialog.is_indexing = false;
            return;
        };
        if syncverse_demux::is_network_stream_url(&media_path.to_string_lossy())
            || !media_path.exists()
        {
            self.subtitle_search_dialog.is_indexing = false;
            return;
        }

        let gen = self.embedded_sub_index_gen;
        if self.embedded_sub_index_in_flight == Some((gen, track_idx)) {
            self.subtitle_search_dialog.is_indexing = true;
            return;
        }

        self.embedded_sub_index_in_flight = Some((gen, track_idx));
        self.subtitle_search_dialog.is_indexing = true;
        let stream_track_id = track.id as u64;
        let codec_name = track.format.clone();
        let tx = self.bg_embedded_sub_tx.clone();

        let _ = std::thread::Builder::new()
            .name("syncverse-sub-indexer".to_string())
            .spawn(move || {
                use syncverse_demux::Demuxer;
                let res = (|| -> Result<Vec<SubtitleCue>, String> {
                    let mut demuxer = syncverse_demux::UniversalDemuxer::open_file(&media_path)
                        .map_err(|e| e.to_string())?;
                    demuxer.set_active_streams(None, None, false);
                    demuxer.set_active_subtitle_track(Some(stream_track_id));
                    let mut decoder =
                        syncverse_codecs::subtitle_decoder::UniversalSubtitleDecoder::new_packet_parser(
                            &codec_name,
                        );
                    let mut cues: Vec<SubtitleCue> = Vec::new();
                    while let Ok(Some(pkt)) = demuxer.read_packet() {
                        if pkt.track_id != stream_track_id {
                            continue;
                        }
                        if let Ok(events) =
                            decoder.decode_packet(&pkt.data, pkt.pts_ms, pkt.duration_ms)
                        {
                            for ev in events {
                                match ev {
                                    syncverse_codecs::subtitle_decoder::DecodedSubtitleEvent::Cue(c) => {
                                        if !c.text.trim().is_empty() {
                                            cues.push(SubtitleCue::from(&c));
                                        }
                                    }
                                    syncverse_codecs::subtitle_decoder::DecodedSubtitleEvent::ClearActive { at_ms } => {
                                        let at_i64 = at_ms as i64;
                                        for prev in cues.iter_mut().rev().take(4) {
                                            if prev.end_ms > at_i64 && prev.start_ms < at_i64 {
                                                prev.end_ms = at_i64;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    cues.sort_by_key(|c| (c.start_ms, c.end_ms));
                    Ok(cues)
                })();
                let _ = tx.send((gen, track_idx, res));
            });
    }

    /// Appends a new chat record to the local in-memory view.
    pub fn add_chat_record(&mut self, record: ChatRecord) {
        self.chat_records.push(record);
    }
}

impl SyncverseApp {
    /// Runs a single headless UI frame to drain queued [`UiEvent`]s and update UI state
    /// (such as `sidebar_state`) without requiring a native window or caller `egui` dependency.
    pub fn pump_headless_frame(&mut self) {
        let ctx = Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            self.render_ui(ui);
        });
        out.textures_delta.clear();
    }

    /// Renders one complete application frame into the provided `egui::Ui`.
    ///
    /// Exposed publicly so headless layout and interaction tests can drive `SyncverseApp`
    /// via `egui::Context::run_ui` without requiring a windowing `eframe::Frame`.
    pub fn render_ui(&mut self, ui: &mut egui::Ui) {
        self.render_ui_at(ui, Instant::now());
    }

    /// Renders one complete application frame at an explicit monotonic timestamp `now`.
    pub fn render_ui_at(&mut self, ui: &mut egui::Ui, now: Instant) {
        let ctx: Context = ui.ctx().clone();
        if !self.theme_applied {
            crate::gui::theme::apply_syncverse_theme_with(
                &ctx,
                self.preferences_dialog.theme_mode,
                self.preferences_dialog.accent_color,
            );
            if (self.preferences_dialog.ui_zoom - 1.0).abs() > 0.001 {
                ctx.set_zoom_factor(self.preferences_dialog.ui_zoom);
            }
            self.theme_applied = true;
        }

        // Record per-frame render delta into zero-alloc StatsOverlay inline ring buffer.
        let dt_ms = if let Some(prev) = self.last_frame_instant {
            let elapsed_ms = now.saturating_duration_since(prev).as_secs_f32() * 1000.0;
            if elapsed_ms > 0.0 {
                elapsed_ms
            } else {
                ctx.input(|i| i.unstable_dt * 1000.0)
            }
        } else {
            ctx.input(|i| i.unstable_dt * 1000.0)
        };
        self.last_frame_instant = Some(now);
        self.stats_overlay.record_frame_time_ms(dt_ms);

        // Scan raw events for any Event::Paste to keep cached clipboard text fresh without cloning Vec<Event>
        ctx.input(|i| {
            for ev in &i.raw.events {
                if let egui::Event::Paste(text) = ev {
                    self.cached_clipboard = Some(text.clone());
                }
            }
        });

        // 0. Drain events from playback runtime and local UI workers
        let mut events = Vec::new();
        while let Ok(event) = self.event_rx.try_recv() {
            events.push(event);
        }
        while let Ok(event) = self.local_event_rx.try_recv() {
            events.push(event);
        }

        for event in events {
            match event {
                UiEvent::NewChatRecord(record) => {
                    self.chat_records.push(record);
                    self.sidebar_state.autoscroll = true;
                    if !self.sidebar_state.is_expanded {
                        self.sidebar_state.unread_count =
                            self.sidebar_state.unread_count.saturating_add(1);
                    }
                }
                UiEvent::RoomMembersUpdated(members) => {
                    let was_host = self
                        .sidebar_state
                        .members
                        .iter()
                        .any(|m| m.is_local && m.is_host);
                    if let Some(local) = members.iter().find(|m| m.is_local) {
                        self.sidebar_state.local_ready = local.is_ready;
                    }
                    self.sidebar_state.members = members;
                    self.host_dialog.is_hosting_pending = false;
                    let is_now_host = self
                        .sidebar_state
                        .members
                        .iter()
                        .any(|m| m.is_local && m.is_host);
                    if !was_host && is_now_host && !self.playlist_manager.items.is_empty() {
                        self.emit_shared_playlist_sync();
                    }
                }
                UiEvent::UnpauseBlocked {
                    unready_peers,
                    message,
                } => {
                    self.unpause_blocked_banner = Some(UnpauseBlockedBanner {
                        unready_peers,
                        message,
                        timestamp: now,
                    });
                }
                UiEvent::UpdateAvailable {
                    latest_version,
                    release_url,
                    download_url,
                } => {
                    let (prev_checksums, prev_sha) = self
                        .update_info
                        .as_ref()
                        .map(|u| (u.checksums_url.clone(), u.expected_sha256.clone()))
                        .unwrap_or((None, None));
                    self.update_info = Some(UpdateBannerInfo {
                        latest_version,
                        release_url,
                        download_url,
                        checksums_url: prev_checksums,
                        expected_sha256: prev_sha,
                    });
                    self.is_update_banner_dismissed = false;
                    self.update_status_toast = None;
                }
                UiEvent::UpdateChecked {
                    is_latest,
                    current_version,
                } => {
                    if is_latest {
                        self.update_status_toast = Some((
                            format!("Syncverse v{} is up to date!", current_version),
                            now,
                        ));
                    }
                }
                UiEvent::UpdateFailed { error } => {
                    self.update_status_toast = Some((
                        format!("Update check failed: {}", error),
                        now,
                    ));
                }
                UiEvent::HudNotification { text, timestamp } => {
                    if text.starts_with("Error opening ") || text.starts_with("Failed to open") {
                        self.is_loading_file = None;
                    }
                    let lower = text.to_ascii_lowercase();
                    if lower.contains("hole punch") || lower.contains("punch") {
                        self.host_dialog.is_punching_peer = false;
                        let is_ok = !lower.contains("before")
                            && !lower.contains("fail")
                            && !lower.contains("invalid")
                            && !lower.contains("error");
                        self.host_dialog.punch_status = Some((text.clone(), is_ok));
                    }
                    self.osd_overlay.show_notification(text, timestamp);
                }
                UiEvent::AudioTrackSelected { track_id, name } => {
                    self.controls_state.audio_dialog.select_track(track_id);
                    if let Some(pos) = self
                        .controls_state
                        .audio_dialog
                        .tracks
                        .iter()
                        .position(|t| t.id == track_id)
                        .or_else(|| self.audio_tracks.iter().position(|t| t == &name))
                    {
                        self.audio_track_index = pos;
                    }
                    ctx.request_repaint();
                    self.record_current_media_profile();
                    self.osd_overlay.show_notification(format!("Audio: {}", name), now);
                }
                UiEvent::SubtitleTrackSelected { track_index, name } => {
                    self.subtitle_track_index = track_index;
                    self.controls_state.subtitle_dialog.select_track(track_index);
                    self.active_subtitle_cues.clear();
                    self.viewport.clear_bitmap_subtitle();
                    self.invalidate_subtitle_cache();
                    ctx.request_repaint();
                    self.record_current_media_profile();
                    let msg = if name == "Off" || track_index.is_none() {
                        "Subtitles: Off".to_string()
                    } else {
                        format!("Subtitles: {}", name)
                    };
                    self.osd_overlay.show_notification(msg, now);
                }
                UiEvent::AudioDelayChanged(ms) => {
                    self.audio_delay_ms = ms;
                    self.controls_state.audio_dialog.set_delay_ms(ms);
                    self.record_current_media_profile();
                    self.osd_overlay.show_notification(format!("Audio Delay: {:+} ms", ms), now);
                }
                UiEvent::SubtitleDelayChanged(ms) => {
                    self.subtitle_delay_ms = ms;
                    self.controls_state.subtitle_dialog.set_delay_ms(ms);
                    self.invalidate_subtitle_cache();
                    ctx.request_repaint();
                    self.record_current_media_profile();
                    self.osd_overlay.show_notification(format!("Subtitle Delay: {:+} ms", ms), now);
                }
                UiEvent::TracksDiscovered {
                    audio_tracks,
                    subtitle_tracks,
                } => {
                    self.audio_tracks = audio_tracks.clone();
                    if self.controls_state.audio_dialog.tracks.is_empty() {
                        let items: Vec<crate::gui::dialogs::AudioTrackItem> = audio_tracks
                            .iter()
                            .enumerate()
                            .map(|(i, name)| crate::gui::dialogs::AudioTrackItem {
                                id: i as u64,
                                title: name.clone(),
                                language: None,
                                codec: String::new(),
                                channels: None,
                                sample_rate: None,
                            })
                            .collect();
                        self.controls_state.audio_dialog.set_tracks(items);
                    }
                    if self.subtitle_tracks.is_empty() {
                        self.subtitle_tracks = subtitle_tracks;
                    }
                }
                UiEvent::AudioDataDiscovered(tracks) => {
                    self.controls_state.audio_dialog.set_tracks(tracks);
                    if let Some(saved_idx) = self.pending_profile_audio_track.take() {
                        if let Some(item) = self.controls_state.audio_dialog.tracks.get(saved_idx) {
                            let track_id = item.id;
                            self.audio_track_index = saved_idx;
                            let _ = self
                                .command_tx
                                .send(PlayerCommand::SelectAudioTrack(track_id));
                        }
                    }
                }
                UiEvent::VideoMetadataDiscovered(meta) => {
                    if let Some((sar_num, sar_den)) = meta.sample_aspect_ratio {
                        self.viewport.set_sample_aspect_ratio(sar_num, sar_den);
                    } else {
                        self.viewport.set_sample_aspect_ratio(1, 1);
                    }
                    self.viewport
                        .set_rotation_degrees(meta.rotation_degrees.unwrap_or(0));
                    if let Some(ref codec) = meta.codec {
                        let lower = codec.to_ascii_lowercase();
                        if lower.contains("va-api") || lower.contains("vaapi") {
                            self.controls_state
                                .video_dialog
                                .set_active_hwdec_backend("VA-API");
                        } else if lower.contains("d3d11va") {
                            self.controls_state
                                .video_dialog
                                .set_active_hwdec_backend("D3D11VA");
                        } else if lower.contains("vulkan") {
                            self.controls_state
                                .video_dialog
                                .set_active_hwdec_backend("Vulkan");
                        } else if lower.contains("cuda") || lower.contains("nvdec") {
                            self.controls_state
                                .video_dialog
                                .set_active_hwdec_backend("CUDA");
                        } else if self.controls_state.video_dialog.hwdec_mode == "off" {
                            self.controls_state
                                .video_dialog
                                .set_active_hwdec_backend("Software");
                        }
                    }
                    self.controls_state.video_dialog.set_metadata(meta);
                }
                UiEvent::SubtitleDataDiscovered(tracks) => {
                    let mut merged = tracks;
                    for existing in self.subtitle_track_data.drain(..) {
                        if existing.is_external
                            && !merged.iter().any(|t| t.title == existing.title)
                        {
                            merged.push(existing);
                        }
                    }
                    self.subtitle_track_data = merged;
                    self.sync_subtitle_tracks_ui();
                    if let Some(saved_sub) = self.pending_profile_sub_track.take() {
                        if saved_sub < self.subtitle_track_data.len() {
                            self.subtitle_track_index = Some(saved_sub);
                            self.controls_state.subtitle_dialog.select_track(Some(saved_sub));
                            let _ = self
                                .command_tx
                                .send(PlayerCommand::SelectSubtitleTrack(Some(saved_sub)));
                        }
                    }
                    ctx.request_repaint();
                }
                UiEvent::SubtitleCueDemuxed(cue) => {
                    if cue.text.trim().is_empty() {
                        // ClearActive sentinel emitted for mov_text empty/clear packets
                        if let Some(idx) = self.subtitle_track_index {
                            if idx < self.subtitle_track_data.len() {
                                Self::truncate_active_text_cues(
                                    &mut self.subtitle_track_data[idx].cues,
                                    cue.start_ms,
                                );
                            }
                        }
                        Self::truncate_active_text_cues(&mut self.active_subtitle_cues, cue.start_ms);
                    } else if let Some(idx) = self.subtitle_track_index {
                        if idx < self.subtitle_track_data.len() {
                            Self::insert_dedup_text_cue(
                                &mut self.subtitle_track_data[idx].cues,
                                cue,
                            );
                        } else {
                            Self::insert_dedup_text_cue(&mut self.active_subtitle_cues, cue);
                        }
                    } else {
                        Self::insert_dedup_text_cue(&mut self.active_subtitle_cues, cue);
                    }
                    self.invalidate_subtitle_cache();
                    ctx.request_repaint();
                }
                UiEvent::FloatingReaction { emoji, username } => {
                    let target_rect = self
                        .viewport
                        .last_video_rect()
                        .unwrap_or_else(|| egui::Rect::from_min_size(egui::Pos2::new(100.0, 100.0), egui::vec2(600.0, 400.0)));
                    self.reaction_system.spawn(emoji, Some(username), target_rect);
                    ctx.request_repaint();
                }
                UiEvent::UpnpStatusUpdated {
                    is_mapped,
                    external_ip,
                    port,
                    message,
                } => {
                    let toast = if is_mapped {
                        format!(
                            "UPnP: Port {} mapped ({})",
                            port,
                            external_ip.as_deref().unwrap_or("Public IP")
                        )
                    } else {
                        format!("UPnP: {}", message)
                    };
                    if is_mapped {
                        if let Some(ref ip) = external_ip {
                            let trimmed_ip = ip.trim();
                            if !trimmed_ip.is_empty() {
                                let formatted = if trimmed_ip.parse::<std::net::SocketAddr>().is_ok() {
                                    trimmed_ip.to_string()
                                } else {
                                    format!("{trimmed_ip}:{port}")
                                };
                                self.host_dialog.public_addr = Some(formatted);
                                if self.sidebar_state.members.iter().any(|m| m.is_local && m.is_host) {
                                    self.sidebar_state.active_invite_link =
                                        Some(self.host_dialog.invite_link());
                                }
                            }
                        }
                    }
                    self.host_dialog.is_upnp_mapping = false;
                    self.host_dialog.upnp_status_text = Some(toast.clone());
                    self.osd_overlay.show_notification(toast, now);
                }
                UiEvent::ChaptersDiscovered(chapters) => {
                    self.controls_state.chapters = chapters;
                    self.chapter_skip_tracker.reset();
                    self.active_chapter_skip_prompt = None;
                }
                UiEvent::CoverArtDiscovered(bytes) => {
                    self.mpris_manager.set_cover_art_bytes(bytes.as_deref());
                    match bytes {
                        Some(data) => {
                            self.pending_cover_art = Some(data);
                        }
                        None => {
                            self.pending_cover_art = None;
                            self.cover_art_texture = None;
                        }
                    }
                }
                UiEvent::EmbeddedFontsDiscovered(fonts) => {
                    self.register_embedded_fonts(&ctx, fonts);
                }
                UiEvent::BookmarksUpdated(bookmarks) => {
                    self.bookmarks = bookmarks;
                }
                UiEvent::WatchPartyTelemetryUpdated {
                    barrier_countdown,
                    buffering_peers,
                } => {
                    self.sidebar_state.barrier_countdown = barrier_countdown;
                    self.sidebar_state.buffering_peers = buffering_peers;
                    self.controls_state.barrier_pending = barrier_countdown.is_some();
                }
                UiEvent::PlaybackEofReached => {
                    self.last_preloaded_next_path = None;
                    if self.sleep_timer.on_eof() == syncverse_common::SleepTimerEvent::PauseNow {
                        self.restore_sleep_timer_base_volume();
                        self.controls_state.sleep_timer_badge = None;
                        self.osd_overlay.show_notification(
                            "🌙 Sleep Timer: Paused at End of File".to_string(),
                            now,
                        );
                    } else if self.ab_repeat.is_active() {
                        if let Some(a_ms) = self.ab_repeat.point_a() {
                            self.seek_to(a_ms, now, Some("A-B Loop Restart".to_string()));
                            let _ = self.command_tx.send(PlayerCommand::TogglePause);
                        }
                    } else if self.playlist_manager.repeat_mode == crate::gui::playlist::PlaylistRepeatMode::Track {
                        self.seek_to(0, now, Some("Repeating Track".to_string()));
                        let _ = self.command_tx.send(PlayerCommand::TogglePause);
                    } else if let Some(next) = self.playlist_manager.next_track() {
                        let fname = next
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Media")
                            .to_string();
                        self.load_file(next);
                        self.osd_overlay.show_notification(format!("Next: {fname}"), now);
                    } else if self.is_solo_playback() {
                        if let Some(next_ep) = self
                            .current_file
                            .as_deref()
                            .and_then(syncverse_common::find_next_episode)
                        {
                            let fname = next_ep
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or("Next Episode")
                                .to_string();
                            self.load_file(next_ep);
                            self.osd_overlay
                                .show_notification(format!("Up Next: {fname}"), now);
                        } else {
                            self.osd_overlay
                                .show_notification("End of Playlist".to_string(), now);
                        }
                    } else {
                        self.osd_overlay
                            .show_notification("End of Playlist".to_string(), now);
                    }
                }
                UiEvent::ResumeAvailable {
                    pos_ms,
                    duration_ms,
                } => {
                    self.resume_banner = Some(ResumeBannerState {
                        pos_ms,
                        duration_ms,
                        shown_at: now,
                    });
                }
                UiEvent::AspectRatioRestored(label) => {
                    if let Some(ar) = Self::parse_aspect_ratio(&label) {
                        self.apply_aspect_ratio(ar, false);
                    }
                }
                UiEvent::PartyConnectionState { state } => {
                    self.connect_dialog.is_connecting_pending = false;
                    self.host_dialog.is_hosting_pending = false;
                    match &state {
                        crate::event::PartyConnectionState::Reconnecting { attempt } => {
                            self.osd_overlay.show_notification(
                                format!("Reconnecting to host... (attempt {})", attempt),
                                now,
                            );
                        }
                        crate::event::PartyConnectionState::Failed { reason } => {
                            self.sidebar_state.room_locked = false;
                            self.sidebar_state.sync_telemetry_history.clear();
                            self.last_sync_telemetry_sample_at = None;
                            self.osd_overlay.show_notification(
                                format!("Watch party failed: {}", reason),
                                now,
                            );
                        }
                        crate::event::PartyConnectionState::Closed => {
                            self.sidebar_state.room_locked = false;
                            self.sidebar_state.sync_telemetry_history.clear();
                            self.last_sync_telemetry_sample_at = None;
                            self.osd_overlay
                                .show_notification("Watch party closed", now);
                        }
                        _ => {}
                    }
                    self.sidebar_state.party_connection_state =
                        if matches!(state, crate::event::PartyConnectionState::Closed) {
                            None
                        } else {
                            Some(state)
                        };
                }
                UiEvent::NatReport {
                    kind,
                    public_addr,
                    error,
                } => {
                    let err_str = error.map(|e| e.to_string());
                    self.host_dialog.is_probing_stun = false;
                    self.host_dialog.nat_kind = Some(kind);
                    self.host_dialog.public_addr = public_addr.clone();
                    self.host_dialog.nat_error = err_str.clone();
                    self.connect_dialog.is_probing_stun = false;
                    self.connect_dialog.nat_kind = Some(kind);
                    self.connect_dialog.public_addr = public_addr;
                    self.connect_dialog.nat_error = err_str;
                }
                UiEvent::BitmapSubtitleOverlay(overlay) => {
                    self.viewport.set_bitmap_subtitle(overlay);
                    ctx.request_repaint();
                }
                UiEvent::AudioOutputDevicesDiscovered(devices) => {
                    self.controls_state.audio_dialog.available_output_devices = devices;
                }
                UiEvent::HostLockChanged(locked) => {
                    self.sidebar_state.host_locked = locked;
                }
                UiEvent::RoomLockChanged(locked) => {
                    self.sidebar_state.room_locked = locked;
                }
                UiEvent::SharedPlaylistUpdated(mut items) => {
                    for (title, _duration_ms, found_locally) in &mut items {
                        if !*found_locally {
                            let target_base = crate::gui::sidebar::extract_basename(title);
                            let in_playlist = self.playlist_manager.items.iter().any(|item| {
                                crate::gui::sidebar::extract_basename(&item.filename)
                                    .eq_ignore_ascii_case(target_base)
                            });
                            let in_recent = self.recent_files.recent_paths.iter().any(|p| {
                                p.file_name()
                                    .and_then(|n| n.to_str())
                                    .is_some_and(|n| n.eq_ignore_ascii_case(target_base))
                            });
                            if in_playlist || in_recent {
                                *found_locally = true;
                            }
                        }
                    }
                    self.sidebar_state.shared_queue_items = items;
                }
                UiEvent::SecondarySubtitleTrackChanged(track_index) => {
                    self.secondary_subtitle_track_index = track_index;
                    if track_index.is_none() {
                        self.active_secondary_subtitle_cues.clear();
                    }
                    ctx.request_repaint();
                }
                UiEvent::SecondarySubtitleCues(cues) => {
                    self.active_secondary_subtitle_cues = cues;
                    ctx.request_repaint();
                }
                UiEvent::AudioTelemetryUpdated {
                    momentary_lufs,
                    sample_peak_dbfs,
                    sample_rate,
                    channels,
                    agc_gain_db,
                } => {
                    self.effects_dialog.update_audio_telemetry(
                        momentary_lufs,
                        sample_peak_dbfs,
                        sample_rate,
                        channels,
                    );
                    self.effects_dialog.update_agc_gain_db(agc_gain_db);
                    if self.effects_dialog.is_open || self.stats_overlay.is_visible() {
                        ctx.request_repaint();
                    }
                }
                UiEvent::VideoTelemetryUpdated {
                    hwdec_backend,
                    hw_transfer_avg_us,
                } => {
                    if !hwdec_backend.is_empty() {
                        self.controls_state
                            .video_dialog
                            .set_active_hwdec_backend(hwdec_backend);
                    }
                    self.hw_transfer_avg_us = hw_transfer_avg_us;
                    if self.stats_overlay.is_visible() {
                        ctx.request_repaint();
                    }
                }
                UiEvent::ClipExportProgress {
                    percent,
                    frame_accurate,
                } => {
                    self.controls_state.clip_export_progress =
                        Some((percent.min(100), frame_accurate));
                    ctx.request_repaint();
                }
                UiEvent::ClipExportFinished { .. } => {
                    self.controls_state.clip_export_progress = None;
                    ctx.request_repaint();
                }
                UiEvent::UpdateInfoDiscovered(info) => {
                    if let Some(ref mut banner) = self.update_info {
                        banner.checksums_url = info.checksums_url.clone();
                        banner.expected_sha256 = info.expected_sha256.clone();
                    } else {
                        self.update_info = Some(UpdateBannerInfo {
                            latest_version: info.latest_version.clone(),
                            release_url: info.release_url.clone(),
                            download_url: info.download_url.clone(),
                            checksums_url: info.checksums_url.clone(),
                            expected_sha256: info.expected_sha256.clone(),
                        });
                    }
                    self.about_dialog.set_update_info(Some(info));
                    ctx.request_repaint();
                }
                UiEvent::ExternalAudioChanged {
                    active_label,
                    discovered,
                } => {
                    self.active_external_audio_label = active_label;
                    self.discovered_external_audio = discovered;
                    ctx.request_repaint();
                }
                UiEvent::AudioSpectrumUpdated(spectrum) => {
                    self.viewport.set_audio_spectrum(spectrum);
                    if self.audio_visualizer_enabled || !self.viewport.has_texture() {
                        ctx.request_repaint();
                    }
                }
                UiEvent::GaplessTrackTransitioned {
                    path,
                    duration_ms: _,
                    title,
                } => {
                    self.persist_media_profiles();
                    self.last_preloaded_next_path = None;
                    self.current_file = Some(path.clone());
                    self.current_window_title = format!("{title} — Syncverse");
                    self.active_media_bookmark_key = Some(Self::compute_media_bookmark_key(&path));
                    self.recent_files.add_file(&path);
                    self.refresh_recent_resume_progress();
                    if !self.playlist_manager.set_current_file(&path) {
                        self.playlist_manager.add_file(path.clone());
                        let _ = self.playlist_manager.set_current_file(&path);
                    }
                    self.is_loading_file = None;
                    self.resume_banner = None;
                    self.ab_repeat.clear();
                    self.controls_state.ab_repeat.clear();
                    self.controls_state.pending_seek_ms = None;
                    self.controls_state.drag_pts_ms = None;
                    self.active_subtitle_cues.clear();
                    self.active_secondary_subtitle_cues.clear();
                    self.bitmap_subtitle_cues.clear();
                    self.viewport.clear_bitmap_subtitle();
                    self.invalidate_subtitle_cache();
                    self.chapter_skip_tracker.reset();
                    self.active_chapter_skip_prompt = None;
                    self.apply_media_profile_for_path(&path);
                    self.osd_overlay
                        .show_notification(format!("Next: {title}"), now);
                    ctx.request_repaint();
                }
            }
        }

        // Drain background subtitle parser notifications (generation-fenced against rapid file switches)
        while let Ok((load_gen, path, res)) = self.bg_subtitle_rx.try_recv() {
            if load_gen != self.sub_loader_gen {
                continue;
            }
            match res {
                Ok(track) => {
                    let new_track_id = self.subtitle_track_data.len();
                    let filename = track.title.clone();
                    let ext = track.format.clone();
                    self.subtitle_tracks.push(filename.clone());
                    self.active_subtitle_cues.clear();
                    self.subtitle_track_data.push(track);
                    self.subtitle_track_index = Some(new_track_id);
                    self.invalidate_subtitle_cache();

                    let new_dialog_item = crate::gui::dialogs::SubtitleTrackItem {
                        id: new_track_id,
                        title: filename.clone(),
                        language: None,
                        format: ext,
                        is_external: true,
                        file_path: Some(path.clone()),
                    };
                    self.controls_state.subtitle_dialog.add_track(new_dialog_item);
                    self.controls_state.subtitle_dialog.select_track(Some(new_track_id));
                    self.controls_state.subtitle_dialog.is_loading_external = false;
                    self.controls_state.subtitle_dialog.status_is_error = false;
                    self.controls_state.subtitle_dialog.status_message =
                        Some(format!("✓ Loaded: {filename}"));

                    let _ = self.command_tx.send(PlayerCommand::LoadExternalSubtitle(path));
                    self.osd_overlay.show_notification(
                        format!("Loaded Subtitles: {filename}"),
                        now,
                    );
                    ctx.request_repaint();
                }
                Err(err) => {
                    eprintln!("[ERROR] Failed to load external subtitle: {err}");
                    self.controls_state.subtitle_dialog.is_loading_external = false;
                    self.controls_state.subtitle_dialog.status_is_error = true;
                    self.controls_state.subtitle_dialog.status_message =
                        Some(format!("✖ Failed: {err}"));
                    self.osd_overlay.show_notification(
                        format!("Subtitle Error: {err}"),
                        now,
                    );
                    ctx.request_repaint();
                }
            }
        }

        // Drain generation-fenced background embedded subtitle indexing results
        while let Ok((idx_gen, track_idx, res)) = self.bg_embedded_sub_rx.try_recv() {
            if idx_gen != self.embedded_sub_index_gen {
                continue;
            }
            if self.embedded_sub_index_in_flight == Some((idx_gen, track_idx)) {
                self.embedded_sub_index_in_flight = None;
            }
            self.subtitle_search_dialog.is_indexing = false;
            if let Ok(cues) = res {
                if let Some(track) = self.subtitle_track_data.get_mut(track_idx) {
                    if !cues.is_empty() {
                        track.cues = cues;
                        self.invalidate_subtitle_cache();
                    }
                }
            }
            ctx.request_repaint();
        }

        // Drain background folder playlist scanner results (generation-fenced against rapid switches)
        while let Ok((scan_gen, scanned_file, discovered)) = self.bg_folder_scan_rx.try_recv() {
            if scan_gen != self.folder_scan_gen {
                continue;
            }
            if self.current_file.as_ref() == Some(&scanned_file) {
                self.playlist_manager.clear();
                let last = discovered.len().saturating_sub(1);
                for (idx, p) in discovered.into_iter().enumerate() {
                    if idx == last {
                        self.playlist_manager.add_file(p);
                    } else {
                        self.playlist_manager
                            .items
                            .push(crate::gui::playlist::PlaylistItem::new(p));
                    }
                }
                self.playlist_manager.set_current_file(&scanned_file);
            }
        }

        // 0b. Poll single-instance Unix socket IPC for paths forwarded by secondary invocations
        if let Some(incoming) = self
            .ipc_server
            .as_ref()
            .map(|srv| srv.poll_incoming_paths())
            .filter(|paths| !paths.is_empty())
        {
            self.handle_ipc_incoming_paths(incoming, now);
            ctx.send_viewport_cmd(ViewportCommand::Focus);
            ctx.request_repaint();
        }

        // 1. Check window close request
        if ctx.input(|i| i.viewport().close_requested()) {
            self.stream_cancel.store(true, Ordering::Release);
            self.clear_thumbnail_preview();
            let _ = self.command_tx.send(PlayerCommand::Stop);
        }

        // 2. Always poll latest atomic UI snapshot and update idle inhibitor + MPRIS v2 D-Bus
        // BEFORE the minimized / tiny-surface guard so desktop media controls never freeze while minimized.
        let snapshot = self.exchange.poll_latest_snapshot();
        self.is_live_stream = snapshot.is_live_stream();
        let effective_muted = self.muted_toggle.reconcile_at(snapshot.is_muted(), now);
        self.controls_state.volume.is_muted = effective_muted;
        let effective_loop = self.loop_toggle.reconcile_at(snapshot.is_loop_enabled(), now);
        if self.loop_enabled != effective_loop {
            self.loop_enabled = effective_loop;
            self.sync_playlist_repeat_from_loop(effective_loop);
        }
        self.controls_state.ab_repeat = self.ab_repeat;
        self.controls_state.ab_loop_editable =
            crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                != crate::gui::ab_loop::AbLoopPolicy::Disabled;

        // Reconcile watch-party readiness & host force-play snapshot flags into sidebar state
        let snap_local_ready = snapshot.is_local_ready();
        if snap_local_ready != self.last_snapshot_local_ready {
            self.last_snapshot_local_ready = snap_local_ready;
            self.sidebar_state.local_ready = snap_local_ready;
            if let Some(local) = self.sidebar_state.members.iter_mut().find(|m| m.is_local) {
                local.is_ready = snap_local_ready;
            }
        }
        let snap_force_play = snapshot.is_force_play();
        if snap_force_play != self.last_snapshot_force_play {
            self.last_snapshot_force_play = snap_force_play;
            self.sidebar_state.force_play = snap_force_play;
        }

        if snapshot.is_playing() {
            self.idle_inhibitor.inhibit();
        } else {
            self.idle_inhibitor.uninhibit();
        }

        let media_title = self
            .current_file
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("Syncverse")
            .to_string();
        let pos_ms = snapshot.media_position_pts / 1_000_000;
        let dur_ms = snapshot.media_duration_pts / 1_000_000;
        let is_playing = snapshot.is_playing();
        self.mpris_manager.update(
            &media_title,
            is_playing,
            pos_ms,
            dur_ms,
            self.controls_state.volume.effective_volume(),
        );
        let mpris_loop_status = match self.playlist_manager.repeat_mode {
            crate::gui::playlist::PlaylistRepeatMode::Off => "None",
            crate::gui::playlist::PlaylistRepeatMode::Track => "Track",
            crate::gui::playlist::PlaylistRepeatMode::All => "Playlist",
        };
        self.mpris_manager.update_state(
            self.controls_state.speed,
            mpris_loop_status,
            self.playlist_manager.shuffle_enabled,
        );
        for mpris_cmd in self.mpris_manager.poll_mpris_commands() {
            match mpris_cmd {
                crate::gui::mpris::MprisCommand::SetRate(rate) => {
                    let spd = rate.clamp(0.25, 4.0);
                    self.controls_state.speed = spd;
                    self.controls_state.video_dialog.speed = spd;
                    let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                    self.record_current_media_profile();
                }
                crate::gui::mpris::MprisCommand::SetLoopStatus(status) => {
                    let mode = match status.as_str() {
                        "Track" => crate::gui::playlist::PlaylistRepeatMode::Track,
                        "Playlist" => crate::gui::playlist::PlaylistRepeatMode::All,
                        _ => crate::gui::playlist::PlaylistRepeatMode::Off,
                    };
                    self.playlist_manager.repeat_mode = mode;
                    let track_loop = mode == crate::gui::playlist::PlaylistRepeatMode::Track;
                    self.loop_enabled = track_loop;
                    self.loop_toggle.set_optimistic_at(track_loop, now);
                    let _ = self.command_tx.send(PlayerCommand::SetLoop(track_loop));
                }
                crate::gui::mpris::MprisCommand::SetShuffle(enabled) => {
                    if self.playlist_manager.shuffle_enabled != enabled {
                        self.playlist_manager.toggle_shuffle();
                    }
                }
            }
        }

        // [U2] Trigger background gapless preload of the next track in solo playback within 5s of EOF.
        if self.is_solo_playback() && is_playing && dur_ms > 0 && !self.is_live_stream {
            let remaining_ms = dur_ms.saturating_sub(pos_ms);
            if remaining_ms <= 5_000 {
                let candidate = self.peek_next_solo_track();
                if candidate != self.last_preloaded_next_path {
                    self.last_preloaded_next_path = candidate.clone();
                    let _ = self
                        .command_tx
                        .send(PlayerCommand::PreloadNextTrack(candidate));
                }
            }
        }
        let has_media =
            self.current_file.is_some() || dur_ms > 0 || is_playing || self.is_live_stream;
        self.windows_media.set_active(has_media);
        let last_win = self.windows_media.last_metadata();
        if last_win.is_playing != is_playing
            || last_win.duration_ms != dur_ms
            || last_win.position_ms != pos_ms
            || last_win.title != media_title
        {
            self.windows_media
                .update_metadata(crate::gui::win_media::WindowsMediaMetadata {
                    title: media_title.to_string(),
                    artist: String::new(),
                    is_playing,
                    duration_ms: dur_ms,
                    position_ms: pos_ms,
                });
        }

        // Wayland / 0x0 minimized & degenerate surface guard: skip UI layout when minimized or < 64x64
        let content_rect = ctx.content_rect();
        let is_minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        let is_tiny_surface = !content_rect.width().is_finite()
            || !content_rect.height().is_finite()
            || content_rect.width() < 64.0
            || content_rect.height() < 64.0;
        if is_minimized || is_tiny_surface {
            if !self.was_minimized && self.preferences_dialog.mute_on_minimize {
                let prev_muted = self.controls_state.volume.is_muted;
                self.muted_before_minimize = Some(prev_muted);
                if !prev_muted {
                    self.muted_toggle.set_optimistic_at(true, now);
                    self.controls_state.volume.is_muted = true;
                    let _ = self.command_tx.send(PlayerCommand::ToggleMute);
                }
            }
            self.was_minimized = true;
            let needs_fast_bg_poll = is_playing
                || self.is_loading_file.is_some()
                || self.sidebar_state.is_in_room_or_connecting()
                || self.active_contact_sheet_export.is_some();
            if needs_fast_bg_poll {
                ctx.request_repaint_after(Duration::from_millis(250));
            } else {
                ctx.request_repaint_after(Duration::from_secs(2));
            }
            return;
        } else if self.was_minimized {
            self.was_minimized = false;
            if let Some(prev_muted) = self.muted_before_minimize.take() {
                if self.controls_state.volume.is_muted != prev_muted {
                    self.muted_toggle.set_optimistic_at(prev_muted, now);
                    self.controls_state.volume.is_muted = prev_muted;
                    let _ = self.command_tx.send(PlayerCommand::ToggleMute);
                }
            }
            ctx.request_repaint();
        }

        // Sync fullscreen state from compositor / window manager
        if let Some(fs) = ctx.input(|i| i.viewport().fullscreen) {
            self.controls_state.is_fullscreen = fs;
        }

        // Push current dynamic window title to viewport (cached to eliminate redundant IPC spam)
        if self.last_sent_window_title.as_ref() != Some(&self.current_window_title) {
            ctx.send_viewport_cmd(ViewportCommand::Title(self.current_window_title.clone()));
            self.last_sent_window_title = Some(self.current_window_title.clone());
        }

        // Evaluate A-B repeat boundary and loop back to point A when reaching point B
        if self.ab_repeat.is_active() && snapshot.is_playing() {
            let current_ms = self.controls_state.effective_position_ms(snapshot.media_position_pts / 1_000_000, now);
            if self.controls_state.pending_seek_ms.is_none() {
                let role = self.loop_room_role();
                if let Some(loop_target_ms) = self.ab_repeat.evaluate_loop_for_role(current_ms, role) {
                    self.seek_to(loop_target_ms, now, None);
                }
            }
        }

        // Tick Sleep Timer (5s smooth volume fade-out + auto-pause + live HUD badge)
        self.tick_sleep_timer(&snapshot, now);
        self.poll_contact_sheet_export(&ctx, now);

        // Push live Watch-Party Sync Telemetry Graph samples at ~2 Hz while in an active room
        if self.sidebar_state.is_in_room_or_connecting() {
            let due = self
                .last_sync_telemetry_sample_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_millis(500));
            if due {
                self.last_sync_telemetry_sample_at = Some(now);
                let rtt_ms = snapshot.network_rtt_nanos as f32 / 1_000_000.0;
                let drift_ms = snapshot.phase_error_nanos as f32 / 1_000_000.0;
                let pll_rate = if snapshot.pll_speed_ratio_q16 == 0 {
                    1.0
                } else {
                    snapshot.pll_speed_ratio_q16 as f64 / 65536.0
                };
                self.sidebar_state
                    .sync_telemetry_history
                    .push(crate::sync_graph::SyncTelemetrySample {
                        rtt_ms,
                        drift_ms,
                        pll_rate,
                        dispersion_ms: 5.0,
                    });
                let has_relay = !self.host_dialog.relay_addr.trim().is_empty()
                    || !self.connect_dialog.relay_addr.trim().is_empty();
                self.sidebar_state.sync_transport_label = if has_relay {
                    "Relay (SVREL1)".to_string()
                } else {
                    "Direct P2P".to_string()
                };
                self.sidebar_state.sync_pll_zone_label = if drift_ms.abs() > 1500.0 {
                    "Hard Seek".to_string()
                } else if drift_ms.abs() >= 15.0 || (pll_rate - 1.0).abs() > 0.001 {
                    "Micro-Speed".to_string()
                } else {
                    "Deadband".to_string()
                };
            }
        } else if !self.sidebar_state.sync_telemetry_history.is_empty() {
            self.sidebar_state.sync_telemetry_history.clear();
            self.last_sync_telemetry_sample_at = None;
        }

        // Evaluate Smart Chapter Skip against active container chapters & current media PTS
        if !self.controls_state.chapters.is_empty()
            && self.chapter_skip_policy != syncverse_common::ChapterSkipPolicy::Disabled
        {
            let current_ms = self
                .controls_state
                .effective_position_ms(snapshot.media_position_pts / 1_000_000, now);
            let in_watch_party = self.sidebar_state.is_in_room_or_connecting();
            let chapter_tuples: Vec<(u64, u64, &str)> = self
                .controls_state
                .chapters
                .iter()
                .map(|c| (c.start_ms, c.end_ms, c.title.as_str()))
                .collect();
            match self.chapter_skip_tracker.evaluate(
                &chapter_tuples,
                current_ms,
                self.chapter_skip_policy,
                in_watch_party,
            ) {
                syncverse_common::ChapterSkipDecision::AutoSeek(target_ms, hit) => {
                    let kind = hit.label.trim_start_matches("⏭ Skip ");
                    self.active_chapter_skip_prompt = None;
                    self.seek_to(target_ms, now, Some(format!("⏭ Auto-skipped {kind}")));
                }
                syncverse_common::ChapterSkipDecision::Prompt(hit) => {
                    self.active_chapter_skip_prompt = Some(hit);
                }
                syncverse_common::ChapterSkipDecision::None => {
                    self.active_chapter_skip_prompt = None;
                }
            }
        } else {
            self.active_chapter_skip_prompt = None;
        }

        // 2b. Focus-loss seekbar drag guard: if the window loses OS focus mid-scrub (e.g. Alt-Tab),
        // release the drag cleanly so the seekbar never remains stuck in dragging state.
        if !ctx.input(|i| i.focused) {
            if let Some(drag_pts) = self.controls_state.drag_pts_ms.take() {
                let duration_ms = snapshot.media_duration_pts / 1_000_000;
                if duration_ms > 0 {
                    let final_pts = self.controls_state.debouncer.on_release_instant(drag_pts, now);
                    self.controls_state.pending_seek_ms = Some((final_pts, now));
                    self.seek_to(final_pts, now, None);
                }
            }
            self.controls_state.hover_pts_ms = None;
            self.controls_state.hovered_seek_pts_ms = None;
        }

        // 3. User activity tracking for fullscreen / mini-player auto-hide & cursor visibility
        self.controls_state.is_mini_player = self.is_mini_player;
        let any_modal = self.is_any_modal_open();
        let is_dragging = self.controls_state.drag_pts_ms.is_some()
            || ctx.input(|i| i.pointer.is_decidedly_dragging());
        let screen_rect = ctx.content_rect();
        let is_in_controls_zone = if self.controls_state.is_fullscreen || self.is_mini_player {
            ctx.input(|i| i.pointer.hover_pos())
                .map(|p| p.y >= screen_rect.bottom() - 90.0 || p.y <= screen_rect.top() + 45.0)
                .unwrap_or(false)
        } else {
            false
        };
        // Only block auto-hide while a text input actually wants keyboard input;
        // clicking Play/Pause or volume leaves non-text widget focus in memory and must not stall auto-hide.
        let has_focus = ctx.egui_wants_keyboard_input();

        if any_modal
            || is_dragging
            || has_focus
            || is_in_controls_zone
            || ctx.input(|i| {
                i.pointer.is_moving()
                    || i.pointer.any_click()
                    || i.smooth_scroll_delta != egui::Vec2::ZERO
            })
        {
            self.controls_state.on_user_activity(now);
        }
        if (self.controls_state.is_fullscreen || self.is_mini_player) && !any_modal {
            if !self.controls_state.is_visible(now) {
                if self.controls_state.is_fullscreen {
                    ctx.set_cursor_icon(egui::CursorIcon::None);
                }
            } else {
                let remaining = Duration::from_secs_f64(self.controls_state.autohide_delay_secs)
                    .saturating_sub(now.saturating_duration_since(self.controls_state.last_mouse_activity));
                ctx.request_repaint_after(remaining);
            }
        }

        // Escape hierarchy: consumes Escape so ONLY the top-most open modal/dialog closes per press
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            if self.command_palette.is_open() {
                self.command_palette.close();
            } else if self.subtitle_search_dialog.is_open {
                self.subtitle_search_dialog.close();
            } else if self.bookmarks_chapters_dialog.is_open {
                self.bookmarks_chapters_dialog.close();
            } else if self.effects_dialog.is_open {
                self.effects_dialog.close();
            } else if self.jump_time_dialog.is_open {
                self.jump_time_dialog.close();
            } else if self.playlist_dialog.is_open {
                self.playlist_dialog.close();
            } else if self.media_info_dialog.is_open {
                self.media_info_dialog.close();
            } else if self.shortcuts_dialog.is_open {
                if self.shortcuts_dialog.is_capturing() {
                    self.shortcuts_dialog.cancel_capture();
                } else {
                    self.shortcuts_dialog.is_open = false;
                }
            } else if self.about_dialog.is_open {
                self.about_dialog.is_open = false;
            } else if self.controls_state.video_dialog.is_open {
                self.controls_state.video_dialog.close();
            } else if self.controls_state.subtitle_dialog.is_open {
                self.controls_state.subtitle_dialog.close();
            } else if self.controls_state.audio_dialog.is_open {
                self.controls_state.audio_dialog.close();
            } else if self.open_url_dialog.is_open {
                self.open_url_dialog.close();
            } else if self.connect_dialog.is_open {
                self.connect_dialog.close();
            } else if self.host_dialog.is_open {
                self.host_dialog.is_open = false;
            } else if self.preferences_dialog.is_open {
                self.preferences_dialog.is_open = false;
            } else if self.is_loading_file.is_some() {
                self.is_loading_file = None;
            } else if self.controls_state.is_fullscreen {
                self.controls_state.is_fullscreen = false;
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(false));
            } else if self.is_mini_player {
                self.toggle_mini_player(&ctx);
            }
        }

        // Ctrl+K or Ctrl+Shift+P toggles the Fuzzy Command Palette
        if !self.shortcuts_dialog.is_capturing()
            && ctx.input(|i| {
                i.events.iter().any(|ev| {
                    if let egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } = ev
                    {
                        let ctrl = modifiers.ctrl || i.modifiers.ctrl;
                        let alt = modifiers.alt || i.modifiers.alt;
                        let shift = modifiers.shift || i.modifiers.shift;
                        (ctrl && !alt && !shift && *key == egui::Key::K)
                            || (ctrl && shift && !alt && *key == egui::Key::P)
                    } else {
                        false
                    }
                })
            })
        {
            self.command_palette.toggle();
            ctx.request_repaint();
        }

        // Ctrl+Shift+F opens/toggles the Subtitle Dialogue Search & Export dialog (never stacks over other modals)
        if !self.shortcuts_dialog.is_capturing()
            && (self.subtitle_search_dialog.is_open || !self.is_any_modal_open())
            && ctx.input(|i| {
                i.events.iter().any(|ev| {
                    if let egui::Event::Key {
                        key: egui::Key::F,
                        pressed: true,
                        modifiers,
                        ..
                    } = ev
                    {
                        let ctrl = modifiers.ctrl || i.modifiers.ctrl;
                        let alt = modifiers.alt || i.modifiers.alt;
                        let shift = modifiers.shift || i.modifiers.shift;
                        ctrl && shift && !alt
                    } else {
                        false
                    }
                })
            })
        {
            self.subtitle_search_dialog.toggle();
            ctx.request_repaint();
        }

        // Ctrl+Shift+B opens/toggles the unified Chapters & Persistent Media Bookmarks drawer (never stacks over other modals)
        if !self.shortcuts_dialog.is_capturing()
            && (self.bookmarks_chapters_dialog.is_open || !self.is_any_modal_open())
            && ctx.input(|i| {
                i.events.iter().any(|ev| {
                    if let egui::Event::Key {
                        key: egui::Key::B,
                        pressed: true,
                        modifiers,
                        ..
                    } = ev
                    {
                        let ctrl = modifiers.ctrl || i.modifiers.ctrl;
                        let alt = modifiers.alt || i.modifiers.alt;
                        let shift = modifiers.shift || i.modifiers.shift;
                        ctrl && shift && !alt
                    } else {
                        false
                    }
                })
            })
        {
            self.bookmarks_chapters_dialog.toggle();
            ctx.request_repaint();
        }

        // Ctrl+Q cleanly stops playback and closes application (guarded during shortcut capture)
        if !self.shortcuts_dialog.is_capturing()
            && ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::Q))
        {
            self.stream_cancel.store(true, Ordering::Release);
            self.is_loading_file = None;
            self.clear_thumbnail_preview();
            let _ = self.command_tx.send(PlayerCommand::Stop);
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }

        // 4. Global keyboard shortcuts (suppressed only when a TextEdit wants keyboard input or a modal dialog is open)
        let has_text_focus = ctx.egui_wants_keyboard_input();
        if !has_text_focus && !self.is_any_modal_open() {
            // 4a. Zero-allocation dispatch of customizable KeyBindings table
            let mut pressed_combos: [Option<KeyCombo>; 8] = [None; 8];
            let mut pressed_len = 0usize;
            ctx.input(|i| {
                for ev in &i.events {
                    if pressed_len >= pressed_combos.len() {
                        break;
                    }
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
                            pressed_combos[pressed_len] =
                                Some(KeyCombo::new(ctrl, alt, shift, logical));
                            pressed_len += 1;
                        }
                    }
                }
            });

            let mut consumed_combos: [Option<KeyCombo>; 8] = [None; 8];
            let mut consumed_len = 0usize;
            for combo in pressed_combos.iter().take(pressed_len).flatten().copied() {
                if let Some(action) = self.keybindings.lookup(combo) {
                    if consumed_len < consumed_combos.len() {
                        consumed_combos[consumed_len] = Some(combo);
                        consumed_len += 1;
                    }
                    match action {
                        KeyAction::TogglePlayPause => {
                            let _ = self.command_tx.send(PlayerCommand::TogglePause);
                            let glyph_kind = if snapshot.is_playing() {
                                TransportGlyphKind::Pause
                            } else {
                                TransportGlyphKind::Play
                            };
                            self.trigger_transport_glyph(glyph_kind, now);
                        }
                        KeyAction::Stop => {
                            self.stream_cancel.store(true, Ordering::Release);
                            self.is_loading_file = None;
                            self.clear_thumbnail_preview();
                            let _ = self.command_tx.send(PlayerCommand::Stop);
                            self.trigger_transport_glyph(TransportGlyphKind::Stop, now);
                            self.osd_overlay.show_notification("Stopped".to_string(), now);
                        }
                        KeyAction::SeekBackSmall => {
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let target = (current_ms - 5_000).max(0) as u64;
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::SeekBack,
                                Some("-5s".to_string()),
                                now,
                            );
                            self.seek_to(
                                target,
                                now,
                                Some(format!(
                                    "Seek: {} (-5s)",
                                    ControlsBarState::format_timestamp(target)
                                )),
                            );
                        }
                        KeyAction::SeekForwardSmall => {
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let dur_ms = snapshot.media_duration_pts / 1_000_000;
                            let target = ((current_ms + 5_000).max(0) as u64).min(dur_ms);
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::SeekForward,
                                Some("+5s".to_string()),
                                now,
                            );
                            self.seek_to(
                                target,
                                now,
                                Some(format!(
                                    "Seek: {} (+5s)",
                                    ControlsBarState::format_timestamp(target)
                                )),
                            );
                        }
                        KeyAction::SeekBackLarge => {
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let target = (current_ms - 30_000).max(0) as u64;
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::SeekBack,
                                Some("-30s".to_string()),
                                now,
                            );
                            self.seek_to(
                                target,
                                now,
                                Some(format!(
                                    "Seek: {} (-30s)",
                                    ControlsBarState::format_timestamp(target)
                                )),
                            );
                        }
                        KeyAction::SeekForwardLarge => {
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let dur_ms = snapshot.media_duration_pts / 1_000_000;
                            let target = ((current_ms + 30_000).max(0) as u64).min(dur_ms);
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::SeekForward,
                                Some("+30s".to_string()),
                                now,
                            );
                            self.seek_to(
                                target,
                                now,
                                Some(format!(
                                    "Seek: {} (+30s)",
                                    ControlsBarState::format_timestamp(target)
                                )),
                            );
                        }
                        KeyAction::VolumeUp => {
                            let new_vol = (self.controls_state.volume.volume + 0.05)
                                .min(crate::gui::controls::VolumeControlState::MAX_VOLUME);
                            self.set_volume_optimistic(new_vol, now, true);
                        }
                        KeyAction::VolumeDown => {
                            let new_vol = (self.controls_state.volume.volume - 0.05).max(0.0);
                            self.set_volume_optimistic(new_vol, now, true);
                        }
                        KeyAction::ToggleMute => {
                            self.toggle_mute_optimistic(now);
                        }
                        KeyAction::ToggleFullscreen => {
                            self.controls_state.is_fullscreen = !self.controls_state.is_fullscreen;
                            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(
                                self.controls_state.is_fullscreen,
                            ));
                        }
                        KeyAction::ToggleSidebar => {
                            self.sidebar_state.toggle();
                        }
                        KeyAction::ToggleStatsHud => {
                            let now_visible = self.stats_overlay.toggle();
                            if now_visible {
                                self.show_stats_overlay = false;
                            }
                        }
                        KeyAction::OpenFile => {
                            self.file_dialog.open_file_dialog();
                        }
                        KeyAction::OpenUrl => {
                            self.open_url_dialog.open();
                        }
                        KeyAction::CycleSubtitle => {
                            let _ = self.command_tx.send(PlayerCommand::CycleSubtitleTrack);
                            let notif = if !self.subtitle_tracks.is_empty() {
                                let next_idx = match self.subtitle_track_index {
                                    None => Some(0),
                                    Some(idx) if idx + 1 < self.subtitle_tracks.len() => {
                                        Some(idx + 1)
                                    }
                                    Some(_) => None,
                                };
                                self.subtitle_track_index = next_idx;
                                self.controls_state.subtitle_dialog.select_track(next_idx);
                                self.active_subtitle_cues.clear();
                                self.invalidate_subtitle_cache();
                                ctx.request_repaint();
                                match next_idx {
                                    Some(idx) => format!(
                                        "Subtitles: [{}/{}] {}",
                                        idx + 1,
                                        self.subtitle_tracks.len(),
                                        self.subtitle_tracks[idx]
                                    ),
                                    None => "Subtitles: Off".to_string(),
                                }
                            } else {
                                self.active_subtitle_cues.clear();
                                self.invalidate_subtitle_cache();
                                ctx.request_repaint();
                                "Subtitles: Off".to_string()
                            };
                            self.osd_overlay.show_notification(notif, now);
                        }
                        KeyAction::CycleAudio => {
                            let _ = self.command_tx.send(PlayerCommand::CycleAudioTrack);
                            let notif = if !self.audio_tracks.is_empty() {
                                self.audio_track_index =
                                    (self.audio_track_index + 1) % self.audio_tracks.len();
                                if self.audio_track_index
                                    < self.controls_state.audio_dialog.tracks.len()
                                {
                                    let id = self.controls_state.audio_dialog.tracks
                                        [self.audio_track_index]
                                        .id;
                                    self.controls_state.audio_dialog.select_track(id);
                                }
                                format!(
                                    "Audio: Track {}/{} - {}",
                                    self.audio_track_index + 1,
                                    self.audio_tracks.len(),
                                    self.audio_tracks[self.audio_track_index]
                                )
                            } else {
                                "Audio: Track 1/1 - Default".to_string()
                            };
                            self.osd_overlay.show_notification(notif, now);
                            ctx.request_repaint();
                        }
                        KeyAction::FrameStepForward => {
                            let current_ms = snapshot.media_position_pts / 1_000_000;
                            let dur_ms = snapshot.media_duration_pts / 1_000_000;
                            let target = (current_ms + 42).min(dur_ms);
                            if snapshot.is_playing() {
                                let _ = self.command_tx.send(PlayerCommand::TogglePause);
                            }
                            self.viewport.clear_pending();
                            self.controls_state.pending_seek_ms = Some((target, now));
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::FrameStep,
                                Some("+1f".to_string()),
                                now,
                            );
                            if self
                                .command_tx
                                .send(PlayerCommand::StepFrame { forward: true })
                                .is_err()
                            {
                                self.osd_overlay.show_notification(
                                    format!(
                                        "Frame Step: +1 ({})",
                                        ControlsBarState::format_timestamp(target)
                                    ),
                                    now,
                                );
                            }
                        }
                        KeyAction::FrameStepBackward => {
                            let current_ms = snapshot.media_position_pts / 1_000_000;
                            let target = current_ms.saturating_sub(42);
                            if snapshot.is_playing() {
                                let _ = self.command_tx.send(PlayerCommand::TogglePause);
                            }
                            self.viewport.clear_pending();
                            self.controls_state.pending_seek_ms = Some((target, now));
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::FrameStep,
                                Some("-1f".to_string()),
                                now,
                            );
                            if self
                                .command_tx
                                .send(PlayerCommand::StepFrame { forward: false })
                                .is_err()
                            {
                                self.osd_overlay.show_notification(
                                    format!(
                                        "Frame Step: -1 ({})",
                                        ControlsBarState::format_timestamp(target)
                                    ),
                                    now,
                                );
                            }
                        }
                        KeyAction::RotateVideo => {
                            self.rotate_video_cw_90(&ctx, now);
                        }
                        KeyAction::FlipHorizontal => {
                            self.toggle_video_flip_horizontal(&ctx, now);
                        }
                        KeyAction::SpeedUp => {
                            let spd = ((self.controls_state.speed + 0.1).min(4.0) * 10.0).round()
                                / 10.0;
                            self.controls_state.speed = spd;
                            self.controls_state.video_dialog.speed = spd;
                            let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                            self.record_current_media_profile();
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::Speed,
                                Some(format!("{:.2}x", spd)),
                                now,
                            );
                            self.osd_overlay
                                .show_notification(format!("Speed: {:.2}x", spd), now);
                        }
                        KeyAction::SpeedDown => {
                            let spd = ((self.controls_state.speed - 0.1).max(0.25) * 10.0).round()
                                / 10.0;
                            self.controls_state.speed = spd;
                            self.controls_state.video_dialog.speed = spd;
                            let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                            self.record_current_media_profile();
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::Speed,
                                Some(format!("{:.2}x", spd)),
                                now,
                            );
                            self.osd_overlay
                                .show_notification(format!("Speed: {:.2}x", spd), now);
                        }
                        KeyAction::SpeedReset => {
                            let spd = 1.0;
                            self.controls_state.speed = spd;
                            self.controls_state.video_dialog.speed = spd;
                            let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                            self.record_current_media_profile();
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::Speed,
                                Some("1.00x".to_string()),
                                now,
                            );
                            self.osd_overlay
                                .show_notification("Speed: 1.00x".to_string(), now);
                        }
                        KeyAction::AbLoopToggle => {
                            let current_ms = self.controls_state.effective_position_ms(
                                snapshot.media_position_pts / 1_000_000,
                                now,
                            );
                            self.cycle_ab_repeat(current_ms, now);
                        }
                        KeyAction::Screenshot => {
                            self.take_screenshot(now);
                        }
                    }
                }
            }

            let is_consumed = |ctrl: bool, alt: bool, shift: bool, key: egui::Key| -> bool {
                let Some(logical) = egui_key_to_logical_key(key) else {
                    return false;
                };
                let target = KeyCombo::new(ctrl, alt, shift, logical);
                consumed_combos
                    .iter()
                    .take(consumed_len)
                    .flatten()
                    .any(|&c| c == target)
            };

            // 4b. Secondary aliases and non-configurable global shortcuts (skipped if claimed by KeyBindings)
            if ctx.input(|i| i.modifiers.ctrl && i.modifiers.shift && !i.modifiers.alt && i.key_pressed(egui::Key::M))
                && !is_consumed(true, false, true, egui::Key::M)
            {
                self.toggle_mini_player(&ctx);
            }
            if ctx.input(|i| {
                (i.key_pressed(egui::Key::F11) && !is_consumed(i.modifiers.ctrl, i.modifiers.alt, i.modifiers.shift, egui::Key::F11))
                    || (i.modifiers.alt && i.key_pressed(egui::Key::Enter) && !is_consumed(i.modifiers.ctrl, true, i.modifiers.shift, egui::Key::Enter))
            }) {
                self.controls_state.is_fullscreen = !self.controls_state.is_fullscreen;
                ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.controls_state.is_fullscreen));
            }
            if ctx.input(|i| {
                let shift = i.modifiers.shift;
                i.modifiers.ctrl
                    && !i.modifiers.alt
                    && ((i.key_pressed(egui::Key::Plus)
                        && !is_consumed(true, false, shift, egui::Key::Plus))
                        || (i.key_pressed(egui::Key::Equals)
                            && !is_consumed(true, false, shift, egui::Key::Equals)))
            }) {
                let z = self.preferences_dialog.set_ui_zoom(self.preferences_dialog.ui_zoom + 0.10);
                ctx.set_zoom_factor(z);
                self.osd_overlay
                    .show_notification(format!("UI Zoom: {:.0}%", z * 100.0), now);
            }
            if ctx.input(|i| {
                i.modifiers.ctrl
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::Minus)
                    && !is_consumed(true, false, i.modifiers.shift, egui::Key::Minus)
            }) {
                let z = self.preferences_dialog.set_ui_zoom(self.preferences_dialog.ui_zoom - 0.10);
                ctx.set_zoom_factor(z);
                self.osd_overlay
                    .show_notification(format!("UI Zoom: {:.0}%", z * 100.0), now);
            }
            if ctx.input(|i| {
                i.modifiers.ctrl
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::Num0)
                    && !is_consumed(true, false, i.modifiers.shift, egui::Key::Num0)
            }) {
                let z = self.preferences_dialog.set_ui_zoom(1.0);
                ctx.set_zoom_factor(z);
                self.osd_overlay
                    .show_notification("UI Zoom: 100%".to_string(), now);
            }
            if ctx.input(|i| i.key_pressed(egui::Key::F1))
                && !is_consumed(false, false, false, egui::Key::F1)
            {
                self.shortcuts_dialog.open();
            }
            if ctx.input(|i| i.modifiers.ctrl && !i.modifiers.alt && i.modifiers.shift && i.key_pressed(egui::Key::O))
                && !is_consumed(true, false, true, egui::Key::O)
            {
                self.file_dialog.open_add_to_playlist_dialog();
            }
            if ctx.input(|i| (i.modifiers.alt || i.modifiers.ctrl) && i.key_pressed(egui::Key::ArrowLeft)) {
                let (ctrl, alt, shift) = ctx.input(|i| (i.modifiers.ctrl, i.modifiers.alt, i.modifiers.shift));
                if !is_consumed(ctrl, alt, shift, egui::Key::ArrowLeft) {
                    let offset_ms = if alt { -300_000 } else { -60_000 };
                    let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                    let target = (current_ms + offset_ms).max(0) as u64;
                    self.trigger_transport_glyph_with_caption(
                        TransportGlyphKind::SeekBack,
                        Some(format!("{:+}s", offset_ms / 1000)),
                        now,
                    );
                    self.seek_to(
                        target,
                        now,
                        Some(format!(
                            "Seek: {} ({:+}s)",
                            ControlsBarState::format_timestamp(target),
                            offset_ms / 1000
                        )),
                    );
                }
            }
            if ctx.input(|i| (i.modifiers.alt || i.modifiers.ctrl) && i.key_pressed(egui::Key::ArrowRight)) {
                let (ctrl, alt, shift) = ctx.input(|i| (i.modifiers.ctrl, i.modifiers.alt, i.modifiers.shift));
                if !is_consumed(ctrl, alt, shift, egui::Key::ArrowRight) {
                    let offset_ms = if alt { 300_000 } else { 60_000 };
                    let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                    let dur_ms = snapshot.media_duration_pts / 1_000_000;
                    let target = ((current_ms + offset_ms).max(0) as u64).min(dur_ms);
                    self.trigger_transport_glyph_with_caption(
                        TransportGlyphKind::SeekForward,
                        Some(format!("+{}s", offset_ms / 1000)),
                        now,
                    );
                    self.seek_to(
                        target,
                        now,
                        Some(format!(
                            "Seek: {} (+{}s)",
                            ControlsBarState::format_timestamp(target),
                            offset_ms / 1000
                        )),
                    );
                }
            }
            if ctx.input(|i| {
                !i.modifiers.ctrl
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::Home)
                    && !is_consumed(false, false, i.modifiers.shift, egui::Key::Home)
            }) {
                self.trigger_transport_glyph(TransportGlyphKind::SeekBack, now);
                self.seek_to(0, now, Some("Seek: 00:00:00 (Start)".to_string()));
            }
            if ctx.input(|i| {
                !i.modifiers.ctrl
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::End)
                    && !is_consumed(false, false, i.modifiers.shift, egui::Key::End)
            }) {
                let dur_ms = snapshot.media_duration_pts / 1_000_000;
                let target = dur_ms.saturating_sub(1000);
                self.trigger_transport_glyph(TransportGlyphKind::SeekForward, now);
                self.seek_to(
                    target,
                    now,
                    Some(format!("Seek: {} (End)", ControlsBarState::format_timestamp(target))),
                );
            }
            if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::L))
                && !is_consumed(false, false, false, egui::Key::L)
            {
                self.toggle_loop_optimistic(now);
            }
            if ctx.input(|i| {
                i.modifiers.ctrl
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::V)
                    && !is_consumed(true, false, i.modifiers.shift, egui::Key::V)
            }) {
                let clipboard_text = ctx.input(|i| {
                    for ev in &i.raw.events {
                        if let egui::Event::Paste(text) = ev {
                            return Some(text.clone());
                        }
                    }
                    None
                }).or_else(|| self.cached_clipboard.clone());
                if let Some(text) = clipboard_text {
                    let trimmed = text.trim().trim_matches('"').trim_matches('\'');
                    if trimmed.starts_with("syncverse://") {
                        self.open_connect_with_invite(trimmed, now);
                    } else if let Ok(stream_url) = validate_stream_url(trimmed) {
                        self.stream_cancel.store(true, Ordering::Release);
                        self.current_file = None;
                        self.ab_repeat.clear();
                        self.controls_state.ab_repeat.clear();
                        self.record_stream_url_played(&stream_url);
                        let _ = self
                            .command_tx
                            .send(PlayerCommand::OpenFile(PathBuf::from(&stream_url)));
                        self.osd_overlay.show_notification(
                            format!("Opening network stream: {}", stream_url),
                            now,
                        );
                    } else if !trimmed.is_empty() {
                        let unescaped = if let Some(after) = trimmed.strip_prefix("file://") {
                            let path_part = after.strip_prefix("localhost").unwrap_or(after);
                            let mut decoded = crate::gui::playlist::decode_percent_encoded(path_part);
                            if decoded.starts_with('/') && decoded.len() >= 3 && decoded.as_bytes()[2] == b':' {
                                decoded.remove(0);
                            }
                            decoded
                        } else {
                            crate::gui::playlist::decode_percent_encoded(trimmed)
                        };
                        let pb = PathBuf::from(&unescaped);
                        if pb.exists() {
                            if crate::gui::drag_drop::is_supported_playlist(&pb) {
                                self.load_playlist_file(&pb, now);
                            } else {
                                self.load_file(pb.clone());
                                let fname = pb.file_name().and_then(|n| n.to_str()).unwrap_or(&unescaped);
                                self.osd_overlay.show_notification(
                                    format!("Loaded from clipboard: {}", fname),
                                    now,
                                );
                            }
                        } else {
                            self.osd_overlay.show_notification(
                                format!("File not found: {}", unescaped),
                                now,
                            );
                        }
                    }
                }
            }
            // Fine volume tuning (Ctrl+ArrowUp / Ctrl+ArrowDown, unless claimed by KeyBindings)
            if ctx.input(|i| {
                i.modifiers.ctrl
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::ArrowUp)
                    && !is_consumed(true, false, i.modifiers.shift, egui::Key::ArrowUp)
            }) {
                let new_vol = (self.controls_state.volume.volume + 0.01)
                    .min(crate::gui::controls::VolumeControlState::MAX_VOLUME);
                self.set_volume_optimistic(new_vol, now, true);
            }
            if ctx.input(|i| {
                i.modifiers.ctrl
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::ArrowDown)
                    && !is_consumed(true, false, i.modifiers.shift, egui::Key::ArrowDown)
            }) {
                let new_vol = (self.controls_state.volume.volume - 0.01).max(0.0);
                self.set_volume_optimistic(new_vol, now, true);
            }
            // Ctrl+E: Effects and Filters dialog (Audio Equalizer & Video Adjustments)
            if ctx.input(|i| i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::E))
                && !is_consumed(true, false, false, egui::Key::E)
            {
                if self.effects_dialog.is_open {
                    self.effects_dialog.close();
                } else {
                    self.effects_dialog.open(crate::gui::effects_dialog::EffectsTab::Audio);
                }
            }
            // Ctrl+T: Jump to Specific Time dialog
            if ctx.input(|i| i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::T))
                && !is_consumed(true, false, false, egui::Key::T)
            {
                let current_ms = snapshot.media_position_pts / 1_000_000;
                self.jump_time_dialog.open(current_ms);
            }
            // Secondary playback speed aliases (-, +, =) when unclaimed by KeyBindings
            if ctx.input(|i| {
                !i.modifiers.ctrl
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::Minus)
                    && !is_consumed(false, false, i.modifiers.shift, egui::Key::Minus)
            }) {
                let spd = ((self.controls_state.speed - 0.1).max(0.25) * 10.0).round() / 10.0;
                self.controls_state.speed = spd;
                let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                self.trigger_transport_glyph_with_caption(
                    TransportGlyphKind::Speed,
                    Some(format!("{:.2}x", spd)),
                    now,
                );
                self.osd_overlay.show_notification(format!("Speed: {:.2}x", spd), now);
            }
            if ctx.input(|i| {
                !i.modifiers.ctrl
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::Plus)
                    && !is_consumed(false, false, i.modifiers.shift, egui::Key::Plus)
            }) {
                let spd = ((self.controls_state.speed + 0.1).min(4.0) * 10.0).round() / 10.0;
                self.controls_state.speed = spd;
                let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                self.trigger_transport_glyph_with_caption(
                    TransportGlyphKind::Speed,
                    Some(format!("{:.2}x", spd)),
                    now,
                );
                self.osd_overlay.show_notification(format!("Speed: {:.2}x", spd), now);
            }
            if ctx.input(|i| {
                !i.modifiers.ctrl
                    && !i.modifiers.alt
                    && !i.modifiers.shift
                    && i.key_pressed(egui::Key::Equals)
            }) && !is_consumed(false, false, false, egui::Key::Equals)
            {
                self.controls_state.speed = 1.0;
                let _ = self.command_tx.send(PlayerCommand::SetSpeed(1.0));
                self.trigger_transport_glyph_with_caption(
                    TransportGlyphKind::Speed,
                    Some("1.00x".to_string()),
                    now,
                );
                self.osd_overlay.show_notification("Speed: 1.00x".to_string(), now);
            }
            // Secondary subtitle track cycling alias (C) when unclaimed by KeyBindings
            if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::C))
                && !is_consumed(false, false, false, egui::Key::C)
            {
                let _ = self.command_tx.send(PlayerCommand::CycleSubtitleTrack);
                let notif = if !self.subtitle_tracks.is_empty() {
                    let next_idx = match self.subtitle_track_index {
                        None => Some(0),
                        Some(idx) if idx + 1 < self.subtitle_tracks.len() => Some(idx + 1),
                        Some(_) => None,
                    };
                    self.subtitle_track_index = next_idx;
                    self.controls_state.subtitle_dialog.select_track(next_idx);
                    self.active_subtitle_cues.clear();
                    self.invalidate_subtitle_cache();
                    ctx.request_repaint();
                    match next_idx {
                        Some(idx) => {
                            format!(
                                "Subtitles: [{}/{}] {}",
                                idx + 1,
                                self.subtitle_tracks.len(),
                                self.subtitle_tracks[idx]
                            )
                        }
                        None => "Subtitles: Off".to_string(),
                    }
                } else {
                    self.active_subtitle_cues.clear();
                    self.invalidate_subtitle_cache();
                    ctx.request_repaint();
                    "Subtitles: Off".to_string()
                };
                self.osd_overlay.show_notification(notif, now);
            }
            // Aspect ratio cycling (A)
            if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::A))
                && !is_consumed(false, false, false, egui::Key::A)
            {
                let new_ar = self.viewport.cycle_aspect_override();
                self.apply_aspect_ratio(new_ar, true);
                self.osd_overlay.show_notification(format!("Aspect Ratio: {}", new_ar.display_name()), now);
            }
            // Video Zoom mode cycling (Z) & Zoom Reset (Shift+Z)
            if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && i.modifiers.shift && i.key_pressed(egui::Key::Z))
                && !is_consumed(false, false, true, egui::Key::Z)
            {
                self.viewport.set_zoom_mode(crate::gui::aspect_ratio::ZoomMode::Fit);
                self.viewport.reset_pan();
                self.osd_overlay.show_notification("Zoom: Fit (Reset)".to_string(), now);
            } else if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::Z))
                && !is_consumed(false, false, false, egui::Key::Z)
            {
                let zm = self.viewport.cycle_zoom_mode();
                self.osd_overlay.show_notification(format!("Zoom: {}", zm.display_name()), now);
            }
            // Audio delay adjustment (VLC standard: J: -50ms, K: +50ms, Shift+J: Reset 0ms)
            if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && i.modifiers.shift && i.key_pressed(egui::Key::J))
                && !is_consumed(false, false, true, egui::Key::J)
            {
                self.audio_delay_ms = 0;
                let _ = self.command_tx.send(PlayerCommand::SetAudioDelay(0));
                self.controls_state.audio_dialog.set_delay_ms(0);
                self.osd_overlay.show_notification("Audio Delay: 0 ms (Synchronized)".to_string(), now);
            } else if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::J))
                && !is_consumed(false, false, false, egui::Key::J)
            {
                self.audio_delay_ms = (self.audio_delay_ms - 50).clamp(-5000, 5000);
                let _ = self.command_tx.send(PlayerCommand::AdjustAudioDelay(-50));
                self.controls_state.audio_dialog.set_delay_ms(self.audio_delay_ms);
                self.osd_overlay.show_notification(format!("Audio Delay: {:+} ms", self.audio_delay_ms), now);
            }
            if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::K))
                && !is_consumed(false, false, false, egui::Key::K)
            {
                self.audio_delay_ms = (self.audio_delay_ms + 50).clamp(-5000, 5000);
                let _ = self.command_tx.send(PlayerCommand::AdjustAudioDelay(50));
                self.controls_state.audio_dialog.set_delay_ms(self.audio_delay_ms);
                self.osd_overlay.show_notification(format!("Audio Delay: {:+} ms", self.audio_delay_ms), now);
            }
            // Subtitle delay adjustment (VLC standard: G: -50ms, H: +50ms, Shift+G: Reset 0ms)
            if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && i.modifiers.shift && i.key_pressed(egui::Key::G))
                && !is_consumed(false, false, true, egui::Key::G)
            {
                self.subtitle_delay_ms = 0;
                let _ = self.command_tx.send(PlayerCommand::SetSubtitleDelay(0));
                self.controls_state.subtitle_dialog.set_delay_ms(0);
                self.invalidate_subtitle_cache();
                ctx.request_repaint();
                self.osd_overlay.show_notification("Subtitle Delay: 0 ms (Synchronized)".to_string(), now);
            } else if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::G))
                && !is_consumed(false, false, false, egui::Key::G)
            {
                self.subtitle_delay_ms = (self.subtitle_delay_ms - 50).clamp(-5000, 5000);
                let _ = self.command_tx.send(PlayerCommand::AdjustSubtitleDelay(-50));
                self.controls_state.subtitle_dialog.set_delay_ms(self.subtitle_delay_ms);
                self.invalidate_subtitle_cache();
                ctx.request_repaint();
                self.osd_overlay.show_notification(format!("Subtitle Delay: {:+} ms", self.subtitle_delay_ms), now);
            }
            if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::H))
                && !is_consumed(false, false, false, egui::Key::H)
            {
                self.subtitle_delay_ms = (self.subtitle_delay_ms + 50).clamp(-5000, 5000);
                let _ = self.command_tx.send(PlayerCommand::AdjustSubtitleDelay(50));
                self.controls_state.subtitle_dialog.set_delay_ms(self.subtitle_delay_ms);
                self.invalidate_subtitle_cache();
                ctx.request_repaint();
                self.osd_overlay.show_notification(format!("Subtitle Delay: {:+} ms", self.subtitle_delay_ms), now);
            }

            // A-B Repeat Looping: Clear immediately (Shift+R) or Secondary alias (Shift+L)
            if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && i.modifiers.shift && i.key_pressed(egui::Key::R))
                && !is_consumed(false, false, true, egui::Key::R)
            {
                self.ab_repeat.clear();
                self.controls_state.ab_repeat.clear();
                self.osd_overlay.show_notification("A-B Loop: Off (Cleared)".to_string(), now);
            } else if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && i.modifiers.shift && i.key_pressed(egui::Key::L))
                && !is_consumed(false, false, true, egui::Key::L)
            {
                let current_ms = self.controls_state.effective_position_ms(snapshot.media_position_pts / 1_000_000, now);
                self.cycle_ab_repeat(current_ms, now);
            }

            // A-B Repeat Fine-Tuning: Alt+[ / Alt+] nudges Point A (-100ms / +100ms); Alt+Shift+[ / Alt+Shift+] nudges Point B (-100ms / +100ms)
            if self.ab_repeat != crate::gui::ab_loop::AbRepeatState::Disabled {
                let dur_ms = snapshot.media_duration_pts / 1_000_000;
                if ctx.input(|i| i.modifiers.alt && !i.modifiers.shift && !i.modifiers.ctrl && i.key_pressed(egui::Key::OpenBracket)) {
                    self.ab_repeat.nudge_point_a(-100);
                    self.controls_state.ab_repeat = self.ab_repeat;
                    self.controls_state.ab_loop_editable =
                        crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                            != crate::gui::ab_loop::AbLoopPolicy::Disabled;
                    self.osd_overlay.show_notification(self.ab_repeat.status_text(), now);
                } else if ctx.input(|i| i.modifiers.alt && !i.modifiers.shift && !i.modifiers.ctrl && i.key_pressed(egui::Key::CloseBracket)) {
                    self.ab_repeat.nudge_point_a(100);
                    self.controls_state.ab_repeat = self.ab_repeat;
                    self.controls_state.ab_loop_editable =
                        crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                            != crate::gui::ab_loop::AbLoopPolicy::Disabled;
                    self.osd_overlay.show_notification(self.ab_repeat.status_text(), now);
                } else if self.ab_repeat.is_active() && ctx.input(|i| i.modifiers.alt && i.modifiers.shift && !i.modifiers.ctrl && i.key_pressed(egui::Key::OpenBracket)) {
                    self.ab_repeat.nudge_point_b(-100, dur_ms);
                    self.controls_state.ab_repeat = self.ab_repeat;
                    self.controls_state.ab_loop_editable =
                        crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                            != crate::gui::ab_loop::AbLoopPolicy::Disabled;
                    self.osd_overlay.show_notification(self.ab_repeat.status_text(), now);
                } else if self.ab_repeat.is_active() && ctx.input(|i| i.modifiers.alt && i.modifiers.shift && !i.modifiers.ctrl && i.key_pressed(egui::Key::CloseBracket)) {
                    self.ab_repeat.nudge_point_b(100, dur_ms);
                    self.controls_state.ab_repeat = self.ab_repeat;
                    self.controls_state.ab_loop_editable =
                        crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                            != crate::gui::ab_loop::AbLoopPolicy::Disabled;
                    self.osd_overlay.show_notification(self.ab_repeat.status_text(), now);
                }
            }

            // Playlist Queue Dialog Toggle (Ctrl+L, unless claimed by KeyBindings)
            if ctx.input(|i| i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::L))
                && !is_consumed(true, false, false, egui::Key::L)
            {
                self.playlist_dialog.toggle();
            }

            // Stats-for-Nerds Live Overlay (Ctrl+I, unless claimed by KeyBindings)
            if ctx.input(|i| {
                i.modifiers.ctrl
                    && !i.modifiers.alt
                    && !i.modifiers.shift
                    && i.key_pressed(egui::Key::I)
            }) && !is_consumed(true, false, false, egui::Key::I)
            {
                self.show_stats_overlay = !self.show_stats_overlay;
                if self.show_stats_overlay {
                    self.stats_overlay.set_visible(false);
                }
            }

            // Live Luma/RGB Video Histogram HUD (Shift+W, zero CPU cost when hidden)
            if ctx.input(|i| {
                i.events.iter().any(|ev| {
                    if let egui::Event::Key {
                        key: egui::Key::W,
                        pressed: true,
                        modifiers,
                        ..
                    } = ev
                    {
                        let ctrl = modifiers.ctrl || i.modifiers.ctrl;
                        let alt = modifiers.alt || i.modifiers.alt;
                        let shift = modifiers.shift || i.modifiers.shift;
                        !ctrl && !alt && shift
                    } else {
                        false
                    }
                })
            }) && !is_consumed(false, false, true, egui::Key::W)
            {
                self.toggle_histogram(now);
                ctx.request_repaint();
            }

            // Media Info & Codec Statistics Dialog (Ctrl+J)
            if ctx.input(|i| i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::J))
                && !is_consumed(true, false, false, egui::Key::J)
            {
                self.media_info_dialog.toggle();
            }

            // Previous File in Playlist/Folder (P)
            if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::P))
                && !is_consumed(false, false, false, egui::Key::P)
            {
                self.play_previous_file(now);
            }

            // Next File in Playlist/Folder (N)
            if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::N))
                && !is_consumed(false, false, false, egui::Key::N)
            {
                self.play_next_file(now);
            }

            // Floating emoji reactions (1: ❤️, 2: 😂, 3: 🔥, 4: 👏, 5: 🍿, 6: 🎉)
            let reaction_keys = [
                (egui::Key::Num1, "❤️"),
                (egui::Key::Num2, "😂"),
                (egui::Key::Num3, "🔥"),
                (egui::Key::Num4, "👏"),
                (egui::Key::Num5, "🍿"),
                (egui::Key::Num6, "🎉"),
            ];
            for (key, emoji) in reaction_keys {
                if ctx.input(|i| !i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(key))
                    && !is_consumed(false, false, false, key)
                    && self
                        .command_tx
                        .send(PlayerCommand::SendReaction(emoji.to_string()))
                        .is_err()
                {
                    let target_rect = self.viewport.last_video_rect().unwrap_or_else(|| {
                        egui::Rect::from_min_size(
                            egui::Pos2::new(100.0, 100.0),
                            egui::vec2(600.0, 400.0),
                        )
                    });
                    self.reaction_system
                        .spawn(emoji, Some("You".to_string()), target_rect);
                    ctx.request_repaint();
                }
            }

            // Chapter Navigation (PageUp: Previous, PageDown: Next)
            if ctx.input(|i| {
                !i.modifiers.ctrl
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::PageUp)
                    && !is_consumed(false, false, i.modifiers.shift, egui::Key::PageUp)
            }) {
                let current_ms = snapshot.media_position_pts / 1_000_000;
                self.jump_prev_chapter(current_ms, now);
            }
            if ctx.input(|i| {
                !i.modifiers.ctrl
                    && !i.modifiers.alt
                    && i.key_pressed(egui::Key::PageDown)
                    && !is_consumed(false, false, i.modifiers.shift, egui::Key::PageDown)
            }) {
                let current_ms = snapshot.media_position_pts / 1_000_000;
                self.jump_next_chapter(current_ms, now);
            }

            // Secondary Lossless Screenshot Snapshot alias (Ctrl+S, unless claimed by KeyBindings)
            if ctx.input(|i| i.modifiers.ctrl && !i.modifiers.alt && !i.modifiers.shift && i.key_pressed(egui::Key::S))
                && !is_consumed(true, false, false, egui::Key::S)
            {
                self.take_screenshot(now);
            }
        }

        // 5. Poll background native file picker & drag-and-drop
        if let Some(res) = self.file_dialog.poll_result() {
            match res.purpose {
                crate::gui::file_dialog::FileDialogPurpose::OpenMedia => {
                    if let Some(p) = res.paths.into_iter().next() {
                        if crate::gui::drag_drop::is_supported_playlist(&p) {
                            self.load_playlist_file(&p, now);
                        } else {
                            self.load_file(p);
                        }
                    }
                }
                crate::gui::file_dialog::FileDialogPurpose::AddToPlaylist => {
                    let count = res.paths.len();
                    let play_next = std::mem::take(&mut self.pending_queue_play_next);
                    if play_next {
                        self.playlist_manager.play_next_many(res.paths);
                    } else {
                        self.playlist_manager.add_to_queue(res.paths);
                    }
                    let label = if play_next { "Play next" } else { "Queued" };
                    self.osd_overlay.show_notification(
                        format!("Playlist: {} {} file(s)", label, count),
                        now,
                    );
                }
                crate::gui::file_dialog::FileDialogPurpose::LoadM3u => {
                    if let Some(playlist_path) = res.paths.into_iter().next() {
                        self.load_playlist_file(&playlist_path, now);
                    }
                }
                crate::gui::file_dialog::FileDialogPurpose::SaveM3u => {
                    if let Some(save_path) = res.paths.into_iter().next() {
                        self.save_playlist_file(&save_path, now);
                    }
                }
            }
        }

        let raw_dropped = ctx.input(|i| i.raw.dropped_files.clone());
        let dropped_actions = DragDropHandler::handle_dropped_files(&ctx);
        let shift_held = ctx.input(|i| i.modifiers.shift);
        let media = DragDropHandler::dropped_media_paths(&dropped_actions);

        // Provide immediate OSD feedback when any unsupported file type is dropped onto the window
        if !raw_dropped.is_empty() {
            let unsupported: Vec<String> = raw_dropped
                .iter()
                .filter_map(|f| {
                    let p = f.path();
                    if p.is_dir()
                        || crate::gui::drag_drop::is_supported_media(p)
                        || crate::gui::drag_drop::is_supported_playlist(p)
                        || crate::gui::drag_drop::is_supported_subtitle(p)
                    {
                        None
                    } else if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                        Some(format!(".{}", ext))
                    } else {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .map(|s| s.to_string())
                            .or_else(|| Some("unknown".to_string()))
                    }
                })
                .collect();
            if !unsupported.is_empty() && dropped_actions.is_empty() {
                self.osd_overlay.show_notification(
                    format!("Unsupported file type: {}", unsupported.join(", ")),
                    now,
                );
            }
        }
        for action in &dropped_actions {
            match action {
                DroppedFileAction::OpenMedia(_) => {}
                DroppedFileAction::LoadSubtitle(path) => {
                    self.load_external_subtitle_file(path.clone(), now);
                }
                DroppedFileAction::LoadPlaylist(path) => {
                    self.load_playlist_file(path, now);
                }
            }
        }

        if !media.is_empty() {
            if DragDropHandler::should_enqueue(&dropped_actions, shift_held) {
                let count = media.len();
                let had_file = self.current_file.is_some();
                self.playlist_manager.add_to_queue(media);
                if !had_file {
                    if let Some(first) = self.playlist_manager.select_index(0) {
                        self.load_file(first);
                    }
                } else {
                    self.osd_overlay.show_notification(
                        format!("Playlist: Queued {} file(s)", count),
                        now,
                    );
                }
            } else {
                self.load_file(media.into_iter().next().unwrap());
            }
        }

        // 6. Handle sidebar dialog requests
        if self.sidebar_state.request_open_host_dialog {
            self.sidebar_state.request_open_host_dialog = false;
            self.host_dialog.open();
        }
        if self.sidebar_state.request_open_connect_dialog {
            self.sidebar_state.request_open_connect_dialog = false;
            self.connect_dialog.open();
        }
        if self.sidebar_state.request_rejoin {
            self.sidebar_state.request_rejoin = false;
            let addr = self.connect_dialog.host_addr.trim().to_string();
            if !addr.is_empty() {
                let room = {
                    let r = self.connect_dialog.room_name.trim();
                    if r.is_empty() { "default".to_string() } else { r.to_string() }
                };
                let username = self.connect_dialog.username.trim().to_string();
                let password = if self.connect_dialog.password.is_empty() {
                    None
                } else {
                    Some(self.connect_dialog.password.clone())
                };
                self.sidebar_state.party_connection_state =
                    Some(crate::event::PartyConnectionState::Connecting);
                let _ = self.command_tx.send(PlayerCommand::ConnectParty {
                    addr: addr.clone(),
                    room,
                    username: username.clone(),
                    password,
                });
                let relay_opt = {
                    let trimmed = self.connect_dialog.relay_addr.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    }
                };
                self.record_recent_room_joined(&addr, relay_opt.as_deref(), &username);
                self.osd_overlay
                    .show_notification(format!("Rejoining {}...", addr), now);
            } else {
                self.connect_dialog.open();
            }
        }
        if self.sidebar_state.members.iter().any(|m| m.is_local && m.is_host) {
            if self.sidebar_state.active_invite_link.is_none() {
                self.sidebar_state.active_invite_link = Some(self.host_dialog.invite_link());
            }
        } else if self.sidebar_state.active_invite_link.is_some() {
            self.sidebar_state.active_invite_link = None;
        }

        // 7. Update video frames from SPSC ring against presentation clock
        self.viewport
            .update_playback_ring(&ctx, &self.video_ring, &self.clock, now);
        if self.viewport.has_texture()
            || (self.is_loading_file.is_some()
                && snapshot.is_playing()
                && snapshot.media_position_pts > 0
                && self.controls_state.video_dialog.metadata.width.is_none())
        {
            self.is_loading_file = None;
        }

        // 7a. Update native OS taskbar / dock progress indicator (non-blocking, quantized & throttled)
        {
            use crate::gui::taskbar::TaskbarProgressState;
            let dur_pts = snapshot.media_duration_pts;
            let (tb_state, tb_progress) = if self.current_file.is_none() && dur_pts == 0 {
                (TaskbarProgressState::Hidden, 0.0)
            } else {
                let ratio = if dur_pts > 0 {
                    (snapshot.media_position_pts as f64 / dur_pts as f64).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                match snapshot.playback_state {
                    crate::snapshot::PLAYBACK_STATE_PLAYING => {
                        if dur_pts > 0 {
                            (TaskbarProgressState::Playing, ratio)
                        } else {
                            (TaskbarProgressState::Buffering, 0.0)
                        }
                    }
                    crate::snapshot::PLAYBACK_STATE_PAUSED => {
                        if dur_pts > 0 {
                            (TaskbarProgressState::Paused, ratio)
                        } else {
                            (TaskbarProgressState::Hidden, 0.0)
                        }
                    }
                    crate::snapshot::PLAYBACK_STATE_BUFFERING
                    | crate::snapshot::PLAYBACK_STATE_SEEKING => {
                        (TaskbarProgressState::Buffering, 0.0)
                    }
                    _ => (TaskbarProgressState::Hidden, 0.0),
                }
            };
            self.taskbar_progress.update_at(tb_state, tb_progress, now);
        }

        let content_w = ctx.content_rect().width();
        let banner_max_w = (content_w - 24.0).max(160.0);

        // 8a. Top Update Notification Banner (rendered when an update is available and not dismissed)
        if self.controls_state.is_visible(now) {
            if let Some(ref update) = self.update_info {
                if !self.is_update_banner_dismissed {
                    egui::Panel::top("update_notification_banner")
                        .frame(
                            egui::Frame::new()
                                .fill(egui::Color32::from_rgb(15, 23, 42))
                                .inner_margin(egui::Margin::symmetric(12, 6))
                                .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(30, 41, 59))),
                        )
                        .show(ui, |ui| {
                            ui.set_max_width(banner_max_w);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new(format!("🚀 Update Available: v{}", update.latest_version))
                                        .strong()
                                        .color(egui::Color32::from_rgb(56, 189, 248)),
                                );
                                if content_w >= 560.0 {
                                    ui.label(
                                        egui::RichText::new(format!("(current: v{})", env!("CARGO_PKG_VERSION")))
                                            .small()
                                            .color(egui::Color32::from_rgb(148, 163, 184)),
                                    );
                                }
                                if update.checksums_url.is_some() || update.expected_sha256.is_some() {
                                    ui.label(
                                        egui::RichText::new("🔒 SHA-256 checksums published")
                                            .small()
                                            .strong()
                                            .color(egui::Color32::from_rgb(134, 239, 172)),
                                    );
                                }

                                if ui.button(egui::RichText::new("📥 Download").strong().color(egui::Color32::WHITE)).clicked() {
                                    let target = update.download_url.as_deref().unwrap_or(&update.release_url);
                                    if crate::gui::updater::open_browser_url(target).is_err() {
                                        ui.ctx().open_url(egui::OpenUrl::new_tab(target));
                                    }
                                }

                                if content_w >= 560.0
                                    && ui.button("Release Page").clicked()
                                    && crate::gui::updater::open_browser_url(&update.release_url).is_err()
                                {
                                    ui.ctx().open_url(egui::OpenUrl::new_tab(&update.release_url));
                                }

                                if ui.button("✖ Dismiss").clicked() {
                                    self.is_update_banner_dismissed = true;
                                }
                            });
                        });
                }
            }
            if self.update_info.is_none() || self.is_update_banner_dismissed {
                if let Some((ref msg, timestamp)) = self.update_status_toast {
                    if now.duration_since(timestamp).as_secs() < 6 {
                        let mut dismiss_toast = false;
                        let toast_msg = msg.clone();
                        egui::Panel::top("update_status_toast")
                            .frame(
                                egui::Frame::new()
                                    .fill(egui::Color32::from_rgb(30, 41, 59))
                                    .inner_margin(egui::Margin::symmetric(12, 6)),
                            )
                            .show(ui, |ui| {
                                ui.set_max_width(banner_max_w);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        egui::RichText::new(&toast_msg)
                                            .color(egui::Color32::from_rgb(226, 232, 240)),
                                    );
                                    if ui.button("✖").clicked() {
                                        dismiss_toast = true;
                                    }
                                });
                            });
                        if dismiss_toast {
                            self.update_status_toast = None;
                        }
                    }
                }
            }
        }

        // 8b. Resume Playback Banner (auto-hides after 8 seconds; hiding = implicit decline)
        if let Some(banner) = self.resume_banner.clone() {
            if now.duration_since(banner.shown_at) >= Duration::from_secs(8) {
                self.resume_banner = None;
            } else {
                let mut clear_banner = false;
                let pos_text = ControlsBarState::format_timestamp(banner.pos_ms);
                let prompt_text = if banner.duration_ms > 0 {
                    format!(
                        "⏯ Resume from {} / {}?",
                        pos_text,
                        ControlsBarState::format_timestamp(banner.duration_ms)
                    )
                } else {
                    format!("⏯ Resume from {}?", pos_text)
                };
                egui::Panel::top("resume_playback_banner")
                    .frame(
                        egui::Frame::new()
                            .fill(egui::Color32::from_rgb(15, 23, 42))
                            .inner_margin(egui::Margin::symmetric(12, 6))
                            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(30, 41, 59))),
                    )
                    .show(ui, |ui| {
                        ui.set_max_width(banner_max_w);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                egui::RichText::new(prompt_text)
                                    .strong()
                                    .color(egui::Color32::from_rgb(56, 189, 248)),
                            );
                            if ui
                                .button(
                                    egui::RichText::new("Resume")
                                        .strong()
                                        .color(egui::Color32::WHITE),
                                )
                                .clicked()
                            {
                                let _ = self.command_tx.send(PlayerCommand::ResumeAccept);
                                clear_banner = true;
                            }
                            if ui.button("Start over").clicked() {
                                let _ = self.command_tx.send(PlayerCommand::ResumeDecline);
                                clear_banner = true;
                            }
                            if ui.button("✖").clicked() {
                                clear_banner = true;
                            }
                        });
                    });
                if clear_banner {
                    self.resume_banner = None;
                }
            }
        }

        // 8c. Media Mismatch Top Banner (visible whenever mismatch is active and not dismissed
        // for the current host/local file pair — especially helpful when sidebar is collapsed)
        if self.controls_state.is_visible(now) && self.refresh_mismatch_banner(&snapshot) {
            let mut open_file_clicked = false;
            let mut dismiss_clicked = false;
            egui::Panel::top("media_mismatch_banner")
                .frame(
                    egui::Frame::new()
                        .fill(Color32::from_rgb(56, 32, 8))
                        .inner_margin(egui::Margin::symmetric(12, 6))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(217, 119, 6))),
                )
                .show(ui, |ui| {
                    ui.set_max_width(banner_max_w);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(self.cached_mismatch_label.as_str())
                                .small()
                                .strong()
                                .color(Color32::from_rgb(254, 240, 138)),
                        );
                        let open_btn = egui::Button::new(
                            egui::RichText::new("📂 Open File")
                                .small()
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgb(180, 83, 9));
                        if ui
                            .add(open_btn)
                            .on_hover_text("Open the matching local media file (Ctrl+O)")
                            .clicked()
                        {
                            open_file_clicked = true;
                        }
                        if ui
                            .button(
                                egui::RichText::new("✕")
                                    .small()
                                    .color(Color32::from_rgb(253, 224, 71)),
                            )
                            .on_hover_text("Dismiss warning for this file pair")
                            .clicked()
                        {
                            dismiss_clicked = true;
                        }
                    });
                });
            if open_file_clicked {
                self.file_dialog.open_file_dialog();
            }
            if dismiss_clicked {
                self.mismatch_banner_dismissed_key = self.cached_mismatch_key.clone();
            }
        }

        // 8. Top Menu Bar (hidden in fullscreen if controls auto-hidden, or in mini-player mode)
        if !self.is_mini_player && self.controls_state.is_visible(now) {
            egui::Panel::top("top_menu_bar").show(ui, |ui| {
                egui::menu::MenuBar::new().ui(ui, |ui| {
                    // --- FILE MENU ---
                    ui.menu_button("File", |ui| {
                        if ui.button("Open File... (Ctrl+O)").clicked() {
                            ui.close();
                            self.file_dialog.open_file_dialog();
                        }
                        if ui.button("🌐 Open Network URL... (Ctrl+U)").clicked() {
                            ui.close();
                            self.open_url_dialog.open();
                        }
                        if ui.button("Add to Queue... (Ctrl+Shift+O)").clicked() {
                            ui.close();
                            self.pending_queue_play_next = false;
                            self.file_dialog.open_add_to_playlist_dialog();
                        }
                        if ui.button("Play Next...").clicked() {
                            ui.close();
                            self.pending_queue_play_next = true;
                            self.file_dialog.open_add_to_playlist_dialog();
                        }
                        if ui.button("Load M3U Playlist...").clicked() {
                            ui.close();
                            self.file_dialog.open_load_m3u_dialog();
                        }
                        if ui.button("Save M3U Playlist...").clicked() {
                            ui.close();
                            self.file_dialog.open_save_m3u_dialog();
                        }
                        if ui.button("Open Path from Clipboard (Ctrl+V)").clicked() {
                            ui.close();
                            let clipboard_text = ctx.input(|i| {
                                for ev in &i.raw.events {
                                    if let egui::Event::Paste(text) = ev {
                                        return Some(text.clone());
                                    }
                                }
                                None
                            }).or_else(|| self.cached_clipboard.clone());
                            if let Some(text) = clipboard_text {
                                let trimmed = text.trim().trim_matches('"').trim_matches('\'');
                                if trimmed.starts_with("syncverse://") {
                                    self.open_connect_with_invite(trimmed, now);
                                } else if let Ok(stream_url) = validate_stream_url(trimmed) {
                                    self.record_stream_url_played(&stream_url);
                                    let _ = self
                                        .command_tx
                                        .send(PlayerCommand::OpenFile(PathBuf::from(&stream_url)));
                                    self.osd_overlay.show_notification(
                                        format!("Opening network stream: {}", stream_url),
                                        now,
                                    );
                                } else if !trimmed.is_empty() {
                                    let unescaped = if let Some(after) = trimmed.strip_prefix("file://") {
                                        let path_part = after.strip_prefix("localhost").unwrap_or(after);
                                        let mut decoded = crate::gui::playlist::decode_percent_encoded(path_part);
                                        if decoded.starts_with('/') && decoded.len() >= 3 && decoded.as_bytes()[2] == b':' {
                                            decoded.remove(0);
                                        }
                                        decoded
                                    } else {
                                        crate::gui::playlist::decode_percent_encoded(trimmed)
                                    };
                                    let pb = PathBuf::from(&unescaped);
                                    if pb.exists() {
                                        if crate::gui::drag_drop::is_supported_playlist(&pb) {
                                            self.load_playlist_file(&pb, now);
                                        } else {
                                            self.load_file(pb.clone());
                                            let fname = pb.file_name().and_then(|n| n.to_str()).unwrap_or(&unescaped);
                                            self.osd_overlay.show_notification(
                                                format!("Loaded from clipboard: {}", fname),
                                                now,
                                            );
                                        }
                                    } else {
                                        self.osd_overlay.show_notification(
                                            format!("File not found: {}", unescaped),
                                            now,
                                        );
                                    }
                                }
                            }
                        }

                        ui.menu_button("Recent Files", |ui| {
                            if self.recent_files.recent_paths.is_empty() {
                                ui.label(egui::RichText::new("No recent files").italics().color(egui::Color32::GRAY));
                            } else {
                                let mut to_open = None;
                                for p in &self.recent_files.recent_paths {
                                    let filename = p.file_name().and_then(|n| n.to_str()).unwrap_or("Media File");
                                    if ui.button(filename).on_hover_text(p.to_string_lossy()).clicked() {
                                        if p.exists() {
                                            to_open = Some(p.clone());
                                        } else {
                                            self.osd_overlay.show_notification(
                                                format!("File not found: {}", filename),
                                                now,
                                            );
                                        }
                                        ui.close();
                                    }
                                }
                                if let Some(p) = to_open {
                                    self.load_file(p);
                                }
                                ui.separator();
                                if ui.button("Clear History").clicked() {
                                    self.recent_files.clear();
                                    ui.close();
                                }
                            }
                        });

                        ui.separator();

                        if ui.button("📸 Take Snapshot (F8 / Ctrl+S)").clicked() {
                            ui.close();
                            self.take_screenshot(now);
                        }
                        if let Some(pct) = self.contact_sheet_export_progress() {
                            if ui
                                .button(format!("✖ Cancel Contact Sheet Export ({pct}%)"))
                                .clicked()
                            {
                                ui.close();
                                self.cancel_contact_sheet_export(now);
                            }
                        } else if ui.button("🖼 Export Contact Sheet (PNG)...").clicked() {
                            ui.close();
                            self.trigger_export_contact_sheet(now);
                        }

                        if ui.button("Close Media").clicked() {
                            ui.close();
                            self.viewport.reset();
                            self.current_file = None;
                            self.active_media_bookmark_key = None;
                            self.is_loading_file = None;
                            self.current_window_title = "Syncverse — Desktop Media Player".to_string();
                            self.subtitle_tracks.clear();
                            self.subtitle_track_data.clear();
                            self.active_subtitle_cues.clear();
                            self.bitmap_subtitle_cues.clear();
                            self.subtitle_track_index = None;
                            self.invalidate_subtitle_cache();
                            self.controls_state.subtitle_dialog.tracks.clear();
                            self.controls_state.subtitle_dialog.is_loading_external = false;
                            self.controls_state.subtitle_dialog.status_message = None;
                            self.controls_state.subtitle_dialog.status_is_error = false;
                            self.audio_tracks.clear();
                            self.audio_track_index = 0;
                            self.active_external_audio_label = None;
                            self.discovered_external_audio.clear();
                            self.controls_state.audio_dialog.tracks.clear();
                            self.controls_state.chapters.clear();
                            self.chapter_skip_tracker.reset();
                            self.active_chapter_skip_prompt = None;
                            self.controls_state.pending_seek_ms = None;
                            self.controls_state.drag_pts_ms = None;
                            self.clear_thumbnail_preview();
                            self.stream_cancel.store(true, Ordering::Release);
                            let _ = self.command_tx.send(PlayerCommand::Stop);
                        }

                        if ui.button("Exit (Ctrl+Q)").clicked() {
                            ctx.send_viewport_cmd(ViewportCommand::Close);
                        }
                    });

                    // --- PLAYBACK MENU ---
                    ui.menu_button("Playback", |ui| {
                        let play_pause_label = if self.clock.is_playing() { "Pause (Space)" } else { "Play (Space)" };
                        if ui.button(play_pause_label).clicked() {
                            ui.close();
                            let _ = self.command_tx.send(PlayerCommand::TogglePause);
                            let glyph_kind = if snapshot.is_playing() {
                                TransportGlyphKind::Pause
                            } else {
                                TransportGlyphKind::Play
                            };
                            self.trigger_transport_glyph(glyph_kind, now);
                        }
                        if ui.button("Stop (S)").clicked() {
                            ui.close();
                            self.stream_cancel.store(true, Ordering::Release);
                            self.is_loading_file = None;
                            self.clear_thumbnail_preview();
                            let _ = self.command_tx.send(PlayerCommand::Stop);
                            self.trigger_transport_glyph(TransportGlyphKind::Stop, now);
                        }

                        ui.separator();

                        if ui.button("Previous Track (P)").clicked() {
                            ui.close();
                            self.play_previous_file(now);
                        }
                        if ui.button("Next Track (N)").clicked() {
                            ui.close();
                            self.play_next_file(now);
                        }

                        ui.separator();

                        if ui.button("Previous Chapter (PageUp)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts / 1_000_000;
                            self.jump_prev_chapter(current_ms, now);
                        }
                        if ui.button("Next Chapter (PageDown)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts / 1_000_000;
                            self.jump_next_chapter(current_ms, now);
                        }
                        if ui.button("📑 Chapters & Bookmarks (Ctrl+Shift+B)").clicked() {
                            ui.close();
                            self.bookmarks_chapters_dialog.toggle();
                        }
                        if ui.button("🔖 Add Bookmark Here").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts / 1_000_000;
                            self.add_media_bookmark_at(current_ms, "", now);
                        }

                        ui.separator();

                        if ui.button("Seek -5s (←)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let target = (current_ms - 5_000).max(0) as u64;
                            self.seek_to(target, now, Some(format!("Seek: {} (-5s)", ControlsBarState::format_timestamp(target))));
                        }
                        if ui.button("Seek +5s (→)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let dur_ms = snapshot.media_duration_pts / 1_000_000;
                            let target = (current_ms + 5_000).max(0) as u64;
                            self.seek_to(target.min(dur_ms), now, Some(format!("Seek: {} (+5s)", ControlsBarState::format_timestamp(target.min(dur_ms)))));
                        }
                        if ui.button("Seek -30s (Shift+←)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let target = (current_ms - 30_000).max(0) as u64;
                            self.seek_to(target, now, Some(format!("Seek: {} (-30s)", ControlsBarState::format_timestamp(target))));
                        }
                        if ui.button("Seek +30s (Shift+→)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let dur_ms = snapshot.media_duration_pts / 1_000_000;
                            let target = (current_ms + 30_000).max(0) as u64;
                            self.seek_to(target.min(dur_ms), now, Some(format!("Seek: {} (+30s)", ControlsBarState::format_timestamp(target.min(dur_ms)))));
                        }
                        if ui.button("Seek -60s (Ctrl+←)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let target = (current_ms - 60_000).max(0) as u64;
                            self.seek_to(target, now, Some(format!("Seek: {} (-60s)", ControlsBarState::format_timestamp(target))));
                        }
                        if ui.button("Seek +60s (Ctrl+→)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let dur_ms = snapshot.media_duration_pts / 1_000_000;
                            let target = (current_ms + 60_000).max(0) as u64;
                            self.seek_to(target.min(dur_ms), now, Some(format!("Seek: {} (+60s)", ControlsBarState::format_timestamp(target.min(dur_ms)))));
                        }
                        if ui.button("Seek -5m (Alt+←)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let target = (current_ms - 300_000).max(0) as u64;
                            self.seek_to(target, now, Some(format!("Seek: {} (-5m)", ControlsBarState::format_timestamp(target))));
                        }
                        if ui.button("Seek +5m (Alt+→)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts as i64 / 1_000_000;
                            let dur_ms = snapshot.media_duration_pts / 1_000_000;
                            let target = (current_ms + 300_000).max(0) as u64;
                            self.seek_to(target.min(dur_ms), now, Some(format!("Seek: {} (+5m)", ControlsBarState::format_timestamp(target.min(dur_ms)))));
                        }
                        if ui.button("⏱ Jump to Specific Time... (Ctrl+T)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts / 1_000_000;
                            self.jump_time_dialog.open(current_ms);
                        }

                        ui.separator();

                        if ui.button("Frame Step Backward (,)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts / 1_000_000;
                            let target = current_ms.saturating_sub(42);
                            if snapshot.is_playing() {
                                let _ = self.command_tx.send(PlayerCommand::TogglePause);
                            }
                            self.viewport.clear_pending();
                            self.controls_state.pending_seek_ms = Some((target, now));
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::FrameStep,
                                Some("-1f".to_string()),
                                now,
                            );
                            if self.command_tx.send(PlayerCommand::StepFrame { forward: false }).is_err() {
                                self.osd_overlay.show_notification(
                                    format!("Frame Step: -1 ({})", ControlsBarState::format_timestamp(target)),
                                    now,
                                );
                            }
                        }
                        if ui.button("Frame Step Forward (.)").clicked() {
                            ui.close();
                            let current_ms = snapshot.media_position_pts / 1_000_000;
                            let dur_ms = snapshot.media_duration_pts / 1_000_000;
                            let target = (current_ms + 42).min(dur_ms);
                            if snapshot.is_playing() {
                                let _ = self.command_tx.send(PlayerCommand::TogglePause);
                            }
                            self.viewport.clear_pending();
                            self.controls_state.pending_seek_ms = Some((target, now));
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::FrameStep,
                                Some("+1f".to_string()),
                                now,
                            );
                            if self.command_tx.send(PlayerCommand::StepFrame { forward: true }).is_err() {
                                self.osd_overlay.show_notification(
                                    format!("Frame Step: +1 ({})", ControlsBarState::format_timestamp(target)),
                                    now,
                                );
                            }
                        }

                        ui.separator();

                        let ab_label = match self.ab_repeat {
                            crate::gui::ab_loop::AbRepeatState::Disabled => "A-B Loop: Set Point A (R)",
                            crate::gui::ab_loop::AbRepeatState::PointASet(_) => "A-B Loop: Set Point B (R)",
                            crate::gui::ab_loop::AbRepeatState::Active { .. } => "A-B Loop: Clear (R)",
                        };
                        if ui.button(ab_label).clicked() {
                            ui.close();
                            let current_ms = self.controls_state.effective_position_ms(snapshot.media_position_pts / 1_000_000, now);
                            self.cycle_ab_repeat(current_ms, now);
                        }
                        if self.ab_repeat != crate::gui::ab_loop::AbRepeatState::Disabled {
                            if ui.button("A-B Loop: Clear Immediately (Shift+R)").clicked() {
                                ui.close();
                                self.ab_repeat.clear();
                                self.controls_state.ab_repeat.clear();
                                self.osd_overlay.show_notification("A-B Loop: Off (Cleared)".to_string(), now);
                            }
                            ui.menu_button("Fine-Tune A-B Loop Points", |ui| {
                                let dur_ms = snapshot.media_duration_pts / 1_000_000;
                                if ui.button("Nudge Point A (-100ms) (Alt+[)").clicked() {
                                    self.ab_repeat.nudge_point_a(-100);
                                    self.controls_state.ab_repeat = self.ab_repeat;
        self.controls_state.ab_loop_editable =
            crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                != crate::gui::ab_loop::AbLoopPolicy::Disabled;
                                    self.osd_overlay.show_notification(self.ab_repeat.status_text(), now);
                                }
                                if ui.button("Nudge Point A (+100ms) (Alt+])").clicked() {
                                    self.ab_repeat.nudge_point_a(100);
                                    self.controls_state.ab_repeat = self.ab_repeat;
        self.controls_state.ab_loop_editable =
            crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                != crate::gui::ab_loop::AbLoopPolicy::Disabled;
                                    self.osd_overlay.show_notification(self.ab_repeat.status_text(), now);
                                }
                                if self.ab_repeat.is_active() {
                                    ui.separator();
                                    if ui.button("Nudge Point B (-100ms) (Alt+Shift+[)").clicked() {
                                        self.ab_repeat.nudge_point_b(-100, dur_ms);
                                        self.controls_state.ab_repeat = self.ab_repeat;
        self.controls_state.ab_loop_editable =
            crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                != crate::gui::ab_loop::AbLoopPolicy::Disabled;
                                        self.osd_overlay.show_notification(self.ab_repeat.status_text(), now);
                                    }
                                    if ui.button("Nudge Point B (+100ms) (Alt+Shift+])").clicked() {
                                        self.ab_repeat.nudge_point_b(100, dur_ms);
                                        self.controls_state.ab_repeat = self.ab_repeat;
        self.controls_state.ab_loop_editable =
            crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                != crate::gui::ab_loop::AbLoopPolicy::Disabled;
                                        self.osd_overlay.show_notification(self.ab_repeat.status_text(), now);
                                    }
                                }
                            });
                        }

                        ui.separator();

                        let loop_label = if self.loop_enabled {
                            "✓ Loop Playback (L)"
                        } else {
                            "Loop Playback (L)"
                        };
                        if ui.button(loop_label).clicked() {
                            ui.close();
                            self.toggle_loop_optimistic(now);
                        }

                        ui.separator();

                        ui.menu_button("Speed", |ui| {
                            if ui.button("Faster (+0.1x) (])").clicked() {
                                let spd = ((self.controls_state.speed + 0.1).min(4.0) * 10.0).round() / 10.0;
                                self.controls_state.speed = spd;
                                let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                                self.trigger_transport_glyph_with_caption(
                                    TransportGlyphKind::Speed,
                                    Some(format!("{:.2}x", spd)),
                                    now,
                                );
                                self.osd_overlay.show_notification(format!("Speed: {:.2}x", spd), now);
                                ui.close();
                            }
                            if ui.button("Slower (-0.1x) ([)").clicked() {
                                let spd = ((self.controls_state.speed - 0.1).max(0.25) * 10.0).round() / 10.0;
                                self.controls_state.speed = spd;
                                let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                                self.trigger_transport_glyph_with_caption(
                                    TransportGlyphKind::Speed,
                                    Some(format!("{:.2}x", spd)),
                                    now,
                                );
                                self.osd_overlay.show_notification(format!("Speed: {:.2}x", spd), now);
                                ui.close();
                            }
                            if ui.button("Reset Normal (1.00x) (=)").clicked() {
                                self.controls_state.speed = 1.0;
                                let _ = self.command_tx.send(PlayerCommand::SetSpeed(1.0));
                                self.trigger_transport_glyph_with_caption(
                                    TransportGlyphKind::Speed,
                                    Some("1.00x".to_string()),
                                    now,
                                );
                                self.osd_overlay.show_notification("Speed: 1.00x".to_string(), now);
                                ui.close();
                            }
                            ui.separator();
                            for &spd in &crate::gui::controls::SUPPORTED_SPEEDS {
                                let is_active = (self.controls_state.speed - spd).abs() < 1e-3;
                                let label = if (spd - 1.0).abs() < 1e-3 {
                                    "1.00x (Normal)".to_string()
                                } else {
                                    format!("{:.2}x", spd)
                                };
                                if ui.selectable_label(is_active, label).clicked() {
                                    ui.close();
                                    self.controls_state.speed = spd;
                                    let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                                    self.trigger_transport_glyph_with_caption(
                                        TransportGlyphKind::Speed,
                                        Some(format!("{:.2}x", spd)),
                                        now,
                                    );
                                    self.osd_overlay.show_notification(format!("Speed: {:.2}x", spd), now);
                                }
                            }
                        });

                        ui.separator();

                        ui.menu_button("⏭ Chapter Skip", |ui| {
                            let mut changed_policy = None;
                            for (policy, label) in [
                                (
                                    syncverse_common::ChapterSkipPolicy::ManualPrompt,
                                    "Manual Prompt",
                                ),
                                (
                                    syncverse_common::ChapterSkipPolicy::AutoSkipSolo,
                                    "Auto-Skip (Solo)",
                                ),
                                (syncverse_common::ChapterSkipPolicy::Disabled, "Off"),
                            ] {
                                let selected = self.chapter_skip_policy == policy;
                                if ui.selectable_label(selected, label).clicked() {
                                    ui.close();
                                    changed_policy = Some((policy, label));
                                }
                            }
                            if let Some((policy, label)) = changed_policy {
                                self.set_chapter_skip_policy(policy);
                                self.osd_overlay.show_notification(
                                    format!("⏭ Chapter Skip: {label}"),
                                    now,
                                );
                                if self.persist_user_settings {
                                    if let Ok(dirs) =
                                        syncverse_common::userdata::UserDirs::from_env()
                                    {
                                        self.save_settings_to_dirs(&dirs);
                                    }
                                }
                            }
                        });

                        let sleep_menu_title = match self.controls_state.sleep_timer_badge {
                            Some(ref badge) => format!("🌙 Sleep Timer ({badge})"),
                            None => "🌙 Sleep Timer".to_string(),
                        };
                        ui.menu_button(sleep_menu_title, |ui| {
                            let mode = self.sleep_timer.mode();
                            if ui
                                .selectable_label(
                                    mode == syncverse_common::SleepTimerMode::Off,
                                    "Off",
                                )
                                .clicked()
                            {
                                ui.close();
                                self.cancel_sleep_timer(now);
                            }
                            ui.separator();
                            for mins in [15u64, 30, 45, 60] {
                                let secs = mins * 60;
                                let is_active = mode
                                    == syncverse_common::SleepTimerMode::Countdown {
                                        duration_secs: secs,
                                    };
                                if ui
                                    .selectable_label(is_active, format!("{mins} min"))
                                    .clicked()
                                {
                                    ui.close();
                                    self.arm_sleep_timer_countdown(
                                        Duration::from_secs(secs),
                                        now,
                                    );
                                }
                            }
                            ui.separator();
                            if ui
                                .selectable_label(
                                    mode == syncverse_common::SleepTimerMode::EndOfFile,
                                    "End of File",
                                )
                                .clicked()
                            {
                                ui.close();
                                self.arm_sleep_timer_eof(now);
                            }
                        });
                    });

                    // --- AUDIO MENU ---
                    ui.menu_button("Audio", |ui| {
                        ui.menu_button("Audio Track (B)", |ui| {
                            let external_active = self.active_external_audio_label.is_some();
                            if self.audio_tracks.is_empty() {
                                ui.label(egui::RichText::new("Default Track").italics().color(egui::Color32::GRAY));
                            } else {
                                let mut selected_audio_idx = None;
                                for (idx, track_name) in self.audio_tracks.iter().enumerate() {
                                    let is_selected = !external_active && self.audio_track_index == idx;
                                    let display_label = format!("Track {} - {}", idx + 1, track_name);
                                    if ui.selectable_label(is_selected, display_label).clicked() {
                                        ui.close();
                                        selected_audio_idx = Some(idx);
                                    }
                                }
                                if let Some(idx) = selected_audio_idx {
                                    self.audio_track_index = idx;
                                    self.active_external_audio_label = None;
                                    let stream_id = self.resolve_audio_stream_id(idx);
                                    self.controls_state.audio_dialog.select_track(stream_id);
                                    let _ = self.command_tx.send(PlayerCommand::SelectAudioTrack(stream_id));
                                    let track_name = &self.audio_tracks[idx];
                                    self.osd_overlay.show_notification(
                                        format!("Audio: Track {}/{} - {}", idx + 1, self.audio_tracks.len(), track_name),
                                        now,
                                    );
                                }
                            }
                        });

                        if ui.button("🎵 Load External Audio...").clicked() {
                            ui.close();
                            if let Some(ext_path) = self.file_dialog.pick_external_audio_file() {
                                let label = ext_path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("External Audio")
                                    .to_string();
                                let _ = self
                                    .command_tx
                                    .send(PlayerCommand::LoadExternalAudio(ext_path));
                                self.osd_overlay
                                    .show_notification(format!("🎵 Loading External Audio: {label}"), now);
                            }
                        }

                        if !self.discovered_external_audio.is_empty() {
                            ui.menu_button(
                                format!(
                                    "Discovered External Audio ({})",
                                    self.discovered_external_audio.len()
                                ),
                                |ui| {
                                    let mut chosen_ext: Option<(PathBuf, String)> = None;
                                    for (path, label) in &self.discovered_external_audio {
                                        let is_active = self.active_external_audio_label.as_deref()
                                            == Some(label.as_str());
                                        if ui.selectable_label(is_active, label).clicked() {
                                            ui.close();
                                            chosen_ext = Some((path.clone(), label.clone()));
                                        }
                                    }
                                    if let Some((ext_path, label)) = chosen_ext {
                                        let _ = self
                                            .command_tx
                                            .send(PlayerCommand::LoadExternalAudio(ext_path));
                                        self.osd_overlay.show_notification(
                                            format!("🎵 External Audio: {label}"),
                                            now,
                                        );
                                    }
                                },
                            );
                        }

                        if let Some(ref active_ext) = self.active_external_audio_label.clone() {
                            if ui
                                .button(format!("↩ Revert to Embedded Audio (active: {active_ext})"))
                                .clicked()
                            {
                                ui.close();
                                let _ = self.command_tx.send(PlayerCommand::ClearExternalAudio);
                                self.osd_overlay.show_notification(
                                    "Audio: Reverting to Embedded Track".to_string(),
                                    now,
                                );
                            }
                        }

                        ui.separator();

                        if ui.button("Audio Delay -50ms (J)").clicked() {
                            self.audio_delay_ms = (self.audio_delay_ms - 50).clamp(-5000, 5000);
                            let _ = self.command_tx.send(PlayerCommand::AdjustAudioDelay(-50));
                            self.controls_state.audio_dialog.set_delay_ms(self.audio_delay_ms);
                            self.osd_overlay.show_notification(format!("Audio Delay: {:+} ms", self.audio_delay_ms), now);
                        }
                        if ui.button("Audio Delay +50ms (K)").clicked() {
                            self.audio_delay_ms = (self.audio_delay_ms + 50).clamp(-5000, 5000);
                            let _ = self.command_tx.send(PlayerCommand::AdjustAudioDelay(50));
                            self.controls_state.audio_dialog.set_delay_ms(self.audio_delay_ms);
                            self.osd_overlay.show_notification(format!("Audio Delay: {:+} ms", self.audio_delay_ms), now);
                        }
                        if ui.button("Reset Audio Delay 0ms (Shift+J)").clicked() {
                            self.audio_delay_ms = 0;
                            let _ = self.command_tx.send(PlayerCommand::SetAudioDelay(0));
                            self.controls_state.audio_dialog.set_delay_ms(0);
                            self.osd_overlay.show_notification("Audio Delay: 0 ms (Synchronized)".to_string(), now);
                        }

                        ui.separator();

                        let mute_label = if self.controls_state.volume.is_muted { "Unmute (M)" } else { "Mute (M)" };
                        if ui.button(mute_label).clicked() {
                            ui.close();
                            self.toggle_mute_optimistic(now);
                        }
                        if ui.button("Volume Up (+5%) (↑)").clicked() {
                            let new_vol = (self.controls_state.volume.volume + 0.05).min(crate::gui::controls::VolumeControlState::MAX_VOLUME);
                            self.set_volume_optimistic(new_vol, now, true);
                        }
                        if ui.button("Volume Down (-5%) (↓)").clicked() {
                            let new_vol = (self.controls_state.volume.volume - 0.05).max(0.0);
                            self.set_volume_optimistic(new_vol, now, true);
                        }

                        ui.separator();

                        if ui.button("🎛 Equalizer & Audio Effects... (Ctrl+E)").clicked() {
                            ui.close();
                            self.effects_dialog.open(crate::gui::effects_dialog::EffectsTab::Audio);
                        }

                        if ui.button("Audio Settings & Track Selection...").clicked() {
                            ui.close();
                            self.controls_state.audio_dialog.open();
                        }
                    });

                    // --- VIDEO MENU ---
                    ui.menu_button("Video", |ui| {
                        ui.menu_button("Aspect Ratio (A)", |ui| {
                            for &ar in &crate::gui::aspect_ratio::AspectRatioOverride::ALL {
                                let is_selected = self.viewport.aspect_override() == ar;
                                if ui.selectable_label(is_selected, ar.display_name()).clicked() {
                                    ui.close();
                                    self.apply_aspect_ratio(ar, true);
                                    self.osd_overlay.show_notification(format!("Aspect Ratio: {}", ar.display_name()), now);
                                }
                            }
                        });

                        ui.menu_button("Zoom (Z)", |ui| {
                            for &zm in &crate::gui::aspect_ratio::ZoomMode::ALL {
                                let is_selected = self.viewport.zoom_mode() == zm;
                                if ui.selectable_label(is_selected, zm.display_name()).clicked() {
                                    ui.close();
                                    self.viewport.set_zoom_mode(zm);
                                    self.osd_overlay.show_notification(format!("Zoom: {}", zm.display_name()), now);
                                }
                            }
                            ui.separator();
                            if ui.button("Reset Zoom & Pan (Shift+Z)").clicked() {
                                ui.close();
                                self.viewport.set_zoom_mode(crate::gui::aspect_ratio::ZoomMode::Fit);
                                self.viewport.reset_pan();
                                self.osd_overlay.show_notification("Zoom: Fit (Reset)".to_string(), now);
                            }
                        });

                        ui.separator();

                        let rot_deg = self.effects_dialog.video_adjustments.normalized_rotation();
                        if ui
                            .button(format!("⟳ Rotate 90° CW ({rot_deg}°) (Ctrl+R)"))
                            .clicked()
                        {
                            ui.close();
                            self.rotate_video_cw_90(&ctx, now);
                        }
                        let flip_h_label = if self.effects_dialog.video_adjustments.flip_horizontal {
                            "✓ Flip Horizontal (Shift+H)"
                        } else {
                            "Flip Horizontal (Shift+H)"
                        };
                        if ui.button(flip_h_label).clicked() {
                            ui.close();
                            self.toggle_video_flip_horizontal(&ctx, now);
                        }
                        let flip_v_label = if self.effects_dialog.video_adjustments.flip_vertical {
                            "✓ Flip Vertical"
                        } else {
                            "Flip Vertical"
                        };
                        if ui.button(flip_v_label).clicked() {
                            ui.close();
                            self.toggle_video_flip_vertical(&ctx, now);
                        }
                        ui.menu_button("Deinterlace", |ui| {
                            for mode in VideoDeinterlaceMode::ALL {
                                let is_selected =
                                    self.effects_dialog.video_adjustments.deinterlace == mode;
                                if ui.selectable_label(is_selected, mode.label()).clicked() {
                                    ui.close();
                                    self.set_video_deinterlace(&ctx, mode, now);
                                }
                            }
                        });

                        ui.separator();

                        let fs_label = if self.controls_state.is_fullscreen { "Exit Fullscreen (F / F11)" } else { "Fullscreen (F / F11)" };
                        if ui.button(fs_label).clicked() {
                            ui.close();
                            self.controls_state.is_fullscreen = !self.controls_state.is_fullscreen;
                            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.controls_state.is_fullscreen));
                        }
                        if ui.button("📸 Take Snapshot (F8 / Ctrl+S)").clicked() {
                            ui.close();
                            self.take_screenshot(now);
                        }
                        if let Some(pct) = self.contact_sheet_export_progress() {
                            if ui
                                .button(format!("✖ Cancel Contact Sheet Export ({pct}%)"))
                                .clicked()
                            {
                                ui.close();
                                self.cancel_contact_sheet_export(now);
                            }
                        } else if ui.button("🖼 Export Contact Sheet (PNG)...").clicked() {
                            ui.close();
                            self.trigger_export_contact_sheet(now);
                        }

                        ui.separator();

                        if ui.button("🎛 Video Effects & Picture Adjustments... (Ctrl+E)").clicked() {
                            ui.close();
                            self.effects_dialog.open(crate::gui::effects_dialog::EffectsTab::Video);
                        }

                        if ui.button("Video Aspect & Stream Details...").clicked() {
                            ui.close();
                            self.controls_state.video_dialog.open();
                        }
                    });

                    // --- RESPONSIVE SECONDARY MENUS ---
                    // >= 600px: Show Subtitle, Tools, View, Watch Party, Help inline.
                    // < 600px: Keep File, Playback, Audio, Video, Watch Party inline (~300px) and
                    // fold Subtitle, Tools, View, Help into a compact "☰ More" menu (~340px total, fits 360px!).
                    if content_w >= 600.0 {
                        ui.menu_button("Subtitle", |ui| {
                            self.render_subtitle_menu_items(ui, &ctx, now);
                        });
                        ui.menu_button("Tools", |ui| {
                            self.render_tools_menu_items(ui);
                        });
                        ui.menu_button("View", |ui| {
                            self.render_view_menu_items(ui, &ctx);
                        });
                        ui.menu_button("Watch Party", |ui| {
                            self.render_watch_party_menu_items(ui);
                        });
                        ui.menu_button("Help", |ui| {
                            self.render_help_menu_items(ui, &ctx);
                        });
                    } else {
                        ui.menu_button("Watch Party", |ui| {
                            self.render_watch_party_menu_items(ui);
                        });
                        ui.menu_button("☰ More", |ui| {
                            ui.menu_button("Subtitle", |ui| {
                                self.render_subtitle_menu_items(ui, &ctx, now);
                            });
                            ui.menu_button("Tools", |ui| {
                                self.render_tools_menu_items(ui);
                            });
                            ui.menu_button("View", |ui| {
                                self.render_view_menu_items(ui, &ctx);
                            });
                            ui.menu_button("Help", |ui| {
                                self.render_help_menu_items(ui, &ctx);
                            });
                        });
                    }

                    // Right-aligned top bar HUD: Persistent Watch-Party Status Pill (when collapsed)
                    // + mismatch / gate-blocked / force-play badges + truncated media filename HUD
                    let show_party_pill = !self.sidebar_state.is_expanded
                        && (self.sidebar_state.is_in_room_or_connecting()
                            || matches!(
                                self.sidebar_state.party_connection_state,
                                Some(crate::event::PartyConnectionState::Failed { .. })
                            ));
                    let show_mismatch_pill = snapshot.has_media_mismatch();
                    let show_gate_pill = snapshot.is_gate_blocked() && !snapshot.is_playing();
                    let show_force_play_pill = snapshot.is_force_play();
                    let has_file = self.current_file.is_some();

                    if show_party_pill
                        || show_mismatch_pill
                        || show_gate_pill
                        || show_force_play_pill
                        || has_file
                    {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if show_party_pill {
                                let ready_suffix = if snapshot.is_local_ready() { " ✓" } else { "" };
                                let (pill_text, pill_fg, pill_bg) = match &self.sidebar_state.party_connection_state {
                                    Some(crate::event::PartyConnectionState::Connecting) => (
                                        "🟡 Connecting...".to_string(),
                                        Color32::from_rgb(254, 240, 138),
                                        Color32::from_rgba_unmultiplied(113, 63, 18, 190),
                                    ),
                                    Some(crate::event::PartyConnectionState::Reconnecting { .. }) => (
                                        "🔴 Reconnecting".to_string(),
                                        Color32::from_rgb(254, 202, 202),
                                        Color32::from_rgba_unmultiplied(127, 29, 29, 200),
                                    ),
                                    Some(crate::event::PartyConnectionState::Failed { .. }) => (
                                        "🔴 Party Failed".to_string(),
                                        Color32::from_rgb(254, 202, 202),
                                        Color32::from_rgba_unmultiplied(127, 29, 29, 210),
                                    ),
                                    _ => (
                                        format!("🟢 Room ({}){}", self.sidebar_state.members.len(), ready_suffix),
                                        Color32::from_rgb(187, 247, 208),
                                        Color32::from_rgba_unmultiplied(20, 83, 45, 190),
                                    ),
                                };
                                let pill_btn = egui::Button::new(
                                    egui::RichText::new(pill_text).small().strong().color(pill_fg),
                                )
                                .fill(pill_bg)
                                .corner_radius(CornerRadius::same(10));
                                if ui
                                    .add(pill_btn)
                                    .on_hover_text("Click to open Watch-Party Sidebar & Chat (Tab)")
                                    .clicked()
                                {
                                    self.sidebar_state.toggle();
                                }
                            }

                            if show_mismatch_pill && ui.available_width() >= 90.0 {
                                let btn = egui::Button::new(
                                    egui::RichText::new("⚠ Media Mismatch")
                                        .small()
                                        .strong()
                                        .color(Color32::from_rgb(254, 202, 202)),
                                )
                                .fill(Color32::from_rgba_unmultiplied(127, 29, 29, 200))
                                .corner_radius(CornerRadius::same(10));
                                if ui
                                    .add(btn)
                                    .on_hover_text("A room peer has a different media file loaded — click to inspect sidebar")
                                    .clicked()
                                {
                                    self.sidebar_state.is_expanded = true;
                                }
                            }

                            if show_gate_pill && ui.available_width() >= 90.0 {
                                let btn = egui::Button::new(
                                    egui::RichText::new("⏳ Gate Blocked")
                                        .small()
                                        .strong()
                                        .color(Color32::from_rgb(254, 240, 138)),
                                )
                                .fill(Color32::from_rgba_unmultiplied(113, 63, 18, 200))
                                .corner_radius(CornerRadius::same(10));
                                if ui
                                    .add(btn)
                                    .on_hover_text("Playback blocked until all peers mark Ready (or Host enables Force Play)")
                                    .clicked()
                                {
                                    self.sidebar_state.is_expanded = true;
                                }
                            }

                            if show_force_play_pill && ui.available_width() >= 85.0 {
                                ui.label(
                                    egui::RichText::new("⚡ Force Play")
                                        .small()
                                        .strong()
                                        .color(Color32::from_rgb(250, 204, 21)),
                                )
                                .on_hover_text("Host Force Play override is active (unpause gate bypassed)");
                            }

                            if let Some(ref path) = self.current_file {
                                if ui.available_width() >= 90.0 {
                                    let max_w = (ui.available_width() - 8.0).max(0.0);
                                    ui.set_max_width(max_w);
                                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(name)
                                                .small()
                                                .color(egui::Color32::from_rgb(148, 163, 184)),
                                        )
                                        .truncate(),
                                    );
                                }
                            }
                        });
                    }
                });
            });
        }

        // 10. Watch-Party Sidebar (Registered BEFORE Bottom Controls Bar so right panel spans
        // full height and bottom controls bar terminates cleanly at the sidebar's left edge)
        self.sidebar_state.media_mismatch_warning = if snapshot.has_media_mismatch() {
            Some("Media file or duration mismatch detected with room peers.".to_string())
        } else {
            None
        };
        if !self.is_mini_player && (!self.controls_state.is_fullscreen || self.controls_state.is_visible(now)) {
            self.sidebar_state.suppress_floating_handle =
                self.is_any_modal_open() || (self.controls_state.is_fullscreen && !self.controls_state.is_visible(now));
            self.sidebar_state.show(ui, &snapshot, &self.chat_records, &self.command_tx);
            if let Some(target_ms) = self.sidebar_state.pending_seek_ms.take() {
                self.controls_state.pending_seek_ms = Some((target_ms, now));
                self.viewport.clear_pending();
            }
            if self.sidebar_state.pending_clear_chat {
                self.sidebar_state.pending_clear_chat = false;
                self.chat_records.clear();
            }
            if !self.sidebar_state.pending_local_records.is_empty() {
                self.chat_records.append(&mut self.sidebar_state.pending_local_records);
                self.sidebar_state.autoscroll = true;
            }
        }

        // Populate unified Wave 1 feedback state on ControlsBarState every frame
        self.controls_state.sidebar_open = self.sidebar_state.is_expanded;
        self.controls_state.playlist_open = self.playlist_dialog.is_open;
        self.controls_state.media_info_open = self.media_info_dialog.is_open;
        self.controls_state.fullscreen_active = self.controls_state.is_fullscreen;
        self.controls_state.subtitles_active = self.subtitle_track_index.is_some();
        self.controls_state.audio_fx_active =
            self.effects_dialog.has_active_audio_effects() || self.audio_delay_ms != 0;
        self.controls_state.gate_blocked = snapshot.is_gate_blocked();
        self.controls_state.playlist_len = self.playlist_manager.items.len();
        let dur_ms_for_markers = snapshot.media_duration_pts / 1_000_000;
        self.controls_state.timeline_markers.clear();
        self.controls_state.bookmark_markers.clear();
        if dur_ms_for_markers > 0 {
            for rec in &self.chat_records {
                if (rec.flags & 0x01) != 0 || rec.media_timestamp_ms == u64::MAX {
                    continue;
                }
                if rec.media_timestamp_ms <= dur_ms_for_markers {
                    let frac =
                        (rec.media_timestamp_ms as f64 / dur_ms_for_markers as f64).clamp(0.0, 1.0)
                            as f32;
                    self.controls_state.timeline_markers.push(frac);
                }
            }
            for bm in &self.bookmarks {
                if bm.media_timestamp_ms <= dur_ms_for_markers {
                    let frac = (bm.media_timestamp_ms as f64 / dur_ms_for_markers as f64)
                        .clamp(0.0, 1.0) as f32;
                    let label = bm.label.clone().unwrap_or_else(|| {
                        format!(
                            "Bookmark {}",
                            ControlsBarState::format_timestamp(bm.media_timestamp_ms)
                        )
                    });
                    self.controls_state.bookmark_markers.push((frac, label));
                }
            }
        }

        // 9. Bottom Docked Playback Controls Bar
        if self.is_mini_player && self.controls_state.is_visible(now) {
            let mut exit_pip = false;
            egui::Area::new(egui::Id::unique("pip_exit_button_overlay"))
                .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-8.0, 8.0))
                .order(egui::Order::Foreground)
                .show(&ctx, |ui| {
                    let btn = egui::Button::new(
                        egui::RichText::new("↗ Exit PiP")
                            .small()
                            .strong()
                            .color(egui::Color32::WHITE),
                    )
                    .fill(egui::Color32::from_rgba_unmultiplied(15, 23, 42, 210))
                    .stroke(egui::Stroke::new(
                        1.0,
                        egui::Color32::from_rgba_unmultiplied(148, 163, 184, 140),
                    ))
                    .corner_radius(egui::CornerRadius::same(6));
                    if ui
                        .add(btn)
                        .on_hover_text("Return to standard window (Ctrl+Shift+M / Esc)")
                        .clicked()
                    {
                        exit_pip = true;
                    }
                });
            if exit_pip {
                self.toggle_mini_player(&ctx);
            }
        }
        if self.controls_state.is_visible(now) {
            self.poll_seekbar_thumbnail(&ctx);
            egui::Panel::bottom("playback_controls_bar").show(ui, |ui| {
                let actions = PlaybackControlsBar::show(ui, &snapshot, &mut self.controls_state, now);
                for action in actions {
                    match action {
                        ControlsBarAction::TogglePause => {
                            let _ = self.command_tx.send(PlayerCommand::TogglePause);
                            let glyph_kind = if snapshot.is_playing() {
                                TransportGlyphKind::Pause
                            } else {
                                TransportGlyphKind::Play
                            };
                            self.trigger_transport_glyph(glyph_kind, now);
                        }
                        ControlsBarAction::Stop => {
                            self.stream_cancel.store(true, Ordering::Release);
                            self.is_loading_file = None;
                            self.clear_thumbnail_preview();
                            let _ = self.command_tx.send(PlayerCommand::Stop);
                            self.trigger_transport_glyph(TransportGlyphKind::Stop, now);
                        }
                        ControlsBarAction::Seek(target_pts) => {
                            let cur_ms = snapshot.media_position_pts / 1_000_000;
                            if target_pts > cur_ms + 1000 {
                                self.trigger_transport_glyph(TransportGlyphKind::SeekForward, now);
                            } else if cur_ms > target_pts + 1000 {
                                self.trigger_transport_glyph(TransportGlyphKind::SeekBack, now);
                            }
                            self.seek_to(target_pts, now, None);
                        }
                        ControlsBarAction::SetVolume(vol) => {
                            self.muted_toggle
                                .set_optimistic_at(self.controls_state.volume.is_muted, now);
                            let pct = (self.controls_state.volume.effective_volume() * 100.0).round() as u32;
                            let glyph = if self.controls_state.volume.is_muted {
                                TransportGlyphKind::Mute
                            } else {
                                TransportGlyphKind::Volume
                            };
                            self.trigger_transport_glyph_with_caption(
                                glyph,
                                Some(format!("{pct}%")),
                                now,
                            );
                            let _ = self.command_tx.send(PlayerCommand::SetVolume(vol));
                        }
                        ControlsBarAction::ToggleMute => {
                            let muted = self.controls_state.volume.is_muted;
                            self.muted_toggle.set_optimistic_at(muted, now);
                            let glyph = if muted {
                                TransportGlyphKind::Mute
                            } else {
                                TransportGlyphKind::Unmute
                            };
                            let caption = if muted {
                                Some("Muted".to_string())
                            } else {
                                Some(self.controls_state.volume.formatted_percentage())
                            };
                            self.trigger_transport_glyph_with_caption(glyph, caption, now);
                            let _ = self.command_tx.send(PlayerCommand::ToggleMute);
                        }
                        ControlsBarAction::SetSpeed(spd) => {
                            self.trigger_transport_glyph_with_caption(
                                TransportGlyphKind::Speed,
                                Some(format!("{:.2}x", spd)),
                                now,
                            );
                            let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                        }
                        ControlsBarAction::ToggleSidebar => {
                            self.sidebar_state.toggle();
                        }
                        ControlsBarAction::ToggleFullscreen => {
                            self.controls_state.is_fullscreen = !self.controls_state.is_fullscreen;
                            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.controls_state.is_fullscreen));
                        }
                        ControlsBarAction::SetAspectRatio(ar) => {
                            self.apply_aspect_ratio(ar, true);
                            self.osd_overlay.show_notification(format!("Aspect Ratio: {}", ar.display_name()), now);
                        }
                        ControlsBarAction::CycleAspectRatio => {
                            let new_ar = self.viewport.cycle_aspect_override();
                            self.apply_aspect_ratio(new_ar, true);
                            self.osd_overlay.show_notification(format!("Aspect Ratio: {}", new_ar.display_name()), now);
                        }
                        ControlsBarAction::OpenAudioSettings => {
                            // `PlaybackControlsBar` already toggled `audio_dialog.is_open`; sync values when open
                            // instead of unconditionally forcing `.open()` (which prevented closing on second click).
                            if self.controls_state.audio_dialog.is_open {
                                self.controls_state.audio_dialog.volume =
                                    self.controls_state.volume.volume;
                                self.controls_state.audio_dialog.is_muted =
                                    self.controls_state.volume.is_muted;
                            }
                        }
                        ControlsBarAction::OpenSubtitleSettings => {
                            // `PlaybackControlsBar` already toggled `subtitle_dialog.is_open`.
                        }
                        ControlsBarAction::OpenVideoSettings => {
                            // `PlaybackControlsBar` already toggled `video_dialog.is_open`.
                            if self.controls_state.video_dialog.is_open {
                                self.controls_state.video_dialog.speed = self.controls_state.speed;
                                self.controls_state.video_dialog.aspect_ratio =
                                    self.controls_state.aspect_ratio;
                            }
                        }
                        ControlsBarAction::NextChapter => {
                            let current_ms = snapshot.media_position_pts / 1_000_000;
                            self.jump_next_chapter(current_ms, now);
                        }
                        ControlsBarAction::PreviousChapter => {
                            let current_ms = snapshot.media_position_pts / 1_000_000;
                            self.jump_prev_chapter(current_ms, now);
                        }
                        ControlsBarAction::TakeScreenshot => {
                            self.take_screenshot(now);
                        }
                        ControlsBarAction::CycleAbRepeat => {
                            let current_ms = snapshot.media_position_pts / 1_000_000;
                            self.cycle_ab_repeat(current_ms, now);
                        }
                        ControlsBarAction::ClearAbRepeat => {
                            self.ab_repeat.clear();
                            self.controls_state.ab_repeat.clear();
                            self.osd_overlay.show_notification("A-B Loop: Off (Cleared)".to_string(), now);
                        }
                        ControlsBarAction::SetAbPointA(ms) => {
                            if crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                                != crate::gui::ab_loop::AbLoopPolicy::Disabled
                            {
                                self.ab_repeat.set_point_a(ms);
                                self.controls_state.ab_repeat = self.ab_repeat;
                            }
                        }
                        ControlsBarAction::SetAbPointB(ms) => {
                            if crate::gui::ab_loop::ab_loop_policy(self.loop_room_role())
                                != crate::gui::ab_loop::AbLoopPolicy::Disabled
                            {
                                self.ab_repeat.set_point_b(ms);
                                self.controls_state.ab_repeat = self.ab_repeat;
                            }
                        }
                        ControlsBarAction::TogglePlaylist => {
                            self.playlist_dialog.toggle();
                        }
                        ControlsBarAction::ToggleMediaInfo => {
                            self.media_info_dialog.toggle();
                        }
                        ControlsBarAction::PreviousTrack => {
                            self.play_previous_file(now);
                        }
                        ControlsBarAction::NextTrack => {
                            self.play_next_file(now);
                        }
                        ControlsBarAction::ExportAbClip {
                            start_ms,
                            end_ms,
                            frame_accurate,
                        } => {
                            let _ = self.command_tx.send(PlayerCommand::ExportSmartClip {
                                start_ms,
                                end_ms,
                                frame_accurate,
                            });
                        }
                        ControlsBarAction::CancelClipExport => {
                            let _ = self.command_tx.send(PlayerCommand::CancelClipExport);
                        }
                        ControlsBarAction::CancelSleepTimer => {
                            self.cancel_sleep_timer(now);
                        }
                    }
                }
            });
            self.poll_seekbar_thumbnail(&ctx);
        }

        // 11. Central Viewport (Consumes 100% of remaining space with perfect aspect ratio)
        let mut central_viewport_rect = ctx.content_rect();
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(egui::Color32::BLACK))
            .show(ui, |ui| {
                let central_rect = ui.max_rect();
                central_viewport_rect = central_rect;
                let current_ar = self.viewport.aspect_override();
                let current_zm = self.viewport.zoom_mode();
                let current_ab = self.ab_repeat;
                let mut menu_aspect_ratio = None;
                let mut menu_zoom_mode = None;
                let mut request_cycle_ab = false;
                let mut request_toggle_playlist = false;
                let mut request_toggle_media_info = false;
                let mut request_take_screenshot = false;
                let mut request_jump_prev_chapter = false;
                let mut request_jump_next_chapter = false;
                let mut request_toggle_loop = false;
                let mut request_toggle_effects = false;
                let mut request_open_jump_time = false;
                let mut request_select_audio_track: Option<usize> = None;
                let mut request_select_subtitle_track: Option<Option<usize>> = None;
                let mut request_select_secondary_subtitle_track: Option<Option<usize>> = None;
                let mut request_toggle_stats = false;
                let mut request_ctx_toggle_pause = false;
                let mut request_ctx_stop = false;
                let mut request_ctx_set_speed: Option<f64> = None;
                let mut request_ctx_toggle_mute = false;

                let duration_ms = snapshot.media_duration_pts / 1_000_000;
                let has_video_frame = self.viewport.has_texture();
                let is_loading = self.is_loading_file.is_some();
                let has_host_prompt = if duration_ms == 0 && !has_video_frame && !is_loading {
                    self.refresh_host_watching_prompt()
                } else {
                    false
                };
                let has_audio_spec = if duration_ms > 0 && !has_video_frame && !is_loading {
                    self.refresh_audio_now_playing_spec()
                } else {
                    false
                };
                self.upload_pending_cover_art(&ctx);
                let audio_now_playing = if duration_ms > 0 && !has_video_frame && !is_loading {
                    let audio_filename = self
                        .current_file
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("Audio Track");
                    Some(AudioNowPlayingContext {
                        filename: audio_filename,
                        is_playing: snapshot.is_playing(),
                        stream_spec: if has_audio_spec {
                            Some(self.cached_audio_spec_label.as_str())
                        } else {
                            None
                        },
                        cover_texture: self.cover_art_texture.as_ref().map(|t| t.id()),
                    })
                } else {
                    None
                };

                let hub_ctx = WelcomeHubContext {
                    recent_files: &self.recent_files.recent_paths,
                    recent_progress: &self.cached_recent_progress,
                    loading_filename: self.is_loading_file.as_ref().map(|(n, _)| n.as_str()),
                    host_watching_prompt: if has_host_prompt {
                        Some(self.cached_host_watching_label.as_str())
                    } else {
                        None
                    },
                    audio_now_playing,
                };

                let action = self.viewport.show_with_hub_and_context_menu(ui, hub_ctx, |ui| {
                    ui.set_min_width(220.0);
                    ui.label(egui::RichText::new("🎬 Syncverse").strong().color(egui::Color32::WHITE));
                    ui.separator();

                    let play_pause_label = if self.clock.is_playing() { "⏸ Pause (Space)" } else { "▶ Play (Space)" };
                    if ui.button(play_pause_label).clicked() {
                        ui.close();
                        request_ctx_toggle_pause = true;
                    }
                    if ui.button("⏹ Stop (S)").clicked() {
                        ui.close();
                        request_ctx_stop = true;
                    }

                    ui.separator();

                    if ui.button("📂 Open File... (Ctrl+O)").clicked() {
                        ui.close();
                        self.file_dialog.open_file_dialog();
                    }

                    let fs_label = if self.controls_state.is_fullscreen { "⛶ Exit Fullscreen (F / F11 / Esc)" } else { "⛶ Fullscreen (F / F11 / Alt+Enter)" };
                    if ui.button(fs_label).clicked() {
                        ui.close();
                        self.controls_state.is_fullscreen = !self.controls_state.is_fullscreen;
                        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.controls_state.is_fullscreen));
                    }

                    ui.separator();

                    ui.menu_button("📐 Aspect Ratio", |ui| {
                        for &ar in &crate::gui::aspect_ratio::AspectRatioOverride::ALL {
                            let is_selected = current_ar == ar;
                            if ui.selectable_label(is_selected, ar.display_name()).clicked() {
                                ui.close();
                                menu_aspect_ratio = Some(ar);
                            }
                        }
                    });

                    ui.menu_button("🔍 Zoom Mode", |ui| {
                        for &zm in &crate::gui::aspect_ratio::ZoomMode::ALL {
                            let is_selected = current_zm == zm;
                            if ui.selectable_label(is_selected, zm.display_name()).clicked() {
                                ui.close();
                                menu_zoom_mode = Some(zm);
                            }
                        }
                    });

                    ui.menu_button("⏩ Playback Speed", |ui| {
                        for &spd in &crate::gui::controls::SUPPORTED_SPEEDS {
                            let label = if (spd - 1.0).abs() < 1e-3 {
                                "1.0x (Normal)".to_string()
                            } else {
                                format!("{:.2}x", spd)
                            };
                            let is_selected = (self.controls_state.speed - spd).abs() < 1e-3;
                            if ui.selectable_label(is_selected, label).clicked() {
                                ui.close();
                                request_ctx_set_speed = Some(spd);
                            }
                        }
                    });

                    ui.menu_button("🔊 Audio", |ui| {
                        let mute_label = if self.controls_state.volume.is_muted { "Unmute (M)" } else { "Mute (M)" };
                        if ui.button(mute_label).clicked() {
                            ui.close();
                            request_ctx_toggle_mute = true;
                        }
                        if ui.button("Audio Settings & Delay...").clicked() {
                            ui.close();
                            self.controls_state.audio_dialog.open();
                        }
                        if !self.audio_tracks.is_empty() {
                            ui.separator();
                            for (idx, track) in self.audio_tracks.iter().enumerate() {
                                let is_selected = self.audio_track_index == idx;
                                if ui.selectable_label(is_selected, track).clicked() {
                                    ui.close();
                                    request_select_audio_track = Some(idx);
                                }
                            }
                        }
                    });

                    ui.menu_button("💬 Subtitles", |ui| {
                        let off_selected = self.subtitle_track_index.is_none();
                        if ui.selectable_label(off_selected, "Off").clicked() {
                            ui.close();
                            request_select_subtitle_track = Some(None);
                        }
                        for (idx, track) in self.subtitle_tracks.iter().enumerate() {
                            let is_selected = self.subtitle_track_index == Some(idx);
                            if ui.selectable_label(is_selected, track).clicked() {
                                ui.close();
                                request_select_subtitle_track = Some(Some(idx));
                            }
                        }
                        ui.separator();
                        ui.menu_button("Secondary Subtitle (Dual Sub)", |ui| {
                            let sec_off = self.secondary_subtitle_track_index.is_none();
                            let off_lbl = if sec_off { "✓ Off" } else { "Off" };
                            if ui.selectable_label(sec_off, off_lbl).clicked() {
                                ui.close();
                                request_select_secondary_subtitle_track = Some(None);
                            }
                            for (idx, track) in self.subtitle_tracks.iter().enumerate() {
                                let is_primary = self.subtitle_track_index == Some(idx);
                                let is_selected = self.secondary_subtitle_track_index == Some(idx);
                                let lbl = if is_selected {
                                    format!("✓ {track}")
                                } else if is_primary {
                                    format!("{track} (Primary)")
                                } else {
                                    track.clone()
                                };
                                if ui
                                    .add_enabled(
                                        !is_primary,
                                        egui::Button::selectable(is_selected, lbl),
                                    )
                                    .clicked()
                                {
                                    ui.close();
                                    request_select_secondary_subtitle_track = Some(Some(idx));
                                }
                            }
                        });
                        ui.separator();
                        if ui.button("🔍 Search Subtitles... (Ctrl+Shift+F)").clicked() {
                            ui.close();
                            self.subtitle_search_dialog.open();
                        }
                        if ui.button("Subtitle Settings & Delay...").clicked() {
                            ui.close();
                            self.controls_state.subtitle_dialog.open();
                        }
                    });

                    ui.separator();
                    if ui.button("📸 Take Snapshot (F8)").clicked() {
                        ui.close();
                        request_take_screenshot = true;
                    }
                    if !self.controls_state.chapters.is_empty() {
                        if ui.button("⏮ Previous Chapter (PageUp)").clicked() {
                            ui.close();
                            request_jump_prev_chapter = true;
                        }
                        if ui.button("⏭ Next Chapter (PageDown)").clicked() {
                            ui.close();
                            request_jump_next_chapter = true;
                        }
                    }

                    let loop_label = if self.loop_enabled { "✓ Loop Playback (L)" } else { "Loop Playback (L)" };
                    if ui.button(loop_label).clicked() {
                        ui.close();
                        request_toggle_loop = true;
                    }

                    let ab_label = match current_ab {
                        crate::gui::ab_loop::AbRepeatState::Disabled => "🔁 A-B Repeat: Off (Shift+L)".to_string(),
                        crate::gui::ab_loop::AbRepeatState::PointASet(a_ms) => {
                            format!("🔁 A-B Repeat: A [{}] (Shift+L)", ControlsBarState::format_timestamp(a_ms))
                        }
                        crate::gui::ab_loop::AbRepeatState::Active { a_ms, b_ms } => {
                            format!("🔁 A-B Repeat: [{} ↔ {}]", ControlsBarState::format_timestamp(a_ms), ControlsBarState::format_timestamp(b_ms))
                        }
                    };
                    if ui.button(ab_label).clicked() {
                        ui.close();
                        request_cycle_ab = true;
                    }

                    if ui.button("📑 Playlist / Queue (Ctrl+L)").clicked() {
                        ui.close();
                        request_toggle_playlist = true;
                    }

                    if ui.button("ℹ️ Media Information (Ctrl+J)").clicked() {
                        ui.close();
                        request_toggle_media_info = true;
                    }

                    let stats_label = if self.show_stats_overlay {
                        "✓ 📊 Stats for Nerds (Ctrl+I)"
                    } else {
                        "📊 Stats for Nerds (Ctrl+I)"
                    };
                    if ui.button(stats_label).clicked() {
                        ui.close();
                        request_toggle_stats = true;
                    }

                    if ui.button("🎛 Effects and Filters (Ctrl+E)").clicked() {
                        ui.close();
                        request_toggle_effects = true;
                    }

                    if ui.button("⏱ Jump to Specific Time (Ctrl+T)").clicked() {
                        ui.close();
                        request_open_jump_time = true;
                    }

                    ui.separator();
                    if ui.button("Video Stream Details...").clicked() {
                        ui.close();
                        self.controls_state.video_dialog.open();
                    }
                    if ui.button("⌨ Keyboard Shortcuts (F1)").clicked() {
                        ui.close();
                        self.shortcuts_dialog.open();
                    }
                });

                if request_ctx_toggle_pause {
                    let _ = self.command_tx.send(PlayerCommand::TogglePause);
                    let glyph_kind = if snapshot.is_playing() {
                        TransportGlyphKind::Pause
                    } else {
                        TransportGlyphKind::Play
                    };
                    self.trigger_transport_glyph(glyph_kind, now);
                    let toast = if snapshot.is_playing() { "Pause" } else { "Play" };
                    self.osd_overlay.show_notification(toast.to_string(), now);
                }
                if request_ctx_stop {
                    self.stream_cancel.store(true, Ordering::Release);
                    self.is_loading_file = None;
                    self.clear_thumbnail_preview();
                    let _ = self.command_tx.send(PlayerCommand::Stop);
                    self.trigger_transport_glyph(TransportGlyphKind::Stop, now);
                    self.osd_overlay.show_notification("Stopped".to_string(), now);
                }
                if let Some(spd) = request_ctx_set_speed {
                    self.controls_state.speed = spd;
                    let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                    self.trigger_transport_glyph_with_caption(
                        TransportGlyphKind::Speed,
                        Some(format!("{:.2}x", spd)),
                        now,
                    );
                    self.osd_overlay.show_notification(format!("Speed: {:.2}x", spd), now);
                }
                if request_ctx_toggle_mute {
                    self.toggle_mute_optimistic(now);
                }
                if let Some(zm) = menu_zoom_mode {
                    self.viewport.set_zoom_mode(zm);
                    self.osd_overlay.show_notification(format!("Zoom: {}", zm.display_name()), now);
                }
                if request_cycle_ab {
                    let current_ms = snapshot.media_position_pts / 1_000_000;
                    self.cycle_ab_repeat(current_ms, now);
                }
                if request_toggle_playlist {
                    self.playlist_dialog.toggle();
                }
                if request_toggle_media_info {
                    self.media_info_dialog.toggle();
                }
                if request_toggle_stats {
                    self.show_stats_overlay = !self.show_stats_overlay;
                }
                if request_toggle_effects {
                    if self.effects_dialog.is_open {
                        self.effects_dialog.close();
                    } else {
                        self.effects_dialog.open(crate::gui::effects_dialog::EffectsTab::Audio);
                    }
                }
                if request_open_jump_time {
                    let current_ms = snapshot.media_position_pts / 1_000_000;
                    self.jump_time_dialog.open(current_ms);
                }

                if request_take_screenshot {
                    self.take_screenshot(now);
                }
                if request_jump_prev_chapter {
                    let current_ms = snapshot.media_position_pts / 1_000_000;
                    self.jump_prev_chapter(current_ms, now);
                }
                if request_jump_next_chapter {
                    let current_ms = snapshot.media_position_pts / 1_000_000;
                    self.jump_next_chapter(current_ms, now);
                }
                if request_toggle_loop {
                    self.toggle_loop_optimistic(now);
                }
                if let Some(idx) = request_select_audio_track {
                    self.audio_track_index = idx;
                    let stream_id = self.resolve_audio_stream_id(idx);
                    self.controls_state.audio_dialog.select_track(stream_id);
                    let _ = self.command_tx.send(PlayerCommand::SelectAudioTrack(stream_id));
                    let track_name = self.audio_tracks.get(idx).cloned().unwrap_or_else(|| format!("Track {}", idx + 1));
                    self.osd_overlay.show_notification(
                        format!("Audio: Track {}/{} - {}", idx + 1, self.audio_tracks.len(), track_name),
                        now,
                    );
                    ctx.request_repaint();
                }
                if let Some(sub_idx) = request_select_subtitle_track {
                    self.select_subtitle_track(sub_idx);
                    let msg = match sub_idx {
                        Some(idx) => {
                            let track_name = self.subtitle_tracks.get(idx).cloned().unwrap_or_else(|| format!("Track {}", idx + 1));
                            format!("Subtitles: [{}/{}] {}", idx + 1, self.subtitle_tracks.len(), track_name)
                        }
                        None => "Subtitles: Off".to_string(),
                    };
                    self.osd_overlay.show_notification(msg, now);
                    ctx.request_repaint();
                }
                if let Some(sec_idx) = request_select_secondary_subtitle_track {
                    self.select_secondary_subtitle_track(sec_idx);
                    let msg = match sec_idx {
                        Some(idx) => {
                            let track_name = self
                                .subtitle_tracks
                                .get(idx)
                                .cloned()
                                .unwrap_or_else(|| format!("Track {}", idx + 1));
                            format!(
                                "Secondary Subtitles: [{}/{}] {}",
                                idx + 1,
                                self.subtitle_tracks.len(),
                                track_name
                            )
                        }
                        None => "Secondary Subtitles: Off".to_string(),
                    };
                    self.osd_overlay.show_notification(msg, now);
                    ctx.request_repaint();
                }

                if let Some(ar) = menu_aspect_ratio {
                    self.apply_aspect_ratio(ar, true);
                    self.osd_overlay.show_notification(format!("Aspect Ratio: {}", ar.display_name()), now);
                }

                if !self.is_any_modal_open() {
                    if action.open_file {
                        if self.current_file.is_none() {
                            self.file_dialog.open_file_dialog();
                        } else {
                            let _ = self.command_tx.send(PlayerCommand::TogglePause);
                            let glyph_kind = if snapshot.is_playing() {
                                TransportGlyphKind::Pause
                            } else {
                                TransportGlyphKind::Play
                            };
                            self.trigger_transport_glyph(glyph_kind, now);
                        }
                    }
                    if action.host_party {
                        self.host_dialog.open();
                    }
                    if action.join_party {
                        self.connect_dialog.open();
                    }
                    if let Some(recent_idx) = action.open_recent_index {
                        if let Some(path) = self.recent_files.recent_paths.get(recent_idx).cloned() {
                            if path.exists() {
                                self.load_file(path);
                            } else {
                                let fname = path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("Media File");
                                self.osd_overlay.show_notification(
                                    format!("File not found: {}", fname),
                                    now,
                                );
                            }
                        }
                    }
                    if action.toggle_fullscreen {
                        self.controls_state.is_fullscreen = !self.controls_state.is_fullscreen;
                        ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.controls_state.is_fullscreen));
                    }
                    if action.toggle_play_pause {
                        let _ = self.command_tx.send(PlayerCommand::TogglePause);
                        let glyph_kind = if snapshot.is_playing() {
                            TransportGlyphKind::Pause
                        } else {
                            TransportGlyphKind::Play
                        };
                        self.trigger_transport_glyph(glyph_kind, now);
                    }
                    if action.toggle_mute {
                        self.toggle_mute_optimistic(now);
                    }
                    if action.scroll_delta.abs() >= 2.0 {
                        let step = action.scroll_delta.signum() * 0.05;
                        let new_vol = (self.controls_state.volume.volume + step).clamp(0.0, crate::gui::controls::VolumeControlState::MAX_VOLUME);
                        self.set_volume_optimistic(new_vol, now, false);
                    }
                }

                // 11a. Synchronized Subtitle Overlay (anchored strictly inside active video_rect)
                let target_video_rect = self
                    .viewport
                    .last_video_rect()
                    .or_else(|| self.viewport.compute_video_rect(central_rect));
                if let Some(video_rect) = target_video_rect {
                    let sub_pts_ms = self
                        .controls_state
                        .effective_position_ms(snapshot.media_position_pts / 1_000_000, now);
                    let query_ms = (sub_pts_ms as i64).saturating_sub(self.subtitle_delay_ms);
                    let mut has_animated_cue = false;
                    if let Some(track_idx) = self.subtitle_track_index {
                        let cues = if track_idx < self.subtitle_track_data.len() {
                            &self.subtitle_track_data[track_idx].cues
                        } else {
                            &self.active_subtitle_cues
                        };
                        let styled_cues = find_active_cues(cues, query_ms);
                        if styled_cues.iter().any(|c| c.is_styled()) {
                            for cue in styled_cues {
                                if cue.is_animated() {
                                    has_animated_cue = true;
                                }
                                self.subtitle_overlay
                                    .render_cue_at(ui, video_rect, cue, query_ms);
                            }
                        } else if let Some(active_text) = self.current_active_subtitle(sub_pts_ms) {
                            self.subtitle_overlay.render(ui, video_rect, &active_text);
                        }
                    } else if let Some(active_text) = self.current_active_subtitle(sub_pts_ms) {
                        self.subtitle_overlay.render(ui, video_rect, &active_text);
                    }

                    // Dual Subtitle: render active secondary cues simultaneously in the top safe band.
                    if let Some(sec_idx) = self.secondary_subtitle_track_index {
                        if !self.active_secondary_subtitle_cues.is_empty() {
                            let sec_refs: Vec<&SubtitleCue> =
                                self.active_secondary_subtitle_cues.iter().collect();
                            self.subtitle_overlay.render_secondary_cues(
                                ui,
                                video_rect,
                                &sec_refs,
                                query_ms,
                            );
                        } else if sec_idx < self.subtitle_track_data.len() {
                            let sec_refs =
                                find_active_cues(&self.subtitle_track_data[sec_idx].cues, query_ms);
                            if !sec_refs.is_empty() {
                                self.subtitle_overlay.render_secondary_cues(
                                    ui,
                                    video_rect,
                                    &sec_refs,
                                    query_ms,
                                );
                            }
                        }
                    }

                    if has_animated_cue && snapshot.is_playing() {
                        ctx.request_repaint();
                    }
                    let active_bmps = Self::collect_active_bitmap_subtitles(
                        self.subtitle_track_index,
                        &self.bitmap_subtitle_cues,
                        self.subtitle_delay_ms,
                        sub_pts_ms,
                    );
                    if !active_bmps.is_empty() {
                        self.subtitle_overlay.render_bitmaps(
                            ui.ctx(),
                            ui.painter(),
                            video_rect,
                            &active_bmps,
                        );
                    }

                    // 11b. Floating Emoji Reactions Particle Simulation
                    let dt = ui.input(|i| i.stable_dt);
                    self.reaction_system.update(dt);
                    self.reaction_system.render(ui, video_rect);
                }

                // 11c. Centered/Third-aligned Transport Glyph micro-feedback (600ms exponential fade)
                let t_secs = now
                    .saturating_duration_since(self.app_start_instant)
                    .as_secs_f64();
                let overlay_rect = target_video_rect.unwrap_or(central_rect);
                if let Some(glyph) = self.active_transport_glyph {
                    if glyph.opacity(t_secs) > 0.001 {
                        VideoViewport::render_transport_glyph_with_caption(
                            ui,
                            overlay_rect,
                            glyph,
                            t_secs,
                            self.active_transport_glyph_caption.as_deref(),
                        );
                    } else {
                        self.active_transport_glyph = None;
                        self.active_transport_glyph_caption = None;
                    }
                }

                // 11c-2. Screenshot 120ms camera shutter flash overlay
                self.shutter_flash.paint(&ctx, overlay_rect, t_secs);

                // 11d. Stats-for-Nerds Live Diagnostic Overlay (Ctrl+I) & Pipeline Stats HUD (Shift+I)
                if self.stats_overlay.is_visible() {
                    let stats_snap = self.build_stats_overlay_snapshot(&snapshot);
                    self.stats_overlay.render(&ctx, central_rect, &stats_snap);
                } else if self.show_stats_overlay {
                    self.render_stats_for_nerds_overlay(ui, central_rect, &snapshot, now);
                }

                // 11d-2. Zero-Alloc Live Luma/RGB Video Histogram HUD (Shift+W) — 0 CPU cost when hidden
                if self.histogram_visible {
                    let cur_seq = self.viewport.frame_seq();
                    if self.last_histogram_frame_seq != Some(cur_seq) {
                        self.viewport
                            .analyze_active_frame_histogram(&mut self.video_histogram);
                        self.last_histogram_frame_seq = Some(cur_seq);
                    }

                    if central_rect.width() >= 96.0 && central_rect.height() >= 80.0 {
                        let hist_pos = egui::pos2(
                            central_rect.right() - 12.0,
                            central_rect.top() + 12.0,
                        );
                        let mut cycle_mode = false;
                        let current_mode = self.histogram_mode;
                        egui::Area::new(egui::Id::unique("video_histogram_hud_area"))
                            .pivot(Align2::RIGHT_TOP)
                            .fixed_pos(hist_pos)
                            .constrain_to(central_rect)
                            .order(egui::Order::Foreground)
                            .show(&ctx, |ui| {
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
                                    ui.horizontal(|ui| {
                                        let chip_label = match current_mode {
                                            HistogramMode::Luma => "Mode: Luma ⇄ RGB",
                                            HistogramMode::RgbParade => "Mode: RGB ⇄ Luma",
                                        };
                                        let chip_btn = egui::Button::new(
                                            egui::RichText::new(chip_label)
                                                .monospace()
                                                .size(9.5)
                                                .strong()
                                                .color(Color32::from_rgb(186, 230, 253)),
                                        )
                                        .fill(Color32::from_rgba_unmultiplied(15, 23, 42, 224))
                                        .stroke(Stroke::new(
                                            1.0,
                                            Color32::from_rgba_unmultiplied(56, 189, 248, 128),
                                        ))
                                        .corner_radius(CornerRadius::same(10));
                                        if ui
                                            .add(chip_btn)
                                            .on_hover_text("Toggle between Luma and RGB Parade histogram")
                                            .clicked()
                                        {
                                            cycle_mode = true;
                                        }
                                    });
                                    render_video_histogram(ui, &self.video_histogram, current_mode);
                                });
                            });
                        if cycle_mode {
                            self.cycle_histogram_mode(now);
                        }
                    }
                }

                // 11e. Viewport-bounded OSD HUD notification banner overlay
                self.osd_overlay
                    .show_in_viewport(ui, target_video_rect.unwrap_or(central_rect), now);
            });

        // 11e-2. Smart Chapter Skip floating pill ("⏭ Skip Intro" + compact × dismiss)
        if let Some(hit) = self.active_chapter_skip_prompt.clone() {
            if central_viewport_rect.width() >= 140.0 && central_viewport_rect.height() >= 80.0 {
                let mut perform_skip = false;
                let mut dismiss_prompt = false;
                let pill_pos = egui::pos2(
                    central_viewport_rect.right() - 16.0,
                    central_viewport_rect.bottom() - 16.0,
                );
                egui::Area::new(egui::Id::unique("smart_chapter_skip_pill"))
                    .pivot(Align2::RIGHT_BOTTOM)
                    .fixed_pos(pill_pos)
                    .constrain_to(central_viewport_rect)
                    .order(egui::Order::Foreground)
                    .show(&ctx, |ui| {
                        egui::Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(15, 23, 42, 232))
                            .stroke(Stroke::new(1.25, Color32::from_rgb(56, 189, 248)))
                            .corner_radius(CornerRadius::same(18))
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
                                    let skip_btn = egui::Button::new(
                                        egui::RichText::new(hit.label)
                                            .strong()
                                            .size(13.0)
                                            .color(Color32::WHITE),
                                    )
                                    .fill(Color32::from_rgba_unmultiplied(14, 165, 233, 64))
                                    .stroke(Stroke::NONE)
                                    .corner_radius(CornerRadius::same(12));
                                    if ui
                                        .add(skip_btn)
                                        .on_hover_text(format!(
                                            "Skip to {}",
                                            ControlsBarState::format_timestamp(hit.end_ms)
                                        ))
                                        .clicked()
                                    {
                                        perform_skip = true;
                                    }
                                    let dismiss_btn = egui::Button::new(
                                        egui::RichText::new("×")
                                            .strong()
                                            .size(13.0)
                                            .color(Color32::from_rgb(148, 163, 184)),
                                    )
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE)
                                    .corner_radius(CornerRadius::same(10));
                                    if ui
                                        .add(dismiss_btn)
                                        .on_hover_text("Dismiss skip prompt for this chapter")
                                        .clicked()
                                    {
                                        dismiss_prompt = true;
                                    }
                                });
                            });
                    });

                if perform_skip {
                    self.chapter_skip_tracker.dismiss(hit.chapter_index);
                    self.active_chapter_skip_prompt = None;
                    self.seek_to(
                        hit.end_ms,
                        now,
                        Some(format!(
                            "{} → {}",
                            hit.label,
                            ControlsBarState::format_timestamp(hit.end_ms)
                        )),
                    );
                } else if dismiss_prompt {
                    self.chapter_skip_tracker.dismiss(hit.chapter_index);
                    self.active_chapter_skip_prompt = None;
                }
            }
        }

        // 11f. On-screen Unpause Blocked Alert Banner over Viewport (horizontal_wrapped + clamped)
        if let Some(ref banner) = self.unpause_blocked_banner.clone() {
            if snapshot.is_playing() {
                self.unpause_blocked_banner = None;
            } else {
                let mut dismiss = false;
                let is_host = self.sidebar_state.members.iter().any(|m| m.is_local && m.is_host);
                let unpause_max_w = (central_viewport_rect.width() - 24.0)
                    .min(content_w - 24.0)
                    .max(160.0)
                    .min(central_viewport_rect.width().max(64.0));

                egui::Area::new(egui::Id::unique("unpause_blocked_alert_area"))
                    .pivot(Align2::CENTER_TOP)
                    .fixed_pos(egui::pos2(
                        central_viewport_rect.center().x,
                        central_viewport_rect.top() + 12.0,
                    ))
                    .constrain_to(central_viewport_rect)
                    .order(egui::Order::Middle)
                    .show(&ctx, |ui| {
                        egui::Frame::popup(ui.style())
                            .fill(Color32::from_rgba_premultiplied(30, 20, 10, 240))
                            .stroke(Stroke::new(1.5, Color32::from_rgb(245, 158, 11)))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(14, 8))
                            .show(ui, |ui| {
                                ui.set_max_width(unpause_max_w);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        egui::RichText::new(&banner.message)
                                            .strong()
                                            .color(Color32::from_rgb(254, 240, 138)),
                                    );

                                    if is_host
                                        && ui
                                            .button(
                                                egui::RichText::new("⚡ Force Play")
                                                    .strong()
                                                    .color(Color32::from_rgb(250, 204, 21)),
                                            )
                                            .on_hover_text("Bypass unpause gate and force start playback for all peers")
                                            .clicked()
                                    {
                                        let _ = self.command_tx.send(PlayerCommand::ForcePlay);
                                        dismiss = true;
                                    }

                                    if ui.button("✖").on_hover_text("Dismiss alert").clicked() {
                                        dismiss = true;
                                    }
                                });
                            });
                    });

                if dismiss {
                    self.unpause_blocked_banner = None;
                }
            }
        }

        // Schedule bounded repaints only while transient animations, transport glyphs, shutter flash, stats, or OSD fades are active
        let frame_t_secs = now
            .saturating_duration_since(self.app_start_instant)
            .as_secs_f64();
        if self.reaction_system.has_active_particles()
            || self.active_transport_glyph.is_some()
            || self.shutter_flash.is_active(frame_t_secs)
        {
            ctx.request_repaint_after(Duration::from_millis(16));
        } else if self.osd_overlay.active_notification(now).is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        } else if self.show_stats_overlay
            || self.stats_overlay.is_visible()
            || self.is_loading_file.is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(200));
        } else if matches!(
            self.sleep_timer.mode(),
            syncverse_common::SleepTimerMode::Countdown { .. }
        ) {
            let delay = if self.sleep_timer.fade_volume_multiplier(now) < 1.0 {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(500)
            };
            ctx.request_repaint_after(delay);
        }

        // 12. Modal Dialogs
        self.host_dialog.show(&ctx, &mut self.sidebar_state, &self.command_tx);
        let (connected_room, rooms_mutated) = self.connect_dialog.show_with_recent_rooms(
            &ctx,
            &mut self.sidebar_state,
            &self.command_tx,
            &mut self.recent_rooms,
        );
        if rooms_mutated {
            self.persist_recent_rooms();
        }
        if let Some((host_addr, relay_addr, username)) = connected_room {
            self.record_recent_room_joined(&host_addr, relay_addr.as_deref(), &username);
        }
        let (opened_url, bookmarks_mutated) = self.open_url_dialog.show_with_bookmarks(
            &ctx,
            self.cached_clipboard.as_deref(),
            &self.command_tx,
            &mut self.stream_bookmarks,
        );
        if bookmarks_mutated {
            self.persist_stream_bookmarks();
        }
        if let Some(url) = opened_url {
            self.stream_cancel.store(true, Ordering::Release);
            self.current_file = None;
            self.ab_repeat.clear();
            self.controls_state.ab_repeat.clear();
            self.record_stream_url_played(&url);
            self.active_media_bookmark_key = Some(url.clone());
            self.osd_overlay
                .show_notification(format!("Opening network stream: {}", url), now);
        }

        if self.bookmarks_chapters_dialog.is_open {
            let active_key = self.resolve_active_media_bookmark_key();
            let current_bookmarks: Vec<syncverse_common::MediaBookmark> = active_key
                .as_deref()
                .map(|k| self.media_bookmarks.bookmarks_for(k).to_vec())
                .unwrap_or_default();
            let media_title_owned: Option<String> = self.current_file.as_ref().map(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| p.to_string_lossy().into_owned())
            }).or_else(|| active_key.clone());
            let current_ms = snapshot.media_position_pts / 1_000_000;
            let chapter_refs: Vec<(u64, u64, &str)> = self
                .controls_state
                .chapters
                .iter()
                .map(|c| (c.start_ms, c.end_ms, c.title.as_str()))
                .collect();
            if let Some(bc_action) = self.bookmarks_chapters_dialog.show(
                &ctx,
                media_title_owned.as_deref(),
                current_ms,
                &chapter_refs,
                &current_bookmarks,
            ) {
                match bc_action {
                    BookmarksChaptersAction::SeekTo {
                        start_ms,
                        title,
                        timecode,
                    } => {
                        self.seek_to(
                            start_ms,
                            now,
                            Some(format!("📑 [{timecode}] {title}")),
                        );
                    }
                    BookmarksChaptersAction::AddBookmark {
                        timestamp_ms,
                        label,
                    } => {
                        self.add_media_bookmark_at(timestamp_ms, &label, now);
                    }
                    BookmarksChaptersAction::RemoveBookmark { timestamp_ms } => {
                        self.remove_media_bookmark_at(timestamp_ms, now);
                    }
                    BookmarksChaptersAction::ExportMarkdown => {
                        if let Some(key) = active_key.as_deref() {
                            let title = media_title_owned.as_deref().unwrap_or("Bookmarks");
                            let default_stem = self
                                .current_file
                                .as_ref()
                                .and_then(|p| p.file_stem())
                                .and_then(|s| s.to_str())
                                .filter(|s| !s.trim().is_empty())
                                .unwrap_or("bookmarks");
                            let default_name = format!("{default_stem}_bookmarks.md");
                            if let Some(dest) =
                                self.file_dialog.pick_save_markdown_file(&default_name)
                            {
                                let md = self.media_bookmarks.export_markdown(key, title);
                                match syncverse_common::atomic_write(&dest, md.as_bytes()) {
                                    Ok(()) => {
                                        let fname = dest
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("bookmarks.md");
                                        self.osd_overlay.show_notification(
                                            format!("💾 Exported bookmarks → {fname}"),
                                            now,
                                        );
                                    }
                                    Err(err) => {
                                        self.osd_overlay.show_notification(
                                            format!("⚠ Bookmark export failed: {err}"),
                                            now,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if self.subtitle_search_dialog.is_open {
            self.maybe_start_embedded_subtitle_index();
            let (track_label, cues_slice): (Option<&str>, &[SubtitleCue]) =
                if let Some(track) = self
                    .subtitle_track_index
                    .and_then(|idx| self.subtitle_track_data.get(idx))
                {
                    if !track.cues.is_empty() {
                        (Some(track.title.as_str()), &track.cues)
                    } else if !self.active_subtitle_cues.is_empty() {
                        (Some(track.title.as_str()), &self.active_subtitle_cues)
                    } else {
                        (Some(track.title.as_str()), &track.cues)
                    }
                } else if !self.active_subtitle_cues.is_empty() {
                    (Some("Active Subtitles"), &self.active_subtitle_cues)
                } else if let Some(track) = self.subtitle_track_data.first() {
                    (Some(track.title.as_str()), &track.cues)
                } else {
                    (None, &[])
                };
            if let Some(search_action) =
                self.subtitle_search_dialog
                    .show(&ctx, track_label, cues_slice)
            {
                match search_action {
                    SubtitleSearchAction::JumpToCue {
                        start_ms,
                        timecode,
                        text,
                    } => {
                        let snippet: String = text.chars().take(48).collect();
                        let adjusted_target_ms = (start_ms as i64)
                            .saturating_add(self.subtitle_delay_ms)
                            .max(0) as u64;
                        self.seek_to(
                            adjusted_target_ms,
                            now,
                            Some(format!("🔍 [{timecode}] {snippet}")),
                        );
                    }
                    SubtitleSearchAction::Export(format) => {
                        let default_stem = self
                            .current_file
                            .as_ref()
                            .and_then(|p| p.file_stem())
                            .and_then(|s| s.to_str())
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or("subtitles");
                        if let Some(dest) = self
                            .file_dialog
                            .pick_save_subtitle_export(default_stem, format.extension())
                        {
                            match self.export_active_subtitles_to_path(&dest, format) {
                                Ok(count) => {
                                    let fname = dest
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("subtitles");
                                    self.osd_overlay.show_notification(
                                        format!(
                                            "💾 Exported {count} subtitle cues → {fname}"
                                        ),
                                        now,
                                    );
                                }
                                Err(err) => {
                                    self.osd_overlay.show_notification(
                                        format!("⚠ Subtitle export failed: {err}"),
                                        now,
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        let shortcuts_res = self
            .shortcuts_dialog
            .show_with_bindings(&ctx, &mut self.keybindings);
        if let Some(toast) = shortcuts_res.toast {
            self.osd_overlay.show_notification(toast, now);
        }
        if shortcuts_res.changed {
            self.persist_keybindings();
        }
        self.about_dialog.show(&ctx);

        let prev_repeat_mode = self.playlist_manager.repeat_mode;
        if let Some(action) = self.playlist_dialog.show(&ctx, &mut self.playlist_manager) {
            match action {
                crate::gui::playlist::PlaylistAction::PlayTrack(path) => {
                    self.load_file(path);
                }
                crate::gui::playlist::PlaylistAction::AddMediaFiles => {
                    self.file_dialog.open_add_to_playlist_dialog();
                }
                crate::gui::playlist::PlaylistAction::LoadM3u => {
                    self.file_dialog.open_load_m3u_dialog();
                }
                crate::gui::playlist::PlaylistAction::SaveM3u => {
                    self.file_dialog.open_save_m3u_dialog();
                }
                crate::gui::playlist::PlaylistAction::ClearQueue => {
                    self.playlist_manager.clear();
                    self.osd_overlay.show_notification("Playlist cleared".to_string(), now);
                }
            }
        }
        let new_repeat_mode = self.playlist_manager.repeat_mode;
        if new_repeat_mode != prev_repeat_mode {
            if new_repeat_mode == crate::gui::playlist::PlaylistRepeatMode::Track {
                self.set_loop_enabled_at(true, now);
            } else if prev_repeat_mode == crate::gui::playlist::PlaylistRepeatMode::Track {
                self.set_loop_enabled_at(false, now);
            }
        }

        let active_audio = if self.audio_tracks.is_empty() {
            None
        } else {
            Some(self.audio_track_index)
        };
        let media_ctx = crate::gui::media_info::MediaInfoContext {
            current_file: self.current_file.as_ref(),
            video_meta: &self.controls_state.video_dialog.metadata,
            audio_tracks: &self.controls_state.audio_dialog.tracks,
            active_audio_track: active_audio,
            audio_delay_ms: self.audio_delay_ms,
            subtitle_delay_ms: self.subtitle_delay_ms,
            aspect_override: self.viewport.aspect_override(),
            zoom_mode: self.viewport.zoom_mode(),
            volume: self.controls_state.volume.effective_volume(),
            snapshot: &snapshot,
        };
        self.media_info_dialog.show(&ctx, &media_ctx);

        let audio_actions = self.controls_state.audio_dialog.show(&ctx);
        for action in audio_actions {
            match action {
                crate::gui::AudioConfigAction::SelectTrack(track_id) => {
                    if let Some(pos) = self
                        .controls_state
                        .audio_dialog
                        .tracks
                        .iter()
                        .position(|t| t.id == track_id)
                    {
                        self.audio_track_index = pos;
                    } else {
                        self.audio_track_index = track_id as usize;
                    }
                    let _ = self.command_tx.send(PlayerCommand::SelectAudioTrack(track_id));
                }
                crate::gui::AudioConfigAction::SetVolume(vol) => {
                    self.set_volume_optimistic(vol, now, false);
                }
                crate::gui::AudioConfigAction::ToggleMute => {
                    self.toggle_mute_optimistic(now);
                }
                crate::gui::AudioConfigAction::SetDelayMs(delay_ms) => {
                    self.audio_delay_ms = delay_ms;
                    let _ = self.command_tx.send(PlayerCommand::SetAudioDelay(delay_ms));
                }
                crate::gui::AudioConfigAction::SelectOutputDevice(device) => {
                    let label = device.as_deref().unwrap_or("System Default").to_string();
                    if self
                        .command_tx
                        .send(PlayerCommand::SetAudioOutputDevice(device))
                        .is_err()
                    {
                        self.osd_overlay
                            .show_notification(format!("Audio Output: {label}"), now);
                    }
                }
                crate::gui::AudioConfigAction::SetReplayGainMode(mode) => {
                    if self
                        .command_tx
                        .send(PlayerCommand::SetReplayGainMode(mode.clone()))
                        .is_err()
                    {
                        self.osd_overlay
                            .show_notification(format!("ReplayGain: {mode}"), now);
                    }
                }
            }
        }

        let video_actions = self.controls_state.video_dialog.show(&ctx);
        for action in video_actions {
            match action {
                crate::gui::VideoConfigAction::SetAspectRatio(ar) => {
                    self.apply_aspect_ratio(ar, true);
                    self.osd_overlay.show_notification(format!("Aspect Ratio: {}", ar.display_name()), now);
                }
                crate::gui::VideoConfigAction::SetSpeed(spd) => {
                    self.controls_state.speed = spd;
                    self.trigger_transport_glyph_with_caption(
                        TransportGlyphKind::Speed,
                        Some(format!("{:.2}x", spd)),
                        now,
                    );
                    let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                }
                crate::gui::VideoConfigAction::SetHwdecMode(mode) => {
                    let _ = self.command_tx.send(PlayerCommand::SetHwdecMode(mode.clone()));
                    self.osd_overlay.show_notification(
                        format!("Hardware Decoding: {} (applies on next open)", mode),
                        now,
                    );
                    if self.persist_user_settings {
                        if let Ok(dirs) = syncverse_common::userdata::UserDirs::from_env() {
                            self.save_settings_to_dirs(&dirs);
                        }
                    }
                }
            }
        }

        self.controls_state.subtitle_dialog.current_pts_ms =
            (snapshot.media_position_pts / 1_000_000) as i64;
        let sub_actions = self.controls_state.subtitle_dialog.show(&ctx);
        for action in sub_actions {
            match action {
                crate::gui::SubtitleConfigAction::SelectTrack(track_id) => {
                    self.select_subtitle_track(track_id);
                    ctx.request_repaint();
                }
                crate::gui::SubtitleConfigAction::LoadExternal(path) => {
                    self.load_external_subtitle_file(path, now);
                }
                crate::gui::SubtitleConfigAction::SetDelayMs(delay_ms) => {
                    self.subtitle_delay_ms = delay_ms;
                    let _ = self.command_tx.send(PlayerCommand::SetSubtitleDelay(delay_ms));
                    self.invalidate_subtitle_cache();
                    ctx.request_repaint();
                }
                crate::gui::SubtitleConfigAction::UpdateConfig(config) => {
                    *self.subtitle_overlay.config_mut() = config;
                }
            }
        }

        let current_pos_ms = snapshot.media_position_pts / 1_000_000;
        let total_dur_ms = snapshot.media_duration_pts / 1_000_000;
        if let Some(target_pts_ms) = self.jump_time_dialog.show(&ctx, current_pos_ms, total_dur_ms) {
            self.seek_to(
                target_pts_ms,
                now,
                Some(format!("Jump: {}", ControlsBarState::format_timestamp(target_pts_ms))),
            );
        }

        let effects_actions = self.effects_dialog.show(&ctx);
        for action in effects_actions {
            match action {
                crate::gui::EffectsAction::AudioEqualizerChanged(cfg) => {
                    let _ = self.command_tx.send(PlayerCommand::SetAudioEqualizer(cfg));
                }
                crate::gui::EffectsAction::AudioCompressorChanged {
                    enabled,
                    threshold_db,
                    ratio,
                    makeup_gain_db,
                } => {
                    let _ = self.command_tx.send(PlayerCommand::SetAudioCompressor {
                        enabled,
                        threshold_db,
                        ratio,
                        makeup_gain_db,
                    });
                }
                crate::gui::EffectsAction::AudioStereoPanChanged(pan) => {
                    let _ = self.command_tx.send(PlayerCommand::SetAudioStereoPan(pan));
                }
                crate::gui::EffectsAction::StereoWidthChanged(width) => {
                    let _ = self.command_tx.send(PlayerCommand::SetStereoWidth(width));
                }
                crate::gui::EffectsAction::AudioOutputModeChanged(mode) => {
                    let _ = self.command_tx.send(PlayerCommand::SetAudioOutputMode(mode));
                    self.osd_overlay.show_notification(
                        format!(
                            "Audio Output: {}",
                            crate::gui::effects_dialog::audio_output_mode_label(mode)
                        ),
                        now,
                    );
                }
                crate::gui::EffectsAction::PreserveNativeSampleRateChanged(preserve) => {
                    let _ = self
                        .command_tx
                        .send(PlayerCommand::SetPreserveNativeSampleRate(preserve));
                    self.osd_overlay.show_notification(
                        if preserve {
                            "Hi-Res Audio: Preserving Native Sample Rate".to_string()
                        } else {
                            "Hi-Res Audio: Standard 48 kHz".to_string()
                        },
                        now,
                    );
                }
                crate::gui::EffectsAction::NightModeChanged(enabled) => {
                    let _ = self.command_tx.send(PlayerCommand::SetNightMode(enabled));
                    self.osd_overlay.show_notification(
                        if enabled {
                            "🌙 Night Mode: On (Dialogue Boost)".to_string()
                        } else {
                            "🌙 Night Mode: Off".to_string()
                        },
                        now,
                    );
                }
                crate::gui::EffectsAction::LoudnessTargetChanged(target) => {
                    let _ = self
                        .command_tx
                        .send(PlayerCommand::SetLoudnessTarget(target));
                    self.osd_overlay.show_notification(
                        format!("🎚 Auto-Leveler (AGC): {}", target.label()),
                        now,
                    );
                }
                crate::gui::EffectsAction::VideoAdjustmentsChanged(adj) => {
                    self.viewport.set_video_adjustments(&ctx, adj);
                }
                crate::gui::EffectsAction::CubeLutChanged {
                    lut,
                    intensity,
                    label,
                } => {
                    self.viewport.set_cube_lut(&ctx, lut, intensity);
                    if self.last_cube_lut_label != label {
                        self.last_cube_lut_label = label.clone();
                        let toast = match label {
                            Some(ref name) => {
                                format!("🎨 Color LUT: {name} ({:.0}%)", intensity * 100.0)
                            }
                            None => "🎨 Color LUT: Off".to_string(),
                        };
                        self.osd_overlay.show_notification(toast, now);
                    }
                }
                crate::gui::EffectsAction::RequestLoadCubeLutFile => {
                    if let Some(path) = self.file_dialog.pick_cube_lut_file() {
                        match crate::gui::cube_lut::CubeLut3D::from_file(&path) {
                            Ok(parsed) => {
                                let label = if !parsed.title.trim().is_empty() {
                                    parsed.title.clone()
                                } else {
                                    path.file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("Custom LUT")
                                        .to_string()
                                };
                                let arc = Arc::new(parsed);
                                let _ = self
                                    .effects_dialog
                                    .set_custom_cube_lut(Arc::clone(&arc), label.clone());
                                let intensity = self.effects_dialog.cube_lut_intensity;
                                self.viewport.set_cube_lut(&ctx, Some(arc), intensity);
                                self.last_cube_lut_label = Some(label.clone());
                                self.osd_overlay.show_notification(
                                    format!("🎨 Color LUT: {label} ({:.0}%)", intensity * 100.0),
                                    now,
                                );
                            }
                            Err(err) => {
                                self.osd_overlay.show_notification(
                                    format!("Color LUT Error: {err}"),
                                    now,
                                );
                            }
                        }
                    }
                }
                crate::gui::EffectsAction::SpeedPresetChanged(spd) => {
                    self.controls_state.speed = spd;
                    self.controls_state.video_dialog.speed = spd;
                    let _ = self.command_tx.send(PlayerCommand::SetSpeed(spd));
                    self.record_current_media_profile();
                }
            }
        }
        if let Some((op_name, sdr_nits)) = self.effects_dialog.take_hdr_tonemap_change() {
            self.viewport
                .set_tonemap_operator(Self::parse_tonemap_operator(&op_name));
            self.viewport.set_sdr_white_nits(sdr_nits);
            if self.persist_user_settings {
                if let Ok(dirs) = syncverse_common::userdata::UserDirs::from_env() {
                    self.save_settings_to_dirs(&dirs);
                }
            }
            self.osd_overlay.show_notification(
                format!(
                    "HDR Tone-Map: {} ({:.0} nits)",
                    crate::gui::effects_dialog::tonemap_operator_label(&op_name),
                    sdr_nits
                ),
                now,
            );
        }

        let pref_actions = self.preferences_dialog.show(&ctx);
        if !pref_actions.is_empty() {
            for action in pref_actions {
                match action {
                    crate::gui::PreferencesAction::SetResumePolicy(p) => {
                        let _ = self.command_tx.send(PlayerCommand::SetResumePolicy(p));
                    }
                    crate::gui::PreferencesAction::SetRememberPerFile(on) => {
                        let _ = self.command_tx.send(PlayerCommand::SetRememberPerFile(on));
                    }
                    crate::gui::PreferencesAction::SetRememberSettings(on) => {
                        let _ = self.command_tx.send(PlayerCommand::SetRememberSettings(on));
                    }
                    crate::gui::PreferencesAction::SetUiZoom(zoom) => {
                        ctx.set_zoom_factor(zoom);
                    }
                    crate::gui::PreferencesAction::SetMuteOnMinimize(on) => {
                        self.preferences_dialog.mute_on_minimize = on;
                        if !on {
                            if let Some(prev_muted) = self.muted_before_minimize.take() {
                                if self.controls_state.volume.is_muted != prev_muted {
                                    self.muted_toggle.set_optimistic_at(prev_muted, now);
                                    self.controls_state.volume.is_muted = prev_muted;
                                    let _ = self.command_tx.send(PlayerCommand::ToggleMute);
                                }
                            }
                        }
                    }
                    crate::gui::PreferencesAction::SetThemeMode(mode) => {
                        crate::gui::theme::apply_syncverse_theme_with(
                            &ctx,
                            mode,
                            self.preferences_dialog.accent_color,
                        );
                    }
                    crate::gui::PreferencesAction::SetAccentColor(accent) => {
                        crate::gui::theme::apply_syncverse_theme_with(
                            &ctx,
                            self.preferences_dialog.theme_mode,
                            accent,
                        );
                    }
                }
            }
            if self.persist_user_settings {
                if let Ok(dirs) = syncverse_common::userdata::UserDirs::from_env() {
                    self.save_settings_to_dirs(&dirs);
                }
            }
        }

        if let Some(palette_action) =
            self.command_palette.show_with_keybindings(&ctx, &self.keybindings)
        {
            self.execute_palette_action(palette_action, &ctx, &snapshot, now);
        }

        // 13. Drag-hover visual overlay + Shift+Drop enqueue visual cue
        DragDropHandler::render_hover_overlay(&ctx);
        let is_hovering_files = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if is_hovering_files && shift_held {
            let screen = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("drag_shift_enqueue_badge"),
            ));
            let clipped = painter.with_clip_rect(screen);
            let pill_w = 240.0f32.min((screen.width() - 24.0).max(80.0));
            let pill_rect = egui::Rect::from_center_size(
                egui::pos2(screen.center().x, (screen.bottom() - 36.0).max(screen.top() + 20.0)),
                egui::vec2(pill_w, 28.0),
            )
            .intersect(screen);
            clipped.rect_filled(
                pill_rect,
                CornerRadius::same(14),
                Color32::from_rgba_unmultiplied(14, 165, 233, 235),
            );
            clipped.text(
                pill_rect.center(),
                Align2::CENTER_CENTER,
                "➕ Shift+Drop: Enqueue to Playlist",
                egui::FontId::proportional(if pill_w < 190.0 { 10.5 } else { 12.5 }),
                Color32::WHITE,
            );
        }

        // 14. Queue autosave and watch-party shared playlist sync on change
        let sig = self.playlist_manager.queue_signature();
        if sig != self.last_queue_sig {
            self.last_queue_sig = sig;
            self.clear_preloaded_next_track();
            if self.persist_user_settings {
                if let Some(qpath) = crate::gui::playlist::default_queue_path() {
                    let _ = self.playlist_manager.save_queue(&qpath);
                }
            }
            let in_party = self
                .sidebar_state
                .members
                .iter()
                .any(|m| m.is_local && m.is_host)
                || self.sidebar_state.party_connection_state.is_some();
            if in_party {
                self.emit_shared_playlist_sync();
            }
        }
    }

    /// Emits [`PlayerCommand::SyncSharedPlaylist`] for the current `playlist_manager` state so
    /// hosts broadcast `PlaylistState` (`0x0F`) to room peers and clients refresh local queue matching.
    pub fn emit_shared_playlist_sync(&self) {
        let items: Vec<(String, u64, [u8; 32])> = self
            .playlist_manager
            .items
            .iter()
            .map(|item| (item.filename.clone(), 0u64, [0u8; 32]))
            .collect();
        let active_index = self.playlist_manager.current_index.unwrap_or(usize::MAX);
        let _ = self.command_tx.send(PlayerCommand::SyncSharedPlaylist {
            items,
            active_index,
        });
    }

    /// Renders items for the `Subtitle` top-level or folded `☰ More` submenu.
    fn render_subtitle_menu_items(&mut self, ui: &mut egui::Ui, ctx: &Context, now: Instant) {
        ui.menu_button("Subtitle Track (V / C)", |ui| {
            let mut selected_sub: Option<Option<usize>> = None;
            let is_off = self.subtitle_track_index.is_none();
            if ui.selectable_label(is_off, "Off / None").clicked() {
                ui.close();
                selected_sub = Some(None);
            }
            for (idx, track_name) in self.subtitle_tracks.iter().enumerate() {
                let is_selected = self.subtitle_track_index == Some(idx);
                let display_label = format!("Track {} - {}", idx + 1, track_name);
                if ui.selectable_label(is_selected, display_label).clicked() {
                    ui.close();
                    selected_sub = Some(Some(idx));
                }
            }
            if let Some(target_sub) = selected_sub {
                self.select_subtitle_track(target_sub);
                ctx.request_repaint();
                let msg = match target_sub {
                    Some(idx) => {
                        let track_name = self
                            .subtitle_tracks
                            .get(idx)
                            .map(|s| s.as_str())
                            .unwrap_or("Track");
                        format!("Subtitles: [{}/{}] {}", idx + 1, self.subtitle_tracks.len(), track_name)
                    }
                    None => "Subtitles: Off".to_string(),
                };
                self.osd_overlay.show_notification(msg, now);
            }
        });

        ui.menu_button("Secondary Subtitle (Dual Sub)", |ui| {
            let mut selected_sec: Option<Option<usize>> = None;
            let is_off = self.secondary_subtitle_track_index.is_none();
            let off_lbl = if is_off { "✓ Off" } else { "Off" };
            if ui.selectable_label(is_off, off_lbl).clicked() {
                ui.close();
                selected_sec = Some(None);
            }
            for (idx, track_name) in self.subtitle_tracks.iter().enumerate() {
                let is_primary = self.subtitle_track_index == Some(idx);
                let is_selected = self.secondary_subtitle_track_index == Some(idx);
                let display_label = if is_selected {
                    format!("✓ Track {} - {}", idx + 1, track_name)
                } else if is_primary {
                    format!("Track {} - {} (Primary)", idx + 1, track_name)
                } else {
                    format!("Track {} - {}", idx + 1, track_name)
                };
                if ui
                    .add_enabled(
                        !is_primary,
                        egui::Button::selectable(is_selected, display_label),
                    )
                    .clicked()
                {
                    ui.close();
                    selected_sec = Some(Some(idx));
                }
            }
            if let Some(target_sec) = selected_sec {
                self.select_secondary_subtitle_track(target_sec);
                ctx.request_repaint();
                let msg = match target_sec {
                    Some(idx) => {
                        let track_name = self
                            .subtitle_tracks
                            .get(idx)
                            .map(|s| s.as_str())
                            .unwrap_or("Track");
                        format!(
                            "Secondary Subtitles: [{}/{}] {}",
                            idx + 1,
                            self.subtitle_tracks.len(),
                            track_name
                        )
                    }
                    None => "Secondary Subtitles: Off".to_string(),
                };
                self.osd_overlay.show_notification(msg, now);
            }
        });

        ui.separator();

        if ui.button("Subtitle Delay -50ms (G)").clicked() {
            self.subtitle_delay_ms = (self.subtitle_delay_ms - 50).clamp(-5000, 5000);
            let _ = self.command_tx.send(PlayerCommand::AdjustSubtitleDelay(-50));
            self.controls_state.subtitle_dialog.set_delay_ms(self.subtitle_delay_ms);
            self.invalidate_subtitle_cache();
            ctx.request_repaint();
            self.osd_overlay.show_notification(format!("Subtitle Delay: {:+} ms", self.subtitle_delay_ms), now);
        }
        if ui.button("Subtitle Delay +50ms (H)").clicked() {
            self.subtitle_delay_ms = (self.subtitle_delay_ms + 50).clamp(-5000, 5000);
            let _ = self.command_tx.send(PlayerCommand::AdjustSubtitleDelay(50));
            self.controls_state.subtitle_dialog.set_delay_ms(self.subtitle_delay_ms);
            self.invalidate_subtitle_cache();
            ctx.request_repaint();
            self.osd_overlay.show_notification(format!("Subtitle Delay: {:+} ms", self.subtitle_delay_ms), now);
        }
        if ui.button("Reset Subtitle Delay 0ms (Shift+G)").clicked() {
            self.subtitle_delay_ms = 0;
            let _ = self.command_tx.send(PlayerCommand::SetSubtitleDelay(0));
            self.controls_state.subtitle_dialog.set_delay_ms(0);
            self.invalidate_subtitle_cache();
            ctx.request_repaint();
            self.osd_overlay.show_notification("Subtitle Delay: 0 ms (Synchronized)".to_string(), now);
        }

        ui.separator();

        if ui.button("🔍 Search Subtitles... (Ctrl+Shift+F)").clicked() {
            ui.close();
            self.subtitle_search_dialog.open();
        }
        if ui.button("Subtitle Styling & Synchronization...").clicked() {
            ui.close();
            self.controls_state.subtitle_dialog.open();
        }
    }

    /// Renders items for the `Tools` top-level or folded `☰ More` submenu.
    fn render_tools_menu_items(&mut self, ui: &mut egui::Ui) {
        let now = Instant::now();
        if ui.button("⌘ Command Palette (Ctrl+K)").clicked() {
            ui.close();
            self.command_palette.open();
        }
        ui.separator();
        if ui.button("🎛 Effects and Filters (Ctrl+E)").clicked() {
            ui.close();
            self.effects_dialog.open(crate::gui::effects_dialog::EffectsTab::Audio);
        }
        if ui.button("📑 Playlist Queue (Ctrl+L)").clicked() {
            ui.close();
            self.playlist_dialog.toggle();
        }
        if ui.button("ℹ Media Information & Codec Statistics (Ctrl+J)").clicked() {
            ui.close();
            self.media_info_dialog.toggle();
        }
        if let Some(pct) = self.contact_sheet_export_progress() {
            if ui
                .button(format!("✖ Cancel Contact Sheet Export ({pct}%)"))
                .clicked()
            {
                ui.close();
                self.cancel_contact_sheet_export(now);
            }
        } else if ui.button("🖼 Export Contact Sheet (PNG)...").clicked() {
            ui.close();
            self.trigger_export_contact_sheet(now);
        }
        let stats_label = if self.show_stats_overlay {
            "✓ 📊 Stats for Nerds Overlay (Ctrl+I)"
        } else {
            "📊 Stats for Nerds Overlay (Ctrl+I)"
        };
        if ui.button(stats_label).clicked() {
            ui.close();
            self.show_stats_overlay = !self.show_stats_overlay;
        }
        ui.separator();
        if ui.button("⚙ Preferences...").clicked() {
            ui.close();
            self.preferences_dialog.open();
        }
    }

    /// Renders items for the `View` top-level or folded `☰ More` submenu.
    fn render_view_menu_items(&mut self, ui: &mut egui::Ui, ctx: &Context) {
        let now = Instant::now();
        if ui.button("⌘ Command Palette (Ctrl+K)").clicked() {
            ui.close();
            self.command_palette.open();
        }
        ui.separator();
        let fs_label = if self.controls_state.is_fullscreen {
            "Exit Fullscreen (F / F11)"
        } else {
            "Fullscreen (F / F11)"
        };
        if ui.button(fs_label).clicked() {
            ui.close();
            self.controls_state.is_fullscreen = !self.controls_state.is_fullscreen;
            ctx.send_viewport_cmd(ViewportCommand::Fullscreen(self.controls_state.is_fullscreen));
        }

        let mini_label = if self.is_mini_player {
            "✓ Mini-Player / Always-On-Top (Ctrl+Shift+M)"
        } else {
            "Mini-Player / Always-On-Top (Ctrl+Shift+M)"
        };
        if ui.button(mini_label).clicked() {
            ui.close();
            self.toggle_mini_player(ctx);
        }

        let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let max_label = if is_maximized { "Restore Window" } else { "Maximize Window" };
        if ui.button(max_label).clicked() {
            ui.close();
            ctx.send_viewport_cmd(ViewportCommand::Maximized(!is_maximized));
        }
        if ui.button("Minimize Window").clicked() {
            ui.close();
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }

        ui.separator();

        let sb_label = if self.sidebar_state.is_expanded {
            "Hide Watch Party Sidebar (Tab)"
        } else {
            "Show Watch Party Sidebar (Tab)"
        };
        if ui.button(sb_label).clicked() {
            ui.close();
            self.sidebar_state.toggle();
        }
        if ui.button("Playlist Queue (Ctrl+L)").clicked() {
            ui.close();
            self.playlist_dialog.toggle();
        }
        if ui.button("Media Information (Ctrl+J)").clicked() {
            ui.close();
            self.media_info_dialog.toggle();
        }
        if ui.button("📑 Chapters & Bookmarks (Ctrl+Shift+B)").clicked() {
            ui.close();
            self.bookmarks_chapters_dialog.toggle();
        }
        let mut vis_enabled = self.audio_visualizer_enabled;
        if ui
            .checkbox(&mut vis_enabled, "🎵 Audio Spectrum Visualizer")
            .changed()
        {
            self.set_audio_visualizer_enabled(vis_enabled, now);
            ui.close();
        }
        let mut hist_visible = self.histogram_visible;
        if ui
            .checkbox(&mut hist_visible, "📊 Video Histogram (Shift+W)")
            .changed()
        {
            self.set_histogram_visible(hist_visible);
            self.osd_overlay.show_notification(
                if hist_visible {
                    format!("📊 Video Histogram: On ({})", self.histogram_mode.label())
                } else {
                    "📊 Video Histogram: Off".to_string()
                },
                now,
            );
            ui.close();
        }
        let mut hud_visible = self.stats_overlay.is_visible();
        if ui
            .checkbox(&mut hud_visible, "⚡ Pipeline Stats HUD (Shift+I)")
            .changed()
        {
            self.stats_overlay.set_visible(hud_visible);
            if hud_visible {
                self.show_stats_overlay = false;
            }
            ui.close();
        }
        let stats_label = if self.show_stats_overlay {
            "✓ Stats for Nerds Overlay (Ctrl+I)"
        } else {
            "Stats for Nerds Overlay (Ctrl+I)"
        };
        if ui.button(stats_label).clicked() {
            ui.close();
            self.show_stats_overlay = !self.show_stats_overlay;
            if self.show_stats_overlay {
                self.stats_overlay.set_visible(false);
            }
        }
    }

    /// Renders items for the `Watch Party` menu.
    fn render_watch_party_menu_items(&mut self, ui: &mut egui::Ui) {
        if ui.button("🌐 Host Watch Party Room...").clicked() {
            ui.close();
            self.host_dialog.open();
        }
        if ui.button("🔗 Connect to Watch Party...").clicked() {
            ui.close();
            self.connect_dialog.open();
        }

        ui.separator();

        if self.sidebar_state.is_in_room_or_connecting() {
            if ui.button("Disconnect / Leave Room").clicked() {
                ui.close();
                let _ = self.command_tx.send(PlayerCommand::DisconnectParty);
                self.sidebar_state.party_connection_state = None;
                self.sidebar_state.sync_telemetry_history.clear();
                self.last_sync_telemetry_sample_at = None;
                self.sidebar_state.members = vec![crate::gui::sidebar::RoomMember::new(
                    self.sidebar_state.local_username.clone(),
                    true,
                    false,
                    0.0,
                )];
            }
            ui.separator();
        }

        let sb_label = if self.sidebar_state.is_expanded {
            "Hide Sidebar (Tab)"
        } else {
            "Show Sidebar (Tab)"
        };
        if ui.button(sb_label).clicked() {
            ui.close();
            self.sidebar_state.toggle();
        }
    }

    /// Renders items for the `Help` top-level or folded `☰ More` submenu.
    fn render_help_menu_items(&mut self, ui: &mut egui::Ui, ctx: &Context) {
        if ui.button("🔄 Check for Updates...").clicked() {
            ui.close();
            self.update_status_toast = Some((
                "Checking for updates...".to_string(),
                Instant::now(),
            ));
            crate::gui::updater::spawn_update_check(
                env!("CARGO_PKG_VERSION"),
                self.local_event_tx.clone(),
                ctx.clone(),
            );
        }
        ui.separator();
        if ui.button("⌨ Keyboard Shortcuts & Controls (F1)").clicked() {
            ui.close();
            self.shortcuts_dialog.open();
        }
        if ui.button("ℹ About Syncverse").clicked() {
            ui.close();
            self.about_dialog.open();
        }
    }

    /// Builds a live [`crate::stats_overlay::StatsOverlaySnapshot`] strictly on demand when
    /// [`Self::stats_overlay`] is visible (zero overhead while hidden).
    fn build_stats_overlay_snapshot(
        &self,
        snapshot: &crate::snapshot::PlayerUiSnapshot,
    ) -> crate::stats_overlay::StatsOverlaySnapshot {
        let meta = &self.controls_state.video_dialog.metadata;
        let (vw, vh) = self.viewport.video_dimensions();
        let width = if vw > 0 { vw } else { meta.width.unwrap_or(0) };
        let height = if vh > 0 { vh } else { meta.height.unwrap_or(0) };

        let pixel_format = self
            .viewport
            .current_planar_frame()
            .map(|f| match f.format {
                syncverse_codecs::PlanarPixelFormat::Yuv420p8 => "yuv420p".to_string(),
                syncverse_codecs::PlanarPixelFormat::Nv12 => "nv12".to_string(),
                syncverse_codecs::PlanarPixelFormat::P010Le => "p010le".to_string(),
            })
            .or_else(|| meta.pixel_format.clone())
            .unwrap_or_default();

        let hdr_transfer = match self.viewport.current_colorimetry() {
            Some(c) => match c.transfer {
                syncverse_codecs::VideoTransferFunction::Pq => "HDR10 (PQ)".to_string(),
                syncverse_codecs::VideoTransferFunction::Hlg => "HDR (HLG)".to_string(),
                syncverse_codecs::VideoTransferFunction::Linear => "Linear".to_string(),
                syncverse_codecs::VideoTransferFunction::Sdr
                | syncverse_codecs::VideoTransferFunction::Unspecified => match c.color_space {
                    syncverse_codecs::VideoColorSpace::Bt709 => "SDR (BT.709)".to_string(),
                    syncverse_codecs::VideoColorSpace::Bt601 => "SDR (BT.601)".to_string(),
                    syncverse_codecs::VideoColorSpace::Bt2020Ncl
                    | syncverse_codecs::VideoColorSpace::Bt2020Cl => "SDR (BT.2020)".to_string(),
                    syncverse_codecs::VideoColorSpace::Unspecified => "SDR".to_string(),
                },
            },
            None => "SDR".to_string(),
        };

        let media_title = self
            .current_file
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();

        let audio_codec = self
            .controls_state
            .audio_dialog
            .tracks
            .get(self.audio_track_index)
            .map(|t| t.codec.clone())
            .filter(|c| !c.is_empty())
            .unwrap_or_default();

        let is_host = self
            .sidebar_state
            .members
            .iter()
            .any(|m| m.is_local && m.is_host);
        let party_active = self.sidebar_state.is_in_room_or_connecting();
        let has_relay = !self.host_dialog.relay_addr.trim().is_empty()
            || !self.connect_dialog.relay_addr.trim().is_empty();
        let transport_path = if !party_active {
            "Solo".to_string()
        } else if has_relay {
            "Relay (SVREL1)".to_string()
        } else {
            "Direct P2P".to_string()
        };
        let pll_rate = if snapshot.pll_speed_ratio_q16 == 0 {
            1.0
        } else {
            snapshot.pll_speed_ratio_q16 as f64 / 65536.0
        };

        crate::stats_overlay::StatsOverlaySnapshot {
            media_title,
            video: crate::stats_overlay::VideoStatsInfo {
                codec: meta.codec.clone().unwrap_or_default(),
                width,
                height,
                pixel_format,
                hwdec_backend: self
                    .controls_state
                    .video_dialog
                    .active_hwdec_backend
                    .clone(),
                hdr_transfer,
                scaling_filter: {
                    let adj = self.viewport.video_adjustments();
                    let active_filter = if adj.enabled {
                        adj.scaling_filter
                    } else {
                        crate::gui::video_effects::VideoScalingFilter::Bilinear
                    };
                    active_filter.label().to_string()
                },
                target_fps: meta.frame_rate.unwrap_or(0.0) as f32,
                dropped_frames: self.viewport.dropped_frames(),
                hw_transfer_avg_us: self.hw_transfer_avg_us,
            },
            audio: crate::stats_overlay::AudioStatsInfo {
                codec: audio_codec,
                sample_rate: self.effects_dialog.active_sample_rate,
                channels: self.effects_dialog.active_channels,
                output_mode: crate::gui::effects_dialog::audio_output_mode_label(
                    self.effects_dialog.audio_output_mode,
                )
                .to_string(),
                momentary_lufs: self.effects_dialog.momentary_lufs,
                sample_peak_dbfs: self.effects_dialog.sample_peak_dbfs,
                av_sync_offset_ms: self.audio_delay_ms as f32,
            },
            sync: crate::stats_overlay::SyncStatsInfo {
                active: party_active,
                role: if is_host { "Host" } else { "Guest" }.to_string(),
                peer_count: self
                    .sidebar_state
                    .members
                    .len()
                    .max(snapshot.peer_count as usize),
                rtt_ms: (snapshot.network_rtt_nanos as f64 / 1_000_000.0) as f32,
                dispersion_ms: 0.0,
                drift_ms: (snapshot.phase_error_nanos as f64 / 1_000_000.0) as f32,
                pll_rate,
                transport_path,
            },
        }
    }

    /// Renders the live Stats-for-Nerds diagnostic overlay (`Ctrl+I`) clipped strictly inside `viewport_rect`.
    fn render_stats_for_nerds_overlay(
        &mut self,
        ui: &mut egui::Ui,
        viewport_rect: egui::Rect,
        snapshot: &crate::snapshot::PlayerUiSnapshot,
        now: Instant,
    ) {
        if viewport_rect.width() < 120.0 || viewport_rect.height() < 80.0 {
            return;
        }
        let meta = &self.controls_state.video_dialog.metadata;
        let measured_fps = self.viewport.measured_fps(now);
        let container_fps = meta
            .frame_rate
            .filter(|&r| r > 0.0)
            .map(|r| format!("{:.2}", r))
            .unwrap_or_else(|| "--".to_string());
        let (vw, vh) = self.viewport.video_dimensions();
        let res_str = if vw > 0 && vh > 0 {
            format!("{}×{}", vw, vh)
        } else {
            meta.resolution_str()
        };
        let hwdec = &self.controls_state.video_dialog.active_hwdec_backend;
        let phase_err_ms = snapshot.phase_error_nanos as f64 / 1_000_000.0;
        let rtt_ms = snapshot.network_rtt_nanos as f64 / 1_000_000.0;
        let pll_speed = if snapshot.pll_speed_ratio_q16 == 0 {
            1.0
        } else {
            snapshot.pll_speed_ratio_q16 as f64 / 65536.0
        };
        let ring_len = self.video_ring.len();
        let ring_cap = self.video_ring.capacity();
        let seek_gen = self.clock.seek_generation();

        let pad = 10.0;
        let max_w = (viewport_rect.width() - pad * 2.0).clamp(100.0, 310.0);
        let max_h = (viewport_rect.height() - pad * 2.0).clamp(60.0, 210.0);
        let overlay_rect = egui::Rect::from_min_size(
            egui::pos2(viewport_rect.left() + pad, viewport_rect.top() + pad),
            egui::vec2(max_w, max_h),
        )
        .intersect(viewport_rect);

        let mut close_clicked = false;
        ui.scope_builder(egui::UiBuilder::new().max_rect(overlay_rect), |ui| {
            ui.shrink_clip_rect(viewport_rect);
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(10, 15, 28, 220))
                .stroke(Stroke::new(1.0, Color32::from_rgb(56, 189, 248)))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_max_width((overlay_rect.width() - 20.0).max(60.0));
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("📊 Stats for Nerds")
                                .small()
                                .strong()
                                .color(Color32::from_rgb(56, 189, 248)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("✖").on_hover_text("Close overlay (Ctrl+I)").clicked() {
                                close_clicked = true;
                            }
                        });
                    });
                    ui.separator();
                    let lines = [
                        format!("FPS: {:.1} live / {} src", measured_fps, container_fps),
                        format!("Res: {}  |  Codec: {}", res_str, meta.codec_str()),
                        format!("HWDec: {} ({})", hwdec, self.controls_state.video_dialog.hwdec_mode),
                        format!(
                            "A/V Sync: e(t) {:+.1}ms | A {:+}ms | S {:+}ms",
                            phase_err_ms, self.audio_delay_ms, self.subtitle_delay_ms
                        ),
                        format!(
                            "Net: RTT {:.1}ms | PLL {:.4}x | Peers {}",
                            rtt_ms, pll_speed, snapshot.peer_count
                        ),
                        format!("Ring: {}/{} frames | SeekGen {}", ring_len, ring_cap, seek_gen),
                    ];
                    for line in lines {
                        if ui.available_height() < 14.0 {
                            break;
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(line)
                                    .size(11.0)
                                    .monospace()
                                    .color(Color32::from_rgb(226, 232, 240)),
                            )
                            .truncate(),
                        );
                    }
                });
        });
        if close_clicked {
            self.show_stats_overlay = false;
        }
    }
}

impl Drop for SyncverseApp {
    fn drop(&mut self) {
        if self.persist_user_settings {
            if let Ok(dirs) = syncverse_common::userdata::UserDirs::from_env() {
                self.save_settings_to_dirs(&dirs);
            }
            if let Some(qpath) = crate::gui::playlist::default_queue_path() {
                let _ = self.playlist_manager.save_queue(&qpath);
            }
        }
    }
}

impl eframe::App for SyncverseApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.render_ui(ui);
    }
}

/// Constructs `eframe::NativeOptions` configured for Wayland/X11 and Windows.
pub fn create_native_options() -> eframe::NativeOptions {
    let viewport = ViewportBuilder::default()
        .with_title("Syncverse — Desktop Media Player")
        .with_inner_size([1280.0, 720.0])
        .with_min_inner_size([480.0, 270.0])
        .with_resizable(true)
        .with_active(true)
        .with_drag_and_drop(true);

    #[cfg(target_os = "linux")]
    let viewport = viewport.with_app_id("syncverse");

    eframe::NativeOptions {
        viewport,
        centered: true,
        ..Default::default()
    }
}

/// Runs the native desktop graphical player with explicit packed-RGBA subsystems.
pub fn run_desktop_player<const N: usize>(
    initial_file: Option<PathBuf>,
    exchange: Arc<TripleBufferSnapshotExchange>,
    video_ring: Arc<SpscRingBuffer<VideoFrameRGBA, N>>,
    clock: Arc<MasterClock>,
    command_tx: Sender<PlayerCommand>,
    event_rx: Receiver<UiEvent>,
) -> Result<(), eframe::Error> {
    crate::gui::win_dwm::set_app_user_model_id();
    let native_options = create_native_options();

    eframe::run_native(
        "Syncverse — Desktop Media Player",
        native_options,
        Box::new(move |cc| {
            let _ = crate::gui::win_dwm::apply_immersive_dark_mode(true);
            Ok(Box::new(SyncverseApp::with_subsystems(
                cc,
                exchange,
                video_ring,
                clock,
                command_tx,
                event_rx,
                initial_file,
            )))
        }),
    )
}

/// Runs the native desktop graphical player with a GPU-native planar YUV/NV12/P010LE video frame ring.
pub fn run_desktop_player_planar<const N: usize>(
    initial_file: Option<PathBuf>,
    exchange: Arc<TripleBufferSnapshotExchange>,
    video_ring: Arc<SpscRingBuffer<VideoFramePlanar, N>>,
    clock: Arc<MasterClock>,
    command_tx: Sender<PlayerCommand>,
    event_rx: Receiver<UiEvent>,
) -> Result<(), eframe::Error> {
    run_desktop_player_planar_with_cancel(
        initial_file,
        exchange,
        video_ring,
        clock,
        command_tx,
        event_rx,
        Arc::new(AtomicBool::new(false)),
    )
}

/// Runs the native desktop graphical player with a GPU-native planar video ring and a shared
/// stream cancellation trigger wired to FFmpeg's `AVIOInterruptCB` for instant abort on Stop/Open/exit.
pub fn run_desktop_player_planar_with_cancel<const N: usize>(
    initial_file: Option<PathBuf>,
    exchange: Arc<TripleBufferSnapshotExchange>,
    video_ring: Arc<SpscRingBuffer<VideoFramePlanar, N>>,
    clock: Arc<MasterClock>,
    command_tx: Sender<PlayerCommand>,
    event_rx: Receiver<UiEvent>,
    stream_cancel: Arc<AtomicBool>,
) -> Result<(), eframe::Error> {
    crate::gui::win_dwm::set_app_user_model_id();
    let native_options = create_native_options();

    eframe::run_native(
        "Syncverse — Desktop Media Player",
        native_options,
        Box::new(move |cc| {
            let _ = crate::gui::win_dwm::apply_immersive_dark_mode(true);
            let mut app = SyncverseApp::with_planar_subsystems(
                cc,
                exchange,
                video_ring,
                clock,
                command_tx,
                event_rx,
                initial_file,
            );
            app.set_stream_cancel_trigger(stream_cancel);
            Ok(Box::new(app))
        }),
    )
}

/// Launches the desktop graphical player with automatic default subsystem initialization.
pub fn run_desktop_gui(initial_file: Option<PathBuf>) -> Result<(), eframe::Error> {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 32>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (command_tx, _command_rx) = channel();
    let (_event_tx, event_rx) = channel();

    run_desktop_player(
        initial_file,
        exchange,
        video_ring,
        clock,
        command_tx,
        event_rx,
    )
}

#[cfg(test)]
mod v10_ux_tests {
    use super::*;

    fn test_app() -> (SyncverseApp, Receiver<PlayerCommand>, Sender<UiEvent>) {
        let exchange = Arc::new(TripleBufferSnapshotExchange::new());
        let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 4>::new());
        let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
        let (command_tx, command_rx) = channel();
        let (event_tx, event_rx) = channel();
        let app = SyncverseApp::with_headless_subsystems(exchange, video_ring, clock, command_tx, event_rx);
        (app, command_rx, event_tx)
    }

    #[test]
    fn test_pip_mode_autohides_controls_on_idle() {
        let mut state = ControlsBarState::new();
        let t0 = Instant::now();
        state.on_user_activity(t0);
        assert!(state.is_visible(t0 + Duration::from_secs(10)));

        state.is_mini_player = true;
        assert!(state.is_visible(t0 + Duration::from_millis(500)));
        assert!(!state.is_visible(t0 + Duration::from_secs(3)));

        state.on_user_activity(t0 + Duration::from_secs(3));
        assert!(state.is_visible(t0 + Duration::from_secs(4)));
    }

    #[test]
    fn test_open_connect_with_invite_populates_dialog() {
        let (mut app, _cmd_rx, _ev_tx) = test_app();
        assert!(!app.connect_dialog.is_open);
        app.open_connect_with_invite(
            "syncverse://203.0.113.10:19000/movie-night?pw=secret",
            Instant::now(),
        );
        assert!(app.connect_dialog.is_open);
        assert_eq!(app.connect_dialog.host_addr, "203.0.113.10:19000");
        assert_eq!(app.connect_dialog.room_name, "movie-night");
        assert_eq!(app.connect_dialog.password, "secret");
    }

    #[test]
    fn test_upnp_external_ip_populates_host_dialog_public_addr() {
        let (mut app, _cmd_rx, ev_tx) = test_app();
        app.sidebar_state.members = vec![crate::gui::sidebar::RoomMember::new(
            "host".to_string(),
            true,
            true,
            0.0,
        )];
        let ctx = egui::Context::default();
        ev_tx
            .send(UiEvent::UpnpStatusUpdated {
                is_mapped: true,
                external_ip: Some("198.51.100.42".to_string()),
                port: 18242,
                message: "Mapped".to_string(),
            })
            .unwrap();
        let mut out = ctx.run_ui(Default::default(), |ui| {
            app.render_ui(ui);
        });
        out.textures_delta.clear();
        assert_eq!(
            app.host_dialog.public_addr.as_deref(),
            Some("198.51.100.42:18242")
        );
        assert!(
            app.sidebar_state
                .active_invite_link
                .as_deref()
                .is_some_and(|s| s.contains("198.51.100.42:18242")),
            "host invite link should default to UPnP external IP:port"
        );
    }

    #[test]
    fn test_audio_config_dialog_device_and_replay_gain_defaults() {
        let dlg = crate::gui::dialogs::AudioConfigDialog::new();
        assert!(dlg.available_output_devices.is_empty());
        assert_eq!(dlg.selected_output_device, None);
        assert_eq!(dlg.replay_gain_mode, "off");
    }

    #[test]
    fn test_bitmap_subtitle_overlay_as_view_normalizes_coords() {
        let rgba: Arc<[u8]> = Arc::from(vec![255u8; 4 * 2 * 2]);
        let bmp = crate::gui::subtitle_overlay::BitmapSubtitleOverlay {
            rgba,
            width: 2,
            height: 2,
            x: 960,
            y: 864,
            canvas_w: 1920,
            canvas_h: 1080,
        };
        let view = bmp.as_view(42);
        assert_eq!(view.cache_key, 42);
        assert_eq!(view.norm_x, Some(0.5));
        assert_eq!(view.norm_y, Some(0.8));
        assert_eq!(view.canvas_width, Some(1920));
        assert_eq!(view.canvas_height, Some(1080));
    }

    #[test]
    fn test_hotkey_focus_gate_ignores_non_text_widget_focus() {
        let ctx = egui::Context::default();
        let mut button_pos = egui::Pos2::ZERO;
        let mut out1 = ctx.run_ui(Default::default(), |ui| {
            let resp = ui.button("Play");
            button_pos = resp.rect.center();
        });
        out1.textures_delta.clear();

        // Simulate clicking the transport button
        let click_input = egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(button_pos),
                egui::Event::PointerButton {
                    pos: button_pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: button_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let mut wants_kbd_after_click = true;
        let mut out2 = ctx.run_ui(click_input, |ui| {
            let _ = ui.button("Play");
            wants_kbd_after_click = ctx.egui_wants_keyboard_input();
        });
        out2.textures_delta.clear();
        assert!(
            !wants_kbd_after_click,
            "clicking a transport button must not suppress global playback hotkeys"
        );
    }
}
