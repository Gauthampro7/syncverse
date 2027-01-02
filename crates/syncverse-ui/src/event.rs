//! Events delivered from the background runtime engine to the graphical UI presentation thread.

use std::sync::Arc;
use std::time::Instant;
use syncverse_chat::ChatRecord;
use crate::gui::RoomMember;

/// Rasterized RGBA bitmap subtitle cue ready for GPU overlay texture upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleBitmapCue {
    /// Presentation start timestamp in milliseconds.
    pub start_ms: u64,
    /// Presentation end timestamp in milliseconds.
    pub end_ms: u64,
    /// Horizontal offset on the video canvas in pixels.
    pub x: u32,
    /// Vertical offset on the video canvas in pixels.
    pub y: u32,
    /// Width of the bitmap rectangle in pixels.
    pub width: u32,
    /// Height of the bitmap rectangle in pixels.
    pub height: u32,
    /// Reference video canvas width in pixels (`0` if unspecified).
    pub canvas_width: u32,
    /// Reference video canvas height in pixels (`0` if unspecified).
    pub canvas_height: u32,
    /// Packed 32-bit RGBA pixel data (`width * height * 4` bytes).
    pub rgba: Arc<[u8]>,
}

/// Wave-2-ready track-scoped subtitle event supporting text cues, bitmap cues,
/// clear-packet truncation, and initial track auto-selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackSubtitleEvent {
    /// A decoded text subtitle cue routed to `track_index`.
    TextCue {
        /// Target subtitle track index.
        track_index: usize,
        /// Decoded text subtitle cue.
        cue: crate::gui::subtitle_overlay::SubtitleCue,
    },
    /// A decoded rasterized RGBA bitmap subtitle cue routed to `track_index`.
    BitmapCue {
        /// Target subtitle track index.
        track_index: usize,
        /// Decoded bitmap subtitle cue.
        cue: SubtitleBitmapCue,
    },
    /// Truncates active cues on `track_index` at `at_ms`.
    ClearActive {
        /// Target subtitle track index.
        track_index: usize,
        /// Presentation timestamp in milliseconds at which active cues expire.
        at_ms: u64,
    },
    /// Selects the initial subtitle track chosen by auto-selection (`None` disables subtitles).
    AutoSelectTrack {
        /// Selected subtitle track index, or `None` for Off.
        track_index: Option<usize>,
    },
}

/// Coarse NAT behaviour classification derived from STUN probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatKind {
    /// Not yet probed, or probing produced no usable answer.
    Unknown,
    /// Host has a public address (no NAT in the path).
    Open,
    /// Endpoint-independent mapping: hole punching is expected to work.
    EndpointIndependent,
    /// Address/port-dependent (symmetric) mapping: hole punching is unlikely to work.
    Symmetric,
}

/// Why a NAT probe failed.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum NatProbeError {
    /// No STUN server answered before the timeout.
    #[error("no STUN server responded")]
    NoResponse,
    /// A STUN server answered with a malformed or unsupported message.
    #[error("malformed STUN response")]
    BadResponse,
    /// Local socket error while probing (OS error description).
    #[error("socket error: {0}")]
    Socket(String),
}

/// Why a party connection attempt failed.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum PartyFailReason {
    /// The host did not acknowledge the handshake in time.
    #[error("host did not respond")]
    HandshakeTimeout,
    /// Room password / authentication failed.
    #[error("authentication failed (wrong password)")]
    AuthFailed,
    /// Room has reached its maximum client capacity.
    #[error("room is full")]
    HostFull,
    /// Wire protocol version mismatch between client and host.
    #[error("incompatible protocol version")]
    VersionUnsupported,
    /// The host address could not be parsed or resolved.
    #[error("invalid host address")]
    InvalidAddress,
    /// The host stopped responding after a successful connection and retries ran out.
    #[error("host lost")]
    HostLost,
    /// The host has banned this peer's username or IP address from the room.
    #[error("you are banned from this room")]
    Banned,
    /// The host has locked the room against new joiners.
    #[error("room is locked by host")]
    RoomLocked,
    /// Local socket error (OS error description).
    #[error("socket error: {0}")]
    Socket(String),
}

