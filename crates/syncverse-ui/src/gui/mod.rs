//! Desktop graphical user interface modules (eframe/egui).

pub mod ab_loop;
pub mod app;
pub mod aspect_ratio;
pub mod contact_sheet;
pub mod controls;
pub mod cube_lut;
pub mod dialogs;
pub mod discord_rpc;
pub mod drag_drop;
pub mod effects_dialog;
pub mod file_dialog;
pub mod gpu_video;
pub mod inhibit;
pub mod ipc;
pub mod jump_time;
pub mod media_info;
pub mod mpris;
pub mod playlist;
pub mod reactions;
pub mod recent_files;
pub mod recent_rooms;
pub mod sidebar;
pub mod stream_bookmarks;
pub mod subtitle_overlay;
pub mod taskbar;
pub mod theme;
pub mod updater;
pub mod video_effects;
pub mod viewport;
pub mod win_dwm;
pub mod win_media;

pub use ab_loop::AbRepeatState;
pub use app::{
    create_native_options, run_desktop_gui, run_desktop_player, run_desktop_player_planar,
    run_desktop_player_planar_with_cancel, SyncplayApp, SyncverseApp,
};
pub use aspect_ratio::{AspectRatioOverride, IntoDimension, ZoomMode};
pub use contact_sheet::{
    compute_sample_timestamps_ms, export_contact_sheet_png, render_contact_sheet_rgba,
    ContactSheetConfig, ContactSheetError, ContactSheetResult,
};
pub use controls::{
    style as controls_style, ControlsBarAction, ControlsBarState, PlaybackControlsBar,
    VolumeControlState, SUPPORTED_SPEEDS,
};
pub use cube_lut::{
    CubeLut3D, CubeLutError, CubeLutPreset, MAX_CUBE_FILE_BYTES, MAX_LUT_3D_SIZE,
};
pub use dialogs::{
    egui_key_to_logical_key, AboutDialog, AudioConfigAction, AudioConfigDialog, AudioTrackItem,
    BookmarksChaptersAction, BookmarksChaptersDialog, ConnectPartyDialog, HostPartyDialog,
    OpenUrlDialog, PreferencesAction, PreferencesDialog, ShortcutsDialog, ShortcutsDialogResult,
    SubtitleConfigAction, SubtitleConfigDialog, SubtitleSearchAction, SubtitleSearchDialog,
    SubtitleTrackItem, VideoConfigAction, VideoConfigDialog, VideoStreamMetadata,
};
pub use discord_rpc::{DiscordActivity, DiscordRichPresence};
pub use drag_drop::{is_supported_media, DragDropHandler, SUPPORTED_EXTENSIONS};
pub use effects_dialog::{EffectsAction, EffectsDialog, EffectsTab};
pub use file_dialog::FileDialogManager;
pub use gpu_video::{
    convert_planar_frame_cpu, create_gpu_video_paint_callback,
    create_gpu_video_paint_callback_with_lut, init_gpu_video_resources, GpuVideoCallback,
    GpuVideoPresenter, GpuVideoResources, ToneMapOperator, VideoShaderUniforms, GPU_VIDEO_WGSL,
};
pub use inhibit::IdleInhibitor;
pub use ipc::{IpcError, SingleInstanceIpc, SingleInstanceServer};
pub use jump_time::{parse_time_input, JumpToTimeDialog};
pub use media_info::{format_file_size, MediaInfoContext, MediaInfoDialog};
pub use mpris::MprisManager;
pub use playlist::{
    PlaylistAction, PlaylistDialog, PlaylistItem, PlaylistManager, PlaylistRepeatMode,
    SUPPORTED_PLAYLIST_EXTENSIONS,
};
pub use reactions::{ReactionParticle, ReactionSystem, REACTION_PRESETS};
pub use recent_files::RecentFilesManager;
pub use recent_rooms::{RecentRoom, RecentRoomStore, MAX_RECENT_ROOMS};
pub use sidebar::{
    evaluate_file_match, evaluate_file_match_with_hash, format_duration_hms, FileMatchStatus,
    RoomMember, SidebarState,
};
pub use stream_bookmarks::{StreamBookmark, StreamBookmarkStore};
pub use subtitle_overlay::{
    compute_effective_pts, find_active_cue, find_active_cue_text, find_active_cues,
    ActiveSubtitleTrack, BitmapSubtitleOverlay, StyledSpan, SubtitleCue, SubtitleOverlay,
    SubtitleOverlayConfig, SubtitleTrack,
};
pub use taskbar::{
    quantize_progress, sanitize_progress, TaskbarProgressController, TaskbarProgressSnapshot,
    TaskbarProgressState, TASKBAR_DESKTOP_ENTRY, TASKBAR_PROGRESS_INTERFACE,
    TASKBAR_PROGRESS_OBJECT_PATH, TASKBAR_PROGRESS_SCALE, TASKBAR_THROTTLE_INTERVAL,
};
pub use theme::{
    apply_syncverse_theme, control_button, control_button_styled, ControlAccent,
    ControlButtonState, CopyFeedback, OptimisticToggle, COPY_FEEDBACK_DURATION,
    OPTIMISTIC_GRACE_DURATION,
};
pub use updater::{
    check_for_updates, open_browser_url, spawn_update_check, UpdateError, UpdateInfo,
};
pub use video_effects::{VideoColorAdjustments, VideoScalingFilter};
pub use viewport::{
    PlanarVideoFrameSource, VideoFrameSource, VideoRingSource, VideoTextureBuffer, VideoViewport,
    ViewportAction, ViewportDisplayMode, ViewportGeometry,
};
pub use win_media::{WindowsMediaController, WindowsMediaMetadata};
