//! Top-level runtime coordinator binding all subsystems.

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

pub mod aggregator;
pub mod audio_sink;
pub mod cli_tools;
pub mod coordinator;
pub mod error;
pub mod external_audio;
pub mod frame_step;
pub mod interactive;
pub mod playback_runtime;
pub mod resume;
mod subtitle_runtime;
mod sync_runtime;
pub mod sync_worker;

pub use aggregator::{SubsystemMetrics, TelemetryAggregator};
pub use audio_sink::{
    list_output_device_names, AudioSink, AutoAudioSink, MockAudioSink, NullAudioSink,
    PipeAudioSink,
};
pub use coordinator::{MediaInfo, PartyRole, PlayerCoordinator};
pub use error::CoreError;
pub use external_audio::{
    scan_external_audio_tracks, ExternalAudioError, ExternalAudioSource, ExternalAudioTrackInfo,
    EXTERNAL_AUDIO_EXTENSIONS,
};
pub use interactive::{InteractivePlayer, PlayerInputMode};
pub use playback_runtime::{
    compute_playback_idle_timeout, compute_session_replay_gain_linear,
    evaluate_host_lost_migration, evaluate_host_lost_migration_with_metrics,
    launch_desktop_player_app, parse_replay_gain_mode, run_audio_sink_worker_with_sink,
    run_audio_sink_worker_with_sink_and_events, run_playback_worker,
    run_playback_worker_planar_with_hw_and_dirs, AudioWorkerCommand, HostLostDecision,
    VIDEO_RING_CAPACITY,
};
pub use subtitle_runtime::{to_ui_subtitle_cue, to_ui_subtitle_tracks};
pub use syncverse_common::normalize_target_path;

/// Resolves a CLI target path to an absolute path for playlist queue matching and single-instance
/// IPC forwarding, leaving synthetic test targets and URI schemes (`syncverse://`, `https://`,
/// `http://`, `rtsp://`, etc.) untouched.
pub fn resolve_cli_path(path: &std::path::Path) -> std::path::PathBuf {
    let raw = path.to_string_lossy();
    if raw.starts_with("synthetic-") || raw.contains("://") || path.is_absolute() {
        return std::path::PathBuf::from(raw.as_ref());
    }
    std::env::current_dir()
        .map(|dir| dir.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