/// Verified client-side connection state of the watch-party link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartyConnectionState {
    /// Handshake sent, waiting for the host acknowledgement.
    Connecting,
    /// Host acknowledged; the link is alive.
    Connected,
    /// Host went silent; retrying. `attempt` starts at 1.
    Reconnecting {
        /// 1-based retry attempt counter.
        attempt: u32,
    },
    /// Gave up; see `reason`.
    Failed {
        /// Cause of the failure.
        reason: PartyFailReason,
    },
    /// Cleanly closed (local leave or host Bye).
    Closed,
}

/// Events delivered from the background engine to the graphical UI thread.
#[derive(Debug, Clone)]
pub enum UiEvent {
    /// Result of a STUN / NAT probe started by [`crate::PlayerCommand::DetectPublicAddress`].
    NatReport {
        /// Classified NAT behaviour (`NatKind::Unknown` when `error` is set).
        kind: NatKind,
        /// Public endpoint as a `"ip:port"` string, if discovered.
        public_addr: Option<String>,
        /// Probe failure, if any.
        error: Option<NatProbeError>,
    },
    /// Client-side watch-party connection state changed.
    PartyConnectionState {
        /// The new state.
        state: PartyConnectionState,
    },
    /// A saved position exists for the loaded file; UI should offer to resume, answering with
    /// [`crate::PlayerCommand::ResumeAccept`] or [`crate::PlayerCommand::ResumeDecline`].
    ResumeAvailable {
        /// Saved playback position in milliseconds.
        pos_ms: u64,
        /// Media duration in milliseconds (`0` if unknown).
        duration_ms: u64,
    },
    /// Per-file aspect ratio restored by core when opening a file.
    AspectRatioRestored(String),
    /// New chat message to append to the sidebar chat history.
    NewChatRecord(ChatRecord),
    /// Updated list of watch-party room members.
    RoomMembersUpdated(Vec<RoomMember>),
    /// Playback unpause gate blocked notification with list of blocking usernames.
    UnpauseBlocked {
        /// List of usernames that are not ready or have not loaded media.
        unready_peers: Vec<String>,
        /// Descriptive alert message.
        message: String,
    },
    /// Notification that a newer version is available.
    UpdateAvailable {
        /// Latest version tag string.
        latest_version: String,
        /// Web URL to the GitHub release page.
        release_url: String,
        /// Direct download URL for the platform asset, if available.
        download_url: Option<String>,
    },
    /// Notification that an update check completed.
    UpdateChecked {
        /// Whether the local version is the latest.
        is_latest: bool,
        /// Current application version string.
        current_version: String,
    },
    /// Notification that an update check encountered an error.
    UpdateFailed {
        /// Error description message.
        error: String,
    },
    /// Transient HUD / OSD notification banner to display on the video viewport.
    HudNotification {
        /// Banner notification text to present.
        text: String,
        /// Instant when the notification was triggered.
        timestamp: Instant,
    },
    /// Notification that active audio track was selected or switched.
    AudioTrackSelected {
        /// Selected stream track identifier.
        track_id: u64,
        /// Human-readable track display name or metadata description.
        name: String,
    },
    /// Notification that active subtitle track was selected or switched.
    SubtitleTrackSelected {
        /// Selected subtitle track index (`None` when subtitles are disabled).
        track_index: Option<usize>,
        /// Human-readable track display name or "Off".
        name: String,
    },
    /// Notification that audio presentation delay was updated.
    AudioDelayChanged(i64),
    /// Notification that subtitle presentation delay was updated.
    SubtitleDelayChanged(i64),
    /// Discovered audio and subtitle track inventories for loaded media.
    TracksDiscovered {
        /// List of discovered audio track descriptions.
        audio_tracks: Vec<String>,
        /// List of discovered subtitle track descriptions.
        subtitle_tracks: Vec<String>,
    },
    /// Discovered subtitle track data with full parsed cues.
    SubtitleDataDiscovered(Vec<crate::gui::subtitle_overlay::SubtitleTrack>),
    /// Streaming subtitle cue dynamically demuxed from container bitstream, preserving inline
    /// [`crate::gui::subtitle_overlay::StyledSpan`] runs and optional ASS `\an1..9` alignment.
    SubtitleCueDemuxed(crate::gui::subtitle_overlay::SubtitleCue),
    /// Discovered audio streams with detailed channel, codec, and sample rate metadata.
    AudioDataDiscovered(Vec<crate::gui::dialogs::AudioTrackItem>),
    /// Discovered video stream metadata including resolution, codec, and timescale.
    VideoMetadataDiscovered(crate::gui::dialogs::VideoStreamMetadata),
    /// Floating emoji reaction arrived from a watch-party peer.
    FloatingReaction {
        /// Emoji string (e.g. "❤️", "😂", "🔥").
        emoji: String,
        /// Username of the sender.
        username: String,
    },
    /// UPnP port forwarding status update.
    UpnpStatusUpdated {
        /// Whether port mapping is active on router.
        is_mapped: bool,
        /// Public WAN IP address of the router, if discoverable.
        external_ip: Option<String>,
        /// Forwarded UDP port.
        port: u16,
        /// Diagnostic message or status.
        message: String,
    },
    /// Discovered container chapter markers.
    ChaptersDiscovered(Vec<syncverse_demux::MediaChapter>),
    /// Embedded album cover art bytes discovered for the loaded audio file.
    CoverArtDiscovered(Option<Arc<[u8]>>),
    /// Embedded container font attachments (e.g., MKV ASS TrueType/OpenType fonts)
    /// as `(filename, raw_font_bytes)` pairs for one-shot registration in `egui::FontDefinitions`.
    EmbeddedFontsDiscovered(Vec<(String, Arc<[u8]>)>),
    /// Persistent timeline bookmarks synchronized from [`syncverse_chat::ChatStore::bookmarks`].
    BookmarksUpdated(Vec<syncverse_chat::BookmarkEntry>),
    /// Live watch-party barrier unpause countdown and peer buffering telemetry.
    WatchPartyTelemetryUpdated {
        /// Active barrier unpause countdown: `(eta_ms, ready_peers, total_peers)`, or `None` if idle.
        barrier_countdown: Option<(u64, usize, usize)>,
        /// Usernames of peers currently stalling / buffering playback.
        buffering_peers: Vec<String>,
    },
    /// Playback reached the end of the loaded media (EOF).
    PlaybackEofReached,
    /// Active rasterized bitmap subtitle overlay (PGS / VobSub / DVB) to render directly on top
    /// of the video viewport rectangle, or `None` to clear the active bitmap subtitle.
    BitmapSubtitleOverlay(Option<crate::gui::subtitle_overlay::BitmapSubtitleOverlay>),
    /// Enumerated host audio output device names discovered on worker startup.
    AudioOutputDevicesDiscovered(Vec<String>),
    /// Host DJ-lock (host-only playback control) state changed for the active watch-party room.
    HostLockChanged(bool),
    /// Host room-lock state changed (`true` = locked against new joiners, `false` = unlocked).
    RoomLockChanged(bool),
    /// Shared watch-party room playlist queue (`0x0F`) updated from the host.
    ///
    /// Each tuple is `(title, duration_ms, found_locally)`.
    SharedPlaylistUpdated(Vec<(String, u64, bool)>),
    /// Active secondary (dual-subtitle) track selection changed (`None` disables dual subtitles).
    SecondarySubtitleTrackChanged(Option<usize>),
    /// Active secondary subtitle cues resolved at the current playback position for top-band rendering.
    SecondarySubtitleCues(Vec<crate::gui::subtitle_overlay::SubtitleCue>),
    /// Live ITU-R BS.1770 momentary loudness, sample peak, AGC gain, and active output audio format telemetry (~10 Hz).
    AudioTelemetryUpdated {
        /// Momentary loudness in LUFS (`-70.0..=0.0`).
        momentary_lufs: f32,
        /// Observed sample peak in dBFS (`-120.0..=0.0`).
        sample_peak_dbfs: f32,
        /// Active audio sample rate in Hz (e.g. `48_000`, `96_000`).
        sample_rate: u32,
        /// Active audio channel count (e.g. `1`, `2`, `6`, `8`).
        channels: u16,
        /// Live ITU-R BS.1770 Auto-Leveler (AGC) applied gain in dB (`-12.0..=+15.0`, `0.0` when Off).
        agc_gain_db: f32,
    },
    /// Live video hardware-decode backend and HW-to-system transfer telemetry (~4 Hz, emitted on change).
    VideoTelemetryUpdated {
        /// Active decoder backend label (e.g. `"VA-API"`, `"D3D11VA"`, `"Vulkan"`, `"CUDA"`, `"software"`).
        hwdec_backend: String,
        /// Rolling EMA hardware-to-system surface transfer latency in microseconds.
        hw_transfer_avg_us: u32,
    },
    /// Monotonic progress update (`0..=100`) emitted during a background smart clip export.
    ClipExportProgress {
        /// Completion percentage in `0..=100`.
        percent: u8,
        /// Whether the running export is using frame-accurate re-encoding (`true`) or lossless remux (`false`).
        frame_accurate: bool,
    },
    /// Completion, cancellation, or failure notice for a background smart clip export.
    ClipExportFinished {
        /// Output clip file path when export succeeded.
        output_path: Option<String>,
        /// Error message when export failed.
        error: Option<String>,
        /// `true` if the export was cooperatively cancelled by the user.
        cancelled: bool,
    },
    /// Complete remote update metadata including optional `SHA256SUMS.txt` manifest URL and digest.
    UpdateInfoDiscovered(crate::gui::updater::UpdateInfo),
    /// Active external audio sidecar track or auto-discovered sibling external audio tracks changed.
    ExternalAudioChanged {
        /// Human-readable display label of the currently active external audio track, or `None`
        /// when embedded container audio is active.
        active_label: Option<String>,
        /// Auto-discovered sibling external audio tracks `(path, label)` adjacent to the opened media.
        discovered: Vec<(std::path::PathBuf, String)>,
    },
    /// Real-time 32-band FFT audio spectrum snapshot emitted at ~30 Hz max while visualizer is active.
    AudioSpectrumUpdated(syncverse_codecs::SpectrumSnapshot),
    /// Emitted when solo playback transitions seamlessly to a preloaded next track at EOF
    /// without resetting the audio sink or pausing playback.
    GaplessTrackTransitioned {
        /// File path of the newly active track.
        path: std::path::PathBuf,
        /// Duration of the newly active track in milliseconds.
        duration_ms: u64,
        /// Display title of the newly active track.
        title: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ui_event_hud_and_tracks() {
        let now = Instant::now();
        let hud_ev = UiEvent::HudNotification {
            text: "Audio: Track 1/2".to_string(),
            timestamp: now,
        };
        if let UiEvent::HudNotification { text, timestamp } = hud_ev.clone() {
            assert_eq!(text, "Audio: Track 1/2");
            assert_eq!(timestamp, now);
        } else {
            panic!("Expected HudNotification");
        }

        let audio_ev = UiEvent::AudioTrackSelected {
            track_id: 1,
            name: "English (AAC 2ch)".to_string(),
        };
        let sub_ev = UiEvent::SubtitleTrackSelected {
            track_index: Some(0),
            name: "English (.srt)".to_string(),
        };
        let sub_off = UiEvent::SubtitleTrackSelected {
            track_index: None,
            name: "Off".to_string(),
        };
        let audio_delay = UiEvent::AudioDelayChanged(-50);
        let sub_delay = UiEvent::SubtitleDelayChanged(50);
        let tracks_disc = UiEvent::TracksDiscovered {
            audio_tracks: vec!["English (AAC)".to_string()],
            subtitle_tracks: vec!["English (.srt)".to_string()],
        };

        let sub_data = UiEvent::SubtitleDataDiscovered(vec![
            crate::gui::subtitle_overlay::SubtitleTrack::new(
                0,
                "English",
                Some("en".to_string()),
                vec![crate::gui::subtitle_overlay::SubtitleCue::new(100, 500, "Test")],
            ),
        ]);
        let sub_cue = UiEvent::SubtitleCueDemuxed(
            crate::gui::subtitle_overlay::SubtitleCue::new(600, 1200, "Streamed")
                .with_alignment(Some(8))
                .with_style_spans(vec![crate::gui::subtitle_overlay::StyledSpan {
                    text: "Streamed".to_string(),
                    bold: true,
                    italic: false,
                    underline: true,
                    color: Some([255, 255, 0, 255]),
                }]),
        );

        let audio_data = UiEvent::AudioDataDiscovered(vec![crate::gui::dialogs::AudioTrackItem::new(
            0,
            "English",
            "aac",
        )]);
        let video_meta = UiEvent::VideoMetadataDiscovered(crate::gui::dialogs::VideoStreamMetadata::default());

        assert!(matches!(audio_ev, UiEvent::AudioTrackSelected { track_id: 1, .. }));
        assert!(matches!(sub_ev, UiEvent::SubtitleTrackSelected { track_index: Some(0), .. }));
        assert!(matches!(sub_off, UiEvent::SubtitleTrackSelected { track_index: None, .. }));
        assert!(matches!(audio_delay, UiEvent::AudioDelayChanged(-50)));
        assert!(matches!(sub_delay, UiEvent::SubtitleDelayChanged(50)));
        assert!(matches!(tracks_disc, UiEvent::TracksDiscovered { .. }));
        assert!(matches!(sub_data, UiEvent::SubtitleDataDiscovered(..)));
        assert!(matches!(audio_data, UiEvent::AudioDataDiscovered(..)));
        assert!(matches!(video_meta, UiEvent::VideoMetadataDiscovered(..)));
        assert!(matches!(sub_cue, UiEvent::SubtitleCueDemuxed(..)));
    }

    #[test]
    fn test_wave2_track_subtitle_event_types() {
        let bmp = SubtitleBitmapCue {
            start_ms: 1000,
            end_ms: 4000,
            x: 100,
            y: 800,
            width: 2,
            height: 2,
            canvas_width: 1920,
            canvas_height: 1080,
            rgba: Arc::from([255u8; 16]),
        };

        let text_ev = TrackSubtitleEvent::TextCue {
            track_index: 0,
            cue: crate::gui::subtitle_overlay::SubtitleCue::new(500, 1500, "Line"),
        };
        let bmp_ev = TrackSubtitleEvent::BitmapCue {
            track_index: 1,
            cue: bmp.clone(),
        };
        let clear_ev = TrackSubtitleEvent::ClearActive {
            track_index: 1,
            at_ms: 2500,
        };
        let auto_ev = TrackSubtitleEvent::AutoSelectTrack {
            track_index: Some(0),
        };

        assert!(matches!(text_ev, TrackSubtitleEvent::TextCue { track_index: 0, .. }));
        assert!(matches!(bmp_ev, TrackSubtitleEvent::BitmapCue { track_index: 1, .. }));
        assert!(matches!(clear_ev, TrackSubtitleEvent::ClearActive { track_index: 1, at_ms: 2500 }));
        assert!(matches!(auto_ev, TrackSubtitleEvent::AutoSelectTrack { track_index: Some(0) }));
    }
}
