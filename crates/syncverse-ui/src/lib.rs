//! Native UI state, lock-free triple-buffered atomic snapshots, and desktop graphical player UI.

#![deny(warnings)]
#![deny(missing_docs)]

pub mod command;
pub mod command_palette;
pub mod debouncer;
pub mod error;
pub mod event;
pub mod gui;
pub mod histogram;
pub mod osd;
pub mod overlay;
pub mod qr_code;
pub mod render;
pub mod scrubber;
pub mod snapshot;
pub mod stats_overlay;
pub mod sync_graph;
pub mod terminal;

/// Re-exported `egui` crate for headless UI rendering and cross-crate integration tests.
pub use egui;

/// Re-exported `wgpu` crate (from `eframe`) for GPU video shader/pipeline integration verification.
pub use eframe::wgpu;

pub use command::PlayerCommand;
pub use command_palette::{fuzzy_score, CommandPalette, PaletteAction, PaletteEntry};
pub use debouncer::SeekDebouncer;
pub use error::UiError;
pub use event::UiEvent;
pub use gui::{
    controls_style, create_native_options, evaluate_file_match, evaluate_file_match_with_hash,
    format_duration_hms, format_file_size, is_supported_media, run_desktop_gui, run_desktop_player,
    run_desktop_player_planar, run_desktop_player_planar_with_cancel, AbRepeatState,
    ActiveSubtitleTrack, AspectRatioOverride,
    BitmapSubtitleOverlay, BookmarksChaptersAction, BookmarksChaptersDialog, ControlsBarAction,
    ControlsBarState, DragDropHandler, FileDialogManager, FileMatchStatus, IntoDimension,
    MediaInfoContext, MediaInfoDialog, PlanarVideoFrameSource, PlaybackControlsBar, PlaylistAction,
    PlaylistDialog, PlaylistItem, PlaylistManager, PlaylistRepeatMode, ReactionParticle,
    ReactionSystem, RecentFilesManager, RecentRoom, RecentRoomStore, RoomMember, SidebarState,
    SubtitleCue, SubtitleOverlay, SubtitleOverlayConfig, SubtitleTrack, SyncplayApp, SyncverseApp,
    VideoColorAdjustments, VideoRingSource, VideoScalingFilter, VideoTextureBuffer, VideoViewport,
    ViewportAction, ViewportDisplayMode, ViewportGeometry, VolumeControlState,
    WindowsMediaController, WindowsMediaMetadata, ZoomMode,
    compute_effective_pts, find_active_cue, find_active_cue_text, find_active_cues,
    REACTION_PRESETS, SUPPORTED_EXTENSIONS, SUPPORTED_PLAYLIST_EXTENSIONS, SUPPORTED_SPEEDS,
};
pub use histogram::{
    render_video_histogram, HistogramMode, VideoHistogram, HISTOGRAM_BINS,
};
pub use osd::{
    calculate_alpha_dwell_fade, evaluate_tight_sync_badge, render_faded_chat_comment,
    OsdOverlay, TightSyncBadge,
};
pub use overlay::{
    evaluate_sync_health, format_timecode_hud, BoundedChatOverlay, ChatBubble, FontAtlasAlpha8,
    SyncBadgeColor, TransportGlyph, TransportGlyphKind,
};
pub use qr_code::{render_qr_code, QrCode, QrError};
pub use render::{
    render_half_block_canvas, render_half_block_row, render_styled_scrubber_bar,
    render_sync_diagnostics_panel, ScrubberStyle,
};
pub use scrubber::ScrubberDebouncer;
pub use snapshot::{
    PlayerUiSnapshot, TripleBufferSnapshotExchange, PLAYBACK_STATE_BUFFERING, PLAYBACK_STATE_PAUSED,
    PLAYBACK_STATE_PLAYING, PLAYBACK_STATE_SEEKING, SNAPSHOT_FLAG_FORCE_PLAY,
    SNAPSHOT_FLAG_GATE_BLOCKED, SNAPSHOT_FLAG_HAS_MISMATCH, SNAPSHOT_FLAG_LIVE_STREAM,
    SNAPSHOT_FLAG_LOCAL_READY, SNAPSHOT_FLAG_LOOP_ENABLED, SNAPSHOT_FLAG_MUTED,
};
pub use stats_overlay::{
    AudioStatsInfo, StatsOverlay, StatsOverlaySnapshot, SyncStatsInfo, VideoStatsInfo,
};
pub use sync_graph::{
    render_sync_telemetry_graph, SyncTelemetryHistory, SyncTelemetrySample, SyncTelemetrySummary,
    SYNC_HISTORY_LEN,
};
pub use terminal::{
    get_terminal_size, parse_key_sequence, render_hotkeys_footer, render_osd_hud,
    render_scrubber_bar, KeyCommand, OsdHudState, TerminalGuard,
};
