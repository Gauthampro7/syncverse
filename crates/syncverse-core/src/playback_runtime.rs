//! Desktop playback runtime and background media decoding worker.
//!
//! Spawns a dedicated playback coordinator thread that handles commands from the desktop GUI
//! (`PlayerCommand`), demuxes containers with `UniversalDemuxer`, decodes video frames into
//! the SPSC ring buffer for GPU viewport rendering, streams normalized audio to `AutoAudioSink`
//! over a decoupled asynchronous channel, and publishes atomic UI snapshots to `TripleBufferSnapshotExchange`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use syncverse_chat::{
    commands::{
        parse_clip_frame_accurate, parse_dj_command, parse_export_command,
        parse_moderation_or_export_command, parse_poll_close_command, parse_transfer_host_command,
        parse_vote_command, DjCommand, ModerationOrExportCommand,
    },
    export_chat_to_path, format_help, format_sync_status_report, format_timecode, ActivePoll,
    BookmarkEntry, ChatDeduplicator, ChatError, ChatExportFormat, ChatLogStorage, ChatRecord,
    ChatStore, ClearReport, CompactionPolicy, DispatchAction, ExportFormat, ParsedSlashCommand,
    RoomAnnouncement, SearchResult, SlashCommandDispatcher, SlashCommandParser, SyncDiagnostics,
};
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::audio::dsp::NightModeProcessor;
use syncverse_codecs::audio::{
    compute_replay_gain_linear, AudioOutputMode, AudioSpectrumAnalyzer, DynamicLoudnessLeveler,
    LinearResampler, LoudnessNormalizerConfig, LoudnessTarget, MomentaryLoudnessMeter,
    ReplayGainMetadata, ReplayGainMode, SpectrumSnapshot, StereoSpatializer, WsolaTimeStretcher,
    WSOLA_MIN_SPEED,
};
use syncverse_codecs::frame::{PlanarFramePool, RgbaFramePool};
use syncverse_codecs::hwaccel::{HwdecConfig, HwdecPolicy};
use syncverse_codecs::{
    apply_gain, export_smart_clip, true_peak_limit_sample, ClipExportError, ClipExportMode,
    ClipExportOptions, UniversalAudioDecoder, UniversalVideoDecoder, VideoFramePlanar,
    VideoFrameRGBA,
};
use syncverse_common::subtitles::{
    normalize_lang_tag, select_initial_subtitle_track_by_langs, SubtitleSource,
    SubtitleTrack as CommonSubtitleTrack, SubtitleTrackCandidate,
};
use syncverse_common::userdata::{keys, FileKey, Settings, UserDirs};
use syncverse_demux::{
    is_network_stream_url, validate_stream_url, DemuxPacket, Demuxer, RawPacketMeta,
    ReplayGainTags, TrackInfo, TrackType, UniversalDemuxer,
};
use syncverse_sync::client::{
    ClientConnectionState, CloseReason, ConnectFailReason, ConnectionEvent,
};
use syncverse_sync::migration::{
    elect_next_host, DirectRelayRacer, HostCandidate, HostMigrationPlan, HostMigrationReason,
    MigrationTimelineSnapshot, PathKind, RacerAction,
};
use syncverse_sync::nat::KeepAlive;
use syncverse_sync::wire::{HelloStatus, ModerationAction};
use syncverse_sync::{
    bind_dual_stack_udp, probe_failure, room_token_from_room_with_secret, spawn_upnp_mapping,
    ClientNode, HostServer, LanBeaconPacket, LanRoomAnnouncer, MediaFingerprint, NatMapping,
    NatMux, PacketPayload, PeerControlAction, PeerStatusPayload, PlaylistStatePayload,
    PollStatePayload, ProbeFailure, PunchConfig, PunchOutcome, ReaderGuard, RoomCryptoSession,
    RoomState, SharedPlaylistItem, StunConfig, SyncError, DEFAULT_ANNOUNCE_INTERVAL,
    DEFAULT_STUN_SERVERS, KEEPALIVE_INTERVAL,
};
use syncverse_ui::event::{NatKind, NatProbeError, PartyConnectionState, PartyFailReason};
use syncverse_ui::gui::sidebar::extract_basename;
use syncverse_ui::{
    evaluate_file_match, FileMatchStatus, PlayerCommand, PlayerUiSnapshot, RoomMember,
    TripleBufferSnapshotExchange, UiEvent, PLAYBACK_STATE_BUFFERING, PLAYBACK_STATE_PAUSED,
    PLAYBACK_STATE_PLAYING, PLAYBACK_STATE_SEEKING, SNAPSHOT_FLAG_FORCE_PLAY,
    SNAPSHOT_FLAG_GATE_BLOCKED, SNAPSHOT_FLAG_HAS_MISMATCH, SNAPSHOT_FLAG_LIVE_STREAM,
    SNAPSHOT_FLAG_LOCAL_READY, SNAPSHOT_FLAG_LOOP_ENABLED, SNAPSHOT_FLAG_MUTED,
};

use crate::audio_sink::{create_default_audio_sink, list_output_device_names, AudioSink};
use crate::error::CoreError;
use crate::frame_step::{
    estimate_frame_ms, plan_step_for_role, PtsHistory, StepError, StepPlan, StepRole,
    CLIENT_STEP_DISABLED_HUD,
};
use crate::resume::{FileMemory, ResumeDecision, ResumePolicy, ResumeTracker};
use crate::subtitle_runtime::{
    build_embedded_subtitle_decoders, choose_initial_subtitle_track,
    composite_active_bitmap_subtitle, extract_active_bitmap_subtitle,
    find_exact_stem_sidecar_languages, process_embedded_subtitle_packet,
    resolve_active_subtitle_cues, to_ui_subtitle_tracks, BitmapOverlayKey,
    EmbeddedSubtitleDecoderEntry,
};
use crate::sync_runtime::{
    broadcast_chat_announcement, broadcast_host_room_state, broadcast_local_peer_status,
    current_room_sequence, get_sender_name, poll_host_upnp_status, send_client_peer_control,
    WatchPartyRole,
};
use crate::sync_worker::resolve_socket_addr_prefer_ipv4;

/// Capacity of the lock-free SPSC decoded video frame ring buffer (8 frames).
///
/// Paired with auto-recycling [`RgbaFramePool`] buffers, an 8-frame ring cuts peak
/// uncompressed RGBA RAM footprint by ~75% versus 32 frames while keeping >130ms of
/// headroom at 60fps and >330ms at 24fps.
pub const VIDEO_RING_CAPACITY: usize = 8;

/// Speed deviation threshold beyond which pitch-preserving [`WsolaTimeStretcher`] activates.
///
/// Subtle +/-4% watch-party PLL micro-speed steering stays on zero-latency linear resampling,
/// while user playback speed selections (`0.5x`, `1.25x`, `1.5x`, `2.0x`, etc.) preserve pitch.
pub const WSOLA_ACTIVATION_THRESHOLD: f64 = 0.05;

/// Maximum number of recent persisted chat records replayed into the desktop sidebar on startup.
const MAX_RESTORED_CHAT_HISTORY: usize = 50;

/// Duration the video ring must remain starved while playing before `PLAYBACK_STATE_BUFFERING`
/// is emitted, avoiding transient single-frame handoff flicker.
const VIDEO_BUFFERING_STARVATION_MS: u64 = 50;

/// Bounded backtrack window (in milliseconds) scanned on the active embedded subtitle stream
/// during random-access seeks so cues straddling the seek point appear immediately.
const SUBTITLE_SEEK_BACKTRACK_MS: u64 = 10_000;

/// Minimum interval between throttled CPAL hot-unplug reopen probes in [`run_audio_sink_worker`].
const AUDIO_REOPEN_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// Default UDP port used when hosting watch parties or probing pre-host STUN reachability.
pub const DEFAULT_WATCH_PARTY_PORT: u16 = 18242;

/// Maximum number of queued PCM audio chunks buffered in the audio worker before oldest chunks
/// are dropped to bound memory and latency under stall/burst conditions.
pub const MAX_PENDING_AUDIO_CHUNKS: usize = 64;

/// Computes the adaptive idle `recv_timeout` budget for the playback worker loop.
///
/// Replaces unconditional 250–1000 Hz `thread::sleep` polling with event-driven waits:
/// - Active watch party: `2 ms` (keeps NTP/UDP/barrier polling sub-2 ms jitter).
/// - Solo playing (ring full or EOF): `4 ms` (keeps frame delivery and EOF detection crisp).
/// - Solo paused with a loaded file: `16 ms` (~60 Hz telemetry/resume tick ceiling).
/// - Solo idle with no file loaded: `100 ms` (near-zero idle CPU/battery; instant command wakeup).
#[inline]
pub fn compute_playback_idle_timeout(
    is_playing: bool,
    has_session: bool,
    in_party: bool,
) -> Duration {
    if in_party {
        Duration::from_millis(2)
    } else if is_playing {
        Duration::from_millis(4)
    } else if has_session {
        Duration::from_millis(16)
    } else {
        Duration::from_millis(100)
    }
}

/// Parses a persisted ReplayGain mode string (`"off"`, `"track"`, or `"album"`) into a
/// [`ReplayGainMode`], defaulting to [`ReplayGainMode::Track`] when unset or unrecognized.
#[inline]
pub fn parse_replay_gain_mode(mode: &str) -> ReplayGainMode {
    match mode.trim().to_ascii_lowercase().as_str() {
        "off" => ReplayGainMode::Off,
        "album" => ReplayGainMode::Album,
        _ => ReplayGainMode::Track,
    }
}

/// Selects the preferred audio track index from `tracks` according to an ordered list of
/// ISO 639-1 / ISO 639-2 language codes (e.g., `["jpn", "ja", "eng", "en"]`).
///
/// Priority order:
/// 1. For each preferred language in order: first matching track with `is_default == true`,
///    otherwise the first matching track of that language.
/// 2. Fallback when no preferred language matches (or `preferred_langs` is empty): first
///    track with `is_default == true`, otherwise index `0` (first track).
///
/// Returns `None` only when `tracks` is empty.
pub fn select_preferred_audio_track(
    tracks: &[TrackInfo],
    preferred_langs: &[String],
) -> Option<usize> {
    if tracks.is_empty() {
        return None;
    }

    for pref in preferred_langs {
        let pref_norm = normalize_lang_tag(pref);
        if pref_norm.is_empty() {
            continue;
        }
        if let Some(idx) = tracks.iter().position(|t| {
            t.is_default
                && t.language
                    .as_deref()
                    .map(normalize_lang_tag)
                    .is_some_and(|l| l == pref_norm)
        }) {
            return Some(idx);
        }
        if let Some(idx) = tracks.iter().position(|t| {
            t.language
                .as_deref()
                .map(normalize_lang_tag)
                .is_some_and(|l| l == pref_norm)
        }) {
            return Some(idx);
        }
    }

    tracks
        .iter()
        .position(|t| t.is_default)
        .or(Some(0))
}

/// Runs initial subtitle track selection honoring an ordered list of preferred language codes.
fn choose_initial_subtitle_track_with_prefs(
    tracks: &[CommonSubtitleTrack],
    embedded_flags: &[(bool, bool)],
    has_exact_stem_external: bool,
    preferred_langs: &[String],
) -> Option<usize> {
    if preferred_langs.is_empty() {
        return choose_initial_subtitle_track(
            tracks,
            embedded_flags,
            has_exact_stem_external,
            None,
        );
    }

    let mut candidates = Vec::with_capacity(tracks.len());
    let mut assigned_exact_external = false;
    for (index, track) in tracks.iter().enumerate() {
        let is_external = track.source == SubtitleSource::External;
        let (is_forced, is_default) = if is_external {
            (false, false)
        } else {
            embedded_flags.get(index).copied().unwrap_or((false, false))
        };
        let exact_stem_match = if is_external
            && has_exact_stem_external
            && !assigned_exact_external
            && track.title == "External Subtitle"
        {
            assigned_exact_external = true;
            true
        } else {
            false
        };
        candidates.push(SubtitleTrackCandidate {
            index,
            is_external,
            is_forced,
            is_default,
            language: track.language.clone(),
            exact_stem_match,
        });
    }

    select_initial_subtitle_track_by_langs(&candidates, preferred_langs)
}

enum ChatIoJob {
    Append(ChatRecord),
    Rewrite(Vec<ChatRecord>),
    Flush(Sender<()>),
}

/// Asynchronous persistence wrapper around [`ChatStore`] that keeps in-memory
/// `InvertedIndexFts` / `records` updates synchronous while offloading `syncplay_chat.bin`
/// disk `append` + `sync_data()` and `/clear` compaction onto a lightweight `"syncverse-chat-io"`
/// background worker thread that drains cleanly on [`Drop`].
pub struct AsyncChatStore {
    inner: ChatStore,
    io_tx: Option<Sender<ChatIoJob>>,
    io_handle: Option<thread::JoinHandle<()>>,
}

impl AsyncChatStore {
    /// Creates an in-memory chat store with no background disk writer.
    pub fn new_in_memory() -> Self {
        Self {
            inner: ChatStore::new_in_memory(),
            io_tx: None,
            io_handle: None,
        }
    }

    /// Opens `path`, recovers and auto-compacts persisted chat records via
    /// [`ChatStore::open_with_policy`] using [`CompactionPolicy::default()`], and spawns the
    /// `"syncverse-chat-io"` background thread to handle future disk writes.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ChatError> {
        let path_ref = path.as_ref();
        let recovered_store = ChatStore::open_with_policy(path_ref, CompactionPolicy::default())?;
        let recovered = recovered_store.records().to_vec();
        drop(recovered_store);

        let mut storage = ChatLogStorage::open(path_ref)?;

        let mut inner = ChatStore::new_in_memory();
        for rec in &recovered {
            let _ = inner.append(rec);
        }

        let (tx, rx) = channel::<ChatIoJob>();
        let handle = thread::Builder::new()
            .name("syncverse-chat-io".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    match job {
                        ChatIoJob::Append(rec) => {
                            let _ = storage.append(&rec);
                        }
                        ChatIoJob::Rewrite(records) => {
                            let _ = storage.rewrite(&records);
                        }
                        ChatIoJob::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            })
            .ok();

        Ok(Self {
            inner,
            io_tx: if handle.is_some() { Some(tx) } else { None },
            io_handle: handle,
        })
    }

    /// Synchronously indexes `record` in memory and enqueues its binary-log disk append on
    /// the background I/O thread without stalling the caller.
    pub fn append(&mut self, record: &ChatRecord) -> Result<u64, ChatError> {
        let pos = self.inner.append(record)?;
        if let Some(ref tx) = self.io_tx {
            let _ = tx.send(ChatIoJob::Append(record.clone()));
        }
        Ok(pos)
    }

    /// Deduplicates `record`, synchronously indexes fresh records in memory, and enqueues
    /// disk persistence on the background I/O thread.
    pub fn append_deduplicated(
        &mut self,
        record: &ChatRecord,
        dedup: &mut ChatDeduplicator,
    ) -> Result<Option<u64>, ChatError> {
        let res = self.inner.append_deduplicated(record, dedup)?;
        if res.is_some() {
            if let Some(ref tx) = self.io_tx {
                let _ = tx.send(ChatIoJob::Append(record.clone()));
            }
        }
        Ok(res)
    }

    /// Applies a `/clear` command synchronously to the in-memory index and enqueues log
    /// compaction on the background I/O thread.
    pub fn apply_clear_command(&mut self, input: &str) -> Result<ClearReport, ChatError> {
        let report = self.inner.apply_clear_command(input)?;
        if let Some(ref tx) = self.io_tx {
            let _ = tx.send(ChatIoJob::Rewrite(self.inner.records().to_vec()));
        }
        Ok(report)
    }

    /// Blocks until all previously enqueued disk writes have completed on the background thread.
    pub fn flush_pending_io(&self) {
        if let Some(ref tx) = self.io_tx {
            let (ack_tx, ack_rx) = channel();
            if tx.send(ChatIoJob::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv();
            }
        }
    }

    /// Returns all currently indexed chat records.
    pub fn records(&self) -> &[ChatRecord] {
        self.inner.records()
    }

    /// Returns the number of indexed chat records.
    pub fn record_count(&self) -> usize {
        self.inner.record_count()
    }

    /// Returns all live timeline bookmarks sorted chronologically.
    pub fn bookmarks(&self) -> Vec<BookmarkEntry> {
        self.inner.bookmarks()
    }

    /// Returns live timeline bookmarks scoped to the specified 32-byte SHA-256 `media_hash`.
    pub fn bookmarks_for_media(&self, media_hash: [u8; 32]) -> Vec<BookmarkEntry> {
        self.inner.bookmarks_for_media(media_hash)
    }

    /// Executes a synchronous full-text search against the in-memory inverted index.
    pub fn search(&self, query: &str) -> Vec<SearchResult> {
        self.inner.search(query)
    }

    /// Exports chat history to `path` in `format`.
    pub fn export_to_path(&self, path: &Path, format: ExportFormat) -> Result<usize, ChatError> {
        self.inner.export_to_path(path, format)
    }

    /// Read-only access to the slash-command dispatcher.
    pub fn dispatcher(&self) -> &SlashCommandDispatcher {
        self.inner.dispatcher()
    }

    /// Mutable access to the slash-command dispatcher.
    pub fn dispatcher_mut(&mut self) -> &mut SlashCommandDispatcher {
        self.inner.dispatcher_mut()
    }
}

impl Drop for AsyncChatStore {
    fn drop(&mut self) {
        self.io_tx.take();
        if let Some(handle) = self.io_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Computes the linear ReplayGain / EBU R128 loudness normalization multiplier from optional
/// track-level and container-level [`ReplayGainTags`].
///
/// Prefers track-level fields over container-level fields, applies [`compute_replay_gain_linear`]
/// under `mode`, and returns unity (`1.0`) when no loudness tags are present or `mode` is `Off`.
pub fn compute_session_replay_gain_linear(
    track_tags: Option<&ReplayGainTags>,
    container_tags: Option<&ReplayGainTags>,
    mode: ReplayGainMode,
) -> f32 {
    if mode == ReplayGainMode::Off {
        return 1.0;
    }
    let meta = ReplayGainMetadata {
        track_gain_db: track_tags
            .and_then(|t| t.track_gain_db)
            .or_else(|| container_tags.and_then(|c| c.track_gain_db)),
        track_peak: track_tags
            .and_then(|t| t.track_peak)
            .or_else(|| container_tags.and_then(|c| c.track_peak)),
        album_gain_db: track_tags
            .and_then(|t| t.album_gain_db)
            .or_else(|| container_tags.and_then(|c| c.album_gain_db)),
        album_peak: track_tags
            .and_then(|t| t.album_peak)
            .or_else(|| container_tags.and_then(|c| c.album_peak)),
        r128_track_gain_db: track_tags
            .and_then(|t| t.r128_track_gain_db)
            .or_else(|| container_tags.and_then(|c| c.r128_track_gain_db)),
        r128_album_gain_db: track_tags
            .and_then(|t| t.r128_album_gain_db)
            .or_else(|| container_tags.and_then(|c| c.r128_album_gain_db)),
    };
    if !meta.has_any_gain() {
        return 1.0;
    }
    let cfg = LoudnessNormalizerConfig {
        mode,
        ..LoudnessNormalizerConfig::default()
    };
    compute_replay_gain_linear(&meta, &cfg)
}

/// Returns `true` when `speed` deviates enough from `1.0x` to engage pitch-preserving
/// [`WsolaTimeStretcher`] instead of low-latency linear resampling.
#[inline]
pub fn should_use_wsola(speed: f64) -> bool {
    speed.is_finite()
        && speed >= WSOLA_MIN_SPEED
        && (speed - 1.0).abs() > WSOLA_ACTIVATION_THRESHOLD + 1e-9
}

/// Maps the active [`MasterClock`] state and video-ring starvation flag to the low-byte
/// `PlayerUiSnapshot::playback_state` code (`PAUSED=0`, `PLAYING=1`, `SEEKING=2`, `BUFFERING=3`).
#[inline]
pub fn resolve_snapshot_playback_state(clock_state: PlaybackState, is_video_buffering: bool) -> u64 {
    match clock_state {
        PlaybackState::Seeking => PLAYBACK_STATE_SEEKING,
        PlaybackState::Buffering => PLAYBACK_STATE_BUFFERING,
        PlaybackState::Playing if is_video_buffering => PLAYBACK_STATE_BUFFERING,
        PlaybackState::Playing => PLAYBACK_STATE_PLAYING,
        PlaybackState::Paused => PLAYBACK_STATE_PAUSED,
    }
}

/// Clamps a remote `Seek` or `RoomState` hard-seek target timestamp to
/// `duration_ms.saturating_sub(1)` when `duration_ms > 0`.
///
/// Prevents a watch-party client holding a slightly shorter media cut from entering an
/// infinite EOF seek loop when the Host's timeline advances past the client's container duration.
#[inline]
pub fn clamp_remote_seek_target(target_ms: u64, duration_ms: u64) -> u64 {
    if duration_ms > 0 {
        target_ms.min(duration_ms.saturating_sub(1))
    } else {
        target_ms
    }
}

/// Computes the Host's live media presentation timestamp when a late-joining client opens
/// media after receiving a [`RoomState`].
///
/// When playback is active and at least one NTP clock-offset sample has been accepted,
/// extrapolates forward using [`RoomState::compute_target_media_pts`]; otherwise returns
/// `room_state.tau_ref_media_ms` directly to avoid subtracting an uncalibrated epoch delta.
#[inline]
pub fn compute_client_open_target_ms(client: &ClientNode, room_state: &RoomState) -> u64 {
    if !room_state.is_paused && client.ntp_accepted_count() >= 1 {
        let theta_hat = client.filtered_offset_nanos().unwrap_or(0.0);
        room_state.compute_target_media_pts(client.current_local_nanos(), theta_hat)
    } else {
        room_state.tau_ref_media_ms
    }
}

/// Action to execute when playback reaches end-of-file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EofAction {
    /// Loop back to start (`0 ms`) and continue playing.
    LoopToStart,
    /// Pause playback and emit [`UiEvent::PlaybackEofReached`] (enabling playlist auto-advance / repeat).
    PauseAndNotifyUi,
    /// Watch-party client reached EOF: pause locally without looping or auto-advancing playlist.
    PauseOnlyForPartyClient,
}

/// Evaluates whether playback has reached end-of-file without cutting off buffered video frames.
///
/// - For streams with unknown container duration (`duration_ms == 0`, e.g. MPEG-TS or unindexed
///   MKV), EOF is reached once the demuxer reports `demux_eof_reached` AND all queued video frames
///   (`video_ring` and `overflow_frame`) have drained.
/// - For streams with known duration (`duration_ms > 0`), EOF is reached once `current_pts_ms >=
///   duration_ms` AND either the session has no video track or all buffered video frames have
///   drained, avoiding premature cutoff when container headers slightly under-report duration.
#[inline]
pub fn is_playback_eof_reached(
    duration_ms: u64,
    current_pts_ms: f64,
    demux_eof_reached: bool,
    has_video_track: bool,
    video_ring_empty: bool,
    has_overflow_frame: bool,
) -> bool {
    let frames_drained = !has_video_track || (video_ring_empty && !has_overflow_frame);
    if duration_ms == 0 {
        demux_eof_reached && frames_drained
    } else {
        current_pts_ms >= duration_ms as f64 && frames_drained
    }
}

/// Decides the EOF action based on watch-party client role and repeat-loop state.
///
/// Watch-party clients must never independently loop or advance the playlist; the Host controls
/// timeline transitions and media switching.
#[inline]
pub fn resolve_eof_action(is_party_client: bool, is_loop_enabled: bool) -> EofAction {
    if is_party_client {
        EofAction::PauseOnlyForPartyClient
    } else if is_loop_enabled {
        EofAction::LoopToStart
    } else {
        EofAction::PauseAndNotifyUi
    }
}

/// Coalesces redundant queued [`PlayerCommand::OpenFile`] and [`PlayerCommand::Seek`] commands
/// in a single drained worker batch.
///
/// - When multiple `OpenFile` commands are queued in the same batch, only the latest `OpenFile`
///   is retained so rapid playlist skips never decode intermediate files.
/// - Any `Seek` queued prior to a later `OpenFile` or superseded by a later `Seek` is skipped.
pub fn coalesce_command_batch(batch: Vec<PlayerCommand>) -> Vec<PlayerCommand> {
    let last_open_index = batch
        .iter()
        .rposition(|cmd| matches!(cmd, PlayerCommand::OpenFile(_)));
    let last_seek_index = batch
        .iter()
        .rposition(|cmd| matches!(cmd, PlayerCommand::Seek(_)));

    batch
        .into_iter()
        .enumerate()
        .filter(|(idx, cmd)| match cmd {
            PlayerCommand::OpenFile(_) => Some(*idx) == last_open_index,
            PlayerCommand::Seek(_) => {
                Some(*idx) == last_seek_index && last_open_index.is_none_or(|open_i| *idx > open_i)
            }
            _ => true,
        })
        .map(|(_, cmd)| cmd)
        .collect()
}

/// Returns whether a host-tracked remote peer is effectively ready for the unpause gate,
/// accounting for peers whose readiness was invalidated when the host opened a new file.
#[inline]
pub fn is_host_peer_effectively_ready(
    addr: &SocketAddr,
    client_has_media: bool,
    client_is_user_ready: bool,
    peers_awaiting_reconfirm: &HashSet<SocketAddr>,
) -> bool {
    client_has_media && client_is_user_ready && !peers_awaiting_reconfirm.contains(addr)
}

/// Binds a temporary dual-stack UDP socket for standalone pre-host STUN discovery (trying
/// `preferred_port` first when non-zero, falling back to an ephemeral dual-stack port), wraps it
/// in a [`NatMux`], and starts its background reader thread via [`NatMux::spawn_reader`] so STUN
/// replies are actually read instead of timing out.
///
/// Hold the returned [`ReaderGuard`] alive for the duration of STUN probing; dropping it cleanly
/// stops the reader thread.
pub fn create_pre_host_stun_mux(preferred_port: Option<u16>) -> std::io::Result<(NatMux, ReaderGuard)> {
    let sock = match preferred_port.filter(|&p| p != 0) {
        Some(port) => bind_dual_stack_udp(port).or_else(|_| bind_dual_stack_udp(0))?,
        None => bind_dual_stack_udp(0)?,
    };
    let mux = NatMux::from_socket(&sock)?;
    let reader = mux.spawn_reader()?;
    Ok((mux, reader))
}

/// Binds a promoted [`HostServer`] during watch-party host migration, trying the departing
/// client's local UDP port first (after the client socket has been dropped) so migrating peers
/// targeting `observed_addr` reach the new host, then falling back to `fallback_port` and
/// finally an OS-assigned ephemeral dual-stack port.
pub fn bind_promoted_host_server(
    client_local_port: Option<u16>,
    fallback_port: u16,
) -> Result<HostServer, SyncError> {
    let mut candidates = Vec::with_capacity(2);
    if let Some(p) = client_local_port.filter(|&p| p != 0) {
        candidates.push(p);
    }
    if fallback_port != 0 && !candidates.contains(&fallback_port) {
        candidates.push(fallback_port);
    }
    for port in candidates {
        let res = HostServer::bind_dual_stack(port);
        if res.is_ok() {
            return res;
        }
    }
    HostServer::bind_dual_stack(0)
}

/// Result of evaluating deterministic host succession after [`ConnectFailReason::HostLost`].
#[derive(Debug, Clone, PartialEq)]
pub enum HostLostDecision {
    /// Local peer was elected as the next host and at least one other surviving peer exists.
    PromoteToHost {
        /// Deterministic ordered succession plan built for this failover.
        plan: HostMigrationPlan,
        /// Authoritative timeline snapshot to seed [`HostServer::seed_from_migration`].
        timeline: MigrationTimelineSnapshot,
    },
    /// Another surviving peer won the election and has a known host-observed UDP endpoint.
    ReconnectToNewHost {
        /// Observed UDP endpoint of the newly elected host.
        new_host_addr: SocketAddr,
        /// Human-readable display name of the newly elected host.
        new_host_name: String,
    },
    /// Local peer should fall back cleanly to standalone solo playback.
    FallbackToSolo {
        /// Concise user-facing status message explaining the fallback.
        reason_message: String,
    },
}

/// Evaluates deterministic watch-party host migration on [`ConnectFailReason::HostLost`]
/// using [`elect_next_host`] and [`HostMigrationPlan`].
///
/// Builds remote candidates from `peer_statuses` via [`HostCandidate::from_peer_status`]
/// (excluding outgoing host `client_id == 0`) plus the local peer. Returns:
/// - [`HostLostDecision::PromoteToHost`] when at least one other surviving peer exists and the
///   local peer wins the deterministic election.
/// - [`HostLostDecision::ReconnectToNewHost`] when another peer wins and carries a known
///   `observed_addr`.
/// - [`HostLostDecision::FallbackToSolo`] when no other peers remain or the elected successor
///   has no known endpoint address.
pub fn evaluate_host_lost_migration(
    local_client_id: u32,
    local_username: &str,
    local_addr: Option<SocketAddr>,
    local_has_media: bool,
    peer_statuses: &HashMap<u32, PeerStatusPayload>,
    previous_host_epoch: Option<u32>,
    timeline: MigrationTimelineSnapshot,
) -> HostLostDecision {
    evaluate_host_lost_migration_with_metrics(
        local_client_id,
        local_username,
        local_addr,
        local_has_media,
        0,
        NatMapping::Unknown,
        peer_statuses,
        previous_host_epoch,
        timeline,
    )
}

/// Evaluates deterministic watch-party host migration on [`ConnectFailReason::HostLost`] with
/// explicit local RTT and NAT mapping measurements for fair comparison against remote peers.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_host_lost_migration_with_metrics(
    local_client_id: u32,
    local_username: &str,
    local_addr: Option<SocketAddr>,
    local_has_media: bool,
    local_rtt_ms: u64,
    local_nat_mapping: NatMapping,
    peer_statuses: &HashMap<u32, PeerStatusPayload>,
    previous_host_epoch: Option<u32>,
    timeline: MigrationTimelineSnapshot,
) -> HostLostDecision {
    let mut candidates: Vec<HostCandidate> = Vec::with_capacity(peer_statuses.len().saturating_add(1));
    let mut other_peers = 0usize;

    for status in peer_statuses.values() {
        if status.client_id != 0 && status.client_id != local_client_id {
            other_peers += 1;
            let mut candidate = HostCandidate::from_peer_status(status);
            // Legacy/un-relayed PeerStatusPayload::with_hash carries all-zero migration fields;
            // normalize those to Unknown so they do not falsely outrank peers with real tiers.
            if status.observed_addr.is_none() && status.rtt_ms == 0 && status.nat_tier == 0 {
                candidate.nat_mapping = NatMapping::Unknown;
            }
            candidates.push(candidate);
        }
    }

    if other_peers == 0 {
        return HostLostDecision::FallbackToSolo {
            reason_message: "Host lost — no other peers remaining; returned to solo playback."
                .to_string(),
        };
    }

    let local_candidate = if let Some(local_status) = peer_statuses.get(&local_client_id) {
        let mut candidate = HostCandidate::from_peer_status(local_status);
        if local_status.observed_addr.is_none()
            && local_status.rtt_ms == 0
            && local_status.nat_tier == 0
        {
            candidate.nat_mapping = local_nat_mapping;
            candidate.rtt_ms = local_rtt_ms;
        }
        if candidate.addr.is_none() {
            candidate.addr = local_addr;
        }
        if candidate.username.is_empty() {
            candidate.username = local_username.to_string();
        }
        candidate.has_media = local_has_media;
        candidate
    } else {
        HostCandidate::new(
            local_client_id,
            local_username.to_string(),
            local_addr,
            local_rtt_ms,
            local_nat_mapping,
            local_has_media,
        )
    };
    candidates.push(local_candidate);

    let elected_id = elect_next_host(&candidates);
    let plan = HostMigrationPlan::new(
        previous_host_epoch,
        HostMigrationReason::HostDropped,
        &candidates,
        timeline,
    );

    if elected_id == Some(local_client_id) && plan.is_local_elected(local_client_id) {
        HostLostDecision::PromoteToHost { plan, timeline }
    } else if let Some(nominee) = plan.current_nominee() {
        let new_host_name = if nominee.username.is_empty() {
            format!("Peer #{}", nominee.client_id)
        } else {
            nominee.username.clone()
        };
        if let Some(new_host_addr) = nominee.addr {
            HostLostDecision::ReconnectToNewHost {
                new_host_addr,
                new_host_name,
            }
        } else {
            HostLostDecision::FallbackToSolo {
                reason_message: format!(
                    "Host lost — {new_host_name} elected as next host; returned to solo playback."
                ),
            }
        }
    } else {
        HostLostDecision::FallbackToSolo {
            reason_message:
                "Host lost — another peer elected as next host; returned to solo playback."
                    .to_string(),
        }
    }
}

/// Derives a deterministic 16-byte sender identifier from a username for [`ChatRecord`]
/// attribution and per-sender `/vote` deduplication.
fn derive_sender_id(username: &str) -> [u8; 16] {
    let mut id = [0u8; 16];
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    for &b in username.as_bytes() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0100_0000_01b3);
        h2 ^= (b as u64).rotate_left(3);
    }
    id[..8].copy_from_slice(&h1.to_le_bytes());
    id[8..].copy_from_slice(&h2.to_le_bytes());
    id
}

/// Converts an [`ActivePoll`] and closed flag into a wire [`PollStatePayload`] (`0x0B`).
fn active_poll_to_payload(poll: &ActivePoll, is_closed: bool) -> PollStatePayload {
    PollStatePayload {
        poll_id: poll.poll_id,
        question: poll.question.clone(),
        options: poll.options.clone(),
        votes: poll.votes.clone(),
        is_closed,
    }
}

/// Formats an authoritative wire [`PollStatePayload`] tally for chat display.
fn format_poll_state_tally(poll: &PollStatePayload) -> String {
    let total: u32 = poll.votes.iter().sum();
    let mut parts = Vec::with_capacity(poll.options.len());
    for (idx, (opt, &count)) in poll.options.iter().zip(poll.votes.iter()).enumerate() {
        parts.push(format!("{}. {} ({})", idx + 1, opt, count));
    }
    if poll.is_closed {
        format!(
            "🔒 Poll Closed: {} [{} total] — {}",
            poll.question,
            total,
            parts.join(" | ")
        )
    } else {
        format!(
            "📊 Poll: {} [{} total] — {}",
            poll.question,
            total,
            parts.join(" | ")
        )
    }
}

/// Formats full-text search hits from [`ChatStore`] (`InvertedIndexFts`) for chat display.
fn format_chat_search_results(query: &str, hits: &[SearchResult]) -> String {
    if hits.is_empty() {
        return format!("🔍 No chat messages matched \"{}\".", query);
    }
    const MAX_SHOWN: usize = 10;
    let start = hits.len().saturating_sub(MAX_SHOWN);
    let mut lines = Vec::with_capacity(MAX_SHOWN + 1);
    lines.push(format!(
        "🔍 Found {} match{} for \"{}\":",
        hits.len(),
        if hits.len() == 1 { "" } else { "es" },
        query
    ));
    for hit in &hits[start..] {
        let tc = format_timecode(hit.record.media_timestamp_ms);
        let body = String::from_utf8_lossy(&hit.record.payload);
        lines.push(format!("  [{}] {}: {}", tc, hit.record.sender_name, body));
    }
    lines.join("\n")
}

/// Commands delivered to the asynchronous audio streaming thread.
#[derive(Debug, Clone)]
pub enum AudioWorkerCommand {
    /// Normalized interleaved f32 PCM samples ready for soundcard delivery.
    Samples(Vec<f32>),
    /// Timestamped normalized interleaved f32 PCM samples with presentation timestamp and seek generation.
    TimestampedSamples {
        /// Media presentation timestamp of the first sample in milliseconds.
        pts_ms: u64,
        /// Normalized interleaved f32 audio samples.
        samples: Vec<f32>,
        /// Monotonically increasing seek generation epoch to instantly reject stale frames.
        generation: u64,
    },
    /// Pauses audio playback output.
    Pause,
    /// Resumes audio playback output.
    Resume,
    /// Resets the audio sink, instantly terminating stale playback streams.
    Reset,
    /// Update 10-band audio equalizer settings.
    SetEqualizer(syncverse_codecs::audio::AudioEqualizerConfig),
    /// Update audio dynamic compressor (custom dynamics) settings.
    SetCompressor(Option<syncverse_codecs::audio::AudioDynamicsCompressor>),
    /// Toggle Night Mode (Dialogue Boost + 4:1 DRC + true-peak ceiling limiter) DSP.
    SetNightMode(bool),
    /// Update stereo balance panning [-1.0, 1.0].
    SetStereoPan(f32),
    /// Update Mid/Side stereo spatializer width multiplier `[0.0, 2.0]` (`1.0` = unity bypass).
    SetStereoWidth(f32),
    /// Reconfigure the audio worker sink, resampler, WSOLA, and LUFS meter for a new `(sample_rate, channels)` format.
    ConfigureFormat {
        /// Active PCM sample rate in Hz (e.g. `48_000`, `96_000`).
        sample_rate: u32,
        /// Active PCM channel count (e.g. `1`, `2`, `6`, `8`).
        channels: u16,
    },
    /// Update output volume gain `[0.0, 2.0]`.
    SetVolume(f32),
    /// Update ReplayGain / EBU R128 linear loudness normalization multiplier (`1.0` = unity).
    SetReplayGain(f32),
    /// Update mute state non-destructively.
    SetMuted(bool),
    /// Update playback speed multiplier `[0.2, 4.0]` for real-time resampling.
    SetSpeed(f64),
    /// Update audio presentation delay offset in milliseconds `[-5000, 5000]`.
    SetAudioDelay(i64),
    /// Switch live audio output device (`None` = system default).
    SwitchDevice(Option<String>),
    /// Enable or disable zero-allocation 512-point FFT audio spectrum analysis on the audio worker.
    SetVisualizerEnabled(bool),
    /// Update the zero-allocation ITU-R BS.1770 dynamic loudness leveler (AGC) target preset.
    SetLoudnessTarget(LoudnessTarget),
    /// Cleanly terminates the audio worker thread.
    Shutdown,
}

/// State tracking an in-flight asynchronous smart clip export thread.
struct ActiveClipExport {
    cancel_flag: Arc<AtomicBool>,
    progress_pct: Arc<AtomicU8>,
    in_flight: Arc<AtomicBool>,
    frame_accurate: bool,
    last_emitted_pct: u8,
}

/// Spawns a dedicated `"syncverse-clip-export"` worker thread executing [`export_smart_clip`]
/// with cooperative cancellation (`cancel_flag`) and monotonic `0..=100` progress (`progress_pct`).
#[allow(clippy::too_many_arguments)]
fn spawn_smart_clip_export(
    input_path: PathBuf,
    start_ms: u64,
    end_ms: u64,
    frame_accurate: bool,
    label: Option<String>,
    emit_chat_record: bool,
    event_tx: Sender<UiEvent>,
) -> ActiveClipExport {
    let output_path = build_clip_output_path(&input_path, start_ms, end_ms);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let progress_pct = Arc::new(AtomicU8::new(0));
    let in_flight = Arc::new(AtomicBool::new(true));

    let mode_label = if frame_accurate {
        "frame-accurate"
    } else {
        "lossless"
    };
    let _ = event_tx.send(UiEvent::ClipExportProgress {
        percent: 0,
        frame_accurate,
    });
    let _ = event_tx.send(UiEvent::HudNotification {
        text: format!(
            "✂️ Exporting {mode_label} clip ({} – {})...",
            format_timecode(start_ms),
            format_timecode(end_ms)
        ),
        timestamp: Instant::now(),
    });

    let worker_cancel = Arc::clone(&cancel_flag);
    let worker_progress = Arc::clone(&progress_pct);
    let worker_in_flight = Arc::clone(&in_flight);
    let _ = thread::Builder::new()
        .name("syncverse-clip-export".to_string())
        .spawn(move || {
            let options = ClipExportOptions {
                mode: if frame_accurate {
                    ClipExportMode::FrameAccurate
                } else {
                    ClipExportMode::LosslessKeyframe
                },
                cancel_flag: Some(worker_cancel),
                progress_pct: Some(worker_progress),
            };
            let res = export_smart_clip(&input_path, &output_path, start_ms, end_ms, &options);
            worker_in_flight.store(false, Ordering::Release);

            let done_wall_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let done_now = Instant::now();

            match res {
                Ok(export) => {
                    let out_name = export
                        .output_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("clip");
                    let size_kb = (export.bytes_written / 1024).max(1);
                    let tag = label
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|l| format!(" \"{l}\""))
                        .unwrap_or_default();
                    let msg = format!(
                        "✂️ Clip{tag} ({mode_label}) exported: {out_name} ({:.1}s, {size_kb} KB)",
                        export.actual_duration_ms as f64 / 1000.0
                    );
                    let _ = event_tx.send(UiEvent::ClipExportProgress {
                        percent: 100,
                        frame_accurate,
                    });
                    let _ = event_tx.send(UiEvent::ClipExportFinished {
                        output_path: Some(export.output_path.display().to_string()),
                        error: None,
                        cancelled: false,
                    });
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: msg.clone(),
                        timestamp: done_now,
                    });
                    if emit_chat_record {
                        let _ = event_tx.send(UiEvent::NewChatRecord(
                            RoomAnnouncement::create_record(done_wall_ms, start_ms, &msg),
                        ));
                    }
                }
                Err(ClipExportError::Cancelled) => {
                    let msg = "✂️ Clip export cancelled".to_string();
                    let _ = event_tx.send(UiEvent::ClipExportFinished {
                        output_path: None,
                        error: None,
                        cancelled: true,
                    });
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: msg.clone(),
                        timestamp: done_now,
                    });
                    if emit_chat_record {
                        let _ = event_tx.send(UiEvent::NewChatRecord(
                            RoomAnnouncement::create_record(done_wall_ms, start_ms, &msg),
                        ));
                    }
                }
                Err(err) => {
                    let msg = format!("❌ Clip export failed: {err}");
                    let _ = event_tx.send(UiEvent::ClipExportFinished {
                        output_path: None,
                        error: Some(err.to_string()),
                        cancelled: false,
                    });
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: msg.clone(),
                        timestamp: done_now,
                    });
                    if emit_chat_record {
                        let _ = event_tx.send(UiEvent::NewChatRecord(
                            RoomAnnouncement::create_record(done_wall_ms, start_ms, &msg),
                        ));
                    }
                }
            }
        });

    ActiveClipExport {
        cancel_flag,
        progress_pct,
        in_flight,
        frame_accurate,
        last_emitted_pct: 0,
    }
}

/// Formats a millisecond timestamp into a filesystem-safe clip segment label (e.g. `01m30s`).
fn format_clip_filename_ts(ms: u64) -> String {
    let total_secs = ms / 1000;
    let rem_ms = ms % 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    match (hours > 0, rem_ms > 0) {
        (true, true) => format!("{hours:02}h{mins:02}m{secs:02}s{rem_ms:03}ms"),
        (true, false) => format!("{hours:02}h{mins:02}m{secs:02}s"),
        (false, true) => format!("{mins:02}m{secs:02}s{rem_ms:03}ms"),
        (false, false) => format!("{mins:02}m{secs:02}s"),
    }
}

/// Builds the lossless clip export destination path `<stem>_clip_<start>-<end>.<ext>`
/// placed in the same directory as `input_path`.
pub(crate) fn build_clip_output_path(input_path: &Path, start_ms: u64, end_ms: u64) -> PathBuf {
    let stem = input_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("syncverse");
    let ext = input_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
        .unwrap_or("mkv");
    let start_label = format_clip_filename_ts(start_ms);
    let end_label = format_clip_filename_ts(end_ms);
    let filename = format!("{stem}_clip_{start_label}-{end_label}.{ext}");
    match input_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(filename),
        _ => PathBuf::from(filename),
    }
}

/// Queued PCM audio chunk awaiting paced submission to the active [`AudioSink`].
struct PendingAudioChunk {
    /// Presentation timestamp of the first sample in milliseconds.
    pts_ms: u64,
    /// Interleaved `f32` PCM samples.
    samples: Vec<f32>,
    /// Seek generation epoch for instant stale-frame rejection.
    generation: u64,
    /// `true` when DSP, ReplayGain, resampling, and software gain were already applied
    /// (used when requeuing an unwritten partial-write tail via `push_front`).
    processed: bool,
}

/// Minimum interval between `UiEvent::AudioTelemetryUpdated` emissions (~10 Hz).
const AUDIO_TELEMETRY_INTERVAL: Duration = Duration::from_millis(100);

/// Minimum interval between `UiEvent::AudioSpectrumUpdated` emissions (~30 Hz max).
const AUDIO_SPECTRUM_INTERVAL: Duration = Duration::from_millis(33);

/// Dispatches a single [`AudioWorkerCommand`] inside [`run_audio_sink_worker_with_sink`].
///
/// Returns `false` when [`AudioWorkerCommand::Shutdown`] is received.
#[allow(clippy::too_many_arguments)]
fn handle_audio_worker_command(
    cmd: AudioWorkerCommand,
    sink: &mut Box<dyn AudioSink>,
    local_generation: &mut u64,
    pending_queue: &mut VecDeque<PendingAudioChunk>,
    needs_fade_in: &mut bool,
    equalizer: &mut syncverse_codecs::audio::AudioEqualizer10Band,
    compressor: &mut Option<syncverse_codecs::audio::AudioDynamicsCompressor>,
    night_mode: &mut NightModeProcessor,
    spatializer: &mut StereoSpatializer,
    loudness_leveler: &mut DynamicLoudnessLeveler,
    lufs_meter: &mut MomentaryLoudnessMeter,
    spectrum_analyzer: &mut AudioSpectrumAnalyzer,
    visualizer_active: &AtomicBool,
    spectrum_has_energy: &mut bool,
    active_sample_rate: &mut u32,
    active_channels: &mut u16,
    stereo_pan: &mut f32,
    volume: &mut f32,
    replay_gain: &mut f32,
    muted: &mut bool,
    speed: &mut f64,
    audio_delay_ms: &mut i64,
    resampler: &mut LinearResampler,
    wsola: &mut WsolaTimeStretcher,
    clock: &MasterClock,
    event_tx: Option<&Sender<UiEvent>>,
) -> bool {
    match cmd {
        AudioWorkerCommand::Shutdown => return false,
        AudioWorkerCommand::Reset => {
            *local_generation = local_generation.wrapping_add(1);
            equalizer.reset();
            if let Some(ref mut c) = compressor {
                c.reset();
            }
            night_mode.reset();
            loudness_leveler.reset();
            lufs_meter.reset();
            spectrum_analyzer.reset();
            if *spectrum_has_energy {
                *spectrum_has_energy = false;
                if let Some(tx) = event_tx {
                    let _ = tx.send(UiEvent::AudioSpectrumUpdated(SpectrumSnapshot::default()));
                }
            }
            resampler.reset();
            wsola.reset();
            let _ = sink.flush();
            pending_queue.clear();
            *needs_fade_in = true;
        }
        AudioWorkerCommand::Pause => {
            let _ = sink.pause();
        }
        AudioWorkerCommand::Resume => {
            let _ = sink.resume();
        }
        AudioWorkerCommand::SetEqualizer(cfg) => {
            equalizer.set_config(cfg);
        }
        AudioWorkerCommand::SetCompressor(mut comp) => {
            if let Some(ref mut c) = comp {
                c.set_sample_rate(*active_sample_rate);
            }
            *compressor = comp;
        }
        AudioWorkerCommand::SetNightMode(enabled) => {
            night_mode.set_enabled(enabled);
        }
        AudioWorkerCommand::SetStereoPan(pan) => {
            *stereo_pan = pan;
        }
        AudioWorkerCommand::SetStereoWidth(width) => {
            spatializer.set_width(width);
        }
        AudioWorkerCommand::SetLoudnessTarget(target) => {
            loudness_leveler.set_target(target);
        }
        AudioWorkerCommand::SetVisualizerEnabled(enabled) => {
            visualizer_active.store(enabled, Ordering::Release);
            if !enabled {
                spectrum_analyzer.reset();
                if *spectrum_has_energy {
                    *spectrum_has_energy = false;
                    if let Some(tx) = event_tx {
                        let _ = tx.send(UiEvent::AudioSpectrumUpdated(SpectrumSnapshot::default()));
                    }
                }
            }
        }
        AudioWorkerCommand::ConfigureFormat {
            sample_rate,
            channels,
        } => {
            let sr = sample_rate.clamp(8_000, 384_000);
            let ch = channels.clamp(1, 8);
            if sr != *active_sample_rate || ch != *active_channels {
                // Purge pending old-format audio chunks and flush the hardware ring BEFORE
                // switching sample rate / channel count so mismatched PCM never bleeds through.
                pending_queue.clear();
                let _ = sink.flush();
                match sink.reconfigure_format(sr, ch) {
                    Ok(_) => {
                        *active_sample_rate = sink.sample_rate().clamp(8_000, 384_000);
                        *active_channels = sink.channels().clamp(1, 8);
                    }
                    Err(e) => {
                        *active_sample_rate = sink.sample_rate().clamp(8_000, 384_000);
                        *active_channels = sink.channels().clamp(1, 8);
                        if let Some(tx) = event_tx {
                            let _ = tx.send(UiEvent::HudNotification {
                                text: format!(
                                    "Audio format switch ({sr} Hz, {ch}ch) failed: {e}"
                                ),
                                timestamp: Instant::now(),
                            });
                        }
                    }
                }
                let applied_sr = *active_sample_rate;
                let applied_ch = *active_channels;
                let effective = if *muted { 0.0 } else { *volume };
                sink.set_volume(effective);
                sink.set_muted(*muted);
                if !clock.is_playing() {
                    let _ = sink.pause();
                }
                if let Ok(new_resampler) =
                    LinearResampler::new(applied_sr, applied_sr, applied_ch)
                {
                    let _ = new_resampler.set_speed_ratio(*speed);
                    *resampler = new_resampler;
                }
                let mut new_wsola = WsolaTimeStretcher::new(applied_sr, applied_ch);
                new_wsola.set_speed(*speed);
                *wsola = new_wsola;
                equalizer.set_sample_rate(applied_sr);
                if let Some(ref mut c) = compressor {
                    c.set_sample_rate(applied_sr);
                }
                night_mode.set_sample_rate(applied_sr);
                *lufs_meter = MomentaryLoudnessMeter::new(applied_sr);
                loudness_leveler.set_sample_rate(applied_sr);
                spectrum_analyzer.set_sample_rate(applied_sr);
                *needs_fade_in = true;
                if let Some(tx) = event_tx {
                    let _ = tx.send(UiEvent::AudioTelemetryUpdated {
                        momentary_lufs: lufs_meter.momentary_lufs(),
                        sample_peak_dbfs: lufs_meter.sample_peak_dbfs(),
                        sample_rate: applied_sr,
                        channels: applied_ch,
                        agc_gain_db: loudness_leveler.current_gain_db(),
                    });
                }
            }
        }
        AudioWorkerCommand::SetVolume(vol) => {
            *volume = vol.clamp(0.0, 2.0);
            let effective = if *muted { 0.0 } else { *volume };
            sink.set_volume(effective);
        }
        AudioWorkerCommand::SetReplayGain(gain) => {
            *replay_gain = if gain.is_finite() && gain > 0.0 {
                gain.clamp(0.001, 16.0)
            } else {
                1.0
            };
        }
        AudioWorkerCommand::SetMuted(m) => {
            *muted = m;
            sink.set_muted(*muted);
            let effective = if *muted { 0.0 } else { *volume };
            sink.set_volume(effective);
        }
        AudioWorkerCommand::SetSpeed(spd) => {
            let clamped = spd.clamp(0.2, 4.0);
            let was_wsola = should_use_wsola(*speed);
            let now_wsola = should_use_wsola(clamped);
            let was_linear = !was_wsola && (*speed - 1.0).abs() >= 1e-4;
            let now_linear = !now_wsola && (clamped - 1.0).abs() >= 1e-4;
            if was_wsola != now_wsola {
                wsola.reset();
            }
            if !was_linear && now_linear {
                resampler.reset();
            }
            *speed = clamped;
            wsola.set_speed(clamped);
            let _ = resampler.set_speed_ratio(clamped);
        }
        AudioWorkerCommand::SetAudioDelay(delay) => {
            *audio_delay_ms = delay.clamp(-5000, 5000);
        }
        AudioWorkerCommand::SwitchDevice(device) => {
            let label = device
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("System Default");
            match sink.switch_device(device.as_deref()) {
                Ok(true) => {
                    let effective = if *muted { 0.0 } else { *volume };
                    sink.set_volume(effective);
                    sink.set_muted(*muted);
                    if !clock.is_playing() {
                        let _ = sink.pause();
                    }
                    *needs_fade_in = true;
                    if let Some(tx) = event_tx {
                        let _ = tx.send(UiEvent::HudNotification {
                            text: format!("Audio Output: {label}"),
                            timestamp: Instant::now(),
                        });
                    }
                }
                Ok(false) => {
                    if let Some(tx) = event_tx {
                        let _ = tx.send(UiEvent::HudNotification {
                            text: format!("Audio Output: {label}"),
                            timestamp: Instant::now(),
                        });
                    }
                }
                Err(e) => {
                    if let Some(tx) = event_tx {
                        let _ = tx.send(UiEvent::HudNotification {
                            text: format!("Audio Output error ({label}): {e}"),
                            timestamp: Instant::now(),
                        });
                    }
                }
            }
        }
        AudioWorkerCommand::TimestampedSamples {
            pts_ms,
            samples,
            generation,
        } => {
            if generation >= *local_generation && !samples.is_empty() {
                while pending_queue.len() >= MAX_PENDING_AUDIO_CHUNKS {
                    pending_queue.pop_front();
                }
                pending_queue.push_back(PendingAudioChunk {
                    pts_ms,
                    samples,
                    generation,
                    processed: false,
                });
            }
        }
        AudioWorkerCommand::Samples(samples) => {
            if !samples.is_empty() {
                while pending_queue.len() >= MAX_PENDING_AUDIO_CHUNKS {
                    pending_queue.pop_front();
                }
                let now_pts = clock.current_pts(Instant::now()).max(0.0) as u64;
                pending_queue.push_back(PendingAudioChunk {
                    pts_ms: now_pts,
                    samples,
                    generation: *local_generation,
                    processed: false,
                });
            }
        }
    }
    true
}

/// Runs the dedicated audio sink output loop on an isolated OS thread with MasterClock pacing and closed-loop sync.
fn run_audio_sink_worker(
    rx: Receiver<AudioWorkerCommand>,
    clock: Arc<MasterClock>,
    running: Arc<AtomicBool>,
    event_tx: Sender<UiEvent>,
) {
    let sink = create_default_audio_sink(false);
    run_audio_sink_worker_with_sink_and_events(rx, clock, running, sink, Some(event_tx));
}

/// Runs the dedicated audio sink output loop against an explicitly injected [`AudioSink`].
///
/// Features event-driven blocking command waits (`rx.recv_timeout`), lock-free hot-unplug
/// auto-recovery (`is_device_healthy` + throttled `try_reopen_device`), lossless partial-write
/// tail requeuing (`push_front` without double-DSP), and ReplayGain / DSP processing.
pub fn run_audio_sink_worker_with_sink(
    rx: Receiver<AudioWorkerCommand>,
    clock: Arc<MasterClock>,
    running: Arc<AtomicBool>,
    sink: Box<dyn AudioSink>,
) {
    run_audio_sink_worker_with_sink_and_events(rx, clock, running, sink, None);
}

/// Runs the dedicated audio sink output loop against an explicitly injected [`AudioSink`] and
/// optional [`UiEvent`] sender for live output device switch confirmations/errors.
pub fn run_audio_sink_worker_with_sink_and_events(
    rx: Receiver<AudioWorkerCommand>,
    clock: Arc<MasterClock>,
    running: Arc<AtomicBool>,
    mut sink: Box<dyn AudioSink>,
    event_tx: Option<Sender<UiEvent>>,
) {
    let mut local_generation: u64 = 0;
    let mut pending_queue: VecDeque<PendingAudioChunk> =
        VecDeque::with_capacity(MAX_PENDING_AUDIO_CHUNKS);
    let mut needs_fade_in = false;
    let mut dropping_late = false;
    let mut equalizer = syncverse_codecs::audio::AudioEqualizer10Band::default();
    let mut compressor: Option<syncverse_codecs::audio::AudioDynamicsCompressor> = None;
    let mut night_mode = NightModeProcessor::new(48_000);
    night_mode.set_enabled(false);
    let mut spatializer = StereoSpatializer::default();
    let mut active_sample_rate: u32 = sink.sample_rate().max(8_000);
    let mut active_channels: u16 = sink.channels().clamp(1, 8);
    let mut loudness_leveler = DynamicLoudnessLeveler::new(active_sample_rate, LoudnessTarget::Off);
    let mut lufs_meter = MomentaryLoudnessMeter::new(active_sample_rate);
    let mut spectrum_analyzer = AudioSpectrumAnalyzer::new(active_sample_rate);
    let visualizer_active = AtomicBool::new(false);
    let mut spectrum_has_energy = false;
    let mut last_telemetry_emit = Instant::now();
    let mut last_spectrum_emit = Instant::now()
        .checked_sub(AUDIO_SPECTRUM_INTERVAL)
        .unwrap_or_else(Instant::now);
    let mut stereo_pan: f32 = 0.0;
    let mut volume: f32 = 1.0;
    let mut replay_gain: f32 = 1.0;
    let mut muted: bool = false;
    let mut speed: f64 = 1.0;
    let mut audio_delay_ms: i64 = 0;
    let mut last_reopen_attempt: Option<Instant> = None;
    let mut resampler = LinearResampler::new(active_sample_rate, active_sample_rate, active_channels)
        .expect("initial LinearResampler initialization must succeed");
    let mut wsola = WsolaTimeStretcher::new(active_sample_rate, active_channels);
    let mut resampled_buf: Vec<f32> = Vec::with_capacity(4096);

    while running.load(Ordering::Relaxed) {
        // 1. Drain incoming commands non-blockingly to catch Resets, control changes, and fresh samples
        while let Ok(cmd) = rx.try_recv() {
            if matches!(cmd, AudioWorkerCommand::Reset | AudioWorkerCommand::Pause) {
                dropping_late = false;
            }
            if !handle_audio_worker_command(
                cmd,
                &mut sink,
                &mut local_generation,
                &mut pending_queue,
                &mut needs_fade_in,
                &mut equalizer,
                &mut compressor,
                &mut night_mode,
                &mut spatializer,
                &mut loudness_leveler,
                &mut lufs_meter,
                &mut spectrum_analyzer,
                &visualizer_active,
                &mut spectrum_has_energy,
                &mut active_sample_rate,
                &mut active_channels,
                &mut stereo_pan,
                &mut volume,
                &mut replay_gain,
                &mut muted,
                &mut speed,
                &mut audio_delay_ms,
                &mut resampler,
                &mut wsola,
                &clock,
                event_tx.as_ref(),
            ) {
                return;
            }
        }

        // Lock-free device health check (Acquire load): on hot-unplug, keep the sink alive and
        // attempt throttled reopening every 500ms without permanently downgrading to NullAudioSink.
        if !sink.is_device_healthy() {
            let should_retry = last_reopen_attempt
                .map(|prev| prev.elapsed() >= AUDIO_REOPEN_RETRY_INTERVAL)
                .unwrap_or(true);
            if should_retry {
                last_reopen_attempt = Some(Instant::now());
                if let Ok(true) = sink.try_reopen_device() {
                    let effective_vol = if muted { 0.0 } else { volume };
                    sink.set_volume(effective_vol);
                    sink.set_muted(muted);
                    if !clock.is_playing() {
                        let _ = sink.pause();
                    }
                    needs_fade_in = true;
                    last_reopen_attempt = None;
                }
            }
        } else {
            last_reopen_attempt = None;
        }

        // Report remaining DAC hardware buffer latency excluding queued ring samples
        let dac_latency_ms = sink.latency_ms().saturating_sub(sink.queued_ms());
        clock.set_audio_latency_ms(dac_latency_ms);

        // 2. If clock is not playing, wait event-driven on command channel (instant wakeup on Resume/Reset/etc.)
        if !clock.is_playing() {
            dropping_late = false;
            let decaying_spectrum =
                visualizer_active.load(Ordering::Acquire) && spectrum_has_energy;
            let wait_timeout = if decaying_spectrum {
                AUDIO_SPECTRUM_INTERVAL
            } else {
                Duration::from_millis(50)
            };
            match rx.recv_timeout(wait_timeout) {
                Ok(cmd) => {
                    if !handle_audio_worker_command(
                        cmd,
                        &mut sink,
                        &mut local_generation,
                        &mut pending_queue,
                        &mut needs_fade_in,
                        &mut equalizer,
                        &mut compressor,
                        &mut night_mode,
                        &mut spatializer,
                        &mut loudness_leveler,
                        &mut lufs_meter,
                        &mut spectrum_analyzer,
                        &visualizer_active,
                        &mut spectrum_has_energy,
                        &mut active_sample_rate,
                        &mut active_channels,
                        &mut stereo_pan,
                        &mut volume,
                        &mut replay_gain,
                        &mut muted,
                        &mut speed,
                        &mut audio_delay_ms,
                        &mut resampler,
                        &mut wsola,
                        &clock,
                        event_tx.as_ref(),
                    ) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    if !running.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
            if visualizer_active.load(Ordering::Acquire)
                && spectrum_has_energy
                && last_spectrum_emit.elapsed() >= AUDIO_SPECTRUM_INTERVAL
            {
                spectrum_analyzer.decay_silence();
                last_spectrum_emit = Instant::now();
                let snap = spectrum_analyzer.snapshot();
                spectrum_has_energy = snap.rms_level > 0.0
                    || snap.bars.iter().any(|&v| v > 0.0)
                    || snap.peaks.iter().any(|&v| v > 0.0);
                if let Some(ref tx) = event_tx {
                    let _ = tx.send(UiEvent::AudioSpectrumUpdated(snap));
                }
            }
            continue;
        }

        // 3. If pending queue is empty, block event-driven waiting for fresh commands/samples
        if pending_queue.is_empty() {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(cmd) => {
                    if !handle_audio_worker_command(
                        cmd,
                        &mut sink,
                        &mut local_generation,
                        &mut pending_queue,
                        &mut needs_fade_in,
                        &mut equalizer,
                        &mut compressor,
                        &mut night_mode,
                        &mut spatializer,
                        &mut loudness_leveler,
                        &mut lufs_meter,
                        &mut spectrum_analyzer,
                        &visualizer_active,
                        &mut spectrum_has_energy,
                        &mut active_sample_rate,
                        &mut active_channels,
                        &mut stereo_pan,
                        &mut volume,
                        &mut replay_gain,
                        &mut muted,
                        &mut speed,
                        &mut audio_delay_ms,
                        &mut resampler,
                        &mut wsola,
                        &clock,
                        event_tx.as_ref(),
                    ) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    if !running.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            }
            continue;
        }

        // 4. Process candidate audio frame from front of pending queue
        let (pts_ms, generation) = match pending_queue.front() {
            Some(chunk) => (chunk.pts_ms, chunk.generation),
            None => continue,
        };

        if generation < local_generation {
            pending_queue.pop_front();
            continue;
        }

        let now = Instant::now();
        let master_pts = clock.current_pts(now);
        let effective_pts_ms = (pts_ms as i64 + audio_delay_ms).max(0) as f64;
        let healthy = sink.is_device_healthy();
        let playout_err_ms =
            effective_pts_ms - (master_pts + (sink.queued_ms() as f64) * speed);

        if playout_err_ms < -40.0 {
            dropping_late = true;
        } else if dropping_late && playout_err_ms >= -20.0 {
            dropping_late = false;
        }

        if dropping_late {
            // Late frame relative to true DAC playout horizon: drop until converged >= -20ms
            // and arm a short fade-in ramp to eliminate audible click on rejoin.
            needs_fade_in = true;
            pending_queue.pop_front();
            continue;
        } else if (healthy && sink.queued_ms() >= 80) || playout_err_ms > 20.0 {
            // Soundcard ring already holds >= 80ms wall-clock audio or chunk is > 20ms ahead of
            // true DAC playout horizon; wait via recv_timeout so commands wake instantaneously.
            let wait_ms = if playout_err_ms > 20.0 {
                ((playout_err_ms - 10.0) / speed.max(0.1)).clamp(1.0, 10.0) as u64
            } else {
                3
            };
            match rx.recv_timeout(Duration::from_millis(wait_ms)) {
                Ok(cmd) => {
                    if matches!(cmd, AudioWorkerCommand::Reset | AudioWorkerCommand::Pause) {
                        dropping_late = false;
                    }
                    if !handle_audio_worker_command(
                        cmd,
                        &mut sink,
                        &mut local_generation,
                        &mut pending_queue,
                        &mut needs_fade_in,
                        &mut equalizer,
                        &mut compressor,
                        &mut night_mode,
                        &mut spatializer,
                        &mut loudness_leveler,
                        &mut lufs_meter,
                        &mut spectrum_analyzer,
                        &visualizer_active,
                        &mut spectrum_has_energy,
                        &mut active_sample_rate,
                        &mut active_channels,
                        &mut stereo_pan,
                        &mut volume,
                        &mut replay_gain,
                        &mut muted,
                        &mut speed,
                        &mut audio_delay_ms,
                        &mut resampler,
                        &mut wsola,
                        &clock,
                        event_tx.as_ref(),
                    ) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    if !running.load(Ordering::Relaxed) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(wait_ms));
                }
            }
            continue;
        } else {
            // Chunk is within active DAC playout window (-40ms <= playout_err_ms <= +20ms)
            let chunk = pending_queue.pop_front().unwrap();

            // While audio hardware is unplugged/unhealthy, silently pace and drop frames in real
            // time so MasterClock and video playback never stall waiting for an audio device.
            if !healthy {
                continue;
            }

            let mut samples = chunk.samples;
            let mut use_resampled = false;
            if !chunk.processed {
                if needs_fade_in && !samples.is_empty() {
                    let ch_usize = (active_channels as usize).max(1);
                    let total_frames = samples.len() / ch_usize;
                    let fade_frames = total_frames.min(128);
                    if fade_frames > 0 {
                        for (frame_idx, frame) in
                            samples.chunks_exact_mut(ch_usize).take(fade_frames).enumerate()
                        {
                            let gain = frame_idx as f32 / fade_frames as f32;
                            for s in frame.iter_mut() {
                                *s *= gain;
                            }
                        }
                    }
                    needs_fade_in = false;
                }

                // Apply ReplayGain / EBU R128 loudness normalization before dynamics & resampling
                if (replay_gain - 1.0).abs() > 1e-6 {
                    for s in samples.iter_mut() {
                        *s = true_peak_limit_sample(*s * replay_gain);
                    }
                }

                // Zero-allocation audio DSP chain: stereo spatializer/pan (2ch) plus full 1..=8ch
                // dynamics compressor, 10-band EQ, Night Mode, BS.1770 AGC, and LUFS metering.
                let ch_usize = (active_channels as usize).max(1);
                if active_channels == 2 {
                    spatializer.process(&mut samples);
                    if stereo_pan.abs() > 0.01 {
                        syncverse_codecs::audio::AudioStereoPan::pan_interleaved(
                            &mut samples,
                            stereo_pan,
                        );
                    }
                }
                if let Some(ref mut c) = compressor {
                    c.process_interleaved(&mut samples, ch_usize);
                }
                if equalizer.is_active() {
                    equalizer.process_interleaved_channels(&mut samples, ch_usize);
                }
                if night_mode.is_enabled() {
                    night_mode.process_interleaved(&mut samples, ch_usize);
                }

                // Zero-allocation ITU-R BS.1770 dynamic loudness leveler (AGC, 1..=8ch inline; instant bypass when Off)
                loudness_leveler.process(&mut samples, active_channels);

                // Zero-allocation ITU-R BS.1770-4 momentary loudness & peak metering (1..=8ch inline)
                lufs_meter.process(&samples, active_channels);
                if let Some(ref tx) = event_tx {
                    if last_telemetry_emit.elapsed() >= AUDIO_TELEMETRY_INTERVAL {
                        last_telemetry_emit = Instant::now();
                        let _ = tx.send(UiEvent::AudioTelemetryUpdated {
                            momentary_lufs: lufs_meter.momentary_lufs(),
                            sample_peak_dbfs: lufs_meter.sample_peak_dbfs(),
                            sample_rate: active_sample_rate,
                            channels: active_channels,
                            agc_gain_db: loudness_leveler.current_gain_db(),
                        });
                    }
                }

                // Zero-allocation 512-point radix-2 FFT audio spectrum analysis (0% CPU when visualizer off)
                if visualizer_active.load(Ordering::Acquire)
                    && spectrum_analyzer.push_samples(&samples, active_channels)
                {
                    spectrum_has_energy = true;
                    if let Some(ref tx) = event_tx {
                        if last_spectrum_emit.elapsed() >= AUDIO_SPECTRUM_INTERVAL {
                            last_spectrum_emit = Instant::now();
                            let _ = tx.send(UiEvent::AudioSpectrumUpdated(
                                spectrum_analyzer.snapshot(),
                            ));
                        }
                    }
                }

                // Pitch-preserving WSOLA for user speed changes (|speed - 1.0| > 0.05);
                // low-latency linear resampling for subtle +/-4% PLL micro-speed steering;
                // transparent passthrough at 1.0x.
                // Never swap `resampled_buf` with `samples` so `resampled_buf` retains its
                // high-water capacity permanently (0 steady-state heap reallocations).
                if should_use_wsola(speed) {
                    resampled_buf.clear();
                    wsola.process(&samples, &mut resampled_buf);
                    use_resampled = true;
                } else if (speed - 1.0).abs() >= 1e-4
                    && resampler.resample_into(&samples, &mut resampled_buf).is_ok()
                {
                    use_resampled = true;
                }

                let out_mut: &mut [f32] = if use_resampled {
                    resampled_buf.as_mut_slice()
                } else {
                    samples.as_mut_slice()
                };
                if out_mut.is_empty() {
                    continue;
                }

                // Apply software gain only if the backend does not scale gain internally in its callback
                if !sink.handles_gain_internally() {
                    let effective_vol = if muted { 0.0 } else { volume };
                    if (effective_vol - 1.0).abs() > 1e-4 {
                        apply_gain(out_mut, effective_vol);
                    }
                }
            }

            let out_slice: &[f32] = if use_resampled {
                resampled_buf.as_slice()
            } else {
                samples.as_slice()
            };
            if out_slice.is_empty() {
                continue;
            }

            match sink.write_samples(out_slice) {
                Ok(written) => {
                    if written < out_slice.len() {
                        // Requeue the unwritten tail losslessly at the front without re-running DSP,
                        // dropping sub-frame remainders `< ch` to prevent unwriteable-tail livelock.
                        let ch_usize = sink.channels().max(1) as usize;
                        let ch = ch_usize as u64;
                        let sr = sink.sample_rate().max(1) as u64;
                        let written_frames = (written as u64) / ch;
                        let advanced_ms =
                            ((written_frames as f64 * 1000.0 * speed) / (sr as f64)) as u64;
                        let tail_len = out_slice.len() - written;
                        if tail_len >= ch_usize {
                            let tail = if use_resampled {
                                out_slice[written..].to_vec()
                            } else {
                                samples.drain(..written);
                                samples
                            };
                            while pending_queue.len() >= MAX_PENDING_AUDIO_CHUNKS {
                                pending_queue.pop_back();
                            }
                            pending_queue.push_front(PendingAudioChunk {
                                pts_ms: chunk.pts_ms.saturating_add(advanced_ms),
                                samples: tail,
                                generation: chunk.generation,
                                processed: true,
                            });
                        }
                        // On zero-write backpressure (e.g. 44.1 kHz resampler tail busy), yield
                        // briefly via recv_timeout so hardware can drain without spinning CPU.
                        if written == 0 {
                            match rx.recv_timeout(Duration::from_millis(2)) {
                                Ok(cmd) => {
                                    if !handle_audio_worker_command(
                                        cmd,
                                        &mut sink,
                                        &mut local_generation,
                                        &mut pending_queue,
                                        &mut needs_fade_in,
                                        &mut equalizer,
                                        &mut compressor,
                                        &mut night_mode,
                                        &mut spatializer,
                                        &mut loudness_leveler,
                                        &mut lufs_meter,
                                        &mut spectrum_analyzer,
                                        &visualizer_active,
                                        &mut spectrum_has_energy,
                                        &mut active_sample_rate,
                                        &mut active_channels,
                                        &mut stereo_pan,
                                        &mut volume,
                                        &mut replay_gain,
                                        &mut muted,
                                        &mut speed,
                                        &mut audio_delay_ms,
                                        &mut resampler,
                                        &mut wsola,
                                        &clock,
                                        event_tx.as_ref(),
                                    ) {
                                        return;
                                    }
                                }
                                Err(RecvTimeoutError::Timeout) => {}
                                Err(RecvTimeoutError::Disconnected) => {
                                    if !running.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    thread::sleep(Duration::from_millis(2));
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    if !sink.is_device_healthy() {
                        // Health-aware sink (CpalAudioSink) reported hot-unplug: keep it alive for
                        // throttled `try_reopen_device()` recovery instead of downgrading to NullAudioSink.
                        continue;
                    }
                    // Non-CPAL backend failure (e.g., PipeAudioSink broken pipe): rebuild default sink
                    // and restore active sample rate / channel count before writing.
                    sink = create_default_audio_sink(false);
                    let _ = sink.reconfigure_format(active_sample_rate, active_channels);
                    let effective_vol = if muted { 0.0 } else { volume };
                    sink.set_volume(effective_vol);
                    sink.set_muted(muted);
                    if let Ok(written) = sink.write_samples(&samples) {
                        if written < samples.len() {
                            let ch_usize = sink.channels().max(1) as usize;
                            let ch = ch_usize as u64;
                            let sr = sink.sample_rate().max(1) as u64;
                            let written_frames = (written as u64) / ch;
                            let advanced_ms =
                                ((written_frames as f64 * 1000.0 * speed) / (sr as f64)) as u64;
                            samples.drain(..written);
                            if samples.len() >= ch_usize {
                                while pending_queue.len() >= MAX_PENDING_AUDIO_CHUNKS {
                                    pending_queue.pop_back();
                                }
                                pending_queue.push_front(PendingAudioChunk {
                                    pts_ms: chunk.pts_ms.saturating_add(advanced_ms),
                                    samples,
                                    generation: chunk.generation,
                                    processed: true,
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Formats track info into a human-readable display string.
fn format_track_info(track: &TrackInfo) -> String {
    let mut parts = Vec::new();
    if let Some(ref title) = track.title {
        if !title.is_empty() {
            parts.push(title.clone());
        }
    }
    if let Some(ref lang) = track.language {
        if !lang.is_empty() {
            parts.push(lang.to_uppercase());
        }
    }
    if parts.is_empty() {
        parts.push(format!("Track {}", track.track_id));
    }
    if !track.codec_id.is_empty() {
        parts.push(track.codec_id.clone());
    }
    if let Some(ch) = track.channels {
        match ch {
            1 => parts.push("Mono".to_string()),
            2 => parts.push("Stereo".to_string()),
            n => parts.push(format!("{n}ch")),
        }
    }
    parts.join(" - ")
}

/// Decodes a demuxed audio packet, applying Opus/AAC gapless trim side-data
/// (`skip_samples` / `discard_padding`) whenever present on the container packet.
#[inline]
fn decode_audio_packet(
    adec: &mut UniversalAudioDecoder,
    packet: &DemuxPacket,
) -> Result<
    Vec<syncverse_codecs::frame::AudioFramePCM>,
    syncverse_codecs::audio::UniversalAudioError,
> {
    if packet.skip_samples > 0 || packet.discard_padding > 0 {
        adec.decode_packet_with_gapless(
            &packet.data,
            Some(packet.pts_us),
            packet.skip_samples,
            packet.discard_padding,
        )
    } else {
        adec.decode_packet_us(&packet.data, packet.pts_us)
    }
}

/// Decoded video frame dispatched by the playback worker to either a legacy RGBA ring or a
/// GPU-native planar YUV/NV12/P010LE ring.
enum DecodedVideoFrame {
    /// Packed RGBA8888 frame (legacy / headless test path).
    Rgba(VideoFrameRGBA),
    /// Planar YUV420p / NV12 / P010LE frame with full HDR10/HLG colorimetry (desktop GPU path).
    Planar(VideoFramePlanar),
}

impl DecodedVideoFrame {
    #[inline]
    fn pts_ms(&self) -> u64 {
        match self {
            Self::Rgba(f) => f.pts_ms,
            Self::Planar(f) => f.pts_ms,
        }
    }

    #[inline]
    fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Rgba(f) => (f.width, f.height),
            Self::Planar(f) => (f.width, f.height),
        }
    }
}

/// Polymorphic producer-side video frame sink owning the ring buffer reference, single-frame
/// backpressure overflow slot, and (in planar mode) bitmap subtitle overlay deduplication state.
enum WorkerVideoSink {
    Rgba {
        ring: Arc<SpscRingBuffer<VideoFrameRGBA, VIDEO_RING_CAPACITY>>,
        overflow: Option<VideoFrameRGBA>,
    },
    Planar {
        ring: Arc<SpscRingBuffer<VideoFramePlanar, VIDEO_RING_CAPACITY>>,
        overflow: Option<VideoFramePlanar>,
        last_emitted_bitmap: Option<BitmapOverlayKey>,
    },
}

impl WorkerVideoSink {
    #[inline]
    fn is_planar(&self) -> bool {
        matches!(self, Self::Planar { .. })
    }

    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Rgba { ring, .. } => ring.is_empty(),
            Self::Planar { ring, .. } => ring.is_empty(),
        }
    }

    #[inline]
    fn has_overflow(&self) -> bool {
        match self {
            Self::Rgba { overflow, .. } => overflow.is_some(),
            Self::Planar { overflow, .. } => overflow.is_some(),
        }
    }

    #[inline]
    fn clear_overflow(&mut self) {
        match self {
            Self::Rgba { overflow, .. } => *overflow = None,
            Self::Planar { overflow, .. } => *overflow = None,
        }
    }

    #[inline]
    fn take_overflow(&mut self) -> Option<DecodedVideoFrame> {
        match self {
            Self::Rgba { overflow, .. } => overflow.take().map(DecodedVideoFrame::Rgba),
            Self::Planar { overflow, .. } => overflow.take().map(DecodedVideoFrame::Planar),
        }
    }

    /// Stamps `frame` with `generation` and attempts a lock-free push into the underlying ring,
    /// retaining it in the single overflow slot if the ring is full. Never calls `try_pop()`.
    #[inline]
    fn push_stamped(&mut self, frame: DecodedVideoFrame, generation: u64) -> bool {
        match (self, frame) {
            (Self::Rgba { ring, overflow }, DecodedVideoFrame::Rgba(mut f)) => {
                f.set_generation(generation);
                if let Err(err) = ring.try_push(f) {
                    *overflow = Some(err.item);
                    false
                } else {
                    true
                }
            }
            (Self::Planar { ring, overflow, .. }, DecodedVideoFrame::Planar(mut f)) => {
                f.generation = generation;
                if let Err(err) = ring.try_push(f) {
                    *overflow = Some(err.item);
                    false
                } else {
                    true
                }
            }
            _ => false,
        }
    }

    /// In planar mode, emits `UiEvent::BitmapSubtitleOverlay` whenever the active PGS/VobSub
    /// bitmap cue changes or expires (zero CPU RGBA alpha-blending on the decode thread).
    fn sync_bitmap_subtitle(
        &mut self,
        active_sub: Option<&CommonSubtitleTrack>,
        pts_ms: u64,
        subtitle_delay_ms: i64,
        frame_w: u32,
        frame_h: u32,
        event_tx: Option<&Sender<UiEvent>>,
    ) {
        let Self::Planar {
            last_emitted_bitmap,
            ..
        } = self
        else {
            return;
        };
        let Some(tx) = event_tx else {
            return;
        };
        match extract_active_bitmap_subtitle(
            active_sub,
            pts_ms,
            subtitle_delay_ms,
            frame_w,
            frame_h,
        ) {
            Some((key, overlay)) => {
                if last_emitted_bitmap.as_ref() != Some(&key) {
                    *last_emitted_bitmap = Some(key);
                    let _ = tx.send(UiEvent::BitmapSubtitleOverlay(Some(overlay)));
                }
            }
            None => {
                if last_emitted_bitmap.take().is_some() {
                    let _ = tx.send(UiEvent::BitmapSubtitleOverlay(None));
                }
            }
        }
    }

    /// Clears any active planar bitmap subtitle overlay and notifies the UI if one was displayed.
    fn clear_bitmap_subtitle(&mut self, event_tx: &Sender<UiEvent>) {
        if let Self::Planar {
            last_emitted_bitmap,
            ..
        } = self
        {
            if last_emitted_bitmap.take().is_some() {
                let _ = event_tx.send(UiEvent::BitmapSubtitleOverlay(None));
            }
        }
    }
}

/// Bounded reusable pool of `ffmpeg_next::Packet` shells (cap 64) eliminating per-packet
/// heap allocations in the steady-state demux -> decode loop.
struct RawPacketPool {
    free: Vec<ffmpeg_next::Packet>,
}

impl RawPacketPool {
    const MAX_CAP: usize = 64;

    fn new() -> Self {
        Self {
            free: Vec::with_capacity(Self::MAX_CAP),
        }
    }

    #[inline]
    fn acquire(&mut self) -> ffmpeg_next::Packet {
        self.free.pop().unwrap_or_else(ffmpeg_next::Packet::empty)
    }

    #[inline]
    fn release(&mut self, pkt: ffmpeg_next::Packet) {
        if self.free.len() < Self::MAX_CAP {
            self.free.push(pkt);
        }
    }
}

/// Completed background container demuxer preload handed back to the playback runtime
/// for fast in-memory [`PlaybackSession::from_demuxer`] construction and gapless EOF swap.
struct PreloadedDemuxerReady {
    generation: u64,
    path: PathBuf,
    demuxer: UniversalDemuxer,
}

/// Ready-to-swap preloaded playback session held by [`PreloadState`].
struct ReadyPreloadSession {
    path: PathBuf,
    session: PlaybackSession,
    audio_format: Option<(u32, u16)>,
}

/// Tracks an in-flight or ready preloaded next track for solo gapless EOF transitions.
struct PreloadState {
    generation: u64,
    requested_path: Option<PathBuf>,
    cancel_flag: Option<Arc<AtomicBool>>,
    ready: Option<ReadyPreloadSession>,
    tx: Sender<PreloadedDemuxerReady>,
    rx: Receiver<PreloadedDemuxerReady>,
}

impl PreloadState {
    fn new() -> Self {
        let (tx, rx) = channel();
        Self {
            generation: 0,
            requested_path: None,
            cancel_flag: None,
            ready: None,
            tx,
            rx,
        }
    }

    fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.requested_path = None;
        if let Some(flag) = self.cancel_flag.take() {
            flag.store(true, Ordering::Release);
        }
        self.ready = None;
    }

    #[allow(clippy::too_many_arguments)]
    fn poll_ready(
        &mut self,
        hwdec_config: &HwdecConfig,
        preferred_audio_langs: &[String],
        preferred_sub_langs: &[String],
        audio_output_mode: AudioOutputMode,
        preserve_native_sample_rate: bool,
    ) {
        while let Ok(item) = self.rx.try_recv() {
            if item.generation == self.generation {
                self.cancel_flag = None;
                if let Ok(mut pre_sess) = PlaybackSession::from_demuxer(
                    item.demuxer,
                    &item.path,
                    false,
                    hwdec_config,
                    preferred_audio_langs,
                    preferred_sub_langs,
                ) {
                    pre_sess.audio_output_mode = audio_output_mode;
                    pre_sess.preserve_native_sample_rate = preserve_native_sample_rate;
                    pre_sess.apply_audio_decoder_settings();
                    let audio_format = pre_sess.expected_audio_output_format();
                    self.ready = Some(ReadyPreloadSession {
                        path: item.path,
                        session: pre_sess,
                        audio_format,
                    });
                }
            }
        }
    }
}

/// Returns `true` when two optional `(sample_rate, channels)` audio formats can transition
/// gaplessly without flushing or reconfiguring the CPAL audio sink.
pub fn audio_formats_match_for_gapless(
    current: Option<(u32, u16)>,
    next: Option<(u32, u16)>,
) -> bool {
    match (current, next) {
        (Some(a), Some(b)) => a == b,
        (None, None) => true,
        _ => false,
    }
}

/// Active media playback session managing container demuxing, decoders, pooled frames, and subtitles.
struct PlaybackSession {
    demuxer: UniversalDemuxer,
    video_decoder: Option<UniversalVideoDecoder>,
    audio_decoder: Option<UniversalAudioDecoder>,
    external_audio: Option<crate::external_audio::ExternalAudioSource>,
    external_audio_label: Option<String>,
    discovered_external_audio: Vec<(PathBuf, String)>,
    video_track_id: Option<u64>,
    audio_track_id: Option<u64>,
    available_audio_tracks: Vec<TrackInfo>,
    available_subtitle_tracks: Vec<CommonSubtitleTrack>,
    selected_subtitle_track_index: Option<usize>,
    subtitle_track_id: Option<u64>,
    selected_secondary_subtitle_track_index: Option<usize>,
    secondary_subtitle_track_id: Option<u64>,
    audio_output_mode: AudioOutputMode,
    preserve_native_sample_rate: bool,
    subtitle_decoders: HashMap<u64, EmbeddedSubtitleDecoderEntry>,
    duration_ms: u64,
    eof_reached: bool,
    pending_video_packets: VecDeque<DemuxPacket>,
    unsent_video_packet: Option<DemuxPacket>,
    pending_raw_video_packets: VecDeque<(ffmpeg_next::Packet, RawPacketMeta)>,
    unsent_raw_video_packet: Option<(ffmpeg_next::Packet, RawPacketMeta)>,
    raw_packet_pool: RawPacketPool,
    embedded_audio_needs_resync: bool,
    video_eof_sent: bool,
    last_demuxed_video_dts: Option<u64>,
    last_demuxed_audio_pts_ms: Option<u64>,
    rgba_pool: RgbaFramePool,
    planar_pool: PlanarFramePool,
    video_fps: Option<f64>,
    video_metadata: syncverse_ui::gui::dialogs::VideoStreamMetadata,
    chapters: Vec<syncverse_demux::MediaChapter>,
    container_replay_gain: Option<ReplayGainTags>,
    fallback_notice: Option<String>,
    is_network_stream: bool,
    is_live_stream: bool,
    stream_url: Option<String>,
}

/// Derives a deterministic, human-readable display title for a network stream URL so
/// watch-party peers opening the same URL show identical media names without touching disk.
pub fn derive_stream_title(url: &str) -> String {
    let trimmed = url.trim();
    let without_query = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    if let Some(scheme_pos) = without_query.find("://") {
        let rest = &without_query[scheme_pos + 3..];
        let mut parts = rest.splitn(2, '/');
        let host = parts.next().unwrap_or("").trim();
        let path_seg = parts
            .next()
            .and_then(|p| p.rsplit('/').find(|seg| !seg.is_empty()))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(seg) = path_seg {
            return seg.to_string();
        }
        if !host.is_empty() {
            return host.to_string();
        }
    }
    "Network Stream".to_string()
}

/// Outcome of an interruptible [`PlaybackSession::seek_preroll`] operation.
enum SeekPrerollOutcome {
    /// Preroll finished at `(landed_pts_ms, first_video_frame)`.
    Completed(u64, Option<Box<DecodedVideoFrame>>),
    /// A newer [`PlayerCommand::Seek`] superseded this seek mid-GOP.
    SupersededBySeek(u64),
    /// Aborted mid-GOP because `OpenFile`, `Stop`, or worker shutdown arrived.
    Aborted,
}

/// Polls `command_rx` during seek preroll to abort superseded seeks mid-GOP without losing
/// non-seek commands (which are preserved in FIFO order inside `deferred_commands`).
fn poll_seek_interrupt(
    command_rx: Option<&Receiver<PlayerCommand>>,
    deferred_commands: Option<&mut VecDeque<PlayerCommand>>,
    running: Option<&AtomicBool>,
) -> Option<SeekPrerollOutcome> {
    if let Some(flag) = running {
        if !flag.load(Ordering::Relaxed) {
            return Some(SeekPrerollOutcome::Aborted);
        }
    }
    let (Some(rx), Some(deferred)) = (command_rx, deferred_commands) else {
        return None;
    };
    let mut latest_seek: Option<u64> = None;
    let mut aborted = false;
    while let Ok(cmd) = rx.try_recv() {
        match cmd {
            PlayerCommand::Seek(ts) => {
                latest_seek = Some(ts);
            }
            PlayerCommand::OpenFile(_) | PlayerCommand::Stop => {
                deferred.push_back(cmd);
                aborted = true;
            }
            other => {
                deferred.push_back(other);
            }
        }
    }
    if aborted {
        Some(SeekPrerollOutcome::Aborted)
    } else {
        latest_seek.map(SeekPrerollOutcome::SupersededBySeek)
    }
}

impl PlaybackSession {
    /// Attempts to open a media file with default software decoding and default language rules.
    #[allow(dead_code)]
    fn open(path: &PathBuf) -> Result<Self, CoreError> {
        let default_subs = vec!["eng".to_string(), "en".to_string()];
        Self::open_with_hw(path, &HwdecConfig::default(), &[], &default_subs)
    }

    /// Attempts to open a media file or network stream and initialize demuxers, decoders
    /// (with `hwdec`), language-prioritized audio/subtitle tracks, subtitle parsers, and pools.
    fn open_with_hw(
        path: &PathBuf,
        hwdec: &HwdecConfig,
        preferred_audio_langs: &[String],
        preferred_sub_langs: &[String],
    ) -> Result<Self, CoreError> {
        Self::open_with_hw_and_cancel(
            path,
            hwdec,
            preferred_audio_langs,
            preferred_sub_langs,
            Arc::new(AtomicBool::new(false)),
        )
    }

    /// Attempts to open a local media file or cancellable network stream (`http://`, `https://`,
    /// `rtsp://`, `rtmp://`, HLS `.m3u8`, DASH `.mpd`) with `cancel` wired to FFmpeg's
    /// `AVIOInterruptCB` so `Stop`, a newer `OpenFile`, or worker shutdown aborts stalled I/O.
    fn open_with_hw_and_cancel(
        path: &PathBuf,
        hwdec: &HwdecConfig,
        preferred_audio_langs: &[String],
        preferred_sub_langs: &[String],
        cancel: Arc<AtomicBool>,
    ) -> Result<Self, CoreError> {
        let path_str = path.to_string_lossy();
        let is_network_stream = is_network_stream_url(&path_str);

        let demuxer = if is_network_stream {
            let validated_url = validate_stream_url(&path_str)?;
            UniversalDemuxer::open_url(validated_url, cancel)?
        } else {
            if !path.exists() {
                return Err(CoreError::Io(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("File does not exist: {:?}", path),
                )));
            }
            UniversalDemuxer::open_file(path)?
        };

        Self::from_demuxer(
            demuxer,
            path,
            is_network_stream,
            hwdec,
            preferred_audio_langs,
            preferred_sub_langs,
        )
    }

    /// Initializes decoders, track selection, and frame pools from an already-opened
    /// [`UniversalDemuxer`] on the playback worker thread.
    fn from_demuxer(
        mut demuxer: UniversalDemuxer,
        path: &PathBuf,
        is_network_stream: bool,
        hwdec: &HwdecConfig,
        preferred_audio_langs: &[String],
        preferred_sub_langs: &[String],
    ) -> Result<Self, CoreError> {

        let info = demuxer
            .container_info()
            .cloned()
            .ok_or_else(|| CoreError::Runtime("Failed to retrieve container metadata".to_string()))?;

        let duration_ms = info.duration_ms.unwrap_or(0);
        let is_live_stream = info.is_live_stream;

        let available_audio_tracks: Vec<TrackInfo> = info
            .tracks
            .iter()
            .filter(|t| t.track_type == TrackType::Audio)
            .cloned()
            .collect();

        let embedded_subtitle_tracks: Vec<TrackInfo> = info
            .tracks
            .iter()
            .filter(|t| t.track_type == TrackType::Subtitle)
            .cloned()
            .collect();

        let mut available_subtitle_tracks = Vec::new();
        let mut subtitle_embedded_flags = Vec::new();
        let mut stream_to_track_index = HashMap::new();
        for t in embedded_subtitle_tracks {
            let track_idx = available_subtitle_tracks.len();
            let title = t.title.clone().unwrap_or_else(|| {
                if let Some(ref lang) = t.language {
                    format!("Embedded Subtitle [{}]", lang.to_uppercase())
                } else {
                    format!("Embedded Subtitle (Track {})", t.track_id)
                }
            });
            stream_to_track_index.insert(t.track_id, track_idx);
            subtitle_embedded_flags.push((t.is_forced, t.is_default));
            available_subtitle_tracks.push(CommonSubtitleTrack::new(
                t.track_id as usize,
                SubtitleSource::Embedded,
                t.codec_id.clone(),
                t.language.clone(),
                title,
                Vec::new(),
            ));
        }

        let vt = info
            .tracks
            .iter()
            .find(|t| t.track_type == TrackType::Video)
            .cloned();
        let at = select_preferred_audio_track(&available_audio_tracks, preferred_audio_langs)
            .and_then(|idx| available_audio_tracks.get(idx))
            .cloned();

        let video_track_id = vt.as_ref().map(|t| t.track_id);
        let audio_track_id = at.as_ref().map(|t| t.track_id);

        let video_frame_rate = vt
            .as_ref()
            .and_then(|v| demuxer.stream_frame_rate(v.track_id as usize));

        let (external_tracks, has_exact_stem_external_subtitle) = if is_network_stream {
            (Vec::new(), false)
        } else {
            (
                syncverse_demux::subtitles::scan_external_subtitles_with_fps(
                    path,
                    video_frame_rate,
                ),
                !find_exact_stem_sidecar_languages(path).is_empty(),
            )
        };
        available_subtitle_tracks.extend(external_tracks);

        let subtitle_decoders = build_embedded_subtitle_decoders(
            &demuxer,
            &info.tracks,
            &stream_to_track_index,
        );

        let selected_subtitle_track_index = choose_initial_subtitle_track_with_prefs(
            &available_subtitle_tracks,
            &subtitle_embedded_flags,
            has_exact_stem_external_subtitle,
            preferred_sub_langs,
        );
        let subtitle_track_id = selected_subtitle_track_index.and_then(|idx| {
            let t = &available_subtitle_tracks[idx];
            if t.source == SubtitleSource::Embedded {
                Some(t.id as u64)
            } else {
                None
            }
        });

        demuxer.set_active_streams(video_track_id, audio_track_id, false);
        demuxer.set_active_subtitle_track(subtitle_track_id);

        let video_decoder = if let Some(ref track) = vt {
            if let Some(params) = demuxer.stream_parameters(track.track_id as usize) {
                UniversalVideoDecoder::from_parameters_with_hw(&params, hwdec).ok()
            } else {
                UniversalVideoDecoder::from_codec_name_with_hw(
                    &track.codec_id,
                    track.width,
                    track.height,
                    track.codec_private.as_deref(),
                    hwdec,
                )
                .ok()
            }
        } else {
            None
        };

        let audio_decoder = if let Some(ref track) = at {
            let tb = demuxer.stream_time_base(track.track_id as usize);
            if let Some(params) = demuxer.stream_parameters(track.track_id as usize) {
                UniversalAudioDecoder::from_parameters(params, tb).ok()
            } else {
                UniversalAudioDecoder::from_codec_name(
                    &track.codec_id,
                    tb,
                    track.codec_private.as_deref(),
                )
                .ok()
            }
        } else {
            None
        };

        let fallback_notice = video_decoder.as_ref().and_then(|d| {
            d.fallback_reason()
                .map(|r| format!("Hardware decode fallback to software: {r}"))
        });
        let video_metadata = syncverse_ui::gui::dialogs::VideoStreamMetadata {
            width: vt.as_ref().and_then(|v| v.width),
            height: vt.as_ref().and_then(|v| v.height),
            codec: video_decoder
                .as_ref()
                .map(|d| d.decoder_description())
                .or_else(|| vt.as_ref().map(|v| v.codec_id.clone())),
            frame_rate: video_frame_rate,
            bit_depth: vt.as_ref().and_then(|v| v.bit_depth).map(u32::from),
            pixel_format: vt.as_ref().and_then(|v| v.pixel_format.clone()),
            timescale: Some(info.timescale),
            sample_aspect_ratio: vt.as_ref().and_then(|v| v.sample_aspect_ratio),
            rotation_degrees: vt.as_ref().and_then(|v| v.rotation_deg),
        };
        let chapters = demuxer.chapters().to_vec();
        let container_replay_gain = info.replay_gain.clone();

        Ok(Self {
            demuxer,
            video_decoder,
            audio_decoder,
            external_audio: None,
            external_audio_label: None,
            discovered_external_audio: Vec::new(),
            video_track_id,
            audio_track_id,
            available_audio_tracks,
            available_subtitle_tracks,
            selected_subtitle_track_index,
            subtitle_track_id,
            selected_secondary_subtitle_track_index: None,
            secondary_subtitle_track_id: None,
            audio_output_mode: AudioOutputMode::default(),
            preserve_native_sample_rate: false,
            subtitle_decoders,
            duration_ms,
            eof_reached: false,
            pending_video_packets: VecDeque::with_capacity(64),
            unsent_video_packet: None,
            pending_raw_video_packets: VecDeque::with_capacity(64),
            unsent_raw_video_packet: None,
            raw_packet_pool: RawPacketPool::new(),
            embedded_audio_needs_resync: false,
            video_eof_sent: false,
            last_demuxed_video_dts: None,
            last_demuxed_audio_pts_ms: None,
            rgba_pool: RgbaFramePool::new(12),
            planar_pool: PlanarFramePool::new(12),
            video_fps: video_frame_rate,
            video_metadata,
            chapters,
            container_replay_gain,
            fallback_notice,
            is_network_stream,
            is_live_stream,
            stream_url: is_network_stream.then(|| path.to_string_lossy().into_owned()),
        })
    }

    /// Returns the expected output `(sample_rate, channels)` for this session's active audio
    /// decoder (respecting `preserve_native_sample_rate` and `audio_output_mode`), or `None`
    /// if this session has no audio track.
    fn expected_audio_output_format(&self) -> Option<(u32, u16)> {
        let adec = self.audio_decoder.as_ref()?;
        let sr = adec.target_sample_rate().unwrap_or(48_000);
        let src_ch = adec.source_channels();
        let ch = match self.audio_output_mode {
            AudioOutputMode::Mono => 1,
            AudioOutputMode::SurroundPassthrough if src_ch > 0 => src_ch.clamp(1, 8),
            _ => 2,
        };
        if sr > 0 && ch > 0 {
            Some((sr, ch))
        } else {
            None
        }
    }

    /// Releases any buffered raw video packets back into the reusable `RawPacketPool`.
    fn clear_raw_video_queues(&mut self) {
        if let Some((pkt, _)) = self.unsent_raw_video_packet.take() {
            self.raw_packet_pool.release(pkt);
        }
        while let Some((pkt, _)) = self.pending_raw_video_packets.pop_front() {
            self.raw_packet_pool.release(pkt);
        }
    }

    /// Computes the ReplayGain linear multiplier under `mode` (unity `1.0` when `Off` or when
    /// no loudness tags exist) for the currently active audio track (external sidecar if loaded,
    /// otherwise embedded container audio).
    fn active_audio_replay_gain(&self, mode: ReplayGainMode) -> f32 {
        if let Some(ref ext) = self.external_audio {
            return compute_session_replay_gain_linear(ext.replay_gain_tags(), None, mode);
        }
        let track_rg = self
            .audio_track_id
            .and_then(|id| self.available_audio_tracks.iter().find(|t| t.track_id == id))
            .or_else(|| self.available_audio_tracks.first())
            .and_then(|t| t.replay_gain.as_ref());
        compute_session_replay_gain_linear(
            track_rg,
            self.container_replay_gain.as_ref(),
            mode,
        )
    }

    /// Switches the active subtitle track to the specified index (`None` = Off/Disabled).
    /// Returns the human-readable description of the selected track or "Off".
    fn select_subtitle_track(&mut self, track_idx: Option<usize>) -> (Option<usize>, String) {
        let result = match track_idx {
            Some(idx) if idx < self.available_subtitle_tracks.len() => {
                self.selected_subtitle_track_index = Some(idx);
                if self.selected_secondary_subtitle_track_index == Some(idx) {
                    self.selected_secondary_subtitle_track_index = None;
                    self.secondary_subtitle_track_id = None;
                }
                let track = &self.available_subtitle_tracks[idx];
                self.subtitle_track_id = if track.source == SubtitleSource::Embedded {
                    Some(track.id as u64)
                } else {
                    None
                };
                (Some(idx), track.display_label())
            }
            _ => {
                self.selected_subtitle_track_index = None;
                self.subtitle_track_id = None;
                (None, "Off".to_string())
            }
        };
        self.demuxer.set_active_subtitle_tracks(
            self.subtitle_track_id,
            self.secondary_subtitle_track_id,
        );
        result
    }

    /// Switches the optional secondary (dual-subtitle) track to `track_idx` (`None` = Off).
    /// Never allows secondary track to duplicate the active primary subtitle track.
    fn select_secondary_subtitle_track(
        &mut self,
        track_idx: Option<usize>,
    ) -> (Option<usize>, String) {
        let result = match track_idx {
            Some(idx)
                if idx < self.available_subtitle_tracks.len()
                    && self.selected_subtitle_track_index != Some(idx) =>
            {
                self.selected_secondary_subtitle_track_index = Some(idx);
                let track = &self.available_subtitle_tracks[idx];
                self.secondary_subtitle_track_id = if track.source == SubtitleSource::Embedded {
                    Some(track.id as u64)
                } else {
                    None
                };
                (Some(idx), track.display_label())
            }
            _ => {
                self.selected_secondary_subtitle_track_index = None;
                self.secondary_subtitle_track_id = None;
                (None, "Off".to_string())
            }
        };
        self.demuxer.set_active_subtitle_tracks(
            self.subtitle_track_id,
            self.secondary_subtitle_track_id,
        );
        result
    }

    /// Applies the active [`AudioOutputMode`] and native Hi-Res sample-rate preservation setting
    /// to both the open embedded [`UniversalAudioDecoder`] and any active [`ExternalAudioSource`].
    fn apply_audio_decoder_settings(&mut self) {
        let target_rate = if self.preserve_native_sample_rate {
            None
        } else {
            Some(48_000)
        };
        if let Some(ref mut adec) = self.audio_decoder {
            adec.set_output_mode(self.audio_output_mode);
            adec.set_target_sample_rate(target_rate);
        }
        if let Some(ref mut ext) = self.external_audio {
            ext.set_output_mode(self.audio_output_mode);
            ext.set_target_sample_rate(target_rate);
        }
    }

    /// Loads an external audio sidecar file synchronized to `current_pts_ms` (compensated for
    /// `audio_delay_ms`), replacing embedded container audio output until cleared or switched
    /// back to an embedded track.
    fn load_external_audio(
        &mut self,
        path: &Path,
        current_pts_ms: u64,
        audio_delay_ms: i64,
    ) -> Result<String, CoreError> {
        let target_rate = if self.preserve_native_sample_rate {
            None
        } else {
            Some(48_000)
        };
        let mut ext = crate::external_audio::ExternalAudioSource::open(
            path,
            self.audio_output_mode,
            target_rate,
        )
        .map_err(|e| CoreError::Runtime(e.to_string()))?;

        let ext_seek_ms = (current_pts_ms as i64 - audio_delay_ms).max(0) as u64;
        if ext_seek_ms > 0 {
            let _ = ext.seek_ms(ext_seek_ms);
        }

        let label = self
            .discovered_external_audio
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, l)| l.clone())
            .unwrap_or_else(|| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "External Audio".to_string())
            });

        self.external_audio = Some(ext);
        self.external_audio_label = Some(label.clone());
        self.last_demuxed_audio_pts_ms = Some(ext_seek_ms);

        // When a video stream drives primary demuxing, discard embedded audio packets to save CPU.
        if self.video_track_id.is_some() {
            self.demuxer
                .set_active_streams(self.video_track_id, None, false);
            self.demuxer.set_active_subtitle_tracks(
                self.subtitle_track_id,
                self.secondary_subtitle_track_id,
            );
        }

        Ok(label)
    }

    /// Drops any active external audio sidecar track and restores embedded container audio streams.
    ///
    /// Returns `true` if an external audio source was active and cleared.
    fn clear_external_audio(&mut self) -> bool {
        let was_active = self.external_audio.take().is_some();
        self.external_audio_label = None;
        if was_active {
            self.demuxer
                .set_active_streams(self.video_track_id, self.audio_track_id, false);
            self.demuxer.set_active_subtitle_tracks(
                self.subtitle_track_id,
                self.secondary_subtitle_track_id,
            );
            if let Some(ref mut adec) = self.audio_decoder {
                adec.flush_buffers();
            }
        }
        was_active
    }

    /// Prerolls decoded frames from the active external audio source starting at `target_ms`.
    fn preroll_external_audio(
        &mut self,
        target_ms: u64,
        audio_tx: &Sender<AudioWorkerCommand>,
        audio_generation: u64,
        audio_delay_ms: i64,
    ) -> bool {
        let Some(ref mut ext) = self.external_audio else {
            return false;
        };
        let mut sent_any = false;
        const MAX_PREROLL_FRAMES: usize = 256;
        let lead_target = target_ms.saturating_add(250);
        for _ in 0..MAX_PREROLL_FRAMES {
            match ext.next_frame() {
                Ok(Some(pcm)) => {
                    let frame_pts = pcm.pts_ms;
                    self.last_demuxed_audio_pts_ms = Some(frame_pts);
                    if Self::trim_and_send_audio_frames(
                        vec![pcm],
                        target_ms,
                        audio_delay_ms,
                        audio_tx,
                        audio_generation,
                    ) {
                        sent_any = true;
                    }
                    let effective_pts = (frame_pts as i64 + audio_delay_ms).max(0) as u64;
                    if sent_any && effective_pts >= lead_target {
                        break;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
        sent_any
    }

    /// Streams upcoming PCM frames from the active external audio source up to 500 ms ahead
    /// of `clock_pts_ms`, keeping `AudioWorkerCommand::ConfigureFormat` synchronized.
    fn pump_external_audio(
        &mut self,
        clock_pts_ms: f64,
        audio_tx: &Sender<AudioWorkerCommand>,
        audio_generation: u64,
        audio_delay_ms: i64,
        last_audio_format: &mut (u32, u16),
    ) -> bool {
        let Some(ref mut ext) = self.external_audio else {
            return false;
        };
        if ext.is_eof() {
            return false;
        }
        let target_ahead_ms = clock_pts_ms + 500.0;
        let mut pumped = false;
        const MAX_FRAMES_PER_ITER: usize = 16;
        for _ in 0..MAX_FRAMES_PER_ITER {
            if let Some(last_pts) = self.last_demuxed_audio_pts_ms {
                let effective_last = (last_pts as i64 + audio_delay_ms).max(0) as f64;
                if effective_last > target_ahead_ms {
                    break;
                }
            }
            match ext.next_frame() {
                Ok(Some(pcm)) => {
                    self.last_demuxed_audio_pts_ms = Some(pcm.pts_ms);
                    if !pcm.samples.is_empty() {
                        if pcm.sample_rate > 0
                            && pcm.channels > 0
                            && (pcm.sample_rate, pcm.channels) != *last_audio_format
                        {
                            *last_audio_format = (pcm.sample_rate, pcm.channels);
                            let _ = audio_tx.send(AudioWorkerCommand::ConfigureFormat {
                                sample_rate: pcm.sample_rate,
                                channels: pcm.channels,
                            });
                        }
                        let _ = audio_tx.send(AudioWorkerCommand::TimestampedSamples {
                            pts_ms: pcm.pts_ms,
                            samples: pcm.samples,
                            generation: audio_generation,
                        });
                        pumped = true;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
        pumped
    }

    /// Non-disruptively backfills cues for a newly selected embedded subtitle track across
    /// `[current_pts - SUBTITLE_SEEK_BACKTRACK_MS .. catchup_dts]` so cues straddling the
    /// current playback position appear immediately even though unused subtitle streams
    /// were discarded (`AVDISCARD_ALL`) during playback.
    fn backfill_selected_subtitle_non_disruptive(
        &mut self,
        current_pts: u64,
        ui_event_tx: Option<&Sender<UiEvent>>,
    ) {
        if let Some(sub_id) = self.subtitle_track_id {
            self.backfill_embedded_subtitle_stream(sub_id, current_pts, ui_event_tx);
        }
    }

    /// Non-disruptively backfills cues for a newly selected secondary embedded subtitle stream.
    fn backfill_secondary_subtitle_non_disruptive(&mut self, current_pts: u64) {
        if let Some(sub_id) = self.secondary_subtitle_track_id {
            self.backfill_embedded_subtitle_stream(sub_id, current_pts, None);
        }
    }

    /// Internal shared backfill helper for a single embedded subtitle stream `sub_id`.
    fn backfill_embedded_subtitle_stream(
        &mut self,
        sub_id: u64,
        current_pts: u64,
        ui_event_tx: Option<&Sender<UiEvent>>,
    ) {
        let catchup_dts = self.last_demuxed_video_dts;
        let was_eof = self.eof_reached;
        let backtrack_ms = current_pts.saturating_sub(SUBTITLE_SEEK_BACKTRACK_MS);
        let upper_bound_ms = catchup_dts
            .unwrap_or(current_pts)
            .max(current_pts)
            .saturating_add(500);

        if let Some(entry) = self.subtitle_decoders.get_mut(&sub_id) {
            entry.decoder.flush();
        }

        let pacing_video = self.video_track_id;
        let pacing_audio = if pacing_video.is_none() {
            self.audio_track_id
        } else {
            None
        };
        self.demuxer
            .set_active_streams(pacing_video, pacing_audio, false);
        self.demuxer.set_active_subtitle_track(Some(sub_id));
        let _ = self.demuxer.seek_to(backtrack_ms);

        const MAX_SUBTITLE_BACKFILL_PACKETS: usize = 1024;
        let mut packets_read = 0usize;
        while packets_read < MAX_SUBTITLE_BACKFILL_PACKETS {
            match self.demuxer.read_packet() {
                Ok(Some(packet)) => {
                    packets_read += 1;
                    if packet.track_id == sub_id {
                        if let Some(entry) = self.subtitle_decoders.get_mut(&sub_id) {
                            process_embedded_subtitle_packet(
                                entry,
                                &packet.data,
                                packet.pts_ms,
                                packet.duration_ms.unwrap_or(3000),
                                &mut self.available_subtitle_tracks,
                                self.selected_subtitle_track_index,
                                ui_event_tx,
                            );
                        }
                        if !was_eof && packet.pts_ms > upper_bound_ms {
                            break;
                        }
                    } else if !was_eof
                        && (Some(packet.track_id) == pacing_video
                            || Some(packet.track_id) == pacing_audio)
                        && packet.pts_ms >= upper_bound_ms
                    {
                        break;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }

        // Restore active streams and re-align demuxer position cleanly without disrupting video
        // or re-enabling embedded audio while an external audio sidecar is active.
        let restore_audio = if self.external_audio.is_some() && self.video_track_id.is_some() {
            None
        } else {
            self.audio_track_id
        };
        self.demuxer
            .set_active_streams(self.video_track_id, restore_audio, false);
        self.demuxer.set_active_subtitle_tracks(
            self.subtitle_track_id,
            self.secondary_subtitle_track_id,
        );

        if was_eof {
            self.eof_reached = true;
            return;
        }

        if let Some(target_dts) = catchup_dts {
            let _ = self.demuxer.seek_to(target_dts);
            self.eof_reached = false;
            let mut catchup_pkts = 0usize;
            while catchup_pkts < 512 {
                match self.demuxer.read_packet() {
                    Ok(Some(packet)) => {
                        catchup_pkts += 1;
                        if Some(packet.track_id) == self.video_track_id {
                            let pkt_dts = packet.dts_ms.unwrap_or(packet.pts_ms);
                            if pkt_dts > target_dts {
                                self.last_demuxed_video_dts = Some(pkt_dts);
                                self.pending_video_packets.push_back(packet);
                                break;
                            }
                        }
                    }
                    Ok(None) => {
                        self.eof_reached = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
        }
    }

    /// Cycles sequentially to the next available subtitle track (including Off).
    /// Sequence: None -> Some(0) -> Some(1) -> ... -> Some(N-1) -> None.
    fn cycle_subtitle_track(&mut self) -> (Option<usize>, String) {
        if self.available_subtitle_tracks.is_empty() {
            return (None, "Off".to_string());
        }
        let next_idx = match self.selected_subtitle_track_index {
            None => Some(0),
            Some(idx) if idx + 1 < self.available_subtitle_tracks.len() => Some(idx + 1),
            Some(_) => None,
        };
        self.select_subtitle_track(next_idx)
    }

    /// Switches the active audio track to the specified `track_id`.
    ///
    /// Constructs a new `UniversalAudioDecoder` for the selected stream and updates
    /// stream discard masks on the primary demuxer.
    fn select_audio_track(&mut self, track_id: u64) -> Result<String, CoreError> {
        let track = self
            .available_audio_tracks
            .iter()
            .find(|t| t.track_id == track_id)
            .cloned()
            .ok_or_else(|| CoreError::Runtime(format!("Audio track ID {} not found", track_id)))?;

        let tb = self.demuxer.stream_time_base(track.track_id as usize);
        let new_decoder = if let Some(params) = self.demuxer.stream_parameters(track.track_id as usize)
        {
            UniversalAudioDecoder::from_parameters(params, tb)?
        } else {
            UniversalAudioDecoder::from_codec_name(
                &track.codec_id,
                tb,
                track.codec_private.as_deref(),
            )?
        };

        self.external_audio = None;
        self.external_audio_label = None;
        self.embedded_audio_needs_resync = false;
        self.audio_decoder = Some(new_decoder);
        self.apply_audio_decoder_settings();
        self.audio_track_id = Some(track_id);
        self.demuxer
            .set_active_streams(self.video_track_id, Some(track_id), false);
        self.demuxer.set_active_subtitle_tracks(
            self.subtitle_track_id,
            self.secondary_subtitle_track_id,
        );

        let desc = format_track_info(&track);
        Ok(desc)
    }

    /// Cycles sequentially to the next available audio track, wrapping around to 0.
    ///
    /// Returns the newly selected track ID and description on success, or None if no audio tracks exist.
    fn cycle_audio_track(&mut self) -> Option<(u64, String)> {
        if self.available_audio_tracks.is_empty() {
            return None;
        }

        let current_idx = self
            .available_audio_tracks
            .iter()
            .position(|t| Some(t.track_id) == self.audio_track_id)
            .unwrap_or(0);

        let next_idx = (current_idx + 1) % self.available_audio_tracks.len();
        let next_track_id = self.available_audio_tracks[next_idx].track_id;

        match self.select_audio_track(next_track_id) {
            Ok(desc) => Some((next_track_id, desc)),
            Err(e) => {
                eprintln!("[WARN] Failed to switch to audio track {next_track_id}: {e}");
                None
            }
        }
    }

    /// Emits decoded PCM frames with boundary trimming at `target_ms` and unity software gain.
    fn trim_and_send_audio_frames(
        pcm_frames: Vec<syncverse_codecs::AudioFramePCM>,
        target_ms: u64,
        audio_delay_ms: i64,
        audio_tx: &Sender<AudioWorkerCommand>,
        audio_generation: u64,
    ) -> bool {
        let mut sent_any = false;
        for mut pcm in pcm_frames {
            let effective_pts = (pcm.pts_ms as i64 + audio_delay_ms).max(0) as u64;
            if effective_pts < target_ms {
                let diff_ms = target_ms - effective_pts;
                let num_frames = (diff_ms * pcm.sample_rate as u64 / 1000) as usize;
                let float_count = num_frames * pcm.channels as usize;
                if float_count < pcm.samples.len() {
                    pcm.samples.drain(0..float_count);
                    pcm.pts_ms = pcm.pts_ms.saturating_add(diff_ms);
                } else {
                    continue;
                }
            }
            if !pcm.samples.is_empty() {
                if pcm.sample_rate > 0 && pcm.channels > 0 {
                    let _ = audio_tx.send(AudioWorkerCommand::ConfigureFormat {
                        sample_rate: pcm.sample_rate,
                        channels: pcm.channels,
                    });
                }
                let _ = audio_tx.send(AudioWorkerCommand::TimestampedSamples {
                    pts_ms: pcm.pts_ms,
                    samples: pcm.samples,
                    generation: audio_generation,
                });
                sent_any = true;
            }
        }
        sent_any
    }

    /// Receives a single decoded video frame from `vdec` into either the planar GPU frame pool
    /// or the packed RGBA frame pool.
    #[inline]
    fn receive_video_frame_from_decoder(
        vdec: &mut UniversalVideoDecoder,
        rgba_pool: &RgbaFramePool,
        planar_pool: &PlanarFramePool,
        use_planar: bool,
        generation: u64,
    ) -> Option<DecodedVideoFrame> {
        if use_planar {
            vdec.receive_frame_planar_pooled(planar_pool, generation)
                .ok()
                .flatten()
                .map(DecodedVideoFrame::Planar)
        } else {
            vdec.receive_frame_rgba_pooled(rgba_pool, generation)
                .ok()
                .flatten()
                .map(DecodedVideoFrame::Rgba)
        }
    }

    /// Receives a preroll video frame at or after `target_ms` from `vdec` into either the planar
    /// GPU frame pool or the packed RGBA frame pool.
    #[inline]
    fn receive_preroll_video_frame_from_decoder(
        vdec: &mut UniversalVideoDecoder,
        target_ms: u64,
        rgba_pool: &RgbaFramePool,
        planar_pool: &PlanarFramePool,
        use_planar: bool,
        generation: u64,
    ) -> Option<DecodedVideoFrame> {
        if use_planar {
            vdec.receive_preroll_or_planar_pooled(target_ms, planar_pool, generation)
                .ok()
                .flatten()
                .map(DecodedVideoFrame::Planar)
        } else {
            vdec.receive_preroll_or_rgba_pooled(target_ms, rgba_pool, generation)
                .ok()
                .flatten()
                .map(DecodedVideoFrame::Rgba)
        }
    }

    /// Decodes the next single video frame in stream order without flushing the decoder
    /// or re-seeking from the previous keyframe, enabling <5ms forward frame-stepping.
    fn decode_next_video_frame(
        &mut self,
        use_planar: bool,
        subtitle_delay_ms: i64,
        ui_event_tx: Option<&Sender<UiEvent>>,
    ) -> Option<DecodedVideoFrame> {
        let video_track_id = self.video_track_id?;
        let mut frame_out: Option<DecodedVideoFrame> = None;

        // 1. Check if the decoder already has a reordered frame ready in its output queue.
        if let Some(ref mut vdec) = self.video_decoder {
            if let Some(frame) = Self::receive_video_frame_from_decoder(
                vdec,
                &self.rgba_pool,
                &self.planar_pool,
                use_planar,
                0,
            ) {
                frame_out = Some(frame);
            }
        }

        // 2. Otherwise feed queued/demuxed video packets until exactly one frame emerges.
        if frame_out.is_none() {
            const MAX_STEP_VIDEO_PACKETS: usize = 64;
            const MAX_STEP_TOTAL_PACKETS: usize = 256;
            let mut video_packets_fed = 0usize;
            let mut total_packets = 0usize;

            while frame_out.is_none()
                && video_packets_fed < MAX_STEP_VIDEO_PACKETS
                && total_packets < MAX_STEP_TOTAL_PACKETS
            {
                let next_packet = if let Some(pkt) = self.unsent_video_packet.take() {
                    Some(pkt)
                } else if let Some(pkt) = self.pending_video_packets.pop_front() {
                    Some(pkt)
                } else if let Some((mut raw_pkt, meta)) = self
                    .unsent_raw_video_packet
                    .take()
                    .or_else(|| self.pending_raw_video_packets.pop_front())
                {
                    if let Some(ref mut vdec) = self.video_decoder {
                        video_packets_fed += 1;
                        raw_pkt.set_pts(Some(meta.pts_ms as i64));
                        raw_pkt.set_dts(meta.dts_ms.map(|d| d as i64));
                        match vdec.try_send_raw_packet(&raw_pkt) {
                            Ok(true) => {
                                self.raw_packet_pool.release(raw_pkt);
                                if let Some(frame) = Self::receive_video_frame_from_decoder(
                                    vdec,
                                    &self.rgba_pool,
                                    &self.planar_pool,
                                    use_planar,
                                    0,
                                ) {
                                    frame_out = Some(frame);
                                }
                            }
                            Ok(false) => {
                                if let Some(frame) = Self::receive_video_frame_from_decoder(
                                    vdec,
                                    &self.rgba_pool,
                                    &self.planar_pool,
                                    use_planar,
                                    0,
                                ) {
                                    frame_out = Some(frame);
                                    self.unsent_raw_video_packet = Some((raw_pkt, meta));
                                } else {
                                    self.unsent_raw_video_packet = Some((raw_pkt, meta));
                                    break;
                                }
                            }
                            Err(_) => {
                                self.raw_packet_pool.release(raw_pkt);
                                break;
                            }
                        }
                        continue;
                    } else {
                        self.raw_packet_pool.release(raw_pkt);
                        break;
                    }
                } else if self.eof_reached {
                    None
                } else {
                    match self.demuxer.read_packet() {
                        Ok(Some(packet)) => {
                            total_packets += 1;
                            if packet.track_id == video_track_id {
                                let pkt_dts = packet.dts_ms.unwrap_or(packet.pts_ms);
                                self.last_demuxed_video_dts = Some(pkt_dts);
                                Some(packet)
                            } else {
                                if let Some(entry) =
                                    self.subtitle_decoders.get_mut(&packet.track_id)
                                {
                                    process_embedded_subtitle_packet(
                                        entry,
                                        &packet.data,
                                        packet.pts_ms,
                                        packet.duration_ms.unwrap_or(3000),
                                        &mut self.available_subtitle_tracks,
                                        self.selected_subtitle_track_index,
                                        ui_event_tx,
                                    );
                                }
                                continue;
                            }
                        }
                        Ok(None) => {
                            self.eof_reached = true;
                            None
                        }
                        Err(_) => break,
                    }
                };

                let Some(ref mut vdec) = self.video_decoder else {
                    break;
                };

                match next_packet {
                    Some(packet) => {
                        video_packets_fed += 1;
                        match vdec.try_send_packet_with_dts(
                            &packet.data,
                            packet.pts_ms,
                            packet.dts_ms,
                            packet.is_keyframe,
                        ) {
                            Ok(true) => {
                                if let Some(frame) = Self::receive_video_frame_from_decoder(
                                    vdec,
                                    &self.rgba_pool,
                                    &self.planar_pool,
                                    use_planar,
                                    0,
                                ) {
                                    frame_out = Some(frame);
                                }
                            }
                            Ok(false) => {
                                // Decoder buffer full (EAGAIN): pop one frame and retain packet for next step.
                                if let Some(frame) = Self::receive_video_frame_from_decoder(
                                    vdec,
                                    &self.rgba_pool,
                                    &self.planar_pool,
                                    use_planar,
                                    0,
                                ) {
                                    frame_out = Some(frame);
                                    self.unsent_video_packet = Some(packet);
                                } else {
                                    self.unsent_video_packet = Some(packet);
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    None => {
                        if self.eof_reached && !self.video_eof_sent {
                            let _ = vdec.send_eof();
                            self.video_eof_sent = true;
                        }
                        if let Some(frame) = Self::receive_video_frame_from_decoder(
                            vdec,
                            &self.rgba_pool,
                            &self.planar_pool,
                            use_planar,
                            0,
                        ) {
                            frame_out = Some(frame);
                        }
                        break;
                    }
                }
            }
        }

        if let Some(DecodedVideoFrame::Rgba(ref mut frame)) = frame_out {
            let pts_ms = frame.pts_ms;
            let active_sub = self
                .selected_subtitle_track_index
                .and_then(|idx| self.available_subtitle_tracks.get(idx));
            composite_active_bitmap_subtitle(frame, active_sub, pts_ms, subtitle_delay_ms);
        }

        frame_out
    }

    /// Performs synchronous random-access seek and keyframe preroll forward to `target_ms`.
    ///
    /// Never pops from `video_ring` (worker owns the producer side only). Decodes up to 600
    /// reference video packets into the active frame pool (`PlanarFramePool` or `RgbaFramePool`),
    /// handles near-EOF draining safely, decodes interleaved embedded subtitles, and checks
    /// `command_rx` mid-GOP so rapid scrubbing aborts superseded seeks immediately without losing
    /// non-seek commands.
    #[allow(clippy::too_many_arguments)]
    fn seek_preroll(
        &mut self,
        target_ms: u64,
        use_planar: bool,
        audio_tx: &Sender<AudioWorkerCommand>,
        audio_generation: u64,
        audio_delay_ms: i64,
        subtitle_delay_ms: i64,
        ui_event_tx: Option<&Sender<UiEvent>>,
        command_rx: Option<&Receiver<PlayerCommand>>,
        mut deferred_commands: Option<&mut VecDeque<PlayerCommand>>,
        running: Option<&AtomicBool>,
    ) -> SeekPrerollOutcome {
        self.pending_video_packets.clear();
        self.unsent_video_packet = None;
        self.clear_raw_video_queues();
        self.embedded_audio_needs_resync = false;
        self.video_eof_sent = false;
        for entry in self.subtitle_decoders.values_mut() {
            entry.decoder.flush();
        }

        // Bounded subtitle backtrack-on-seek: when an embedded subtitle track is active and
        // seeking past 0 ms, scan a bounded backtrack window so cues straddling `target_ms`
        // whose packets precede the landed video keyframe display immediately.
        if let Some(sub_id) = self.subtitle_track_id {
            if target_ms > 0 {
                let backtrack_ms = target_ms.saturating_sub(SUBTITLE_SEEK_BACKTRACK_MS);
                let pacing_video = self.video_track_id;
                let pacing_audio = if pacing_video.is_none() {
                    self.audio_track_id
                } else {
                    None
                };
                self.demuxer
                    .set_active_streams(pacing_video, pacing_audio, false);
                self.demuxer.set_active_subtitle_track(Some(sub_id));
                let _ = self.demuxer.seek_to(backtrack_ms);

                const MAX_SUBTITLE_BACKTRACK_PACKETS: usize = 1024;
                let mut bt_packets = 0usize;
                let mut bt_interrupt: Option<SeekPrerollOutcome> = None;
                while bt_packets < MAX_SUBTITLE_BACKTRACK_PACKETS {
                    if bt_packets & 15 == 0 {
                        if let Some(interrupt) = poll_seek_interrupt(
                            command_rx,
                            deferred_commands.as_deref_mut(),
                            running,
                        ) {
                            bt_interrupt = Some(interrupt);
                            break;
                        }
                    }
                    match self.demuxer.read_packet() {
                        Ok(Some(packet)) => {
                            bt_packets += 1;
                            if packet.track_id == sub_id {
                                if let Some(entry) = self.subtitle_decoders.get_mut(&sub_id) {
                                    process_embedded_subtitle_packet(
                                        entry,
                                        &packet.data,
                                        packet.pts_ms,
                                        packet.duration_ms.unwrap_or(3000),
                                        &mut self.available_subtitle_tracks,
                                        self.selected_subtitle_track_index,
                                        ui_event_tx,
                                    );
                                }
                                if packet.pts_ms > target_ms {
                                    break;
                                }
                            } else if (Some(packet.track_id) == pacing_video
                                || Some(packet.track_id) == pacing_audio)
                                && packet.pts_ms >= target_ms
                            {
                                break;
                            }
                        }
                        Ok(None) | Err(_) => break,
                    }
                }

                // Always restore normal active stream masks before main seek or interrupt return,
                // keeping embedded audio discarded when an external audio sidecar is active.
                let restore_audio = if self.external_audio.is_some() && self.video_track_id.is_some()
                {
                    None
                } else {
                    self.audio_track_id
                };
                self.demuxer
                    .set_active_streams(self.video_track_id, restore_audio, false);
                self.demuxer.set_active_subtitle_tracks(
                    self.subtitle_track_id,
                    self.secondary_subtitle_track_id,
                );
                if let Some(interrupt) = bt_interrupt {
                    return interrupt;
                }
            }
        }

        let _ = self.demuxer.seek_to(target_ms);
        self.last_demuxed_video_dts = Some(target_ms);
        self.last_demuxed_audio_pts_ms = Some(target_ms);

        if let Some(ref mut vdec) = self.video_decoder {
            vdec.flush();
        }
        if let Some(ref mut adec) = self.audio_decoder {
            adec.flush_buffers();
        }
        if let Some(ref mut ext) = self.external_audio {
            let ext_target = (target_ms as i64 - audio_delay_ms).max(0) as u64;
            let _ = ext.seek_ms(ext_target);
            self.last_demuxed_audio_pts_ms = Some(ext_target);
        }
        self.eof_reached = false;

        let mut first_video_frame: Option<DecodedVideoFrame> = None;
        let mut last_drained_frame: Option<DecodedVideoFrame> = None;
        let mut first_audio_sent = false;

        const MAX_VIDEO_PREROLL_PACKETS: usize = 600;
        const MAX_TOTAL_READ_PACKETS: usize = 5000;
        let mut video_packets_sent = 0usize;
        let mut packets_read = 0usize;

        while packets_read < MAX_TOTAL_READ_PACKETS {
            if packets_read & 3 == 0 {
                if let Some(interrupt) =
                    poll_seek_interrupt(command_rx, deferred_commands.as_deref_mut(), running)
                {
                    return interrupt;
                }
            }
            match self.demuxer.read_packet() {
                Ok(Some(packet)) => {
                    packets_read += 1;

                    if Some(packet.track_id) == self.video_track_id {
                        let pkt_dts = packet.dts_ms.unwrap_or(packet.pts_ms);
                        self.last_demuxed_video_dts = Some(pkt_dts);
                        if first_video_frame.is_none() {
                            if video_packets_sent >= MAX_VIDEO_PREROLL_PACKETS {
                                self.pending_video_packets.push_back(packet);
                                break;
                            }
                            if let Some(ref mut vdec) = self.video_decoder {
                                let mut sent = false;
                                for _ in 0..16 {
                                    match vdec.try_send_packet_with_dts(
                                        &packet.data,
                                        packet.pts_ms,
                                        packet.dts_ms,
                                        packet.is_keyframe,
                                    ) {
                                        Ok(true) => {
                                            sent = true;
                                            break;
                                        }
                                        Ok(false) => {
                                            if let Some(frame) =
                                                Self::receive_preroll_video_frame_from_decoder(
                                                    vdec,
                                                    target_ms,
                                                    &self.rgba_pool,
                                                    &self.planar_pool,
                                                    use_planar,
                                                    0,
                                                )
                                            {
                                                first_video_frame = Some(frame);
                                                break;
                                            }
                                        }
                                        Err(_) => break,
                                    }
                                }
                                if sent {
                                    video_packets_sent += 1;
                                    if let Some(frame) =
                                        Self::receive_preroll_video_frame_from_decoder(
                                            vdec,
                                            target_ms,
                                            &self.rgba_pool,
                                            &self.planar_pool,
                                            use_planar,
                                            0,
                                        )
                                    {
                                        first_video_frame = Some(frame);
                                    }
                                } else if first_video_frame.is_none() {
                                    self.unsent_video_packet = Some(packet);
                                    break;
                                } else {
                                    self.pending_video_packets.push_back(packet);
                                }
                            }
                        } else {
                            self.pending_video_packets.push_back(packet);
                        }
                    } else if self.external_audio.is_none()
                        && Some(packet.track_id) == self.audio_track_id
                    {
                        let dur = packet.duration_ms.unwrap_or(25);
                        let delayed_pts = (packet.pts_ms as i64 + audio_delay_ms).max(0) as u64;
                        if delayed_pts + dur >= target_ms {
                            self.last_demuxed_audio_pts_ms = Some(packet.pts_ms);
                            if let Some(ref mut adec) = self.audio_decoder {
                                if let Ok(pcm_frames) = decode_audio_packet(adec, &packet) {
                                    if Self::trim_and_send_audio_frames(
                                        pcm_frames,
                                        target_ms,
                                        audio_delay_ms,
                                        audio_tx,
                                        audio_generation,
                                    ) {
                                        first_audio_sent = true;
                                    }
                                }
                            }
                        }
                    } else if let Some(entry) = self.subtitle_decoders.get_mut(&packet.track_id) {
                        process_embedded_subtitle_packet(
                            entry,
                            &packet.data,
                            packet.pts_ms,
                            packet.duration_ms.unwrap_or(3000),
                            &mut self.available_subtitle_tracks,
                            self.selected_subtitle_track_index,
                            ui_event_tx,
                        );
                    }

                    let v_done = self.video_track_id.is_none() || first_video_frame.is_some();
                    let a_done = self.audio_track_id.is_none()
                        || self.external_audio.is_some()
                        || first_audio_sent;
                    if v_done && a_done {
                        break;
                    }
                }
                Ok(None) => {
                    self.eof_reached = true;
                    break;
                }
                Err(_) => break,
            }
        }

        if let Some(interrupt) =
            poll_seek_interrupt(command_rx, deferred_commands.as_deref_mut(), running)
        {
            return interrupt;
        }

        // Near-EOF or extreme-GOP drain fallback so a valid frame is surfaced instead of blanking
        if first_video_frame.is_none() {
            if let Some(ref mut vdec) = self.video_decoder {
                if self.eof_reached && !self.video_eof_sent {
                    let _ = vdec.send_eof();
                    self.video_eof_sent = true;
                }
                while let Some(frame) = Self::receive_video_frame_from_decoder(
                    vdec,
                    &self.rgba_pool,
                    &self.planar_pool,
                    use_planar,
                    0,
                ) {
                    last_drained_frame = Some(frame);
                }
                if last_drained_frame.is_some() {
                    first_video_frame = last_drained_frame;
                } else if self.eof_reached && target_ms > 0 {
                    // Demuxer landed right past the final packet; step back slightly and recover last frame
                    let fallback_ms = target_ms.saturating_sub(500);
                    let _ = self.demuxer.seek_to(fallback_ms);
                    vdec.flush();
                    self.eof_reached = false;
                    self.video_eof_sent = false;
                    let mut fallback_pkts = 0usize;
                    while fallback_pkts < 64 {
                        if fallback_pkts & 3 == 0 {
                            if let Some(interrupt) = poll_seek_interrupt(
                                command_rx,
                                deferred_commands.as_deref_mut(),
                                running,
                            ) {
                                return interrupt;
                            }
                        }
                        match self.demuxer.read_packet() {
                            Ok(Some(packet)) => {
                                if Some(packet.track_id) == self.video_track_id {
                                    fallback_pkts += 1;
                                    let _ = vdec.try_send_packet_with_dts(
                                        &packet.data,
                                        packet.pts_ms,
                                        packet.dts_ms,
                                        packet.is_keyframe,
                                    );
                                    while let Some(frame) = Self::receive_video_frame_from_decoder(
                                        vdec,
                                        &self.rgba_pool,
                                        &self.planar_pool,
                                        use_planar,
                                        0,
                                    ) {
                                        last_drained_frame = Some(frame);
                                    }
                                }
                            }
                            Ok(None) => {
                                self.eof_reached = true;
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    if self.eof_reached && !self.video_eof_sent {
                        let _ = vdec.send_eof();
                        self.video_eof_sent = true;
                        while let Some(frame) = Self::receive_video_frame_from_decoder(
                            vdec,
                            &self.rgba_pool,
                            &self.planar_pool,
                            use_planar,
                            0,
                        ) {
                            last_drained_frame = Some(frame);
                        }
                    }
                    first_video_frame = last_drained_frame;
                }
            }
        }

        let actual_landed_pts = if let Some(ref f) = first_video_frame {
            f.pts_ms()
        } else {
            target_ms
        };

        if self.external_audio.is_some() {
            if actual_landed_pts != target_ms {
                if let Some(ref mut ext) = self.external_audio {
                    let ext_target = (actual_landed_pts as i64 - audio_delay_ms).max(0) as u64;
                    let _ = ext.seek_ms(ext_target);
                    self.last_demuxed_audio_pts_ms = Some(ext_target);
                }
            }
            self.preroll_external_audio(
                actual_landed_pts,
                audio_tx,
                audio_generation,
                audio_delay_ms,
            );
        }

        // Composite active bitmap subtitle onto packed RGBA frames only (planar frames emit
        // UiEvent::BitmapSubtitleOverlay with zero CPU RGBA alpha-blending on the decode thread).
        if let Some(DecodedVideoFrame::Rgba(ref mut frame)) = first_video_frame {
            let pts_ms = frame.pts_ms;
            let active_sub = self
                .selected_subtitle_track_index
                .and_then(|idx| self.available_subtitle_tracks.get(idx));
            composite_active_bitmap_subtitle(frame, active_sub, pts_ms, subtitle_delay_ms);
        }

        SeekPrerollOutcome::Completed(actual_landed_pts, first_video_frame.map(Box::new))
    }

    /// Performs non-disruptive audio track catch-up preroll without flushing video or resetting clock.
    fn switch_audio_track_preroll(
        &mut self,
        current_pts: u64,
        audio_tx: &Sender<AudioWorkerCommand>,
        audio_generation: u64,
        audio_delay_ms: i64,
    ) {
        let catchup_dts = self.last_demuxed_video_dts;
        let _ = self.demuxer.seek_to(current_pts);
        self.eof_reached = false;

        let max_packets = 5000;
        let mut packets_read = 0;

        while packets_read < max_packets {
            match self.demuxer.read_packet() {
                Ok(Some(packet)) => {
                    packets_read += 1;

                    if Some(packet.track_id) == self.audio_track_id {
                        let dur = packet.duration_ms.unwrap_or(25);
                        let delayed_pts = (packet.pts_ms as i64 + audio_delay_ms).max(0) as u64;
                        if delayed_pts + dur >= current_pts {
                            self.last_demuxed_audio_pts_ms = Some(packet.pts_ms);
                            if let Some(ref mut adec) = self.audio_decoder {
                                if let Ok(pcm_frames) = decode_audio_packet(adec, &packet) {
                                    Self::trim_and_send_audio_frames(
                                        pcm_frames,
                                        current_pts,
                                        audio_delay_ms,
                                        audio_tx,
                                        audio_generation,
                                    );
                                }
                            }
                        }
                    } else if Some(packet.track_id) == self.video_track_id {
                        let pkt_dts = packet.dts_ms.unwrap_or(packet.pts_ms);
                        if let Some(target_dts) = catchup_dts {
                            if pkt_dts > target_dts {
                                self.last_demuxed_video_dts = Some(pkt_dts);
                                self.pending_video_packets.push_back(packet);
                                break;
                            }
                        } else if packet.pts_ms >= current_pts {
                            self.last_demuxed_video_dts = Some(pkt_dts);
                            self.pending_video_packets.push_back(packet);
                            break;
                        }
                    }

                    if self.video_track_id.is_none() && packet.pts_ms >= current_pts + 500 {
                        break;
                    }
                }
                Ok(None) => {
                    self.eof_reached = true;
                    break;
                }
                Err(_) => break,
            }
        }
    }
}

/// Attempts non-blocking packet submission (`try_send_packet_with_dts`) with `EAGAIN` drain/retry,
/// routing decoded frames into either the GPU-native planar ring (emitting
/// `UiEvent::BitmapSubtitleOverlay` with zero CPU alpha-blending) or the legacy packed RGBA ring
/// (compositing active bitmap subtitles onto RGBA frames) and recording presented PTS values into `pts_hist`.
#[allow(clippy::too_many_arguments)]
fn feed_video_packet_with_backpressure(
    packet: DemuxPacket,
    vdec: &mut UniversalVideoDecoder,
    rgba_pool: &RgbaFramePool,
    planar_pool: &PlanarFramePool,
    unsent_video_packet: &mut Option<DemuxPacket>,
    active_subtitle_track: Option<&CommonSubtitleTrack>,
    subtitle_delay_ms: i64,
    generation: u64,
    video_sink: &mut WorkerVideoSink,
    ui_event_tx: Option<&Sender<UiEvent>>,
    pts_hist: &mut PtsHistory,
) {
    let mut drain_ready = |vdec: &mut UniversalVideoDecoder, video_sink: &mut WorkerVideoSink| {
        let use_planar = video_sink.is_planar();
        while !video_sink.has_overflow() {
            if use_planar {
                match vdec.receive_frame_planar_pooled(planar_pool, generation) {
                    Ok(Some(planar)) => {
                        let pts_ms = planar.pts_ms;
                        let (w, h) = (planar.width, planar.height);
                        video_sink.sync_bitmap_subtitle(
                            active_subtitle_track,
                            pts_ms,
                            subtitle_delay_ms,
                            w,
                            h,
                            ui_event_tx,
                        );
                        if !video_sink.push_stamped(DecodedVideoFrame::Planar(planar), generation) {
                            break;
                        }
                        pts_hist.push(pts_ms);
                    }
                    _ => break,
                }
            } else {
                match vdec.receive_frame_rgba_pooled(rgba_pool, generation) {
                    Ok(Some(mut rgba)) => {
                        let pts_ms = rgba.pts_ms;
                        composite_active_bitmap_subtitle(
                            &mut rgba,
                            active_subtitle_track,
                            pts_ms,
                            subtitle_delay_ms,
                        );
                        if !video_sink.push_stamped(DecodedVideoFrame::Rgba(rgba), generation) {
                            break;
                        }
                        pts_hist.push(pts_ms);
                    }
                    _ => break,
                }
            }
        }
    };

    match vdec.try_send_packet_with_dts(
        &packet.data,
        packet.pts_ms,
        packet.dts_ms,
        packet.is_keyframe,
    ) {
        Ok(true) => {
            drain_ready(vdec, video_sink);
        }
        Ok(false) => {
            // Decoder input queue full (EAGAIN): drain decoded output frames and retry once
            drain_ready(vdec, video_sink);
            if video_sink.has_overflow() {
                *unsent_video_packet = Some(packet);
                return;
            }
            match vdec.try_send_packet_with_dts(
                &packet.data,
                packet.pts_ms,
                packet.dts_ms,
                packet.is_keyframe,
            ) {
                Ok(true) => {
                    drain_ready(vdec, video_sink);
                }
                Ok(false) => {
                    *unsent_video_packet = Some(packet);
                }
                Err(_) => {}
            }
        }
        Err(_) => {}
    }
}

/// Zero-copy raw-packet counterpart to [`feed_video_packet_with_backpressure`].
///
/// Normalizes `raw_pkt`'s PTS/DTS header fields to container-normalized milliseconds from `meta`
/// (zero payload copy), submits via `UniversalVideoDecoder::try_send_raw_packet`, drains decoded
/// frames into `video_sink`, and either returns `raw_pkt` to `raw_packet_pool` or parks it in
/// `unsent_raw_video_packet` on `EAGAIN`.
#[allow(clippy::too_many_arguments)]
fn feed_raw_video_packet_with_backpressure(
    mut raw_pkt: ffmpeg_next::Packet,
    meta: RawPacketMeta,
    vdec: &mut UniversalVideoDecoder,
    rgba_pool: &RgbaFramePool,
    planar_pool: &PlanarFramePool,
    raw_packet_pool: &mut RawPacketPool,
    unsent_raw_video_packet: &mut Option<(ffmpeg_next::Packet, RawPacketMeta)>,
    active_subtitle_track: Option<&CommonSubtitleTrack>,
    subtitle_delay_ms: i64,
    generation: u64,
    video_sink: &mut WorkerVideoSink,
    ui_event_tx: Option<&Sender<UiEvent>>,
    pts_hist: &mut PtsHistory,
) {
    let mut drain_ready = |vdec: &mut UniversalVideoDecoder, video_sink: &mut WorkerVideoSink| {
        let use_planar = video_sink.is_planar();
        while !video_sink.has_overflow() {
            if use_planar {
                match vdec.receive_frame_planar_pooled(planar_pool, generation) {
                    Ok(Some(planar)) => {
                        let pts_ms = planar.pts_ms;
                        let (w, h) = (planar.width, planar.height);
                        video_sink.sync_bitmap_subtitle(
                            active_subtitle_track,
                            pts_ms,
                            subtitle_delay_ms,
                            w,
                            h,
                            ui_event_tx,
                        );
                        if !video_sink.push_stamped(DecodedVideoFrame::Planar(planar), generation) {
                            break;
                        }
                        pts_hist.push(pts_ms);
                    }
                    _ => break,
                }
            } else {
                match vdec.receive_frame_rgba_pooled(rgba_pool, generation) {
                    Ok(Some(mut rgba)) => {
                        let pts_ms = rgba.pts_ms;
                        composite_active_bitmap_subtitle(
                            &mut rgba,
                            active_subtitle_track,
                            pts_ms,
                            subtitle_delay_ms,
                        );
                        if !video_sink.push_stamped(DecodedVideoFrame::Rgba(rgba), generation) {
                            break;
                        }
                        pts_hist.push(pts_ms);
                    }
                    _ => break,
                }
            }
        }
    };

    raw_pkt.set_pts(Some(meta.pts_ms as i64));
    raw_pkt.set_dts(meta.dts_ms.map(|d| d as i64));

    match vdec.try_send_raw_packet(&raw_pkt) {
        Ok(true) => {
            raw_packet_pool.release(raw_pkt);
            drain_ready(vdec, video_sink);
        }
        Ok(false) => {
            drain_ready(vdec, video_sink);
            if video_sink.has_overflow() {
                *unsent_raw_video_packet = Some((raw_pkt, meta));
                return;
            }
            match vdec.try_send_raw_packet(&raw_pkt) {
                Ok(true) => {
                    raw_packet_pool.release(raw_pkt);
                    drain_ready(vdec, video_sink);
                }
                Ok(false) => {
                    *unsent_raw_video_packet = Some((raw_pkt, meta));
                }
                Err(_) => {
                    raw_packet_pool.release(raw_pkt);
                }
            }
        }
        Err(_) => {
            raw_packet_pool.release(raw_pkt);
        }
    }
}

/// Flushes and re-aligns embedded audio via `switch_audio_track_preroll` when resuming playback
/// after one or more fast-path forward frame steps (`StepFrame { forward: true }`).
fn resync_embedded_audio_if_needed(
    session: &mut Option<PlaybackSession>,
    current_pts: u64,
    audio_tx: &Sender<AudioWorkerCommand>,
    audio_generation: u64,
    audio_delay_ms: i64,
) {
    if let Some(ref mut sess) = session {
        if sess.embedded_audio_needs_resync {
            sess.embedded_audio_needs_resync = false;
            if sess.external_audio.is_none() && sess.audio_track_id.is_some() {
                if let Some(ref mut adec) = sess.audio_decoder {
                    adec.flush_buffers();
                }
                sess.switch_audio_track_preroll(
                    current_pts,
                    audio_tx,
                    audio_generation,
                    audio_delay_ms,
                );
            }
        }
    }
}

/// Synchronizes interruptible session seek preroll, `PLAYBACK_STATE_SEEKING` snapshot emission,
/// `MasterClock` epoch update, stamped first frame push, and audio worker reset/pause state
/// without ever calling `video_ring.try_pop()`.
#[allow(clippy::too_many_arguments)]
fn perform_session_seek(
    sess: &mut PlaybackSession,
    target_ms: u64,
    was_playing: bool,
    clock: &MasterClock,
    video_sink: &mut WorkerVideoSink,
    audio_tx: &Sender<AudioWorkerCommand>,
    current_audio_generation: &mut u64,
    audio_delay_ms: i64,
    subtitle_delay_ms: i64,
    event_tx: &Sender<UiEvent>,
    exchange: &TripleBufferSnapshotExchange,
    last_published_snapshot: &mut PlayerUiSnapshot,
    command_rx: Option<&Receiver<PlayerCommand>>,
    mut deferred_commands: Option<&mut VecDeque<PlayerCommand>>,
    running: Option<&AtomicBool>,
) -> u64 {
    let mut active_target = target_ms;

    loop {
        video_sink.clear_overflow();
        let now = Instant::now();
        clock.set_state(now, PlaybackState::Seeking);

        // Immediately surface PLAYBACK_STATE_SEEKING (2) to UI while prerolling the GOP.
        let mut seeking_snap = *last_published_snapshot;
        seeking_snap.media_position_pts = active_target.saturating_mul(1_000_000);
        seeking_snap.media_duration_pts = sess.duration_ms.saturating_mul(1_000_000);
        seeking_snap.playback_state =
            (seeking_snap.playback_state & !0xFF) | PLAYBACK_STATE_SEEKING;
        *last_published_snapshot = seeking_snap;
        exchange.publish(seeking_snap);

        *current_audio_generation = current_audio_generation.wrapping_add(1);
        let _ = audio_tx.send(AudioWorkerCommand::Reset);

        match sess.seek_preroll(
            active_target,
            video_sink.is_planar(),
            audio_tx,
            *current_audio_generation,
            audio_delay_ms,
            subtitle_delay_ms,
            Some(event_tx),
            command_rx,
            deferred_commands.as_deref_mut(),
            running,
        ) {
            SeekPrerollOutcome::SupersededBySeek(newer_target) => {
                active_target = if sess.duration_ms > 0 {
                    newer_target.min(sess.duration_ms)
                } else {
                    newer_target
                };
                continue;
            }
            SeekPrerollOutcome::Aborted => {
                let abort_now = Instant::now();
                let restored_state = if was_playing {
                    clock.set_state(abort_now, PlaybackState::Playing);
                    let _ = audio_tx.send(AudioWorkerCommand::Resume);
                    PLAYBACK_STATE_PLAYING
                } else {
                    clock.set_state(abort_now, PlaybackState::Paused);
                    let _ = audio_tx.send(AudioWorkerCommand::Pause);
                    PLAYBACK_STATE_PAUSED
                };
                let mut done_snap = *last_published_snapshot;
                done_snap.playback_state = (done_snap.playback_state & !0xFF) | restored_state;
                *last_published_snapshot = done_snap;
                exchange.publish(done_snap);
                return active_target;
            }
            SeekPrerollOutcome::Completed(landed_pts, first_frame) => {
                let first_frame = first_frame.map(|boxed| *boxed);
                let resume_now = Instant::now();
                clock.seek_to(landed_pts as f64, resume_now);
                let current_gen = clock.seek_generation();
                if let Some(frame) = first_frame {
                    let (w, h) = frame.dimensions();
                    let active_sub = sess
                        .selected_subtitle_track_index
                        .and_then(|idx| sess.available_subtitle_tracks.get(idx));
                    video_sink.sync_bitmap_subtitle(
                        active_sub,
                        frame.pts_ms(),
                        subtitle_delay_ms,
                        w,
                        h,
                        Some(event_tx),
                    );
                    let _ = video_sink.push_stamped(frame, current_gen);
                }

                let restored_state = if was_playing {
                    clock.set_state(resume_now, PlaybackState::Playing);
                    let _ = audio_tx.send(AudioWorkerCommand::Resume);
                    PLAYBACK_STATE_PLAYING
                } else {
                    clock.set_state(resume_now, PlaybackState::Paused);
                    let _ = audio_tx.send(AudioWorkerCommand::Pause);
                    PLAYBACK_STATE_PAUSED
                };

                let mut done_snap = *last_published_snapshot;
                done_snap.media_position_pts = landed_pts.saturating_mul(1_000_000);
                done_snap.media_duration_pts = sess.duration_ms.saturating_mul(1_000_000);
                done_snap.playback_state = (done_snap.playback_state & !0xFF) | restored_state;
                *last_published_snapshot = done_snap;
                exchange.publish(done_snap);

                return landed_pts;
            }
        }
    }
}

fn current_file_memory(
    session: &Option<PlaybackSession>,
    audio_delay_ms: i64,
    subtitle_delay_ms: i64,
    aspect: &str,
) -> FileMemory {
    let audio = session
        .as_ref()
        .and_then(|s| s.audio_track_id)
        .map(|id| id as i32)
        .unwrap_or(-1);
    let sub = session
        .as_ref()
        .map(|s| match s.selected_subtitle_track_index {
            Some(idx) => idx as i32,
            None => -2,
        })
        .unwrap_or(-1);
    FileMemory {
        audio,
        sub,
        audio_delay_ms,
        sub_delay_ms: subtitle_delay_ms,
        aspect: aspect.to_string(),
    }
}

/// Result of a non-blocking off-thread DNS resolution for [`PlayerCommand::ConnectParty`].
struct ConnectDnsResult {
    generation: u64,
    addr: String,
    room: String,
    username: String,
    password: Option<String>,
    relay_addr: Option<String>,
    result: Result<SocketAddr, String>,
}

/// Result of a non-blocking off-thread DNS resolution for an optional `SVREL1` UDP relay.
struct RelayDnsResult {
    generation: u64,
    room_token: [u8; 16],
    raw_addr: String,
    result: Result<SocketAddr, String>,
}

/// Applies a resolved `(relay_addr, room_token)` route onto both `nat_mux` and the active
/// watch-party transport (`HostServer` / `ClientNode`) and sends an initial `SVREL1` registration.
fn apply_resolved_relay(
    relay_addr: SocketAddr,
    room_token: [u8; 16],
    nat_mux: &Option<NatMux>,
    party_role: &WatchPartyRole,
    last_relay_register_sent: &mut Instant,
) {
    let route = Some((relay_addr, room_token));
    if let Some(mux) = nat_mux.as_ref() {
        mux.set_relay(route);
        let _ = mux.send_relay_register();
    }
    match party_role {
        WatchPartyRole::Host { server, .. } => server.set_relay(route),
        WatchPartyRole::Client { client, .. } => client.set_relay(route),
        WatchPartyRole::None => {}
    }
    *last_relay_register_sent = Instant::now();
}

/// Configures an optional `SVREL1` UDP relay endpoint for `room`.
///
/// Literal `ip:port` addresses apply immediately with zero thread overhead; hostnames such as
/// `relay.example.com:18243` resolve asynchronously on a short-lived `"syncverse-relay-dns"`
/// thread so playback and UI never stall on DNS.
#[allow(clippy::too_many_arguments)]
fn schedule_relay_configuration(
    relay_addr_opt: Option<&str>,
    room: &str,
    secret: Option<&str>,
    nat_mux: &Option<NatMux>,
    party_role: &WatchPartyRole,
    relay_dns_gen: &mut u64,
    relay_dns_in_flight: &mut bool,
    relay_dns_tx: &Sender<RelayDnsResult>,
    last_relay_register_sent: &mut Instant,
) -> Option<SocketAddr> {
    *relay_dns_gen = relay_dns_gen.wrapping_add(1);
    *relay_dns_in_flight = false;

    let Some(raw) = relay_addr_opt.map(str::trim).filter(|s| !s.is_empty()) else {
        if let Some(mux) = nat_mux.as_ref() {
            mux.set_relay(None);
        }
        match party_role {
            WatchPartyRole::Host { server, .. } => server.set_relay(None),
            WatchPartyRole::Client { client, .. } => client.set_relay(None),
            WatchPartyRole::None => {}
        }
        return None;
    };

    let room_token = room_token_from_room_with_secret(room, secret);
    if let Ok(sock_addr) = raw.parse::<SocketAddr>() {
        apply_resolved_relay(
            sock_addr,
            room_token,
            nat_mux,
            party_role,
            last_relay_register_sent,
        );
        return Some(sock_addr);
    }

    let gen = *relay_dns_gen;
    let tx = relay_dns_tx.clone();
    let raw_owned = raw.to_string();
    *relay_dns_in_flight = true;
    let _ = thread::Builder::new()
        .name("syncverse-relay-dns".to_string())
        .spawn(move || {
            let result = resolve_socket_addr_prefer_ipv4(&raw_owned);
            let _ = tx.send(RelayDnsResult {
                generation: gen,
                room_token,
                raw_addr: raw_owned,
                result,
            });
        });
    None
}

/// Checks whether a shared playlist queue entry (`0x0F`) is available locally via SHA-256 media
/// fingerprint match, currently loaded file name, cached local playlist items, or a sibling file
/// in the currently loaded file's parent folder.
fn check_shared_playlist_item_local(
    item: &SharedPlaylistItem,
    current_media_hash: [u8; 32],
    current_file_name: Option<&str>,
    current_file_path: Option<&Path>,
    local_playlist_items: &[(String, u64, [u8; 32])],
) -> bool {
    if item.media_hash != [0u8; 32] && item.media_hash == current_media_hash {
        return true;
    }
    let target_base = extract_basename(&item.title);
    if !target_base.is_empty() {
        if let Some(cur_name) = current_file_name {
            if extract_basename(cur_name).eq_ignore_ascii_case(target_base) {
                return true;
            }
        }
    }
    for (local_title, _dur, local_hash) in local_playlist_items {
        if item.media_hash != [0u8; 32] && *local_hash != [0u8; 32] && item.media_hash == *local_hash
        {
            return true;
        }
        if !target_base.is_empty()
            && extract_basename(local_title).eq_ignore_ascii_case(target_base)
        {
            return true;
        }
    }
    if !target_base.is_empty() {
        if let Some(parent) = current_file_path.and_then(Path::parent) {
            if parent.join(target_base).is_file() {
                return true;
            }
        }
    }
    false
}

/// Runs the background playback worker loop in a dedicated OS thread.
pub fn run_playback_worker(
    command_rx: Receiver<PlayerCommand>,
    audio_tx: Sender<AudioWorkerCommand>,
    event_tx: Sender<UiEvent>,
    exchange: Arc<TripleBufferSnapshotExchange>,
    video_ring: Arc<SpscRingBuffer<VideoFrameRGBA, VIDEO_RING_CAPACITY>>,
    clock: Arc<MasterClock>,
    running: Arc<AtomicBool>,
) {
    run_playback_worker_with_dirs(
        command_rx,
        audio_tx,
        event_tx,
        exchange,
        video_ring,
        clock,
        running,
        UserDirs::from_env().ok(),
    );
}

/// Runs the background playback worker loop using explicit per-user directories (or in-memory if `None`).
#[allow(clippy::too_many_arguments)]
pub fn run_playback_worker_with_dirs(
    command_rx: Receiver<PlayerCommand>,
    audio_tx: Sender<AudioWorkerCommand>,
    event_tx: Sender<UiEvent>,
    exchange: Arc<TripleBufferSnapshotExchange>,
    video_ring: Arc<SpscRingBuffer<VideoFrameRGBA, VIDEO_RING_CAPACITY>>,
    clock: Arc<MasterClock>,
    running: Arc<AtomicBool>,
    user_dirs: Option<UserDirs>,
) {
    run_playback_worker_with_hw_and_dirs(
        command_rx,
        audio_tx,
        event_tx,
        exchange,
        video_ring,
        clock,
        running,
        user_dirs,
        None,
    );
}

/// Runs the background playback worker loop with explicit per-user directories and optional hwdec override.
#[allow(clippy::too_many_arguments)]
pub fn run_playback_worker_with_hw_and_dirs(
    command_rx: Receiver<PlayerCommand>,
    audio_tx: Sender<AudioWorkerCommand>,
    event_tx: Sender<UiEvent>,
    exchange: Arc<TripleBufferSnapshotExchange>,
    video_ring: Arc<SpscRingBuffer<VideoFrameRGBA, VIDEO_RING_CAPACITY>>,
    clock: Arc<MasterClock>,
    running: Arc<AtomicBool>,
    user_dirs: Option<UserDirs>,
    hwdec_override: Option<HwdecConfig>,
) {
    run_playback_worker_core(
        command_rx,
        audio_tx,
        event_tx,
        exchange,
        WorkerVideoSink::Rgba {
            ring: video_ring,
            overflow: None,
        },
        clock,
        running,
        Arc::new(AtomicBool::new(false)),
        user_dirs,
        hwdec_override,
    );
}

/// Runs the background playback worker loop delivering GPU-ready planar YUV/NV12/P010LE video
/// frames via `PlanarFramePool` and emitting `UiEvent::BitmapSubtitleOverlay` for PGS/VobSub cues.
#[allow(clippy::too_many_arguments)]
pub fn run_playback_worker_planar_with_hw_and_dirs(
    command_rx: Receiver<PlayerCommand>,
    audio_tx: Sender<AudioWorkerCommand>,
    event_tx: Sender<UiEvent>,
    exchange: Arc<TripleBufferSnapshotExchange>,
    video_ring: Arc<SpscRingBuffer<VideoFramePlanar, VIDEO_RING_CAPACITY>>,
    clock: Arc<MasterClock>,
    running: Arc<AtomicBool>,
    user_dirs: Option<UserDirs>,
    hwdec_override: Option<HwdecConfig>,
) {
    run_playback_worker_planar_with_hw_dirs_and_cancel(
        command_rx,
        audio_tx,
        event_tx,
        exchange,
        video_ring,
        clock,
        running,
        Arc::new(AtomicBool::new(false)),
        user_dirs,
        hwdec_override,
    );
}

/// Runs the background planar playback worker loop with an explicit UI-shared stream cancellation
/// trigger wired directly into FFmpeg's `AVIOInterruptCB` alongside `running`.
#[allow(clippy::too_many_arguments)]
pub fn run_playback_worker_planar_with_hw_dirs_and_cancel(
    command_rx: Receiver<PlayerCommand>,
    audio_tx: Sender<AudioWorkerCommand>,
    event_tx: Sender<UiEvent>,
    exchange: Arc<TripleBufferSnapshotExchange>,
    video_ring: Arc<SpscRingBuffer<VideoFramePlanar, VIDEO_RING_CAPACITY>>,
    clock: Arc<MasterClock>,
    running: Arc<AtomicBool>,
    ui_stream_cancel: Arc<AtomicBool>,
    user_dirs: Option<UserDirs>,
    hwdec_override: Option<HwdecConfig>,
) {
    run_playback_worker_core(
        command_rx,
        audio_tx,
        event_tx,
        exchange,
        WorkerVideoSink::Planar {
            ring: video_ring,
            overflow: None,
            last_emitted_bitmap: None,
        },
        clock,
        running,
        ui_stream_cancel,
        user_dirs,
        hwdec_override,
    );
}

#[allow(clippy::too_many_arguments)]
fn run_playback_worker_core(
    command_rx: Receiver<PlayerCommand>,
    audio_tx: Sender<AudioWorkerCommand>,
    event_tx: Sender<UiEvent>,
    exchange: Arc<TripleBufferSnapshotExchange>,
    mut video_sink: WorkerVideoSink,
    clock: Arc<MasterClock>,
    running: Arc<AtomicBool>,
    ui_stream_cancel: Arc<AtomicBool>,
    user_dirs: Option<UserDirs>,
    hwdec_override: Option<HwdecConfig>,
) {
    let worker_start = Instant::now();
    // Announce available host audio output devices to the UI on worker startup.
    let _ = event_tx.send(UiEvent::AudioOutputDevicesDiscovered(
        list_output_device_names(),
    ));
    let settings = user_dirs
        .as_ref()
        .map(|d| Settings::load(&d.settings_path()))
        .unwrap_or_default();
    let mut replay_gain_mode = parse_replay_gain_mode(settings.replay_gain_mode());
    let preferred_audio_langs = settings.preferred_audio_langs();
    let preferred_sub_langs = settings.preferred_sub_langs();
    let mut remember_settings = settings.get_bool(keys::REMEMBER_SETTINGS).unwrap_or(true);
    let mut remember_per_file = settings.get_bool(keys::REMEMBER_PER_FILE).unwrap_or(true);
    let mut resume_policy = settings
        .get(keys::RESUME_POLICY)
        .and_then(ResumePolicy::parse)
        .unwrap_or(ResumePolicy::Ask);
    let mut hwdec_config = hwdec_override.unwrap_or_else(|| {
        let saved_mode = if remember_settings {
            settings.get(keys::HWDEC_MODE)
        } else {
            None
        };
        HwdecConfig::from_env(saved_mode).unwrap_or_default()
    });
    let mut resume_tracker = ResumeTracker::load(
        user_dirs.as_ref().map(|d| d.resume_path()).as_deref(),
        resume_policy,
    );
    resume_tracker.set_remember_per_file(remember_per_file);

    // Open persistent local chat store (syncplay_chat.bin + InvertedIndexFts) with async background
    // disk writer (`syncverse-chat-io`) and replay recent history.
    let mut chat_store = match user_dirs.as_ref() {
        Some(dirs) => {
            let _ = std::fs::create_dir_all(&dirs.state);
            let chat_path = dirs.state.join("syncplay_chat.bin");
            AsyncChatStore::open(&chat_path).unwrap_or_else(|_| AsyncChatStore::new_in_memory())
        }
        None => AsyncChatStore::new_in_memory(),
    };
    let mut chat_dedup = ChatDeduplicator::default();
    {
        let existing: Vec<ChatRecord> = chat_store.records().to_vec();
        // Rebuild active poll/vote state from persisted commands before surfacing history.
        for rec in &existing {
            chat_dedup.accept(rec);
            let body = String::from_utf8_lossy(&rec.payload);
            let trimmed = body.trim();
            if trimmed.starts_with("/poll") || parse_vote_command(trimmed).is_some() {
                let _ = chat_store.dispatcher_mut().dispatch_for_sender(
                    trimmed,
                    Some(rec.media_timestamp_ms),
                    rec.sender_id,
                );
            }
        }
        let start = existing.len().saturating_sub(MAX_RESTORED_CHAT_HISTORY);
        for rec in existing.into_iter().skip(start) {
            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
        }
        let initial_bookmarks = chat_store.bookmarks_for_media([0u8; 32]);
        if !initial_bookmarks.is_empty() {
            let _ = event_tx.send(UiEvent::BookmarksUpdated(initial_bookmarks));
        }
    }

    let mut last_announced_poll_state: Option<PollStatePayload> = None;
    let mut cached_shared_playlist: Option<PlaylistStatePayload> = None;
    let cached_local_nat_mapping = Arc::new(AtomicU8::new(0));

    let mut session: Option<PlaybackSession> = None;
    let mut current_file_path: Option<PathBuf> = None;
    let mut current_file_name: Option<String> = None;
    let mut last_barrier_telemetry_sent = Instant::now();
    let mut last_sent_barrier_active = false;
    let mut last_sent_buffering_peers: Vec<String> = Vec::new();
    let mut current_file_size: u64 = 0;
    let mut current_media_hash: [u8; 32] = [0u8; 32];
    let mut current_file_key: Option<FileKey> = None;
    let mut pending_resume_pos_ms: Option<u64> = None;
    let mut current_aspect: String = "auto".to_string();
    let mut pts_hist = PtsHistory::new();
    let mut client_initial_connected_announced: bool = false;
    let mut client_connect_addr: String = String::new();
    let mut nat_mux: Option<NatMux> = None;
    let mut nat_keepalive: Option<KeepAlive> = None;
    let mut local_ready: bool = false;
    let mut force_play: bool = false;
    let mut gate_blocked: bool = false;
    let mut auto_paused_for_buffering: bool = false;
    let mut volume: f32 = if remember_settings {
        settings
            .get_f32(keys::VOLUME)
            .map(|v| v.clamp(0.0, 2.0))
            .unwrap_or(1.0)
    } else {
        1.0
    };
    let mut is_muted: bool = if remember_settings {
        settings.get_bool(keys::MUTED).unwrap_or(false)
    } else {
        false
    };
    let _ = audio_tx.send(AudioWorkerCommand::SetVolume(volume));
    let _ = audio_tx.send(AudioWorkerCommand::SetMuted(is_muted));
    let mut is_loop_enabled: bool = false;
    let mut audio_delay_ms: i64 = 0;
    let mut subtitle_delay_ms: i64 = 0;
    let mut speed: f64 = 1.0;
    let mut last_snapshot_instant = Instant::now();
    let mut last_published_snapshot = PlayerUiSnapshot::default();
    let mut last_video_telemetry_instant = Instant::now();
    let mut last_video_telemetry_backend: &'static str = "";
    let mut last_video_telemetry_xfer_us: u32 = 0;
    let mut video_ring_starved_since: Option<Instant> = None;
    let mut is_video_buffering: bool = false;
    let mut deferred_commands: VecDeque<PlayerCommand> = VecDeque::new();
    let mut party_role = WatchPartyRole::None;
    let mut host_peers_awaiting_new_file_ready: HashSet<SocketAddr> = HashSet::new();
    let mut current_audio_generation: u64 = 0;
    let mut stream_cancel_flag: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
    let mut pending_relay_addr: Option<String> = None;
    let mut active_relay_addr: Option<String> = None;
    let mut active_relay_room: Option<String> = None;
    let mut active_relay_secret: Option<String> = None;
    let mut direct_relay_racer: Option<DirectRelayRacer> = None;
    let mut last_relay_register_sent = Instant::now();
    let mut preload_state = PreloadState::new();
    let relay_fallback_requested = Arc::new(AtomicBool::new(false));
    let (connect_dns_tx, connect_dns_rx) = channel::<ConnectDnsResult>();
    let mut connect_dns_gen: u64 = 0;
    let mut connect_dns_in_flight: bool = false;
    let (relay_dns_tx, relay_dns_rx) = channel::<RelayDnsResult>();
    let mut relay_dns_gen: u64 = 0;
    let mut relay_dns_in_flight: bool = false;
    let mut last_emitted_host_locked: bool = false;
    let mut last_emitted_room_locked: bool = false;
    let mut host_playlist_version: u64 = 0;
    let mut local_playlist_items: Vec<(String, u64, [u8; 32])> = Vec::new();
    let mut audio_output_mode = AudioOutputMode::default();
    let mut preserve_native_sample_rate: bool = false;
    let mut last_audio_format: (u32, u16) = (48_000, 2);
    let mut last_emitted_secondary_cues: Vec<syncverse_ui::SubtitleCue> = Vec::new();
    let mut active_clip_export: Option<ActiveClipExport> = None;
    let mut user_visualizer_enabled: bool = false;
    let mut media_is_audio_only: bool = false;

    while running.load(Ordering::Relaxed) {
        preload_state.poll_ready(
            &hwdec_config,
            &preferred_audio_langs,
            &preferred_sub_langs,
            audio_output_mode,
            preserve_native_sample_rate,
        );

        // 1. Drain deferred commands (from interrupted seeks) plus pending UI commands,
        // coalescing consecutive OpenFile and Seek commands.
        let mut command_batch: Vec<PlayerCommand> = deferred_commands.drain(..).collect();
        while let Ok(cmd) = command_rx.try_recv() {
            command_batch.push(cmd);
        }

        for cmd in coalesce_command_batch(command_batch) {
            match cmd {
                PlayerCommand::OpenFile(path) => {
                    preload_state.cancel();
                    // Cancel any prior in-flight or active network stream before opening the next target.
                    stream_cancel_flag.store(true, Ordering::Release);
                    stream_cancel_flag = Arc::new(AtomicBool::new(false));
                    // Clear the UI-shared cancel trigger for this newly dequeued open (unless shutting down).
                    if running.load(Ordering::Acquire) {
                        ui_stream_cancel.store(false, Ordering::Release);
                    }

                    current_audio_generation = current_audio_generation.wrapping_add(1);
                    let _ = audio_tx.send(AudioWorkerCommand::Reset);
                    let _ = audio_tx.send(AudioWorkerCommand::SetVolume(volume));
                    let _ = audio_tx.send(AudioWorkerCommand::SetMuted(is_muted));
                    let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                    let _ = audio_tx.send(AudioWorkerCommand::SetAudioDelay(audio_delay_ms));

                    let path_str = path.to_string_lossy().into_owned();
                    let is_stream = is_network_stream_url(&path_str);
                    let open_result: Option<Result<PlaybackSession, CoreError>> = if is_stream {
                        if let Err(err) = validate_stream_url(&path_str) {
                            Some(Err(CoreError::from(err)))
                        } else {
                            let cancel = Arc::clone(&stream_cancel_flag);
                            let shared_cancel = Arc::clone(&ui_stream_cancel);
                            let run_flag = Arc::clone(&running);
                            let open_url_str = path_str.clone();
                            let (open_tx, open_rx) = channel();
                            match thread::Builder::new()
                                .name("syncverse-stream-open".to_string())
                                .spawn(move || {
                                    let res = UniversalDemuxer::open_url_with_interrupts(
                                        &open_url_str,
                                        cancel,
                                        Some(shared_cancel),
                                        Some(run_flag),
                                    )
                                    .map_err(CoreError::from);
                                    let _ = open_tx.send(res);
                                }) {
                                Ok(_) => {
                                    let mut cancelled = false;
                                    let mut completed: Option<Result<UniversalDemuxer, CoreError>> =
                                        None;
                                    loop {
                                        if !running.load(Ordering::Relaxed) {
                                            stream_cancel_flag.store(true, Ordering::Release);
                                            cancelled = true;
                                            break;
                                        }
                                        while let Ok(next_cmd) = command_rx.try_recv() {
                                            let interrupts = matches!(
                                                next_cmd,
                                                PlayerCommand::Stop | PlayerCommand::OpenFile(_)
                                            );
                                            deferred_commands.push_back(next_cmd);
                                            if interrupts {
                                                stream_cancel_flag.store(true, Ordering::Release);
                                                cancelled = true;
                                            }
                                        }
                                        if cancelled {
                                            break;
                                        }
                                        match open_rx.recv_timeout(Duration::from_millis(20)) {
                                            Ok(res) => {
                                                completed = Some(res);
                                                break;
                                            }
                                            Err(RecvTimeoutError::Timeout) => {}
                                            Err(RecvTimeoutError::Disconnected) => {
                                                completed = Some(Err(CoreError::Runtime(
                                                    "network stream opener exited unexpectedly"
                                                        .to_string(),
                                                )));
                                                break;
                                            }
                                        }
                                    }
                                    if cancelled {
                                        None
                                    } else {
                                        completed.map(|demux_res| {
                                            demux_res.and_then(|demuxer| {
                                                PlaybackSession::from_demuxer(
                                                    demuxer,
                                                    &path,
                                                    true,
                                                    &hwdec_config,
                                                    &preferred_audio_langs,
                                                    &preferred_sub_langs,
                                                )
                                            })
                                        })
                                    }
                                }
                                Err(e) => Some(Err(CoreError::Runtime(format!(
                                    "failed to spawn stream opener thread: {e}"
                                )))),
                            }
                        }
                    } else {
                        Some(PlaybackSession::open_with_hw_and_cancel(
                            &path,
                            &hwdec_config,
                            &preferred_audio_langs,
                            &preferred_sub_langs,
                            Arc::clone(&stream_cancel_flag),
                        ))
                    };

                    let Some(open_outcome) = open_result else {
                        // Aborted by Stop / newer OpenFile / worker shutdown.
                        break;
                    };

                    match open_outcome {
                        Ok(mut new_session) => {
                            if let Some(notice) = new_session.fallback_notice.take() {
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: notice,
                                    timestamp: Instant::now(),
                                });
                            }
                            let dur_ms = new_session.duration_ms;
                            let is_live = new_session.is_live_stream;
                            let now_ms = worker_start.elapsed().as_millis() as u64;
                            let in_party = !matches!(party_role, WatchPartyRole::None);
                            current_aspect = "auto".to_string();
                            pending_resume_pos_ms = None;
                            is_loop_enabled = false;
                            auto_paused_for_buffering = false;
                            pts_hist.clear();
                            new_session.audio_output_mode = audio_output_mode;
                            new_session.preserve_native_sample_rate = preserve_native_sample_rate;
                            new_session.apply_audio_decoder_settings();
                            last_emitted_secondary_cues.clear();
                            let _ = event_tx.send(UiEvent::SecondarySubtitleTrackChanged(None));
                            let _ = event_tx.send(UiEvent::SecondarySubtitleCues(Vec::new()));

                            let open_decision = if is_stream || is_live {
                                current_file_key = None;
                                ResumeDecision::None
                            } else if let Ok(key) = FileKey::from_path(&path) {
                                current_file_key = Some(key);
                                let outcome = resume_tracker.on_open(key, dur_ms, in_party, now_ms);
                                resume_tracker.set_current_path(&path);
                                if let Some(mem) = outcome.memory {
                                    if mem.audio >= 0 {
                                        let _ = new_session.select_audio_track(mem.audio as u64);
                                    }
                                    if mem.sub == -2 {
                                        new_session.select_subtitle_track(None);
                                    } else if mem.sub >= 0
                                        && (mem.sub as usize)
                                            < new_session.available_subtitle_tracks.len()
                                    {
                                        new_session.select_subtitle_track(Some(mem.sub as usize));
                                    }
                                    audio_delay_ms = mem.audio_delay_ms.clamp(-5000, 5000);
                                    let _ = audio_tx
                                        .send(AudioWorkerCommand::SetAudioDelay(audio_delay_ms));
                                    let _ =
                                        event_tx.send(UiEvent::AudioDelayChanged(audio_delay_ms));
                                    subtitle_delay_ms = mem.sub_delay_ms.clamp(-5000, 5000);
                                    let _ = event_tx
                                        .send(UiEvent::SubtitleDelayChanged(subtitle_delay_ms));
                                    if !mem.aspect.is_empty() && mem.aspect != "auto" {
                                        current_aspect = mem.aspect.clone();
                                        let _ = event_tx.send(UiEvent::AspectRatioRestored(
                                            current_aspect.clone(),
                                        ));
                                    }
                                }
                                // Watch-party timeline (especially Host timeline for Clients) is
                                // authoritative — never apply solo resume offers/auto-resume in a party.
                                if in_party {
                                    ResumeDecision::None
                                } else {
                                    outcome.decision
                                }
                            } else {
                                current_file_key = None;
                                ResumeDecision::None
                            };
                            let (filename, file_size, media_hash) = if is_stream {
                                (
                                    derive_stream_title(&path_str),
                                    0u64,
                                    MediaFingerprint::from_stream_url(&path_str, dur_ms).hash,
                                )
                            } else {
                                let name = path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("media")
                                    .to_string();
                                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                                let hash = MediaFingerprint::compute(&path, dur_ms)
                                    .map(|fp| fp.hash)
                                    .unwrap_or([0u8; 32]);
                                (name, size, hash)
                            };
                            current_file_path = if is_stream { None } else { Some(path.clone()) };
                            current_file_name = Some(filename.clone());
                            current_file_size = file_size;
                            current_media_hash = media_hash;
                            local_ready = true;
                            gate_blocked = false;

                            // Broadcast discovered audio and subtitle tracks to UI presentation thread
                            let audio_tracks_info: Vec<String> = new_session
                                .available_audio_tracks
                                .iter()
                                .map(format_track_info)
                                .collect();
                            let subtitle_tracks_info: Vec<String> = new_session
                                .available_subtitle_tracks
                                .iter()
                                .map(|t| t.display_label())
                                .collect();

                            let ui_subtitle_tracks =
                                to_ui_subtitle_tracks(&new_session.available_subtitle_tracks);

                            let audio_items: Vec<syncverse_ui::gui::dialogs::AudioTrackItem> = new_session
                                .available_audio_tracks
                                .iter()
                                .map(|t| syncverse_ui::gui::dialogs::AudioTrackItem {
                                    id: t.track_id,
                                    title: t.title.clone().unwrap_or_else(|| format!("Track {}", t.track_id)),
                                    language: t.language.clone(),
                                    codec: t.codec_id.clone(),
                                    channels: t.channels,
                                    sample_rate: t.sample_rate,
                                })
                                .collect();

                            let _ = event_tx.send(UiEvent::TracksDiscovered {
                                audio_tracks: audio_tracks_info,
                                subtitle_tracks: subtitle_tracks_info,
                            });
                            let _ = event_tx.send(UiEvent::AudioDataDiscovered(audio_items));
                            let _ = event_tx.send(UiEvent::VideoMetadataDiscovered(new_session.video_metadata.clone()));
                            let _ = event_tx.send(UiEvent::SubtitleDataDiscovered(ui_subtitle_tracks));
                            if let Some(sub_idx) = new_session.selected_subtitle_track_index {
                                let _ = event_tx.send(UiEvent::SubtitleTrackSelected {
                                    track_index: Some(sub_idx),
                                    name: new_session.available_subtitle_tracks[sub_idx].display_label(),
                                });
                            }
                            let _ = event_tx.send(UiEvent::ChaptersDiscovered(new_session.chapters.clone()));
                            let cover_art = new_session
                                .demuxer
                                .attached_pic()
                                .map(Arc::<[u8]>::from);
                            let _ = event_tx.send(UiEvent::CoverArtDiscovered(cover_art));
                            let embedded_fonts: Vec<(String, Arc<[u8]>)> = new_session
                                .demuxer
                                .font_attachments()
                                .iter()
                                .filter_map(|fa| {
                                    fa.data
                                        .as_ref()
                                        .filter(|bytes| !bytes.is_empty())
                                        .map(|bytes| (fa.filename.clone(), Arc::clone(bytes)))
                                })
                                .collect();
                            let _ =
                                event_tx.send(UiEvent::EmbeddedFontsDiscovered(embedded_fonts));
                            let _ = event_tx.send(UiEvent::BookmarksUpdated(
                                chat_store.bookmarks_for_media(current_media_hash),
                            ));
                            let active_audio_track = new_session
                                .audio_track_id
                                .and_then(|id| {
                                    new_session
                                        .available_audio_tracks
                                        .iter()
                                        .find(|t| t.track_id == id)
                                })
                                .or_else(|| new_session.available_audio_tracks.first());
                            if let Some(at) = active_audio_track {
                                let _ = event_tx.send(UiEvent::AudioTrackSelected {
                                    track_id: at.track_id,
                                    name: format_track_info(at),
                                });
                            }
                            let discovered_ext: Vec<(PathBuf, String)> = if is_stream {
                                Vec::new()
                            } else {
                                crate::external_audio::scan_external_audio_tracks(&path)
                                    .into_iter()
                                    .map(|t| (t.path, t.label))
                                    .collect()
                            };
                            new_session.discovered_external_audio = discovered_ext.clone();
                            let _ = event_tx.send(UiEvent::ExternalAudioChanged {
                                active_label: None,
                                discovered: discovered_ext,
                            });
                            let _ = audio_tx.send(AudioWorkerCommand::SetReplayGain(
                                new_session.active_audio_replay_gain(replay_gain_mode),
                            ));
                            media_is_audio_only = new_session.video_decoder.is_none()
                                && new_session.audio_track_id.is_some();
                            let _ = audio_tx.send(AudioWorkerCommand::SetVisualizerEnabled(
                                user_visualizer_enabled || media_is_audio_only,
                            ));

                            session = Some(new_session);
                            video_sink.clear_overflow();
                            video_sink.clear_bitmap_subtitle(&event_tx);
                            video_ring_starved_since = None;
                            is_video_buffering = false;

                            let now = Instant::now();
                            let (initial_pos_ms, initial_is_playing): (u64, bool) = match &mut party_role {
                                WatchPartyRole::Client {
                                    client,
                                    initial_sync_locked,
                                    ..
                                } => {
                                    // Late-joiner / client OpenFile: Host's timeline is authoritative.
                                    // Snap directly to the Host's live position & pause state BEFORE
                                    // presenting frame 1 (zero 00:00 audio/video flash).
                                    if let Some(rs) = client.latest_room_state().cloned() {
                                        let synced_speed = rs.r_target.clamp(0.2, 4.0);
                                        speed = synced_speed;
                                        clock.reanchor(now, speed);
                                        let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));

                                        let raw_target_ms =
                                            compute_client_open_target_ms(client, &rs);
                                        let clamped_target_ms =
                                            clamp_remote_seek_target(raw_target_ms, dur_ms);
                                        let should_play =
                                            !rs.is_paused && (dur_ms == 0 || raw_target_ms < dur_ms);

                                        let landed = if let Some(ref mut sess) = session {
                                            perform_session_seek(
                                                sess,
                                                clamped_target_ms,
                                                should_play,
                                                &clock,
                                                &mut video_sink,
                                                &audio_tx,
                                                &mut current_audio_generation,
                                                audio_delay_ms,
                                                subtitle_delay_ms,
                                                &event_tx,
                                                &exchange,
                                                &mut last_published_snapshot,
                                                Some(&command_rx),
                                                Some(&mut deferred_commands),
                                                Some(&running),
                                            )
                                        } else {
                                            clamped_target_ms
                                        };
                                        client.set_local_pts_ms(landed);
                                        *initial_sync_locked =
                                            rs.is_paused || client.ntp_accepted_count() >= 1;
                                        (landed, should_play)
                                    } else {
                                        clock.seek_to(0.0, now);
                                        clock.set_state(now, PlaybackState::Paused);
                                        let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                        *initial_sync_locked = false;
                                        (0, false)
                                    }
                                }
                                WatchPartyRole::Host {
                                    server,
                                    last_member_update,
                                    pending_commit_unpause_ms,
                                    barrier_committed,
                                    room_sequence,
                                    ..
                                } => {
                                    server.reset_barrier();
                                    *pending_commit_unpause_ms = None;
                                    *barrier_committed = false;
                                    // Reset tracked peer readiness whenever the Host loads a new file
                                    // mid-party so the unpause gate genuinely waits for connected
                                    // peers to load the new media and re-confirm readiness.
                                    host_peers_awaiting_new_file_ready.clear();
                                    host_peers_awaiting_new_file_ready
                                        .extend(server.clients().keys().copied());
                                    *last_member_update = now
                                        .checked_sub(Duration::from_secs(1))
                                        .unwrap_or(now);
                                    if !server.clients().is_empty() && !force_play {
                                        // Mid-party new file: start paused at 0 and wait for peers
                                        // to load the new media and ready up.
                                        clock.seek_to(0.0, now);
                                        clock.set_state(now, PlaybackState::Paused);
                                        let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                        server.set_media_state(0, speed, true);
                                        broadcast_host_room_state(server, room_sequence);
                                        (0, false)
                                    } else {
                                        clock.seek_to(0.0, now);
                                        clock.set_state(now, PlaybackState::Playing);
                                        let _ = audio_tx.send(AudioWorkerCommand::Resume);
                                        server.set_media_state(0, speed, false);
                                        broadcast_host_room_state(server, room_sequence);
                                        (0, true)
                                    }
                                }
                                WatchPartyRole::None => {
                                    clock.seek_to(0.0, now);
                                    clock.set_state(now, PlaybackState::Playing);
                                    let _ = audio_tx.send(AudioWorkerCommand::Resume);
                                    let mut pos_ms = 0u64;

                                    match open_decision {
                                        ResumeDecision::Offer { pos_ms: offer_pos } => {
                                            pending_resume_pos_ms = Some(offer_pos);
                                            let _ = event_tx.send(UiEvent::ResumeAvailable {
                                                pos_ms: offer_pos,
                                                duration_ms: dur_ms,
                                            });
                                        }
                                        ResumeDecision::AutoResume { pos_ms: resume_pos } => {
                                            if let Some(ref mut sess) = session {
                                                pos_ms = perform_session_seek(
                                                    sess,
                                                    resume_pos,
                                                    true,
                                                    &clock,
                                                    &mut video_sink,
                                                    &audio_tx,
                                                    &mut current_audio_generation,
                                                    audio_delay_ms,
                                                    subtitle_delay_ms,
                                                    &event_tx,
                                                    &exchange,
                                                    &mut last_published_snapshot,
                                                    Some(&command_rx),
                                                    Some(&mut deferred_commands),
                                                    Some(&running),
                                                );
                                            }
                                        }
                                        ResumeDecision::None => {}
                                    }
                                    (pos_ms, true)
                                }
                            };

                            // Broadcast peer status with loaded media and readiness
                            broadcast_local_peer_status(
                                true,
                                local_ready,
                                dur_ms,
                                file_size,
                                &filename,
                                current_media_hash,
                                &mut party_role,
                            );

                            // Broadcast room activity chat announcement: RoomAnnouncement::media_loaded
                            let sender = get_sender_name(&party_role);
                            let announcement =
                                RoomAnnouncement::media_loaded_ms(&sender, &filename, dur_ms);
                            broadcast_chat_announcement(
                                &announcement,
                                now,
                                &clock,
                                &mut party_role,
                                &event_tx,
                            );

                            // Initial snapshot publication
                            let mut initial_flags = if initial_is_playing {
                                PLAYBACK_STATE_PLAYING
                            } else {
                                PLAYBACK_STATE_PAUSED
                            } | SNAPSHOT_FLAG_LOCAL_READY;
                            if force_play {
                                initial_flags |= SNAPSHOT_FLAG_FORCE_PLAY;
                            }
                            if is_muted {
                                initial_flags |= SNAPSHOT_FLAG_MUTED;
                            }
                            if is_live {
                                initial_flags |= SNAPSHOT_FLAG_LIVE_STREAM;
                            }
                            let snap = PlayerUiSnapshot {
                                monotonic_timestamp: worker_start.elapsed().as_nanos() as u64,
                                media_position_pts: initial_pos_ms.saturating_mul(1_000_000),
                                media_duration_pts: dur_ms.saturating_mul(1_000_000),
                                playback_state: initial_flags,
                                pll_speed_ratio_q16: (speed * 65536.0) as u32,
                                peer_count: 1,
                                peers_ready: 1,
                                room_sequence: current_room_sequence(&party_role),
                                ..Default::default()
                            };
                            last_published_snapshot = snap;
                            exchange.publish(snap);
                        }
                        Err(err) => {
                            eprintln!("[ERROR] PlaybackSession failed to open {:?}: {}", path, err);
                            let fname = path.file_name().and_then(|n| n.to_str()).unwrap_or("media");
                            let now_ms = worker_start.elapsed().as_millis() as u64;
                            let prev_pos_ms = clock.current_pts(Instant::now()).max(0.0) as u64;
                            let prev_mem = current_file_memory(
                                &session,
                                audio_delay_ms,
                                subtitle_delay_ms,
                                &current_aspect,
                            );
                            resume_tracker.on_stop(prev_pos_ms, &prev_mem, false, now_ms);
                            current_file_key = None;
                            pending_resume_pos_ms = None;
                            session = None;
                            video_sink.clear_overflow();
                            video_sink.clear_bitmap_subtitle(&event_tx);
                            current_file_path = None;
                            current_file_name = None;
                            current_file_size = 0;
                            current_media_hash = [0u8; 32];
                            pts_hist.clear();
                            local_ready = false;
                            is_loop_enabled = false;
                            auto_paused_for_buffering = false;
                            video_ring_starved_since = None;
                            is_video_buffering = false;
                            media_is_audio_only = false;
                            let _ = audio_tx.send(AudioWorkerCommand::SetVisualizerEnabled(
                                user_visualizer_enabled,
                            ));
                            let _ = event_tx.send(UiEvent::ExternalAudioChanged {
                                active_label: None,
                                discovered: Vec::new(),
                            });
                            clock.set_state(Instant::now(), PlaybackState::Paused);
                            clock.seek_to(0.0, Instant::now());
                            let _ = audio_tx.send(AudioWorkerCommand::SetReplayGain(1.0));
                            let _ = audio_tx.send(AudioWorkerCommand::Pause);
                            broadcast_local_peer_status(
                                false,
                                false,
                                0,
                                0,
                                "",
                                [0u8; 32],
                                &mut party_role,
                            );
                            let snap = PlayerUiSnapshot {
                                monotonic_timestamp: worker_start.elapsed().as_nanos() as u64,
                                media_position_pts: 0,
                                media_duration_pts: 0,
                                playback_state: PLAYBACK_STATE_PAUSED,
                                room_sequence: current_room_sequence(&party_role),
                                ..Default::default()
                            };
                            last_published_snapshot = snap;
                            exchange.publish(snap);
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: format!("Error opening {}: {}", fname, err),
                                timestamp: Instant::now(),
                            });
                        }
                    }
                }
                PlayerCommand::SetReady(ready) => {
                    local_ready = ready;
                    let now = Instant::now();
                    let dur_ms = session.as_ref().map(|s| s.duration_ms).unwrap_or(0);
                    broadcast_local_peer_status(
                        session.is_some(),
                        local_ready,
                        dur_ms,
                        current_file_size,
                        current_file_name.as_deref().unwrap_or(""),
                        current_media_hash,
                        &mut party_role,
                    );

                    let sender = get_sender_name(&party_role);
                    let msg = RoomAnnouncement::readiness(&sender, ready);
                    broadcast_chat_announcement(&msg, now, &clock, &mut party_role, &event_tx);
                }
                PlayerCommand::SetForcePlay(val) => {
                    force_play = val;
                    if force_play {
                        gate_blocked = false;
                    }
                }
                PlayerCommand::ForcePlay => {
                    force_play = true;
                    gate_blocked = false;
                    auto_paused_for_buffering = false;
                    let now = Instant::now();
                    let current_pts = clock.current_pts(now).max(0.0) as u64;

                    let sender = get_sender_name(&party_role);
                    match &mut party_role {
                        WatchPartyRole::Host {
                            server,
                            pending_commit_unpause_ms,
                            barrier_committed,
                            room_sequence,
                            ..
                        } => {
                            if server.clients().is_empty() {
                                resync_embedded_audio_if_needed(
                                    &mut session,
                                    current_pts,
                                    &audio_tx,
                                    current_audio_generation,
                                    audio_delay_ms,
                                );
                                clock.set_state(now, PlaybackState::Playing);
                                let _ = audio_tx.send(AudioWorkerCommand::Resume);
                                server.set_media_state(current_pts, speed, false);
                                broadcast_host_room_state(server, room_sequence);
                            } else {
                                clock.set_state(now, PlaybackState::Paused);
                                let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                server.set_media_state(current_pts, speed, true);
                                *pending_commit_unpause_ms =
                                    server.prepare_barrier_unpause(50).ok();
                                *barrier_committed = false;
                                broadcast_host_room_state(server, room_sequence);
                            }
                        }
                        WatchPartyRole::Client { .. } => {
                            // Delegate room unpause to host so two-phase barrier synchronizes
                            // start without a local play->pause->play double-toggle stutter.
                            send_client_peer_control(
                                &mut party_role,
                                PeerControlAction::Play,
                                current_pts,
                                speed,
                            );
                        }
                        WatchPartyRole::None => {
                            resync_embedded_audio_if_needed(
                                &mut session,
                                current_pts,
                                &audio_tx,
                                current_audio_generation,
                                audio_delay_ms,
                            );
                            clock.set_state(now, PlaybackState::Playing);
                            let _ = audio_tx.send(AudioWorkerCommand::Resume);
                        }
                    }

                    let msg = RoomAnnouncement::resumed(&sender);
                    broadcast_chat_announcement(&msg, now, &clock, &mut party_role, &event_tx);
                }
                PlayerCommand::TogglePause => {
                    let now = Instant::now();
                    let will_play = !clock.is_playing();
                    let sender = get_sender_name(&party_role);
                    auto_paused_for_buffering = false;

                    if will_play {
                        let current_pts = clock.current_pts(now);
                        let dur = session.as_ref().map(|s| s.duration_ms).unwrap_or(0);
                        let at_eof = (dur > 0 && current_pts >= dur as f64)
                            || session.as_ref().is_some_and(|s| s.duration_ms == 0 && s.eof_reached);
                        if at_eof {
                            if let Some(ref mut sess) = session {
                                perform_session_seek(
                                    sess,
                                    0,
                                    false,
                                    &clock,
                                    &mut video_sink,
                                    &audio_tx,
                                    &mut current_audio_generation,
                                    audio_delay_ms,
                                    subtitle_delay_ms,
                                    &event_tx,
                                    &exchange,
                                    &mut last_published_snapshot,
                                    Some(&command_rx),
                                    Some(&mut deferred_commands),
                                    Some(&running),
                                );
                            } else {
                                video_sink.clear_overflow();
                                current_audio_generation = current_audio_generation.wrapping_add(1);
                                let _ = audio_tx.send(AudioWorkerCommand::Reset);
                                clock.seek_to(0.0, now);
                            }
                        }

                        // Unpause trigger: evaluate unpause gate across room peers
                        let mut unready_peers = Vec::new();
                        let in_watch_party = !matches!(party_role, WatchPartyRole::None);

                        if in_watch_party {
                            // Check local readiness
                            if session.is_none() || !local_ready {
                                unready_peers.push(sender.clone());
                            }

                            // Check remote peers
                            match &party_role {
                                WatchPartyRole::Host {
                                    server,
                                    client_names,
                                    ..
                                } => {
                                    for (addr, client) in server.clients() {
                                        if client.last_seen.elapsed() < Duration::from_secs(15)
                                            && !is_host_peer_effectively_ready(
                                                addr,
                                                client.has_media,
                                                client.is_user_ready,
                                                &host_peers_awaiting_new_file_ready,
                                            )
                                        {
                                            let name = if !client.username.is_empty() {
                                                client.username.clone()
                                            } else {
                                                client_names
                                                    .get(addr)
                                                    .cloned()
                                                    .unwrap_or_else(|| {
                                                        format!("Peer-{}", client.client_id)
                                                    })
                                            };
                                            unready_peers.push(name);
                                        }
                                    }
                                }
                                WatchPartyRole::Client {
                                    client,
                                    host_username,
                                    ..
                                } => {
                                    if client.peer_statuses().is_empty() {
                                        unready_peers.push(host_username.clone());
                                    } else {
                                        for status in client.peer_statuses().values() {
                                            if !status.has_media || !status.is_ready {
                                                unready_peers.push(status.username.clone());
                                            }
                                        }
                                    }
                                }
                                WatchPartyRole::None => {}
                            }
                        }

                        if !unready_peers.is_empty() && !force_play {
                            // Unpause blocked: hold playback paused and alert room
                            clock.set_state(now, PlaybackState::Paused);
                            let _ = audio_tx.send(AudioWorkerCommand::Pause);
                            gate_blocked = true;

                            let msg = RoomAnnouncement::gate_waiting(&unready_peers);
                            let _ = event_tx.send(UiEvent::UnpauseBlocked {
                                unready_peers: unready_peers.clone(),
                                message: msg.clone(),
                            });

                            broadcast_chat_announcement(
                                &msg,
                                now,
                                &clock,
                                &mut party_role,
                                &event_tx,
                            );
                        } else {
                            // Unpause allowed or force_play override active
                            gate_blocked = false;
                            let current_pts_u64 = clock.current_pts(now).max(0.0) as u64;

                            match &mut party_role {
                                WatchPartyRole::Host {
                                    server,
                                    pending_commit_unpause_ms,
                                    barrier_committed,
                                    room_sequence,
                                    ..
                                } => {
                                    if server.clients().is_empty() {
                                        resync_embedded_audio_if_needed(
                                            &mut session,
                                            current_pts_u64,
                                            &audio_tx,
                                            current_audio_generation,
                                            audio_delay_ms,
                                        );
                                        clock.set_state(now, PlaybackState::Playing);
                                        let _ = audio_tx.send(AudioWorkerCommand::Resume);
                                        server.set_media_state(current_pts_u64, speed, false);
                                        broadcast_host_room_state(server, room_sequence);
                                    } else {
                                        clock.set_state(now, PlaybackState::Paused);
                                        let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                        server.set_media_state(current_pts_u64, speed, true);
                                        *pending_commit_unpause_ms =
                                            server.prepare_barrier_unpause(50).ok();
                                        *barrier_committed = false;
                                        broadcast_host_room_state(server, room_sequence);
                                    }
                                }
                                WatchPartyRole::Client { .. } => {
                                    // Delegate room unpause to host so two-phase barrier synchronizes start
                                    send_client_peer_control(
                                        &mut party_role,
                                        PeerControlAction::Play,
                                        current_pts_u64,
                                        speed,
                                    );
                                }
                                WatchPartyRole::None => {
                                    resync_embedded_audio_if_needed(
                                        &mut session,
                                        current_pts_u64,
                                        &audio_tx,
                                        current_audio_generation,
                                        audio_delay_ms,
                                    );
                                    clock.set_state(now, PlaybackState::Playing);
                                    let _ = audio_tx.send(AudioWorkerCommand::Resume);
                                }
                            }

                            let msg = RoomAnnouncement::resumed(&sender);
                            broadcast_chat_announcement(
                                &msg,
                                now,
                                &clock,
                                &mut party_role,
                                &event_tx,
                            );
                        }
                    } else {
                        // Pause trigger
                        gate_blocked = false;
                        clock.set_state(now, PlaybackState::Paused);
                        let _ = audio_tx.send(AudioWorkerCommand::Pause);
                        let current_pts = clock.current_pts(now).max(0.0) as u64;

                        match &mut party_role {
                            WatchPartyRole::Host {
                                server,
                                pending_commit_unpause_ms,
                                barrier_committed,
                                room_sequence,
                                ..
                            } => {
                                server.reset_barrier();
                                *pending_commit_unpause_ms = None;
                                *barrier_committed = false;
                                server.set_media_state(current_pts, speed, true);
                                broadcast_host_room_state(server, room_sequence);
                            }
                            WatchPartyRole::Client { .. } => {
                                send_client_peer_control(
                                    &mut party_role,
                                    PeerControlAction::Pause,
                                    current_pts,
                                    speed,
                                );
                            }
                            WatchPartyRole::None => {}
                        }

                        let msg = RoomAnnouncement::paused(&sender);
                        broadcast_chat_announcement(&msg, now, &clock, &mut party_role, &event_tx);
                        let now_ms = worker_start.elapsed().as_millis() as u64;
                        let mem = current_file_memory(
                            &session,
                            audio_delay_ms,
                            subtitle_delay_ms,
                            &current_aspect,
                        );
                        if !session
                            .as_ref()
                            .is_some_and(|s| s.is_network_stream || s.is_live_stream)
                        {
                            resume_tracker.on_pause(current_pts, &mem, now_ms);
                        }
                    }
                }
                PlayerCommand::Stop => {
                    preload_state.cancel();
                    stream_cancel_flag.store(true, Ordering::Release);
                    let now = Instant::now();
                    let stop_pos_ms = clock.current_pts(now).max(0.0) as u64;
                    let stop_mem = current_file_memory(
                        &session,
                        audio_delay_ms,
                        subtitle_delay_ms,
                        &current_aspect,
                    );
                    if !session
                        .as_ref()
                        .is_some_and(|s| s.is_network_stream || s.is_live_stream)
                    {
                        resume_tracker.on_stop(
                            stop_pos_ms,
                            &stop_mem,
                            false,
                            worker_start.elapsed().as_millis() as u64,
                        );
                    }
                    // Drop active session, decoder contexts, file handles, and pooled RGBA frames
                    // immediately so stopping a high-resolution video frees memory right away.
                    session = None;
                    media_is_audio_only = false;
                    let _ = audio_tx.send(AudioWorkerCommand::SetVisualizerEnabled(
                        user_visualizer_enabled,
                    ));
                    video_sink.clear_overflow();
                    video_sink.clear_bitmap_subtitle(&event_tx);
                    last_emitted_secondary_cues.clear();
                    let _ = event_tx.send(UiEvent::SecondarySubtitleTrackChanged(None));
                    let _ = event_tx.send(UiEvent::SecondarySubtitleCues(Vec::new()));
                    let _ = event_tx.send(UiEvent::ExternalAudioChanged {
                        active_label: None,
                        discovered: Vec::new(),
                    });
                    current_file_path = None;
                    current_file_name = None;
                    current_file_size = 0;
                    current_file_key = None;
                    pending_resume_pos_ms = None;
                    pts_hist.clear();
                    gate_blocked = false;
                    auto_paused_for_buffering = false;
                    is_loop_enabled = false;
                    local_ready = false;
                    current_media_hash = [0u8; 32];
                    video_ring_starved_since = None;
                    is_video_buffering = false;
                    clock.seek_to(0.0, now);
                    clock.set_state(now, PlaybackState::Paused);
                    current_audio_generation = current_audio_generation.wrapping_add(1);
                    let _ = audio_tx.send(AudioWorkerCommand::Reset);
                    let _ = audio_tx.send(AudioWorkerCommand::SetReplayGain(1.0));
                    let _ = audio_tx.send(AudioWorkerCommand::Pause);
                    let _ = event_tx.send(UiEvent::CoverArtDiscovered(None));
                    let _ = event_tx.send(UiEvent::EmbeddedFontsDiscovered(Vec::new()));
                    let _ = event_tx.send(UiEvent::BookmarksUpdated(
                        chat_store.bookmarks_for_media(current_media_hash),
                    ));
                    let mut snap = last_published_snapshot;
                    snap.monotonic_timestamp = worker_start.elapsed().as_nanos() as u64;
                    snap.media_position_pts = 0;
                    snap.media_duration_pts = 0;
                    snap.playback_state = (snap.playback_state
                        & !(0xFF
                            | SNAPSHOT_FLAG_LOCAL_READY
                            | SNAPSHOT_FLAG_LOOP_ENABLED
                            | SNAPSHOT_FLAG_GATE_BLOCKED
                            | SNAPSHOT_FLAG_LIVE_STREAM))
                        | PLAYBACK_STATE_PAUSED;
                    last_published_snapshot = snap;
                    exchange.publish(snap);
                    if let WatchPartyRole::Host {
                        server,
                        pending_commit_unpause_ms,
                        barrier_committed,
                        room_sequence,
                        ..
                    } = &mut party_role
                    {
                        server.reset_barrier();
                        *pending_commit_unpause_ms = None;
                        *barrier_committed = false;
                        server.set_media_state(0, speed, true);
                        broadcast_host_room_state(server, room_sequence);
                    }
                    // Notify Host/peers immediately that media was stopped and peer is no longer ready.
                    broadcast_local_peer_status(
                        false,
                        false,
                        0,
                        0,
                        "",
                        [0u8; 32],
                        &mut party_role,
                    );
                }
                PlayerCommand::Seek(target_ms) => {
                    preload_state.cancel();
                    if session.as_ref().is_some_and(|s| s.is_live_stream) {
                        let _ = event_tx.send(UiEvent::HudNotification {
                            text: "Seeking is not available on live streams".to_string(),
                            timestamp: Instant::now(),
                        });
                        continue;
                    }
                    auto_paused_for_buffering = false;
                    let was_playing = clock.is_playing();
                    video_ring_starved_since = None;
                    is_video_buffering = false;
                    let landed_pts = if let Some(ref mut sess) = session {
                        perform_session_seek(
                            sess,
                            target_ms,
                            was_playing,
                            &clock,
                            &mut video_sink,
                            &audio_tx,
                            &mut current_audio_generation,
                            audio_delay_ms,
                            subtitle_delay_ms,
                            &event_tx,
                            &exchange,
                            &mut last_published_snapshot,
                            Some(&command_rx),
                            Some(&mut deferred_commands),
                            Some(&running),
                        )
                    } else {
                        let now = Instant::now();
                        video_sink.clear_overflow();
                        current_audio_generation = current_audio_generation.wrapping_add(1);
                        let _ = audio_tx.send(AudioWorkerCommand::Reset);
                        clock.seek_to(target_ms as f64, now);
                        if was_playing {
                            clock.set_state(now, PlaybackState::Playing);
                            let _ = audio_tx.send(AudioWorkerCommand::Resume);
                        } else {
                            clock.set_state(now, PlaybackState::Paused);
                            let _ = audio_tx.send(AudioWorkerCommand::Pause);
                        }
                        target_ms
                    };
                    let resume_now = Instant::now();
                    pts_hist.clear();
                    pts_hist.push(landed_pts);

                    match &mut party_role {
                        WatchPartyRole::Host {
                            server,
                            room_sequence,
                            ..
                        } => {
                            server.set_media_state(landed_pts, speed, !was_playing);
                            broadcast_host_room_state(server, room_sequence);
                        }
                        WatchPartyRole::Client { .. } => {
                            send_client_peer_control(
                                &mut party_role,
                                PeerControlAction::Seek,
                                landed_pts,
                                speed,
                            );
                        }
                        WatchPartyRole::None => {}
                    }
                    let sender = get_sender_name(&party_role);
                    let msg = RoomAnnouncement::seeked_ms(&sender, landed_pts);
                    broadcast_chat_announcement(&msg, resume_now, &clock, &mut party_role, &event_tx);
                }
                PlayerCommand::SetSpeed(spd) => {
                    speed = spd.clamp(0.2, 4.0);
                    let now = Instant::now();
                    clock.reanchor(now, speed);
                    let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                    let current_pts = clock.current_pts(now).max(0.0) as u64;
                    match &mut party_role {
                        WatchPartyRole::Host {
                            server,
                            room_sequence,
                            ..
                        } => {
                            server.set_media_state(current_pts, speed, !clock.is_playing());
                            broadcast_host_room_state(server, room_sequence);
                        }
                        WatchPartyRole::Client { .. } => {
                            send_client_peer_control(
                                &mut party_role,
                                PeerControlAction::SetSpeed,
                                current_pts,
                                speed,
                            );
                        }
                        WatchPartyRole::None => {}
                    }
                }
                PlayerCommand::SetVolume(vol) => {
                    volume = vol.clamp(0.0, 2.0);
                    if volume > 0.0 && is_muted {
                        is_muted = false;
                        let _ = audio_tx.send(AudioWorkerCommand::SetMuted(false));
                    }
                    let _ = audio_tx.send(AudioWorkerCommand::SetVolume(volume));
                    let boost_suffix = if volume > 1.0 { " [Boost]" } else { "" };
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: format!("Volume: {}%{}", (volume * 100.0).round() as u32, boost_suffix),
                        timestamp: Instant::now(),
                    });
                }
                PlayerCommand::ToggleMute => {
                    is_muted = !is_muted;
                    let _ = audio_tx.send(AudioWorkerCommand::SetMuted(is_muted));
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: if is_muted {
                            "Muted".to_string()
                        } else {
                            "Unmuted".to_string()
                        },
                        timestamp: Instant::now(),
                    });
                }
                PlayerCommand::SelectAudioTrack(track_id) => {
                    if let Some(ref mut sess) = session {
                        let had_external = sess.external_audio.is_some();
                        match sess.select_audio_track(track_id) {
                            Ok(name) => {
                                let now = Instant::now();
                                let current_pts = clock.current_pts(now).max(0.0) as u64;

                                current_audio_generation = current_audio_generation.wrapping_add(1);
                                last_audio_format = (0, 0);
                                let _ = audio_tx.send(AudioWorkerCommand::Reset);
                                let _ = audio_tx.send(AudioWorkerCommand::SetVolume(volume));
                                let _ = audio_tx.send(AudioWorkerCommand::SetReplayGain(
                                    sess.active_audio_replay_gain(replay_gain_mode),
                                ));
                                let _ = audio_tx.send(AudioWorkerCommand::SetMuted(is_muted));
                                let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                                let _ = audio_tx.send(AudioWorkerCommand::SetAudioDelay(audio_delay_ms));

                                sess.switch_audio_track_preroll(
                                    current_pts,
                                    &audio_tx,
                                    current_audio_generation,
                                    audio_delay_ms,
                                );

                                if clock.is_playing() {
                                    let _ = audio_tx.send(AudioWorkerCommand::Resume);
                                } else {
                                    let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                }

                                if had_external {
                                    let _ = event_tx.send(UiEvent::ExternalAudioChanged {
                                        active_label: None,
                                        discovered: sess.discovered_external_audio.clone(),
                                    });
                                }
                                let _ = event_tx.send(UiEvent::AudioTrackSelected {
                                    track_id,
                                    name: name.clone(),
                                });
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: format!("Audio: {name}"),
                                    timestamp: Instant::now(),
                                });
                            }
                            Err(e) => {
                                eprintln!("[WARN] SelectAudioTrack({track_id}) failed: {e}");
                            }
                        }
                    }
                }
                PlayerCommand::CycleAudioTrack => {
                    if let Some(ref mut sess) = session {
                        let had_external = sess.external_audio.is_some();
                        if let Some((next_id, name)) = sess.cycle_audio_track() {
                            let now = Instant::now();
                            let current_pts = clock.current_pts(now).max(0.0) as u64;

                            current_audio_generation = current_audio_generation.wrapping_add(1);
                            last_audio_format = (0, 0);
                            let _ = audio_tx.send(AudioWorkerCommand::Reset);
                            let _ = audio_tx.send(AudioWorkerCommand::SetVolume(volume));
                            let _ = audio_tx.send(AudioWorkerCommand::SetReplayGain(
                                sess.active_audio_replay_gain(replay_gain_mode),
                            ));
                            let _ = audio_tx.send(AudioWorkerCommand::SetMuted(is_muted));
                            let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                            let _ = audio_tx.send(AudioWorkerCommand::SetAudioDelay(audio_delay_ms));

                            sess.switch_audio_track_preroll(
                                current_pts,
                                &audio_tx,
                                current_audio_generation,
                                audio_delay_ms,
                            );

                            if clock.is_playing() {
                                let _ = audio_tx.send(AudioWorkerCommand::Resume);
                            } else {
                                let _ = audio_tx.send(AudioWorkerCommand::Pause);
                            }

                            if had_external {
                                let _ = event_tx.send(UiEvent::ExternalAudioChanged {
                                    active_label: None,
                                    discovered: sess.discovered_external_audio.clone(),
                                });
                            }
                            let _ = event_tx.send(UiEvent::AudioTrackSelected {
                                track_id: next_id,
                                name: name.clone(),
                            });
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: format!("Audio: {name}"),
                                timestamp: Instant::now(),
                            });
                        }
                    }
                }
                PlayerCommand::LoadExternalAudio(ext_path) => {
                    if let Some(ref mut sess) = session {
                        let now = Instant::now();
                        let current_pts = clock.current_pts(now).max(0.0) as u64;
                        match sess.load_external_audio(&ext_path, current_pts, audio_delay_ms) {
                            Ok(label) => {
                                current_audio_generation = current_audio_generation.wrapping_add(1);
                                last_audio_format = (0, 0);
                                let _ = audio_tx.send(AudioWorkerCommand::Reset);
                                let _ = audio_tx.send(AudioWorkerCommand::SetVolume(volume));
                                let _ = audio_tx.send(AudioWorkerCommand::SetReplayGain(
                                    sess.active_audio_replay_gain(replay_gain_mode),
                                ));
                                let _ = audio_tx.send(AudioWorkerCommand::SetMuted(is_muted));
                                let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                                let _ = audio_tx.send(AudioWorkerCommand::SetAudioDelay(audio_delay_ms));

                                sess.preroll_external_audio(
                                    current_pts,
                                    &audio_tx,
                                    current_audio_generation,
                                    audio_delay_ms,
                                );

                                if clock.is_playing() {
                                    let _ = audio_tx.send(AudioWorkerCommand::Resume);
                                } else {
                                    let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                }

                                let _ = event_tx.send(UiEvent::ExternalAudioChanged {
                                    active_label: Some(label.clone()),
                                    discovered: sess.discovered_external_audio.clone(),
                                });
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: format!("🎵 External Audio: {label}"),
                                    timestamp: Instant::now(),
                                });
                            }
                            Err(e) => {
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: format!("External Audio Error: {e}"),
                                    timestamp: Instant::now(),
                                });
                            }
                        }
                    } else {
                        let _ = event_tx.send(UiEvent::HudNotification {
                            text: "Open a media file before loading an external audio track".to_string(),
                            timestamp: Instant::now(),
                        });
                    }
                }
                PlayerCommand::ClearExternalAudio => {
                    if let Some(ref mut sess) = session {
                        if sess.clear_external_audio() {
                            let now = Instant::now();
                            let current_pts = clock.current_pts(now).max(0.0) as u64;

                            current_audio_generation = current_audio_generation.wrapping_add(1);
                            last_audio_format = (0, 0);
                            let _ = audio_tx.send(AudioWorkerCommand::Reset);
                            let _ = audio_tx.send(AudioWorkerCommand::SetVolume(volume));
                            let _ = audio_tx.send(AudioWorkerCommand::SetReplayGain(
                                sess.active_audio_replay_gain(replay_gain_mode),
                            ));
                            let _ = audio_tx.send(AudioWorkerCommand::SetMuted(is_muted));
                            let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                            let _ = audio_tx.send(AudioWorkerCommand::SetAudioDelay(audio_delay_ms));

                            sess.switch_audio_track_preroll(
                                current_pts,
                                &audio_tx,
                                current_audio_generation,
                                audio_delay_ms,
                            );

                            if clock.is_playing() {
                                let _ = audio_tx.send(AudioWorkerCommand::Resume);
                            } else {
                                let _ = audio_tx.send(AudioWorkerCommand::Pause);
                            }

                            let _ = event_tx.send(UiEvent::ExternalAudioChanged {
                                active_label: None,
                                discovered: sess.discovered_external_audio.clone(),
                            });
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: "Audio: Reverted to Embedded Track".to_string(),
                                timestamp: Instant::now(),
                            });
                        }
                    }
                }
                PlayerCommand::SetAudioDelay(delay_ms) => {
                    audio_delay_ms = delay_ms.clamp(-5000, 5000);
                    let _ = audio_tx.send(AudioWorkerCommand::SetAudioDelay(audio_delay_ms));
                    let _ = event_tx.send(UiEvent::AudioDelayChanged(audio_delay_ms));
                }
                PlayerCommand::AdjustAudioDelay(delta_ms) => {
                    audio_delay_ms = (audio_delay_ms + delta_ms).clamp(-5000, 5000);
                    let _ = audio_tx.send(AudioWorkerCommand::SetAudioDelay(audio_delay_ms));
                    let _ = event_tx.send(UiEvent::AudioDelayChanged(audio_delay_ms));
                }
                PlayerCommand::SelectSubtitleTrack(track_index) => {
                    if let Some(ref mut sess) = session {
                        let had_sec = sess.selected_secondary_subtitle_track_index;
                        let (idx, name) = sess.select_subtitle_track(track_index);
                        if had_sec.is_some() && sess.selected_secondary_subtitle_track_index.is_none()
                        {
                            last_emitted_secondary_cues.clear();
                            let _ = event_tx.send(UiEvent::SecondarySubtitleTrackChanged(None));
                            let _ = event_tx.send(UiEvent::SecondarySubtitleCues(Vec::new()));
                        }
                        let cur_pts = clock.current_pts(Instant::now()).max(0.0) as u64;
                        sess.backfill_selected_subtitle_non_disruptive(cur_pts, None);
                        let ui_tracks = to_ui_subtitle_tracks(&sess.available_subtitle_tracks);
                        let _ = event_tx.send(UiEvent::SubtitleDataDiscovered(ui_tracks));
                            let _ = event_tx.send(UiEvent::SubtitleTrackSelected {
                                track_index: idx,
                                name: name.clone(),
                            });
                            let active_sub = idx
                                .and_then(|i| sess.available_subtitle_tracks.get(i));
                            let (fw, fh) = (
                                sess.video_metadata.width.unwrap_or(0),
                                sess.video_metadata.height.unwrap_or(0),
                            );
                            video_sink.sync_bitmap_subtitle(
                                active_sub,
                                cur_pts,
                                subtitle_delay_ms,
                                fw,
                                fh,
                                Some(&event_tx),
                            );
                        let notif = if idx.is_some() {
                            format!("Subtitles: {name}")
                        } else {
                            "Subtitles: Off".to_string()
                        };
                        let _ = event_tx.send(UiEvent::HudNotification {
                            text: notif,
                            timestamp: Instant::now(),
                        });
                    }
                }
                PlayerCommand::SetSecondarySubtitleTrack(track_index) => {
                    if let Some(ref mut sess) = session {
                        let (idx, name) = sess.select_secondary_subtitle_track(track_index);
                        let cur_pts = clock.current_pts(Instant::now()).max(0.0) as u64;
                        sess.backfill_secondary_subtitle_non_disruptive(cur_pts);
                        let ui_tracks = to_ui_subtitle_tracks(&sess.available_subtitle_tracks);
                        let _ = event_tx.send(UiEvent::SubtitleDataDiscovered(ui_tracks));
                        let _ = event_tx.send(UiEvent::SecondarySubtitleTrackChanged(idx));
                        let sec_track = idx.and_then(|i| sess.available_subtitle_tracks.get(i));
                        let cues = resolve_active_subtitle_cues(sec_track, cur_pts, subtitle_delay_ms);
                        last_emitted_secondary_cues = cues.clone();
                        let _ = event_tx.send(UiEvent::SecondarySubtitleCues(cues));
                        let notif = if idx.is_some() {
                            format!("Secondary Subtitles: {name}")
                        } else {
                            "Secondary Subtitles: Off".to_string()
                        };
                        let _ = event_tx.send(UiEvent::HudNotification {
                            text: notif,
                            timestamp: Instant::now(),
                        });
                    } else {
                        last_emitted_secondary_cues.clear();
                        let _ = event_tx.send(UiEvent::SecondarySubtitleTrackChanged(None));
                        let _ = event_tx.send(UiEvent::SecondarySubtitleCues(Vec::new()));
                    }
                }
                PlayerCommand::CycleSubtitleTrack => {
                    if let Some(ref mut sess) = session {
                        let had_sec = sess.selected_secondary_subtitle_track_index;
                        let (next_idx, name) = sess.cycle_subtitle_track();
                        if had_sec.is_some() && sess.selected_secondary_subtitle_track_index.is_none()
                        {
                            last_emitted_secondary_cues.clear();
                            let _ = event_tx.send(UiEvent::SecondarySubtitleTrackChanged(None));
                            let _ = event_tx.send(UiEvent::SecondarySubtitleCues(Vec::new()));
                        }
                        let cur_pts = clock.current_pts(Instant::now()).max(0.0) as u64;
                        sess.backfill_selected_subtitle_non_disruptive(cur_pts, None);
                        let ui_tracks = to_ui_subtitle_tracks(&sess.available_subtitle_tracks);
                        let _ = event_tx.send(UiEvent::SubtitleDataDiscovered(ui_tracks));
                        let _ = event_tx.send(UiEvent::SubtitleTrackSelected {
                            track_index: next_idx,
                            name: name.clone(),
                        });
                        let active_sub = next_idx
                            .and_then(|i| sess.available_subtitle_tracks.get(i));
                        let (fw, fh) = (
                            sess.video_metadata.width.unwrap_or(0),
                            sess.video_metadata.height.unwrap_or(0),
                        );
                        video_sink.sync_bitmap_subtitle(
                            active_sub,
                            cur_pts,
                            subtitle_delay_ms,
                            fw,
                            fh,
                            Some(&event_tx),
                        );
                        let notif = match next_idx {
                            Some(idx) => format!(
                                "Subtitles: [{}/{}] {}",
                                idx + 1,
                                sess.available_subtitle_tracks.len(),
                                name
                            ),
                            None => "Subtitles: Off".to_string(),
                        };
                        let _ = event_tx.send(UiEvent::HudNotification {
                            text: notif,
                            timestamp: Instant::now(),
                        });
                    }
                }
                PlayerCommand::LoadExternalSubtitle(path) => {
                    if let Some(ref mut sess) = session {
                        let next_track_id = 1000 + sess.available_subtitle_tracks.len();
                        let filename = path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("External Subtitle")
                            .to_string();
                        let ext = path
                            .extension()
                            .and_then(|s| s.to_str())
                            .unwrap_or("srt")
                            .to_string();
                        let track = syncverse_demux::subtitles::parse_subtitle_file_with_fps(
                            &path,
                            next_track_id,
                            Some(&filename),
                            sess.video_fps,
                        )
                        .unwrap_or_else(|_| {
                            CommonSubtitleTrack::new(
                                next_track_id,
                                SubtitleSource::External,
                                ext,
                                None,
                                filename.clone(),
                                Vec::new(),
                            )
                        });
                        let track_idx = sess.available_subtitle_tracks.len();
                        sess.available_subtitle_tracks.push(track);
                        let (selected_idx, name) = sess.select_subtitle_track(Some(track_idx));
                        let ui_tracks = to_ui_subtitle_tracks(&sess.available_subtitle_tracks);
                        let _ = event_tx.send(UiEvent::SubtitleDataDiscovered(ui_tracks));
                        let _ = event_tx.send(UiEvent::SubtitleTrackSelected {
                            track_index: selected_idx,
                            name: name.clone(),
                        });
                        video_sink.clear_bitmap_subtitle(&event_tx);
                        let _ = event_tx.send(UiEvent::HudNotification {
                            text: format!("Subtitles: {name}"),
                            timestamp: Instant::now(),
                        });
                    }
                }
                PlayerCommand::SetSubtitleDelay(delay_ms) => {
                    subtitle_delay_ms = delay_ms.clamp(-5000, 5000);
                    let _ = event_tx.send(UiEvent::SubtitleDelayChanged(subtitle_delay_ms));
                }
                PlayerCommand::AdjustSubtitleDelay(delta_ms) => {
                    subtitle_delay_ms = (subtitle_delay_ms + delta_ms).clamp(-5000, 5000);
                    let _ = event_tx.send(UiEvent::SubtitleDelayChanged(subtitle_delay_ms));
                }
                PlayerCommand::CycleAspectRatio
                | PlayerCommand::NextChapter
                | PlayerCommand::PreviousChapter
                | PlayerCommand::TakeScreenshot => {
                    // Handled by UI presentation layer / video viewport / MPRIS
                }
                PlayerCommand::SendChatMessage(text) => {
                    let now = Instant::now();
                    let wall_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let media_ms = clock.current_pts(now).max(0.0) as u64;

                    let sender_name = get_sender_name(&party_role);
                    let sender_id = derive_sender_id(&sender_name);

                    let rec = ChatRecord::new_text(wall_ms, media_ms, sender_id, sender_name, &text);
                    let wire_bytes = rec.to_network_bytes();
                    let _ = chat_store.append(&rec);
                    chat_dedup.accept(&rec);

                    match &mut party_role {
                        WatchPartyRole::Host { server, .. } => {
                            let _ = server.broadcast_chat_message(&wire_bytes);
                        }
                        WatchPartyRole::Client { client, .. } => {
                            let _ = client.send_chat_message_with_pts(&wire_bytes, media_ms);
                        }
                        WatchPartyRole::None => {}
                    }

                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                }
                PlayerCommand::ExecuteSlashCommand(text) => {
                    let now = Instant::now();
                    let wall_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let media_ms = clock.current_pts(now).max(0.0) as u64;
                    let trimmed_cmd = text.trim();

                    // Watch-party moderation (`/kick`, `/ban`, `/unban`, `/lock`, `/unlock`)
                    // and rich chat export (`/export-chat [md|txt|jsonl|bookmarks]`)
                    if let Some(mod_export_res) = parse_moderation_or_export_command(trimmed_cmd) {
                        match mod_export_res {
                            Ok(ModerationOrExportCommand::Kick { target, reason }) => {
                                if let WatchPartyRole::Host { server, .. } = &mut party_role {
                                    let reason_str = reason.as_deref().unwrap_or("");
                                    if let Some((_cid, kicked_name)) =
                                        server.kick_peer(&target, reason_str)
                                    {
                                        let msg = match reason.as_deref() {
                                            Some(r) if !r.trim().is_empty() => {
                                                format!("👢 Kicked {kicked_name} ({})", r.trim())
                                            }
                                            _ => format!("👢 Kicked {kicked_name}"),
                                        };
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        broadcast_chat_announcement(
                                            &msg,
                                            now,
                                            &clock,
                                            &mut party_role,
                                            &event_tx,
                                        );
                                    } else {
                                        let msg = format!("❌ Peer '{target}' not found in room.");
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, &msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                } else {
                                    let msg = "❌ Only the room host can kick participants.";
                                    let _ = event_tx.send(UiEvent::HudNotification {
                                        text: msg.to_string(),
                                        timestamp: now,
                                    });
                                    let rec =
                                        RoomAnnouncement::create_record(wall_ms, media_ms, msg);
                                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                }
                            }
                            Ok(ModerationOrExportCommand::Ban { target, reason }) => {
                                if let WatchPartyRole::Host { server, .. } = &mut party_role {
                                    let reason_str = reason.as_deref().unwrap_or("");
                                    if let Some((_cid, banned_name)) =
                                        server.ban_peer(&target, reason_str)
                                    {
                                        let msg = match reason.as_deref() {
                                            Some(r) if !r.trim().is_empty() => {
                                                format!("🔨 Banned {banned_name} ({})", r.trim())
                                            }
                                            _ => format!("🔨 Banned {banned_name}"),
                                        };
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        broadcast_chat_announcement(
                                            &msg,
                                            now,
                                            &clock,
                                            &mut party_role,
                                            &event_tx,
                                        );
                                    } else if server.ban_username(&target) {
                                        let msg = match reason.as_deref() {
                                            Some(r) if !r.trim().is_empty() => format!(
                                                "🔨 Banned offline user '{target}' ({})",
                                                r.trim()
                                            ),
                                            _ => format!("🔨 Banned offline user '{target}'"),
                                        };
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        broadcast_chat_announcement(
                                            &msg,
                                            now,
                                            &clock,
                                            &mut party_role,
                                            &event_tx,
                                        );
                                    } else {
                                        let msg = format!(
                                            "ℹ️ User '{target}' is already banned or invalid."
                                        );
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, &msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                } else {
                                    let msg = "❌ Only the room host can ban participants.";
                                    let _ = event_tx.send(UiEvent::HudNotification {
                                        text: msg.to_string(),
                                        timestamp: now,
                                    });
                                    let rec =
                                        RoomAnnouncement::create_record(wall_ms, media_ms, msg);
                                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                }
                            }
                            Ok(ModerationOrExportCommand::Unban { target }) => {
                                if let WatchPartyRole::Host { server, .. } = &mut party_role {
                                    if server.unban_peer(&target) {
                                        let msg = format!("✅ Unbanned '{target}'");
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        broadcast_chat_announcement(
                                            &msg,
                                            now,
                                            &clock,
                                            &mut party_role,
                                            &event_tx,
                                        );
                                    } else {
                                        let msg =
                                            format!("ℹ️ No active ban found for '{target}'.");
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, &msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                } else {
                                    let msg = "❌ Only the room host can unban participants.";
                                    let _ = event_tx.send(UiEvent::HudNotification {
                                        text: msg.to_string(),
                                        timestamp: now,
                                    });
                                    let rec =
                                        RoomAnnouncement::create_record(wall_ms, media_ms, msg);
                                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                }
                            }
                            Ok(ModerationOrExportCommand::RoomLock { locked }) => {
                                if let WatchPartyRole::Host { server, .. } = &mut party_role {
                                    server.set_room_locked(locked);
                                    last_emitted_room_locked = locked;
                                    let _ = event_tx.send(UiEvent::RoomLockChanged(locked));
                                    let msg = if locked {
                                        "🔐 Room locked: new joiners blocked"
                                    } else {
                                        "🔓 Room unlocked: new joiners allowed"
                                    };
                                    let _ = event_tx.send(UiEvent::HudNotification {
                                        text: msg.to_string(),
                                        timestamp: now,
                                    });
                                    broadcast_chat_announcement(
                                        msg,
                                        now,
                                        &clock,
                                        &mut party_role,
                                        &event_tx,
                                    );
                                } else {
                                    let msg =
                                        "❌ Only the room host can lock or unlock the room.";
                                    let _ = event_tx.send(UiEvent::HudNotification {
                                        text: msg.to_string(),
                                        timestamp: now,
                                    });
                                    let rec =
                                        RoomAnnouncement::create_record(wall_ms, media_ms, msg);
                                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                }
                            }
                            Ok(ModerationOrExportCommand::ExportChat { format }) => {
                                let export_dir = user_dirs
                                    .as_ref()
                                    .map(|d| d.state.clone())
                                    .unwrap_or_else(std::env::temp_dir);
                                let _ = std::fs::create_dir_all(&export_dir);
                                let epoch_secs = wall_ms / 1000;
                                let ext = format.extension();
                                let export_path =
                                    export_dir.join(format!("syncverse_chat_{epoch_secs}.{ext}"));
                                let room_title = match &party_role {
                                    WatchPartyRole::Host { _room, .. }
                                    | WatchPartyRole::Client { _room, .. } => Some(_room.as_str()),
                                    WatchPartyRole::None => None,
                                };
                                let title_for_export =
                                    if format == ChatExportFormat::BookmarksCueSheet {
                                        current_file_name.as_deref().or(room_title)
                                    } else {
                                        room_title
                                    };
                                match export_chat_to_path(
                                    &export_path,
                                    chat_store.records(),
                                    format,
                                    title_for_export,
                                    |_| String::new(),
                                ) {
                                    Ok(count) => {
                                        let noun = if format == ChatExportFormat::BookmarksCueSheet
                                        {
                                            if count == 1 {
                                                "bookmark"
                                            } else {
                                                "bookmarks"
                                            }
                                        } else if count == 1 {
                                            "record"
                                        } else {
                                            "records"
                                        };
                                        let msg = format!(
                                            "💾 Exported {count} {noun} to {}",
                                            export_path.display()
                                        );
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, &msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                    Err(err) => {
                                        let err_msg = format!("❌ Chat export failed: {err}");
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: err_msg.clone(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, &err_msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                }
                            }
                            Err(err) => {
                                let err_msg = format!("❌ Command Error: {err}");
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: err_msg.clone(),
                                    timestamp: now,
                                });
                                let rec =
                                    RoomAnnouncement::create_record(wall_ms, media_ms, &err_msg);
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            }
                        }
                        continue;
                    }

                    // Local chat transcript export via `/export [md|json]`
                    if let Some(export_res) = parse_export_command(trimmed_cmd) {
                        match export_res {
                            Ok(format) => {
                                let state_dir = user_dirs
                                    .as_ref()
                                    .map(|d| d.state.clone())
                                    .unwrap_or_else(std::env::temp_dir);
                                let _ = std::fs::create_dir_all(&state_dir);
                                let epoch_secs = wall_ms / 1000;
                                let ext = match format {
                                    ExportFormat::Markdown => "md",
                                    ExportFormat::Json => "json",
                                };
                                let export_path =
                                    state_dir.join(format!("syncverse_chat_{epoch_secs}.{ext}"));
                                let message_count = chat_store.record_count();
                                match chat_store.export_to_path(&export_path, format) {
                                    Ok(_bytes) => {
                                        let msg = format!(
                                            "Exported {} chat message{} to {}",
                                            message_count,
                                            if message_count == 1 { "" } else { "s" },
                                            export_path.display()
                                        );
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, &msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                    Err(err) => {
                                        let err_msg = format!("❌ Chat export failed: {err}");
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: err_msg.clone(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, &err_msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                }
                            }
                            Err(err) => {
                                let err_msg = format!("❌ Command Error: {err}");
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: err_msg.clone(),
                                    timestamp: now,
                                });
                                let rec =
                                    RoomAnnouncement::create_record(wall_ms, media_ms, &err_msg);
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            }
                        }
                        continue;
                    }

                    // Local full-text chat search via ChatStore's InvertedIndexFts
                    if let Some(rest) = trimmed_cmd
                        .strip_prefix("/search")
                        .filter(|r| r.is_empty() || r.starts_with(char::is_whitespace))
                    {
                        let query = rest.trim();
                        let msg = if query.is_empty() {
                            "Usage: /search <query>".to_string()
                        } else {
                            let hits = chat_store.search(query);
                            format_chat_search_results(query, &hits)
                        };
                        let rec = RoomAnnouncement::create_record(wall_ms, media_ms, &msg);
                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                        continue;
                    }

                    // DJ / Host-only playback control lock via `/dj [on|off|allow <user>|deny <user>]`
                    if let Some(dj_res) = parse_dj_command(trimmed_cmd) {
                        match dj_res {
                            Ok(dj_cmd) => match dj_cmd {
                                DjCommand::Status => {
                                    let msg = match &party_role {
                                        WatchPartyRole::Host { server, .. } => {
                                            if server.is_host_locked() {
                                                let mut allowed: Vec<&str> = server
                                                    .dj_allowlist()
                                                    .iter()
                                                    .map(String::as_str)
                                                    .collect();
                                                allowed.sort_unstable();
                                                if allowed.is_empty() {
                                                    "🔒 DJ Lock: ON (host-only playback control)"
                                                        .to_string()
                                                } else {
                                                    format!(
                                                        "🔒 DJ Lock: ON (allowed DJs: {})",
                                                        allowed.join(", ")
                                                    )
                                                }
                                            } else {
                                                "🔓 DJ Lock: OFF (all peers may control playback)"
                                                    .to_string()
                                            }
                                        }
                                        WatchPartyRole::Client { client, .. } => {
                                            if client.is_host_locked() {
                                                "🔒 DJ Lock: ON (host-only playback control)"
                                                    .to_string()
                                            } else {
                                                "🔓 DJ Lock: OFF (all peers may control playback)"
                                                    .to_string()
                                            }
                                        }
                                        WatchPartyRole::None => {
                                            "ℹ️ /dj is only available in a watch party.".to_string()
                                        }
                                    };
                                    let _ = event_tx.send(UiEvent::HudNotification {
                                        text: msg.clone(),
                                        timestamp: now,
                                    });
                                    let rec =
                                        RoomAnnouncement::create_record(wall_ms, media_ms, &msg);
                                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                }
                                DjCommand::Enable => {
                                    if let WatchPartyRole::Host {
                                        server,
                                        room_sequence,
                                        ..
                                    } = &mut party_role
                                    {
                                        server.set_host_locked(true);
                                        broadcast_host_room_state(server, room_sequence);
                                        last_emitted_host_locked = true;
                                        let _ = event_tx.send(UiEvent::HostLockChanged(true));
                                        let msg = "🔒 DJ Lock enabled: host-only playback control";
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.to_string(),
                                            timestamp: now,
                                        });
                                        broadcast_chat_announcement(
                                            msg,
                                            now,
                                            &clock,
                                            &mut party_role,
                                            &event_tx,
                                        );
                                    } else {
                                        let msg =
                                            "❌ Only the room host can modify DJ lock settings.";
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.to_string(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                }
                                DjCommand::Disable => {
                                    if let WatchPartyRole::Host {
                                        server,
                                        room_sequence,
                                        ..
                                    } = &mut party_role
                                    {
                                        server.set_host_locked(false);
                                        broadcast_host_room_state(server, room_sequence);
                                        last_emitted_host_locked = false;
                                        let _ = event_tx.send(UiEvent::HostLockChanged(false));
                                        let msg =
                                            "🔓 DJ Lock disabled: all peers may control playback";
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.to_string(),
                                            timestamp: now,
                                        });
                                        broadcast_chat_announcement(
                                            msg,
                                            now,
                                            &clock,
                                            &mut party_role,
                                            &event_tx,
                                        );
                                    } else {
                                        let msg =
                                            "❌ Only the room host can modify DJ lock settings.";
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.to_string(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                }
                                DjCommand::Allow(user) => {
                                    if let WatchPartyRole::Host { server, .. } = &mut party_role {
                                        server.allow_dj(&user);
                                        let msg = format!("🎧 Granted DJ playback control to {user}");
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        broadcast_chat_announcement(
                                            &msg,
                                            now,
                                            &clock,
                                            &mut party_role,
                                            &event_tx,
                                        );
                                    } else {
                                        let msg =
                                            "❌ Only the room host can modify DJ lock settings.";
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.to_string(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                }
                                DjCommand::Deny(user) => {
                                    if let WatchPartyRole::Host { server, .. } = &mut party_role {
                                        server.deny_dj(&user);
                                        let msg =
                                            format!("🚫 Revoked DJ playback control from {user}");
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        broadcast_chat_announcement(
                                            &msg,
                                            now,
                                            &clock,
                                            &mut party_role,
                                            &event_tx,
                                        );
                                    } else {
                                        let msg =
                                            "❌ Only the room host can modify DJ lock settings.";
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.to_string(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                }
                            },
                            Err(err) => {
                                let err_msg = format!("❌ Command Error: {err}");
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: err_msg.clone(),
                                    timestamp: now,
                                });
                                let rec =
                                    RoomAnnouncement::create_record(wall_ms, media_ms, &err_msg);
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            }
                        }
                        continue;
                    }

                    // Close active room poll via `/poll close`
                    if parse_poll_close_command(trimmed_cmd) {
                        let sender_name = get_sender_name(&party_role);
                        let sender_id = derive_sender_id(&sender_name);
                        match chat_store.dispatcher_mut().close_poll() {
                            Ok(closed_poll) => {
                                let payload = active_poll_to_payload(&closed_poll, true);
                                let rec = ChatRecord::new_text(
                                    wall_ms,
                                    media_ms,
                                    sender_id,
                                    sender_name,
                                    trimmed_cmd,
                                );
                                let wire_bytes = rec.to_network_bytes();
                                let _ = chat_store.append(&rec);
                                chat_dedup.accept(&rec);
                                match &mut party_role {
                                    WatchPartyRole::Host { server, .. } => {
                                        let _ = server.broadcast_poll_state(payload.clone());
                                        let _ = server.broadcast_chat_message(&wire_bytes);
                                    }
                                    WatchPartyRole::Client { client, .. } => {
                                        let _ = client
                                            .send_chat_message_with_pts(&wire_bytes, media_ms);
                                    }
                                    WatchPartyRole::None => {}
                                }
                                last_announced_poll_state = Some(payload.clone());
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                let tally = format_poll_state_tally(&payload);
                                let tally_rec =
                                    RoomAnnouncement::create_record(wall_ms, media_ms, &tally);
                                let _ = event_tx.send(UiEvent::NewChatRecord(tally_rec));
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: "🔒 Poll closed".to_string(),
                                    timestamp: now,
                                });
                            }
                            Err(err) => {
                                let err_msg = format!("❌ Command Error: {err}");
                                let rec =
                                    RoomAnnouncement::create_record(wall_ms, media_ms, &err_msg);
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            }
                        }
                        continue;
                    }

                    // Voluntary watch-party host handoff via `/transfer-host <user>`
                    if let Some(transfer_res) = parse_transfer_host_command(trimmed_cmd) {
                        match transfer_res {
                            Ok(target_user) => {
                                let needle = target_user.trim().to_lowercase();
                                let handoff_target = match &mut party_role {
                                    WatchPartyRole::Host {
                                        server,
                                        client_names,
                                        _room,
                                        local_username,
                                        _crypto,
                                        ..
                                    } => {
                                        let found = server.clients().iter().find_map(|(&addr, sess)| {
                                            let resolved = if !sess.username.is_empty() {
                                                sess.username.clone()
                                            } else {
                                                client_names
                                                    .get(&addr)
                                                    .cloned()
                                                    .unwrap_or_else(|| format!("Peer-{}", sess.client_id))
                                            };
                                            if resolved.trim().to_lowercase() == needle {
                                                Some((addr, sess.client_id, resolved))
                                            } else {
                                                None
                                            }
                                        });
                                        if let Some((target_addr, target_client_id, resolved_name)) =
                                            found
                                        {
                                            server.set_media_state(
                                                media_ms,
                                                speed,
                                                !clock.is_playing(),
                                            );
                                            let _ = server.broadcast_host_handoff(
                                                target_client_id,
                                                target_addr,
                                            );
                                            Some(Ok((
                                                target_addr,
                                                resolved_name,
                                                _room.clone(),
                                                local_username.clone(),
                                                _crypto.clone(),
                                            )))
                                        } else {
                                            Some(Err(format!(
                                                "❌ Peer '{target_user}' not found in room."
                                            )))
                                        }
                                    }
                                    _ => Some(Err(
                                        "❌ Only the room host can transfer host authority."
                                            .to_string(),
                                    )),
                                };

                                match handoff_target {
                                    Some(Ok((
                                        target_addr,
                                        resolved_name,
                                        room_name,
                                        local_user,
                                        crypto,
                                    ))) => {
                                        let msg = format!(
                                            "👑 Transferring host authority to {resolved_name} ({target_addr})..."
                                        );
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, &msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));

                                        // Release outgoing HostServer and reconnect as a client to the new host.
                                        nat_keepalive = None;
                                        nat_mux = None;
                                        party_role = WatchPartyRole::None;
                                        host_peers_awaiting_new_file_ready.clear();

                                        let client_id = ((wall_ms as u32) & 0x7FFF_FFFF).max(1);
                                        match ClientNode::bind_for_target(target_addr, client_id) {
                                            Ok(mut client) => {
                                                client.set_crypto(crypto.clone());
                                                if let Ok(mux) =
                                                    NatMux::from_socket(client.socket())
                                                {
                                                    client.set_datagram_interceptor(Some(
                                                        Box::new(mux.interceptor()),
                                                    ));
                                                    nat_keepalive = Some(mux.start_keepalive(
                                                        target_addr,
                                                        KEEPALIVE_INTERVAL,
                                                    ));
                                                    nat_mux = Some(mux);
                                                }
                                                client.begin_join(&local_user);
                                                let _ =
                                                    event_tx.send(UiEvent::PartyConnectionState {
                                                        state: PartyConnectionState::Connecting,
                                                    });
                                                party_role = WatchPartyRole::Client {
                                                    client,
                                                    _room: room_name,
                                                    local_username: local_user,
                                                    host_username: resolved_name,
                                                    last_probe_sent: now,
                                                    last_member_update: now,
                                                    last_peer_count: 0,
                                                    _crypto: crypto,
                                                    initial_sync_locked: false,
                                                    last_pll_update: now,
                                                };
                                                client_initial_connected_announced = false;
                                                client_connect_addr = target_addr.to_string();
                                            }
                                            Err(err) => {
                                                let err_msg = format!(
                                                    "❌ Host transferred, but client reconnect failed: {err}"
                                                );
                                                let _ = event_tx.send(UiEvent::HudNotification {
                                                    text: err_msg.clone(),
                                                    timestamp: now,
                                                });
                                                let err_rec = RoomAnnouncement::create_record(
                                                    wall_ms, media_ms, &err_msg,
                                                );
                                                let _ =
                                                    event_tx.send(UiEvent::NewChatRecord(err_rec));
                                                let _ =
                                                    event_tx.send(UiEvent::PartyConnectionState {
                                                        state: PartyConnectionState::Closed,
                                                    });
                                            }
                                        }
                                    }
                                    Some(Err(err_msg)) => {
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: err_msg.clone(),
                                            timestamp: now,
                                        });
                                        let rec = RoomAnnouncement::create_record(
                                            wall_ms, media_ms, &err_msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                    }
                                    None => {}
                                }
                            }
                            Err(err) => {
                                let err_msg = format!("❌ Command Error: {err}");
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: err_msg.clone(),
                                    timestamp: now,
                                });
                                let rec =
                                    RoomAnnouncement::create_record(wall_ms, media_ms, &err_msg);
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            }
                        }
                        continue;
                    }

                    // Active poll voting via syncverse_chat::commands::parse_vote_command
                    if parse_vote_command(trimmed_cmd).is_some() {
                        let sender_name = get_sender_name(&party_role);
                        let sender_id = derive_sender_id(&sender_name);
                        match chat_store.dispatcher_mut().dispatch_for_sender(
                            trimmed_cmd,
                            Some(media_ms),
                            sender_id,
                        ) {
                            Ok(DispatchAction::Poll(updated_poll)) => {
                                let is_closed = chat_store.dispatcher().is_active_poll_closed();
                                let poll_payload = active_poll_to_payload(&updated_poll, is_closed);
                                let rec = ChatRecord::new_text(
                                    wall_ms,
                                    media_ms,
                                    sender_id,
                                    sender_name,
                                    trimmed_cmd,
                                );
                                let wire_bytes = rec.to_network_bytes();
                                let _ = chat_store.append(&rec);
                                chat_dedup.accept(&rec);
                                match &mut party_role {
                                    WatchPartyRole::Host { server, .. } => {
                                        let _ = server.broadcast_poll_state(poll_payload.clone());
                                        let _ = server.broadcast_chat_message(&wire_bytes);
                                    }
                                    WatchPartyRole::Client { client, .. } => {
                                        let _ = client
                                            .send_chat_message_with_pts(&wire_bytes, media_ms);
                                    }
                                    WatchPartyRole::None => {}
                                }
                                last_announced_poll_state = Some(poll_payload.clone());
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                let tally = format_poll_state_tally(&poll_payload);
                                let tally_rec =
                                    RoomAnnouncement::create_record(wall_ms, media_ms, &tally);
                                let _ = event_tx.send(UiEvent::NewChatRecord(tally_rec));
                            }
                            Ok(_) => {}
                            Err(err) => {
                                let err_msg = format!("❌ Command Error: {}", err);
                                let rec =
                                    RoomAnnouncement::create_record(wall_ms, media_ms, &err_msg);
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            }
                        }
                        continue;
                    }

                    match SlashCommandParser::parse(&text, Some(media_ms)) {
                        Ok(ParsedSlashCommand::Seek { target_pts_ms }) => {
                            if session.as_ref().is_some_and(|s| s.is_live_stream) {
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: "Seeking is not available on live streams".to_string(),
                                    timestamp: now,
                                });
                                continue;
                            }
                            auto_paused_for_buffering = false;
                            let bounded_target = match session.as_ref().map(|s| s.duration_ms) {
                                Some(dur) if dur > 0 => target_pts_ms.min(dur),
                                _ => target_pts_ms,
                            };
                            let was_playing = clock.is_playing();
                            video_ring_starved_since = None;
                            is_video_buffering = false;
                            let landed_pts = if let Some(ref mut sess) = session {
                                perform_session_seek(
                                    sess,
                                    bounded_target,
                                    was_playing,
                                    &clock,
                                    &mut video_sink,
                                    &audio_tx,
                                    &mut current_audio_generation,
                                    audio_delay_ms,
                                    subtitle_delay_ms,
                                    &event_tx,
                                    &exchange,
                                    &mut last_published_snapshot,
                                    Some(&command_rx),
                                    Some(&mut deferred_commands),
                                    Some(&running),
                                )
                            } else {
                                video_sink.clear_overflow();
                                current_audio_generation = current_audio_generation.wrapping_add(1);
                                let _ = audio_tx.send(AudioWorkerCommand::Reset);
                                clock.seek_to(bounded_target as f64, now);
                                if was_playing {
                                    clock.set_state(now, PlaybackState::Playing);
                                    let _ = audio_tx.send(AudioWorkerCommand::Resume);
                                } else {
                                    clock.set_state(now, PlaybackState::Paused);
                                    let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                }
                                bounded_target
                            };

                            let resume_now = Instant::now();
                    pts_hist.clear();
                    pts_hist.push(landed_pts);
                            match &mut party_role {
                                WatchPartyRole::Host {
                                    server,
                                    room_sequence,
                                    ..
                                } => {
                                    server.set_media_state(landed_pts, speed, !was_playing);
                                    broadcast_host_room_state(server, room_sequence);
                                }
                                WatchPartyRole::Client { .. } => {
                                    send_client_peer_control(
                                        &mut party_role,
                                        PeerControlAction::Seek,
                                        landed_pts,
                                        speed,
                                    );
                                }
                                WatchPartyRole::None => {}
                            }
                            let sender = get_sender_name(&party_role);
                            let msg = RoomAnnouncement::seeked_ms(&sender, landed_pts);
                            broadcast_chat_announcement(&msg, resume_now, &clock, &mut party_role, &event_tx);
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: format!("Seek: {}", format_timecode(landed_pts)),
                                timestamp: resume_now,
                            });
                        }
                        Ok(ParsedSlashCommand::Loop { enabled }) => {
                            is_loop_enabled = enabled.unwrap_or(!is_loop_enabled);
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: format!("Repeat: {}", if is_loop_enabled { "On" } else { "Off" }),
                                timestamp: now,
                            });
                        }
                        Ok(ParsedSlashCommand::Mute { enabled }) => {
                            let new_mute = enabled.unwrap_or(!is_muted);
                            if new_mute != is_muted {
                                is_muted = new_mute;
                                let _ = audio_tx.send(AudioWorkerCommand::SetMuted(is_muted));
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: if is_muted {
                                        "Muted".to_string()
                                    } else {
                                        format!("Volume: {}%", (volume * 100.0).round() as u32)
                                    },
                                    timestamp: now,
                                });
                            }
                        }
                        Ok(ParsedSlashCommand::Speed { speed_permille }) => {
                            let new_speed = (speed_permille as f64 / 1000.0).clamp(0.2, 4.0);
                            speed = new_speed;
                            clock.reanchor(now, speed);
                            let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                            let current_pts = clock.current_pts(now).max(0.0) as u64;
                            match &mut party_role {
                                WatchPartyRole::Host {
                                    server,
                                    room_sequence,
                                    ..
                                } => {
                                    server.set_media_state(current_pts, speed, !clock.is_playing());
                                    broadcast_host_room_state(server, room_sequence);
                                }
                                WatchPartyRole::Client { .. } => {
                                    send_client_peer_control(
                                        &mut party_role,
                                        PeerControlAction::SetSpeed,
                                        current_pts,
                                        speed,
                                    );
                                }
                                WatchPartyRole::None => {}
                            }
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: format!("Speed: {:.2}x", speed),
                                timestamp: now,
                            });
                        }
                        Ok(ParsedSlashCommand::AudioDelay { delay_ms }) => {
                            audio_delay_ms = delay_ms.clamp(-5000, 5000);
                            let _ = audio_tx.send(AudioWorkerCommand::SetAudioDelay(audio_delay_ms));
                            let _ = event_tx.send(UiEvent::AudioDelayChanged(audio_delay_ms));
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: format!("Audio Delay: {:+} ms", audio_delay_ms),
                                timestamp: now,
                            });
                        }
                        Ok(ParsedSlashCommand::SubtitleDelay { delay_ms }) => {
                            subtitle_delay_ms = delay_ms.clamp(-5000, 5000);
                            let _ = event_tx.send(UiEvent::SubtitleDelayChanged(subtitle_delay_ms));
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: format!("Subtitle Delay: {:+} ms", subtitle_delay_ms),
                                timestamp: now,
                            });
                        }
                        Ok(ParsedSlashCommand::Help { command }) => {
                            let help_text = format_help(command.as_deref());
                            let rec = RoomAnnouncement::create_record(wall_ms, media_ms, &help_text);
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                        }
                        Ok(ParsedSlashCommand::SyncStatus) => {
                            let (rtt, offset, peers) = match &party_role {
                                WatchPartyRole::Host { server, .. } => {
                                    (server.max_rtt_ms() as f64, 0.0, server.clients().len() + 1)
                                }
                                WatchPartyRole::Client { client, .. } => (
                                    client.median_rtt_nanos() / 1_000_000.0,
                                    client.filtered_offset_nanos().unwrap_or(0.0) / 1_000_000.0,
                                    client.peer_statuses().len() + 1,
                                ),
                                WatchPartyRole::None => (0.0, 0.0, 1),
                            };
                            let diag = SyncDiagnostics {
                                rtt_ms: rtt,
                                clock_offset_ms: offset,
                                speed_multiplier: speed,
                                peer_count: peers,
                                current_pts_ms: media_ms,
                                is_paused: !clock.is_playing(),
                                pll_zone: if offset.abs() <= 15.0 {
                                    "Deadband".to_string()
                                } else if offset.abs() <= 1500.0 {
                                    "MicroSpeed".to_string()
                                } else {
                                    "HardSeek".to_string()
                                },
                            };
                            let report = format_sync_status_report(&diag);
                            let rec = RoomAnnouncement::create_record(wall_ms, media_ms, &report);
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                        }
                        Ok(ParsedSlashCommand::Clear) => {
                            match chat_store.apply_clear_command(trimmed_cmd) {
                                Ok(report) => {
                                    let _ = event_tx.send(UiEvent::BookmarksUpdated(
                                        chat_store.bookmarks_for_media(current_media_hash),
                                    ));
                                    let msg = if report.retained_records > 0 {
                                        format!(
                                            "Cleared {} message(s); preserved {} bookmark(s)",
                                            report.removed_records, report.retained_records
                                        )
                                    } else {
                                        format!("Cleared {} message(s)", report.removed_records)
                                    };
                                    let _ = event_tx.send(UiEvent::HudNotification {
                                        text: msg,
                                        timestamp: now,
                                    });
                                }
                                Err(err) => {
                                    let err_msg = format!("❌ Clear failed: {}", err);
                                    let rec = RoomAnnouncement::create_record(
                                        wall_ms, media_ms, &err_msg,
                                    );
                                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                }
                            }
                        }
                        Ok(ParsedSlashCommand::Who) => {
                            let mut members_summary = Vec::new();
                            match &party_role {
                                WatchPartyRole::Host { local_username, server, .. } => {
                                    members_summary.push(syncverse_chat::RoomMemberSummary {
                                        username: local_username.clone(),
                                        is_local: true,
                                        is_host: true,
                                        rtt_ms: 0.0,
                                        is_ready: local_ready,
                                        file_name: current_file_name.clone(),
                                    });
                                    for client_sess in server.clients().values() {
                                        members_summary.push(syncverse_chat::RoomMemberSummary {
                                            username: if !client_sess.username.is_empty() {
                                                client_sess.username.clone()
                                            } else {
                                                format!("Peer-{}", client_sess.client_id)
                                            },
                                            is_local: false,
                                            is_host: false,
                                            rtt_ms: client_sess.rtt_ms as f64,
                                            is_ready: client_sess.is_user_ready,
                                            file_name: if client_sess.has_media {
                                                Some(client_sess.filename.clone())
                                            } else {
                                                None
                                            },
                                        });
                                    }
                                }
                                WatchPartyRole::Client { local_username, client, .. } => {
                                    members_summary.push(syncverse_chat::RoomMemberSummary {
                                        username: local_username.clone(),
                                        is_local: true,
                                        is_host: false,
                                        rtt_ms: client.median_rtt_nanos() / 1_000_000.0,
                                        is_ready: local_ready,
                                        file_name: current_file_name.clone(),
                                    });
                                    for status in client.peer_statuses().values() {
                                        members_summary.push(syncverse_chat::RoomMemberSummary {
                                            username: status.username.clone(),
                                            is_local: false,
                                            is_host: status.client_id == 0,
                                            rtt_ms: 0.0,
                                            is_ready: status.is_ready,
                                            file_name: if status.has_media {
                                                Some(status.filename.clone())
                                            } else {
                                                None
                                            },
                                        });
                                    }
                                }
                                WatchPartyRole::None => {
                                    members_summary.push(syncverse_chat::RoomMemberSummary {
                                        username: std::env::var("USER").unwrap_or_else(|_| "You".to_string()),
                                        is_local: true,
                                        is_host: true,
                                        rtt_ms: 0.0,
                                        is_ready: local_ready,
                                        file_name: current_file_name.clone(),
                                    });
                                }
                            }
                            let report = syncverse_chat::format_who_report(&members_summary);
                            let rec = RoomAnnouncement::create_record(wall_ms, media_ms, &report);
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                        }
                        Ok(parsed @ ParsedSlashCommand::Bookmark { .. }) => {
                            let _ = chat_store
                                .dispatcher_mut()
                                .dispatch_parsed(&parsed, Some(media_ms));
                            if let ParsedSlashCommand::Bookmark { label, pts_ms } = parsed {
                                let sender_name = get_sender_name(&party_role);
                                let sender_id = derive_sender_id(&sender_name);
                                let rec = ChatRecord::new_bookmark_for_media(
                                    wall_ms,
                                    pts_ms,
                                    sender_id,
                                    sender_name,
                                    label.as_deref(),
                                    current_media_hash,
                                );
                                let wire_bytes = rec.to_network_bytes();
                                let _ = chat_store.append(&rec);
                                chat_dedup.accept(&rec);
                                match &mut party_role {
                                    WatchPartyRole::Host { server, .. } => {
                                        let _ = server.broadcast_chat_message(&wire_bytes);
                                    }
                                    WatchPartyRole::Client { client, .. } => {
                                        let _ = client
                                            .send_chat_message_with_pts(&wire_bytes, pts_ms);
                                    }
                                    WatchPartyRole::None => {}
                                }
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                let _ = event_tx.send(UiEvent::BookmarksUpdated(
                                    chat_store.bookmarks_for_media(current_media_hash),
                                ));
                                let osd_text = match label {
                                    Some(ref lbl) if !lbl.is_empty() => format!(
                                        "🔖 Bookmark @ {}: {}",
                                        format_timecode(pts_ms),
                                        lbl
                                    ),
                                    _ => format!("🔖 Bookmark saved @ {}", format_timecode(pts_ms)),
                                };
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: osd_text,
                                    timestamp: now,
                                });
                            }
                        }
                        Ok(parsed @ ParsedSlashCommand::Clip { .. }) => {
                            if session.as_ref().is_some_and(|s| s.is_live_stream) {
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: "❌ Clip export is not available on live streams"
                                        .to_string(),
                                    timestamp: now,
                                });
                                continue;
                            }
                            let _ = chat_store
                                .dispatcher_mut()
                                .dispatch_parsed(&parsed, Some(media_ms));
                            if let ParsedSlashCommand::Clip {
                                start_pts_ms,
                                end_pts_ms,
                                label,
                            } = parsed
                            {
                                let sender_name = get_sender_name(&party_role);
                                let sender_id = derive_sender_id(&sender_name);
                                let rec = ChatRecord::new_text(
                                    wall_ms,
                                    media_ms,
                                    sender_id,
                                    sender_name,
                                    &text,
                                );
                                let wire_bytes = rec.to_network_bytes();
                                let _ = chat_store.append(&rec);
                                chat_dedup.accept(&rec);
                                match &mut party_role {
                                    WatchPartyRole::Host { server, .. } => {
                                        let _ = server.broadcast_chat_message(&wire_bytes);
                                    }
                                    WatchPartyRole::Client { client, .. } => {
                                        let _ = client
                                            .send_chat_message_with_pts(&wire_bytes, media_ms);
                                    }
                                    WatchPartyRole::None => {}
                                }
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));

                                if let Some(input_path) = current_file_path.clone() {
                                    let already_running = active_clip_export
                                        .as_ref()
                                        .is_some_and(|e| e.in_flight.load(Ordering::Acquire));
                                    if already_running {
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: "✂️ Clip export already in progress — cancel first".to_string(),
                                            timestamp: now,
                                        });
                                    } else {
                                        let frame_accurate = parse_clip_frame_accurate(&text);
                                        active_clip_export = Some(spawn_smart_clip_export(
                                            input_path,
                                            start_pts_ms,
                                            end_pts_ms,
                                            frame_accurate,
                                            label.clone(),
                                            true,
                                            event_tx.clone(),
                                        ));
                                    }
                                } else {
                                    let msg =
                                        "❌ Clip export failed: no media file loaded".to_string();
                                    let _ = event_tx.send(UiEvent::HudNotification {
                                        text: msg.clone(),
                                        timestamp: now,
                                    });
                                    let _ = event_tx.send(UiEvent::NewChatRecord(
                                        RoomAnnouncement::create_record(wall_ms, media_ms, &msg),
                                    ));
                                }
                            }
                        }
                        Ok(parsed @ ParsedSlashCommand::Poll { .. }) => {
                            let dispatched = chat_store
                                .dispatcher_mut()
                                .dispatch_parsed(&parsed, Some(media_ms))
                                .ok();
                            let sender_name = get_sender_name(&party_role);
                            let sender_id = derive_sender_id(&sender_name);
                            let rec = ChatRecord::new_text(
                                wall_ms,
                                media_ms,
                                sender_id,
                                sender_name,
                                &text,
                            );
                            let wire_bytes = rec.to_network_bytes();
                            let _ = chat_store.append(&rec);
                            chat_dedup.accept(&rec);
                            match &mut party_role {
                                WatchPartyRole::Host { server, .. } => {
                                    if let Some(DispatchAction::Poll(ref poll)) = dispatched {
                                        let is_closed =
                                            chat_store.dispatcher().is_active_poll_closed();
                                        let _ = server.broadcast_poll_state(
                                            active_poll_to_payload(poll, is_closed),
                                        );
                                    }
                                    let _ = server.broadcast_chat_message(&wire_bytes);
                                }
                                WatchPartyRole::Client { client, .. } => {
                                    let _ = client.send_chat_message_with_pts(&wire_bytes, media_ms);
                                }
                                WatchPartyRole::None => {}
                            }
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            if let Some(DispatchAction::Poll(poll)) = dispatched {
                                let is_closed = chat_store.dispatcher().is_active_poll_closed();
                                let poll_payload = active_poll_to_payload(&poll, is_closed);
                                last_announced_poll_state = Some(poll_payload.clone());
                                let tally = format_poll_state_tally(&poll_payload);
                                let tally_rec =
                                    RoomAnnouncement::create_record(wall_ms, media_ms, &tally);
                                let _ = event_tx.send(UiEvent::NewChatRecord(tally_rec));
                            }
                        }
                        Err(err) => {
                            let err_msg = format!("❌ Command Error: {}", err);
                            let rec = RoomAnnouncement::create_record(wall_ms, media_ms, &err_msg);
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                        }
                    }
                }
                PlayerCommand::HostParty {
                    port,
                    room,
                    username,
                    password,
                    enable_upnp,
                } => {
                    connect_dns_gen = connect_dns_gen.wrapping_add(1);
                    connect_dns_in_flight = false;
                    let relay_for_room = pending_relay_addr.take();
                    let bind_res = HostServer::bind_dual_stack(port);

                    match bind_res {
                        Ok(mut server) => {
                            let now = Instant::now();
                            let current_pts = clock.current_pts(now).max(0.0) as u64;
                            let is_paused = !clock.is_playing();

                            let crypto = password
                                .as_deref()
                                .and_then(|pwd| RoomCryptoSession::from_password(&room, pwd).ok())
                                .map(Arc::new);
                            server.set_crypto(crypto.clone());
                            server.set_media_state(current_pts, speed, is_paused);
                            if let Ok(mux) = NatMux::from_socket(server.socket()) {
                                server.set_datagram_interceptor(Some(Box::new(mux.interceptor())));
                                nat_mux = Some(mux);
                            }

                            let upnp_rx = if enable_upnp {
                                Some(spawn_upnp_mapping(port))
                            } else {
                                let _ = event_tx.send(UiEvent::UpnpStatusUpdated {
                                    is_mapped: false,
                                    external_ip: None,
                                    port,
                                    message: "UPnP disabled by user".to_string(),
                                });
                                None
                            };

                            let dur_ms = session.as_ref().map(|s| s.duration_ms);
                            server.set_host_peer_status(PeerStatusPayload::with_hash(
                                0,
                                session.is_some(),
                                local_ready,
                                dur_ms.unwrap_or(0),
                                current_file_size,
                                username.clone(),
                                current_file_name.clone().unwrap_or_default(),
                                current_media_hash,
                            ));

                            let _ = event_tx.send(UiEvent::RoomMembersUpdated(vec![RoomMember::with_media(
                                username.clone(),
                                true,
                                true,
                                0.0,
                                current_file_name.clone(),
                                dur_ms,
                                if session.is_some() { Some(current_file_size) } else { None },
                                local_ready,
                            )]));
                            last_emitted_host_locked = false;
                            let _ = event_tx.send(UiEvent::HostLockChanged(false));
                            last_emitted_room_locked = false;
                            let _ = event_tx.send(UiEvent::RoomLockChanged(false));

                            let wall_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);

                            let enc_notice = if crypto.is_some() { " [E2E Encrypted 🔒]" } else { "" };
                            let rec = ChatRecord::new_text(
                                wall_ms,
                                current_pts,
                                [0u8; 16],
                                "System".to_string(),
                                &format!("★ Hosting watch party in room '{}' on port {}{}", room, port, enc_notice),
                            );
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));

                            let room_for_relay = room.clone();
                            party_role = WatchPartyRole::Host {
                                server,
                                _room: room,
                                local_username: username,
                                client_names: HashMap::new(),
                                last_state_broadcast: now,
                                last_member_update: now,
                                last_peer_count: 0,
                                last_probe_sent: now,
                                upnp_rx,
                                upnp_guard: None,
                                last_upnp_error: None,
                                last_upnp_poll: now,
                                upnp_port: port,
                                _crypto: crypto,
                                pending_commit_unpause_ms: None,
                                barrier_committed: false,
                                room_sequence: 1,
                                lan_announcer: LanRoomAnnouncer::new().ok(),
                            };
                            active_relay_room = Some(room_for_relay.clone());
                            active_relay_addr = relay_for_room.clone();
                            active_relay_secret = password.clone();
                            direct_relay_racer = None;
                            relay_fallback_requested.store(false, Ordering::Release);
                            let _ = schedule_relay_configuration(
                                relay_for_room.as_deref(),
                                &room_for_relay,
                                active_relay_secret.as_deref(),
                                &nat_mux,
                                &party_role,
                                &mut relay_dns_gen,
                                &mut relay_dns_in_flight,
                                &relay_dns_tx,
                                &mut last_relay_register_sent,
                            );
                            host_peers_awaiting_new_file_ready.clear();

                            broadcast_local_peer_status(
                                session.is_some(),
                                local_ready,
                                dur_ms.unwrap_or(0),
                                current_file_size,
                                current_file_name.as_deref().unwrap_or(""),
                                current_media_hash,
                                &mut party_role,
                            );
                            resume_tracker.set_in_party(true);
                            pending_resume_pos_ms = None;
                            auto_paused_for_buffering = false;
                        }
                        Err(e) => {
                            eprintln!("[ERROR] Failed to bind HostServer on port {}: {}", port, e);
                            let wall_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);
                            let rec = ChatRecord::new_text(
                                wall_ms,
                                0,
                                [0u8; 16],
                                "System".to_string(),
                                &format!("❌ Failed to host room on port {}: {}", port, e),
                            );
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                        }
                    }
                }
                PlayerCommand::ConnectParty {
                    addr,
                    room,
                    username,
                    password,
                } => {
                    connect_dns_gen = connect_dns_gen.wrapping_add(1);
                    let generation = connect_dns_gen;
                    let relay_for_room = pending_relay_addr.take();

                    if let Ok(target) = addr.trim().parse::<SocketAddr>() {
                        connect_dns_in_flight = false;
                        let client_id = ((SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u32)
                            .unwrap_or(1))
                            & 0x7FFFFFFF)
                            .max(1);

                        let crypto = password
                            .as_deref()
                            .and_then(|pwd| RoomCryptoSession::from_password(&room, pwd).ok())
                            .map(Arc::new);

                        match ClientNode::bind_for_target(target, client_id) {
                            Ok(mut client) => {
                                client.set_crypto(crypto.clone());
                                if let Ok(mux) = NatMux::from_socket(client.socket()) {
                                    client.set_datagram_interceptor(Some(Box::new(mux.interceptor())));
                                    nat_keepalive = Some(mux.start_keepalive(target, KEEPALIVE_INTERVAL));
                                    nat_mux = Some(mux);
                                }
                                client.begin_join(&username);
                                let _ = event_tx.send(UiEvent::PartyConnectionState {
                                    state: PartyConnectionState::Connecting,
                                });

                                let now = Instant::now();
                                let dur_ms = session.as_ref().map(|s| s.duration_ms);

                                let _ = event_tx.send(UiEvent::RoomMembersUpdated(vec![RoomMember::with_media(
                                    username.clone(),
                                    true,
                                    false,
                                    0.0,
                                    current_file_name.clone(),
                                    dur_ms,
                                    if session.is_some() { Some(current_file_size) } else { None },
                                    local_ready,
                                )]));
                                last_emitted_host_locked = false;
                                let _ = event_tx.send(UiEvent::HostLockChanged(false));

                                let room_for_relay = room.clone();
                                party_role = WatchPartyRole::Client {
                                    client,
                                    _room: room,
                                    local_username: username,
                                    host_username: "Host".to_string(),
                                    last_probe_sent: now,
                                    last_member_update: now,
                                    last_peer_count: 0,
                                    _crypto: crypto,
                                    initial_sync_locked: false,
                                    last_pll_update: now,
                                };
                                active_relay_room = Some(room_for_relay.clone());
                                active_relay_addr = relay_for_room.clone();
                                active_relay_secret = password.clone();
                                relay_fallback_requested.store(false, Ordering::Release);
                                let resolved_relay = schedule_relay_configuration(
                                    relay_for_room.as_deref(),
                                    &room_for_relay,
                                    active_relay_secret.as_deref(),
                                    &nat_mux,
                                    &party_role,
                                    &mut relay_dns_gen,
                                    &mut relay_dns_in_flight,
                                    &relay_dns_tx,
                                    &mut last_relay_register_sent,
                                );
                                direct_relay_racer = resolved_relay.map(|relay_sock| {
                                    let (v6, v4) = if target.is_ipv6() {
                                        (Some(target), None)
                                    } else {
                                        (None, Some(target))
                                    };
                                    DirectRelayRacer::new(v6, v4, Some(relay_sock))
                                });
                                host_peers_awaiting_new_file_ready.clear();
                                client_initial_connected_announced = false;
                                client_connect_addr = addr;
                                resume_tracker.set_in_party(true);
                                pending_resume_pos_ms = None;
                                auto_paused_for_buffering = false;
                            }
                            Err(e) => {
                                eprintln!("[ERROR] Failed to bind ClientNode to {}: {}", addr, e);
                                let _ = event_tx.send(UiEvent::PartyConnectionState {
                                    state: PartyConnectionState::Failed {
                                        reason: PartyFailReason::Socket(e.to_string()),
                                    },
                                });
                                let wall_ms = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0);
                                let rec = ChatRecord::new_text(
                                    wall_ms,
                                    0,
                                    [0u8; 16],
                                    "System".to_string(),
                                    &format!("❌ Failed to connect to {}: {}", addr, e),
                                );
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            }
                        }
                    } else {
                        // Non-blocking off-thread DNS resolution: never stall playback/UI on slow/dead DNS.
                        let _ = event_tx.send(UiEvent::PartyConnectionState {
                            state: PartyConnectionState::Connecting,
                        });
                        connect_dns_in_flight = true;
                        let tx = connect_dns_tx.clone();
                        let addr_clone = addr.clone();
                        if let Err(e) = thread::Builder::new()
                            .name("syncverse-connect-dns".to_string())
                            .spawn(move || {
                                let result = resolve_socket_addr_prefer_ipv4(&addr_clone);
                                let _ = tx.send(ConnectDnsResult {
                                    generation,
                                    addr: addr_clone,
                                    room,
                                    username,
                                    password,
                                    relay_addr: relay_for_room,
                                    result,
                                });
                            })
                        {
                            connect_dns_in_flight = false;
                            let _ = event_tx.send(UiEvent::PartyConnectionState {
                                state: PartyConnectionState::Failed {
                                    reason: PartyFailReason::Socket(format!(
                                        "failed to spawn DNS resolver: {e}"
                                    )),
                                },
                            });
                        }
                    }
                }
                PlayerCommand::SendReaction(emoji) => {
                    let now = Instant::now();
                    let current_pts = clock.current_pts(now).max(0.0) as u64;
                    match &mut party_role {
                        WatchPartyRole::Host { server, local_username, .. } => {
                            let _ = server.broadcast_reaction(&emoji, current_pts, local_username);
                            let _ = event_tx.send(UiEvent::FloatingReaction {
                                emoji,
                                username: local_username.clone(),
                            });
                        }
                        WatchPartyRole::Client { client, local_username, .. } => {
                            let _ = client.send_reaction(&emoji, current_pts, local_username);
                            let _ = event_tx.send(UiEvent::FloatingReaction {
                                emoji,
                                username: local_username.clone(),
                            });
                        }
                        WatchPartyRole::None => {
                            let _ = event_tx.send(UiEvent::FloatingReaction {
                                emoji,
                                username: "You".to_string(),
                            });
                        }
                    }
                }
                PlayerCommand::DisconnectParty => {
                    connect_dns_gen = connect_dns_gen.wrapping_add(1);
                    connect_dns_in_flight = false;
                    relay_dns_gen = relay_dns_gen.wrapping_add(1);
                    relay_dns_in_flight = false;
                    pending_relay_addr = None;
                    active_relay_addr = None;
                    active_relay_room = None;
                    active_relay_secret = None;
                    direct_relay_racer = None;
                    cached_shared_playlist = None;
                    last_announced_poll_state = None;
                    relay_fallback_requested.store(false, Ordering::Release);
                    match &mut party_role {
                        WatchPartyRole::Client { client, .. } => {
                            client.leave();
                            let _ = event_tx.send(UiEvent::PartyConnectionState {
                                state: PartyConnectionState::Closed,
                            });
                        }
                        WatchPartyRole::Host { server, .. } => {
                            server.close_room();
                        }
                        WatchPartyRole::None => {}
                    }
                    party_role = WatchPartyRole::None;
                    host_peers_awaiting_new_file_ready.clear();
                    nat_keepalive = None;
                    nat_mux = None;
                    last_emitted_host_locked = false;
                    let _ = event_tx.send(UiEvent::HostLockChanged(false));
                    last_emitted_room_locked = false;
                    let _ = event_tx.send(UiEvent::RoomLockChanged(false));
                    let _ = event_tx.send(UiEvent::SharedPlaylistUpdated(Vec::new()));
                    // Restore nominal playback speed (clears any active client PLL micro-speed like 1.035x).
                    let disconnect_now = Instant::now();
                    clock.reanchor(disconnect_now, speed);
                    let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                    if last_sent_barrier_active || !last_sent_buffering_peers.is_empty() {
                        last_sent_barrier_active = false;
                        last_sent_buffering_peers.clear();
                        let _ = event_tx.send(UiEvent::WatchPartyTelemetryUpdated {
                            barrier_countdown: None,
                            buffering_peers: Vec::new(),
                        });
                    }
                    resume_tracker.set_in_party(false);
                    gate_blocked = false;
                    auto_paused_for_buffering = false;
                    let local_name = std::env::var("USER").unwrap_or_else(|_| "You".to_string());
                    let dur_ms = session.as_ref().map(|s| s.duration_ms);
                    let _ = event_tx.send(UiEvent::RoomMembersUpdated(vec![RoomMember::with_media(
                        local_name,
                        true,
                        false,
                        0.0,
                        current_file_name.clone(),
                        dur_ms,
                        if session.is_some() { Some(current_file_size) } else { None },
                        local_ready,
                    )]));
                    let wall_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let rec = ChatRecord::new_text(
                        wall_ms,
                        clock.current_pts(Instant::now()).max(0.0) as u64,
                        [0u8; 16],
                        "System".to_string(),
                        "Disconnected from watch party.",
                    );
                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                }
                PlayerCommand::StepFrame { forward } => {
                    auto_paused_for_buffering = false;
                    let now = Instant::now();
                    if let Some(ref mut sess) = session {
                        if sess.is_live_stream {
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: "Frame stepping is not available on live streams".to_string(),
                                timestamp: now,
                            });
                            continue;
                        }
                        if sess.video_track_id.is_none() {
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: "Frame stepping is not available for audio-only media"
                                    .to_string(),
                                timestamp: now,
                            });
                            continue;
                        }
                        let role = match &party_role {
                            WatchPartyRole::Host { .. } => StepRole::Host,
                            WatchPartyRole::Client { .. } => StepRole::Client,
                            WatchPartyRole::None => StepRole::Solo,
                        };
                        let current_clock_pts = clock.current_pts(now).max(0.0) as u64;
                        if pts_hist.as_slice().is_empty() {
                            pts_hist.push(current_clock_pts);
                        }
                        let fps = sess.video_fps.unwrap_or(0.0);
                        match plan_step_for_role(
                            role,
                            pts_hist.as_slice(),
                            fps,
                            forward,
                            Some(sess.duration_ms),
                        ) {
                            Err(StepError::DisabledInPartyClient) => {
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: CLIENT_STEP_DISABLED_HUD.to_string(),
                                    timestamp: now,
                                });
                            }
                            Ok(StepPlan::NoOp) => {}
                            Ok(StepPlan::PresentNextDecoded { fallback_target_ms }) => {
                                video_ring_starved_since = None;
                                is_video_buffering = false;
                                if clock.is_playing() {
                                    clock.set_state(now, PlaybackState::Paused);
                                    let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                }
                                let current_pts = pts_hist
                                    .as_slice()
                                    .last()
                                    .copied()
                                    .unwrap_or(current_clock_pts);
                                let frame_dur = estimate_frame_ms(pts_hist.as_slice(), fps);
                                let max_fast_jump = frame_dur.saturating_mul(3).max(120);

                                // Fast-path (<5ms): check already-decoded overflow frame or decode
                                // the next single frame directly without flushing or keyframe re-seek.
                                let fast_frame = match video_sink.take_overflow() {
                                    Some(f)
                                        if f.pts_ms() > current_pts
                                            && f.pts_ms()
                                                <= current_pts.saturating_add(max_fast_jump) =>
                                    {
                                        Some(f)
                                    }
                                    _ => {
                                        let mut candidate = None;
                                        // Advance past any already-displayed frame without flushing.
                                        for _ in 0..4 {
                                            let Some(f) = sess.decode_next_video_frame(
                                                video_sink.is_planar(),
                                                subtitle_delay_ms,
                                                Some(&event_tx),
                                            ) else {
                                                break;
                                            };
                                            if f.pts_ms() > current_pts {
                                                if f.pts_ms()
                                                    <= current_pts.saturating_add(max_fast_jump)
                                                {
                                                    candidate = Some(f);
                                                }
                                                break;
                                            }
                                        }
                                        candidate
                                    }
                                };

                                let landed = if let Some(frame) = fast_frame {
                                    let landed_pts = frame.pts_ms();
                                    let (fw, fh) = frame.dimensions();
                                    let step_now = Instant::now();
                                    clock.seek_to(landed_pts as f64, step_now);
                                    clock.set_state(step_now, PlaybackState::Paused);
                                    let step_gen = clock.seek_generation();
                                    current_audio_generation =
                                        current_audio_generation.wrapping_add(1);
                                    let _ = audio_tx.send(AudioWorkerCommand::Reset);
                                    let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                    if let Some(ref mut ext) = sess.external_audio {
                                        let ext_target =
                                            (landed_pts as i64 - audio_delay_ms).max(0) as u64;
                                        let _ = ext.seek_ms(ext_target);
                                        sess.last_demuxed_audio_pts_ms = Some(ext_target);
                                    } else if sess.audio_track_id.is_some() {
                                        sess.embedded_audio_needs_resync = true;
                                    }
                                    let active_sub = sess
                                        .selected_subtitle_track_index
                                        .and_then(|idx| sess.available_subtitle_tracks.get(idx));
                                    video_sink.sync_bitmap_subtitle(
                                        active_sub,
                                        landed_pts,
                                        subtitle_delay_ms,
                                        fw,
                                        fh,
                                        Some(&event_tx),
                                    );
                                    let _ = video_sink.push_stamped(frame, step_gen);
                                    let mut step_snap = last_published_snapshot;
                                    step_snap.media_position_pts =
                                        landed_pts.saturating_mul(1_000_000);
                                    step_snap.media_duration_pts =
                                        sess.duration_ms.saturating_mul(1_000_000);
                                    step_snap.playback_state =
                                        (step_snap.playback_state & !0xFF) | PLAYBACK_STATE_PAUSED;
                                    last_published_snapshot = step_snap;
                                    exchange.publish(step_snap);
                                    landed_pts
                                } else {
                                    perform_session_seek(
                                        sess,
                                        fallback_target_ms,
                                        false,
                                        &clock,
                                        &mut video_sink,
                                        &audio_tx,
                                        &mut current_audio_generation,
                                        audio_delay_ms,
                                        subtitle_delay_ms,
                                        &event_tx,
                                        &exchange,
                                        &mut last_published_snapshot,
                                        Some(&command_rx),
                                        Some(&mut deferred_commands),
                                        Some(&running),
                                    )
                                };

                                pts_hist.push(landed);
                                if let WatchPartyRole::Host {
                                    server,
                                    room_sequence,
                                    ..
                                } = &mut party_role
                                {
                                    server.set_media_state(landed, speed, true);
                                    broadcast_host_room_state(server, room_sequence);
                                }
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: format!("Frame @ {} ms", landed),
                                    timestamp: Instant::now(),
                                });
                            }
                            Ok(StepPlan::SeekExact { target_ms }) => {
                                video_ring_starved_since = None;
                                is_video_buffering = false;
                                let landed = perform_session_seek(
                                    sess,
                                    target_ms,
                                    false,
                                    &clock,
                                    &mut video_sink,
                                    &audio_tx,
                                    &mut current_audio_generation,
                                    audio_delay_ms,
                                    subtitle_delay_ms,
                                    &event_tx,
                                    &exchange,
                                    &mut last_published_snapshot,
                                    Some(&command_rx),
                                    Some(&mut deferred_commands),
                                    Some(&running),
                                );
                                pts_hist.push(landed);
                                if let WatchPartyRole::Host {
                                    server,
                                    room_sequence,
                                    ..
                                } = &mut party_role
                                {
                                    server.set_media_state(landed, speed, true);
                                    broadcast_host_room_state(server, room_sequence);
                                }
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: format!("Frame @ {} ms", landed),
                                    timestamp: Instant::now(),
                                });
                            }
                        }
                    }
                }
                PlayerCommand::ToggleLoop => {
                    is_loop_enabled = !is_loop_enabled;
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: format!("Repeat: {}", if is_loop_enabled { "On" } else { "Off" }),
                        timestamp: Instant::now(),
                    });
                }
                PlayerCommand::SetLoop(enabled) => {
                    is_loop_enabled = enabled;
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: format!("Repeat: {}", if is_loop_enabled { "On" } else { "Off" }),
                        timestamp: Instant::now(),
                    });
                }
                PlayerCommand::SetAudioEqualizer(cfg) => {
                    let _ = audio_tx.send(AudioWorkerCommand::SetEqualizer(cfg));
                }
                PlayerCommand::SetAudioCompressor {
                    enabled,
                    threshold_db,
                    ratio,
                    makeup_gain_db,
                } => {
                    let sr = if last_audio_format.0 > 0 {
                        last_audio_format.0.clamp(8_000, 384_000)
                    } else {
                        48_000
                    };
                    let comp = if enabled {
                        Some(syncverse_codecs::audio::AudioDynamicsCompressor::new(
                            threshold_db,
                            ratio,
                            10.0,
                            100.0,
                            makeup_gain_db,
                            sr,
                        ))
                    } else {
                        None
                    };
                    let _ = audio_tx.send(AudioWorkerCommand::SetCompressor(comp));
                }
                PlayerCommand::SetAudioStereoPan(pan) => {
                    let _ = audio_tx.send(AudioWorkerCommand::SetStereoPan(pan));
                }
                PlayerCommand::SetNightMode(enabled) => {
                    let _ = audio_tx.send(AudioWorkerCommand::SetNightMode(enabled));
                }
                PlayerCommand::SetAudioOutputDevice(dev) => {
                    let label = dev
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("System Default")
                        .to_string();
                    if audio_tx
                        .send(AudioWorkerCommand::SwitchDevice(dev))
                        .is_err()
                    {
                        let _ = event_tx.send(UiEvent::HudNotification {
                            text: format!("Audio Output switch failed ({label}): audio worker unavailable"),
                            timestamp: Instant::now(),
                        });
                    }
                }
                PlayerCommand::SetReplayGainMode(mode) => {
                    replay_gain_mode = parse_replay_gain_mode(&mode);
                    let normalized = match replay_gain_mode {
                        ReplayGainMode::Off => "off",
                        ReplayGainMode::Album => "album",
                        ReplayGainMode::Track => "track",
                    };
                    if let Some(ref dirs) = user_dirs {
                        let path = dirs.settings_path();
                        let mut s = Settings::load(&path);
                        s.set_replay_gain_mode(normalized);
                        let _ = s.save(&path);
                    }
                    let gain = session
                        .as_ref()
                        .map(|sess| sess.active_audio_replay_gain(replay_gain_mode))
                        .unwrap_or(1.0);
                    let _ = audio_tx.send(AudioWorkerCommand::SetReplayGain(gain));
                    let label = match replay_gain_mode {
                        ReplayGainMode::Off => "Off",
                        ReplayGainMode::Track => "Track",
                        ReplayGainMode::Album => "Album",
                    };
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: format!("ReplayGain: {label}"),
                        timestamp: Instant::now(),
                    });
                }
                PlayerCommand::SetAudioOutputMode(mode) => {
                    audio_output_mode = mode;
                    last_audio_format = (0, 0);
                    if let Some(ref mut sess) = session {
                        sess.audio_output_mode = mode;
                        sess.apply_audio_decoder_settings();
                    }
                    let label = match mode {
                        AudioOutputMode::Stereo => "Stereo",
                        AudioOutputMode::StereoDialogueBoost => "Dialogue Boost (+3 dB)",
                        AudioOutputMode::SurroundPassthrough => "Surround Passthrough",
                        AudioOutputMode::Mono => "Mono",
                    };
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: format!("Audio Output Mode: {label}"),
                        timestamp: Instant::now(),
                    });
                }
                PlayerCommand::SetPreserveNativeSampleRate(preserve) => {
                    preserve_native_sample_rate = preserve;
                    last_audio_format = (0, 0);
                    if let Some(ref mut sess) = session {
                        sess.preserve_native_sample_rate = preserve;
                        sess.apply_audio_decoder_settings();
                    }
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: if preserve {
                            "Hi-Res Audio: Preserving Native Sample Rate".to_string()
                        } else {
                            "Hi-Res Audio: Standard 48 kHz Output".to_string()
                        },
                        timestamp: Instant::now(),
                    });
                }
                PlayerCommand::SetStereoWidth(width) => {
                    let clamped = if width.is_finite() {
                        width.clamp(0.0, 2.0)
                    } else {
                        1.0
                    };
                    let _ = audio_tx.send(AudioWorkerCommand::SetStereoWidth(clamped));
                }
                PlayerCommand::SetAudioVisualizerEnabled(enabled) => {
                    user_visualizer_enabled = enabled;
                    let _ = audio_tx.send(AudioWorkerCommand::SetVisualizerEnabled(
                        user_visualizer_enabled || media_is_audio_only,
                    ));
                }
                PlayerCommand::SetLoudnessTarget(target) => {
                    let _ = audio_tx.send(AudioWorkerCommand::SetLoudnessTarget(target));
                }
                PlayerCommand::ExportSmartClip {
                    start_ms,
                    end_ms,
                    frame_accurate,
                } => {
                    if session.as_ref().is_some_and(|s| s.is_live_stream) {
                        let _ = event_tx.send(UiEvent::ClipExportFinished {
                            output_path: None,
                            error: Some("clip export is not available on live streams".to_string()),
                            cancelled: false,
                        });
                        let _ = event_tx.send(UiEvent::HudNotification {
                            text: "❌ Clip export is not available on live streams".to_string(),
                            timestamp: Instant::now(),
                        });
                        continue;
                    }
                    let already_running = active_clip_export
                        .as_ref()
                        .is_some_and(|e| e.in_flight.load(Ordering::Acquire));
                    if already_running {
                        let _ = event_tx.send(UiEvent::HudNotification {
                            text: "✂️ Clip export already in progress — cancel first".to_string(),
                            timestamp: Instant::now(),
                        });
                    } else if let Some(input_path) = current_file_path.clone() {
                        active_clip_export = Some(spawn_smart_clip_export(
                            input_path,
                            start_ms,
                            end_ms,
                            frame_accurate,
                            None,
                            false,
                            event_tx.clone(),
                        ));
                    } else {
                        let _ = event_tx.send(UiEvent::ClipExportFinished {
                            output_path: None,
                            error: Some("no media file loaded".to_string()),
                            cancelled: false,
                        });
                        let _ = event_tx.send(UiEvent::HudNotification {
                            text: "❌ Clip export failed: no media file loaded".to_string(),
                            timestamp: Instant::now(),
                        });
                    }
                }
                PlayerCommand::CancelClipExport => {
                    if let Some(ref exp) = active_clip_export {
                        exp.cancel_flag.store(true, Ordering::Release);
                    }
                }
                PlayerCommand::ResumeAccept => {
                    if let Some(target_ms) = pending_resume_pos_ms.take() {
                        if matches!(party_role, WatchPartyRole::None) {
                            if let Some(ref mut sess) = session {
                                video_ring_starved_since = None;
                                is_video_buffering = false;
                                perform_session_seek(
                                    sess,
                                    target_ms,
                                    clock.is_playing(),
                                    &clock,
                                    &mut video_sink,
                                    &audio_tx,
                                    &mut current_audio_generation,
                                    audio_delay_ms,
                                    subtitle_delay_ms,
                                    &event_tx,
                                    &exchange,
                                    &mut last_published_snapshot,
                                    Some(&command_rx),
                                    Some(&mut deferred_commands),
                                    Some(&running),
                                );
                            }
                        }
                    }
                }
                PlayerCommand::ResumeDecline => {
                    pending_resume_pos_ms = None;
                    if let Some(key) = current_file_key {
                        let now_ms = worker_start.elapsed().as_millis() as u64;
                        resume_tracker.decline(&key, now_ms);
                    }
                }
                PlayerCommand::SetAspectRatio(aspect) => {
                    current_aspect = aspect;
                }
                PlayerCommand::SetResumePolicy(policy_str) => {
                    if let Some(pol) = ResumePolicy::parse(&policy_str) {
                        resume_policy = pol;
                        resume_tracker.set_policy(pol);
                    }
                }
                PlayerCommand::SetRememberPerFile(on) => {
                    remember_per_file = on;
                    resume_tracker.set_remember_per_file(on);
                }
                PlayerCommand::SetRememberSettings(on) => {
                    remember_settings = on;
                }
                PlayerCommand::SetHwdecMode(mode) => {
                    if let Ok(policy) = HwdecPolicy::parse(&mode) {
                        hwdec_config.policy = policy;
                    }
                }
                PlayerCommand::DetectPublicAddress => {
                    let tx = event_tx.clone();
                    let existing_mux = nat_mux.clone();
                    let nat_cache = Arc::clone(&cached_local_nat_mapping);
                    thread::spawn(move || {
                        // When probing before hosting/joining, bind a temporary socket (trying
                        // the default host port first, falling back to ephemeral 0.0.0.0:0) AND
                        // start its background reader thread via `NatMux::spawn_reader` so STUN
                        // replies are actually read instead of timing out after 15 seconds.
                        let (mux, _reader_guard) = match existing_mux {
                            Some(m) => (m, None),
                            None => match create_pre_host_stun_mux(Some(DEFAULT_WATCH_PARTY_PORT)) {
                                Ok((m, guard)) => (m, Some(guard)),
                                Err(e) => {
                                    let _ = tx.send(UiEvent::NatReport {
                                        kind: NatKind::Unknown,
                                        public_addr: None,
                                        error: Some(NatProbeError::Socket(e.to_string())),
                                    });
                                    return;
                                }
                            },
                        };
                        let r = mux.detect_named(&DEFAULT_STUN_SERVERS, &StunConfig::default());
                        let mapping_code: u8 = match r.mapping {
                            NatMapping::Unknown => 0,
                            NatMapping::Open => 1,
                            NatMapping::EndpointIndependent => 2,
                            NatMapping::Symmetric => 3,
                        };
                        nat_cache.store(mapping_code, Ordering::Release);
                        let kind = match r.mapping {
                            NatMapping::Open => NatKind::Open,
                            NatMapping::EndpointIndependent => NatKind::EndpointIndependent,
                            NatMapping::Symmetric => NatKind::Symmetric,
                            NatMapping::Unknown => NatKind::Unknown,
                        };
                        let error = r.error.as_ref().map(|e| match probe_failure(e) {
                            ProbeFailure::NoResponse => NatProbeError::NoResponse,
                            ProbeFailure::BadResponse => NatProbeError::BadResponse,
                            ProbeFailure::Socket => NatProbeError::Socket(e.to_string()),
                        });
                        let _ = tx.send(UiEvent::NatReport {
                            kind,
                            public_addr: r.public_addr.map(|a| a.to_string()),
                            error,
                        });
                    });
                }
                PlayerCommand::PunchPeer(addr_str) => {
                    let parsed: Result<SocketAddr, _> = addr_str.trim().parse();
                    match parsed {
                        Err(_) => {
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: format!("Invalid peer address: {addr_str}"),
                                timestamp: Instant::now(),
                            });
                        }
                        Ok(addr) => {
                            if let Some(mux) = nat_mux.clone() {
                                let tx = event_tx.clone();
                                let fallback_flag = Arc::clone(&relay_fallback_requested);
                                thread::spawn(move || {
                                    match mux.punch(addr, &PunchConfig::default()) {
                                        PunchOutcome::Established(a) => {
                                            let _ = tx.send(UiEvent::HudNotification {
                                                text: format!("Hole punch established with {a}"),
                                                timestamp: Instant::now(),
                                            });
                                        }
                                        PunchOutcome::Timeout => {
                                            if mux.relay().is_some() {
                                                let _ = mux.send_relay_register();
                                                fallback_flag.store(true, Ordering::Release);
                                                let _ = tx.send(UiEvent::HudNotification {
                                                    text: "Hole punch timed out — switched to encrypted UDP relay fallback".to_string(),
                                                    timestamp: Instant::now(),
                                                });
                                            } else {
                                                let _ = tx.send(UiEvent::HudNotification {
                                                    text: "Hole punch timed out; NAT may be symmetric. Use UPnP, port-forwarding, or a UDP relay.".to_string(),
                                                    timestamp: Instant::now(),
                                                });
                                            }
                                        }
                                    }
                                });
                            } else {
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: "Host or join a room before hole punching.".to_string(),
                                    timestamp: Instant::now(),
                                });
                            }
                        }
                    }
                }
                PlayerCommand::SetRelayAddr(addr) => {
                    let normalized = addr
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    pending_relay_addr = normalized.clone();
                    if let Some(room) = active_relay_room.clone() {
                        if party_role.is_active() {
                            active_relay_addr = normalized.clone();
                            let resolved_relay = schedule_relay_configuration(
                                normalized.as_deref(),
                                &room,
                                active_relay_secret.as_deref(),
                                &nat_mux,
                                &party_role,
                                &mut relay_dns_gen,
                                &mut relay_dns_in_flight,
                                &relay_dns_tx,
                                &mut last_relay_register_sent,
                            );
                            if let WatchPartyRole::Client { client, .. } = &party_role {
                                direct_relay_racer = resolved_relay.map(|relay_sock| {
                                    let host = client.host_addr();
                                    let (v6, v4) = if host.is_ipv6() {
                                        (Some(host), None)
                                    } else {
                                        (None, Some(host))
                                    };
                                    DirectRelayRacer::new(v6, v4, Some(relay_sock))
                                });
                            }
                        }
                    }
                }
                PlayerCommand::SyncSharedPlaylist {
                    items,
                    active_index,
                } => {
                    local_playlist_items = items.clone();
                    if let WatchPartyRole::Host { server, .. } = &mut party_role {
                        let cur_dur = session.as_ref().map(|s| s.duration_ms).unwrap_or(0);
                        let shared_items: Vec<SharedPlaylistItem> = items
                            .into_iter()
                            .enumerate()
                            .map(|(idx, (title, mut duration_ms, mut media_hash))| {
                                let is_active_or_current = idx == active_index
                                    || current_file_name.as_deref().is_some_and(|cur| {
                                        extract_basename(cur)
                                            .eq_ignore_ascii_case(extract_basename(&title))
                                    });
                                if is_active_or_current {
                                    if duration_ms == 0 {
                                        duration_ms = cur_dur;
                                    }
                                    if media_hash == [0u8; 32] {
                                        media_hash = current_media_hash;
                                    }
                                }
                                SharedPlaylistItem {
                                    title,
                                    duration_ms,
                                    media_hash,
                                }
                            })
                            .collect();
                        host_playlist_version = host_playlist_version.saturating_add(1);
                        let payload = PlaylistStatePayload {
                            version: host_playlist_version,
                            active_index: active_index.min(u32::MAX as usize) as u32,
                            items: shared_items,
                        };
                        cached_shared_playlist = Some(payload.clone());
                        server.set_shared_playlist(Some(payload));
                        let _ = server.broadcast_playlist_state();
                    }
                }
                PlayerCommand::PreloadNextTrack(next_path) => {
                    match next_path {
                        None => {
                            preload_state.cancel();
                        }
                        Some(candidate_path) => {
                            let already_requested = preload_state
                                .requested_path
                                .as_ref()
                                .is_some_and(|p| p == &candidate_path);
                            if !already_requested
                                && matches!(party_role, WatchPartyRole::None)
                                && !is_network_stream_url(&candidate_path.to_string_lossy())
                            {
                                preload_state.cancel();
                                let gen = preload_state.generation;
                                let cancel = Arc::new(AtomicBool::new(false));
                                preload_state.requested_path = Some(candidate_path.clone());
                                preload_state.cancel_flag = Some(Arc::clone(&cancel));
                                let tx = preload_state.tx.clone();
                                let _ = thread::Builder::new()
                                    .name("syncverse-gapless-preload".to_string())
                                    .spawn(move || {
                                        if cancel.load(Ordering::Acquire) {
                                            return;
                                        }
                                        if let Ok(demuxer) =
                                            UniversalDemuxer::open_file(&candidate_path)
                                        {
                                            if cancel.load(Ordering::Acquire) {
                                                return;
                                            }
                                            let _ = tx.send(PreloadedDemuxerReady {
                                                generation: gen,
                                                path: candidate_path,
                                                demuxer,
                                            });
                                        }
                                    });
                            }
                        }
                    }
                }
            }
        }

        // 1b. Drain non-blocking off-thread DNS resolutions (ConnectParty & Relay) and
        // transparent relay fallback triggers without stalling playback or UI.
        while let Ok(dns_res) = connect_dns_rx.try_recv() {
            if dns_res.generation != connect_dns_gen {
                continue;
            }
            connect_dns_in_flight = false;
            match dns_res.result {
                Ok(target) => {
                    let client_id = ((SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u32)
                        .unwrap_or(1))
                        & 0x7FFFFFFF)
                        .max(1);
                    let crypto = dns_res
                        .password
                        .as_deref()
                        .and_then(|pwd| RoomCryptoSession::from_password(&dns_res.room, pwd).ok())
                        .map(Arc::new);
                    match ClientNode::bind_for_target(target, client_id) {
                        Ok(mut client) => {
                            client.set_crypto(crypto.clone());
                            if let Ok(mux) = NatMux::from_socket(client.socket()) {
                                client.set_datagram_interceptor(Some(Box::new(mux.interceptor())));
                                nat_keepalive =
                                    Some(mux.start_keepalive(target, KEEPALIVE_INTERVAL));
                                nat_mux = Some(mux);
                            }
                            client.begin_join(&dns_res.username);
                            let now = Instant::now();
                            let dur_ms = session.as_ref().map(|s| s.duration_ms);
                            let _ = event_tx.send(UiEvent::RoomMembersUpdated(vec![
                                RoomMember::with_media(
                                    dns_res.username.clone(),
                                    true,
                                    false,
                                    0.0,
                                    current_file_name.clone(),
                                    dur_ms,
                                    if session.is_some() {
                                        Some(current_file_size)
                                    } else {
                                        None
                                    },
                                    local_ready,
                                ),
                            ]));
                            last_emitted_host_locked = false;
                            let _ = event_tx.send(UiEvent::HostLockChanged(false));
                            last_emitted_room_locked = false;
                            let _ = event_tx.send(UiEvent::RoomLockChanged(false));

                            let room_for_relay = dns_res.room.clone();
                            party_role = WatchPartyRole::Client {
                                client,
                                _room: dns_res.room,
                                local_username: dns_res.username,
                                host_username: "Host".to_string(),
                                last_probe_sent: now,
                                last_member_update: now,
                                last_peer_count: 0,
                                _crypto: crypto,
                                initial_sync_locked: false,
                                last_pll_update: now,
                            };
                            active_relay_room = Some(room_for_relay.clone());
                            active_relay_addr = dns_res.relay_addr.clone();
                            active_relay_secret = dns_res.password.clone();
                            relay_fallback_requested.store(false, Ordering::Release);
                            let resolved_relay = schedule_relay_configuration(
                                dns_res.relay_addr.as_deref(),
                                &room_for_relay,
                                active_relay_secret.as_deref(),
                                &nat_mux,
                                &party_role,
                                &mut relay_dns_gen,
                                &mut relay_dns_in_flight,
                                &relay_dns_tx,
                                &mut last_relay_register_sent,
                            );
                            direct_relay_racer = resolved_relay.map(|relay_sock| {
                                let (v6, v4) = if target.is_ipv6() {
                                    (Some(target), None)
                                } else {
                                    (None, Some(target))
                                };
                                DirectRelayRacer::new(v6, v4, Some(relay_sock))
                            });
                            host_peers_awaiting_new_file_ready.clear();
                            client_initial_connected_announced = false;
                            client_connect_addr = dns_res.addr;
                            resume_tracker.set_in_party(true);
                            pending_resume_pos_ms = None;
                            auto_paused_for_buffering = false;
                        }
                        Err(e) => {
                            eprintln!(
                                "[ERROR] Failed to bind ClientNode to {}: {}",
                                dns_res.addr, e
                            );
                            let _ = event_tx.send(UiEvent::PartyConnectionState {
                                state: PartyConnectionState::Failed {
                                    reason: PartyFailReason::Socket(e.to_string()),
                                },
                            });
                        }
                    }
                }
                Err(err) => {
                    eprintln!("[ERROR] Could not resolve address {}: {}", dns_res.addr, err);
                    let _ = event_tx.send(UiEvent::PartyConnectionState {
                        state: PartyConnectionState::Failed {
                            reason: PartyFailReason::InvalidAddress,
                        },
                    });
                    let wall_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let rec = ChatRecord::new_text(
                        wall_ms,
                        0,
                        [0u8; 16],
                        "System".to_string(),
                        &format!("❌ Could not resolve address: {}", dns_res.addr),
                    );
                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                }
            }
        }

        while let Ok(relay_res) = relay_dns_rx.try_recv() {
            if relay_res.generation != relay_dns_gen {
                continue;
            }
            relay_dns_in_flight = false;
            match relay_res.result {
                Ok(relay_sock_addr) => {
                    apply_resolved_relay(
                        relay_sock_addr,
                        relay_res.room_token,
                        &nat_mux,
                        &party_role,
                        &mut last_relay_register_sent,
                    );
                    if let WatchPartyRole::Client { client, .. } = &party_role {
                        let host = client.host_addr();
                        let (v6, v4) = if host.is_ipv6() {
                            (Some(host), None)
                        } else {
                            (None, Some(host))
                        };
                        direct_relay_racer = Some(DirectRelayRacer::new(
                            v6,
                            v4,
                            Some(relay_sock_addr),
                        ));
                    }
                }
                Err(err) => {
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: format!(
                            "Could not resolve relay server '{}': {}",
                            relay_res.raw_addr, err
                        ),
                        timestamp: Instant::now(),
                    });
                }
            }
        }

        if relay_fallback_requested.swap(false, Ordering::AcqRel) {
            if let Some(mux) = nat_mux.as_ref() {
                if mux.relay().is_some() {
                    let _ = mux.send_relay_register();
                    match &party_role {
                        WatchPartyRole::Host { server, .. } => server.set_relay_active(true),
                        WatchPartyRole::Client { client, .. } => client.set_relay_active(true),
                        WatchPartyRole::None => {}
                    }
                }
            }
        }

        // Periodically refresh SVREL1 relay registration every 25s (well inside 120s idle TTL).
        if party_role.is_active()
            && last_relay_register_sent.elapsed() >= Duration::from_secs(25)
        {
            if let Some(mux) = nat_mux.as_ref() {
                if mux.relay().is_some() {
                    let _ = mux.send_relay_register();
                    last_relay_register_sent = Instant::now();
                }
            }
        }

        // 2. Process playback decoding and audio output
        let mut did_work = false;
        if let Some(ref mut sess) = session {
            if clock.is_playing() {
                let current_gen = clock.seek_generation();

                // First push any pending overflow frame if ring has space
                if let Some(frame) = video_sink.take_overflow() {
                    let frame_pts_ms = frame.pts_ms();
                    if video_sink.push_stamped(frame, current_gen) {
                        pts_hist.push(frame_pts_ms);
                        did_work = true;
                    }
                }

                // Retry previously EAGAIN-rejected video packet before pulling new ones
                if !video_sink.has_overflow() {
                    if let Some(packet) = sess.unsent_video_packet.take() {
                        if let Some(ref mut vdec) = sess.video_decoder {
                            let active_sub = sess
                                .selected_subtitle_track_index
                                .and_then(|idx| sess.available_subtitle_tracks.get(idx));
                            feed_video_packet_with_backpressure(
                                packet,
                                vdec,
                                &sess.rgba_pool,
                                &sess.planar_pool,
                                &mut sess.unsent_video_packet,
                                active_sub,
                                subtitle_delay_ms,
                                current_gen,
                                &mut video_sink,
                                Some(&event_tx),
                                &mut pts_hist,
                            );
                        }
                        did_work = true;
                    } else if let Some((raw_pkt, meta)) = sess.unsent_raw_video_packet.take() {
                        if let Some(ref mut vdec) = sess.video_decoder {
                            let active_sub = sess
                                .selected_subtitle_track_index
                                .and_then(|idx| sess.available_subtitle_tracks.get(idx));
                            feed_raw_video_packet_with_backpressure(
                                raw_pkt,
                                meta,
                                vdec,
                                &sess.rgba_pool,
                                &sess.planar_pool,
                                &mut sess.raw_packet_pool,
                                &mut sess.unsent_raw_video_packet,
                                active_sub,
                                subtitle_delay_ms,
                                current_gen,
                                &mut video_sink,
                                Some(&event_tx),
                                &mut pts_hist,
                            );
                        } else {
                            sess.raw_packet_pool.release(raw_pkt);
                        }
                        did_work = true;
                    }
                }

                // Decode pending video packets while decoder accepts and ring has room
                // Cap per-iteration video decodes so UI commands (Seek/Pause/Audio switch) stay sub-frame.
                const MAX_VIDEO_DECODE_PER_ITER: usize = 3;
                let mut video_decoded_this_iter = 0usize;
                while !video_sink.has_overflow()
                    && sess.unsent_video_packet.is_none()
                    && sess.unsent_raw_video_packet.is_none()
                    && (!sess.pending_video_packets.is_empty()
                        || !sess.pending_raw_video_packets.is_empty())
                    && video_decoded_this_iter < MAX_VIDEO_DECODE_PER_ITER
                {
                    if let Some(packet) = sess.pending_video_packets.pop_front() {
                        if let Some(ref mut vdec) = sess.video_decoder {
                            let active_sub = sess
                                .selected_subtitle_track_index
                                .and_then(|idx| sess.available_subtitle_tracks.get(idx));
                            feed_video_packet_with_backpressure(
                                packet,
                                vdec,
                                &sess.rgba_pool,
                                &sess.planar_pool,
                                &mut sess.unsent_video_packet,
                                active_sub,
                                subtitle_delay_ms,
                                current_gen,
                                &mut video_sink,
                                Some(&event_tx),
                                &mut pts_hist,
                            );
                        }
                        video_decoded_this_iter += 1;
                        did_work = true;
                    } else if let Some((raw_pkt, meta)) = sess.pending_raw_video_packets.pop_front()
                    {
                        if let Some(ref mut vdec) = sess.video_decoder {
                            let active_sub = sess
                                .selected_subtitle_track_index
                                .and_then(|idx| sess.available_subtitle_tracks.get(idx));
                            feed_raw_video_packet_with_backpressure(
                                raw_pkt,
                                meta,
                                vdec,
                                &sess.rgba_pool,
                                &sess.planar_pool,
                                &mut sess.raw_packet_pool,
                                &mut sess.unsent_raw_video_packet,
                                active_sub,
                                subtitle_delay_ms,
                                current_gen,
                                &mut video_sink,
                                Some(&event_tx),
                                &mut pts_hist,
                            );
                        } else {
                            sess.raw_packet_pool.release(raw_pkt);
                        }
                        video_decoded_this_iter += 1;
                        did_work = true;
                    }
                }

                // Demux new packets from primary container via zero-copy `read_raw_packet_into`
                // backed by the bounded `RawPacketPool` (cap 64), keeping subtitles & backpressure intact.
                let audio_only_ahead = sess.video_track_id.is_none()
                    && sess.external_audio.is_none()
                    && sess.last_demuxed_audio_pts_ms.is_some_and(|last_pts| {
                        let effective_last = (last_pts as i64 + audio_delay_ms).max(0) as f64;
                        effective_last > clock.current_pts(Instant::now()) + 500.0
                    });
                let total_pending_video =
                    sess.pending_video_packets.len() + sess.pending_raw_video_packets.len();
                let mut stream_dropped_reason: Option<String> = None;
                if !sess.eof_reached
                    && !audio_only_ahead
                    && total_pending_video < 64
                    && sess.unsent_video_packet.is_none()
                    && sess.unsent_raw_video_packet.is_none()
                    && video_decoded_this_iter < MAX_VIDEO_DECODE_PER_ITER
                {
                    let mut packets_read = 0;
                    while packets_read < 32 && video_decoded_this_iter < MAX_VIDEO_DECODE_PER_ITER {
                        let mut raw_pkt = sess.raw_packet_pool.acquire();
                        match sess.demuxer.read_raw_packet_into(&mut raw_pkt) {
                            Ok(Some(meta)) => {
                                packets_read += 1;
                                did_work = true;
                                let pkt_pts_ms = meta.pts_ms;

                                if Some(meta.track_id) == sess.video_track_id {
                                    let pkt_dts = meta.dts_ms.unwrap_or(meta.pts_ms);
                                    sess.last_demuxed_video_dts = Some(pkt_dts);
                                    if sess.pending_video_packets.is_empty()
                                        && sess.pending_raw_video_packets.is_empty()
                                        && !video_sink.has_overflow()
                                        && sess.unsent_video_packet.is_none()
                                        && sess.unsent_raw_video_packet.is_none()
                                    {
                                        if let Some(ref mut vdec) = sess.video_decoder {
                                            let active_sub = sess
                                                .selected_subtitle_track_index
                                                .and_then(|idx| sess.available_subtitle_tracks.get(idx));
                                            feed_raw_video_packet_with_backpressure(
                                                raw_pkt,
                                                meta,
                                                vdec,
                                                &sess.rgba_pool,
                                                &sess.planar_pool,
                                                &mut sess.raw_packet_pool,
                                                &mut sess.unsent_raw_video_packet,
                                                active_sub,
                                                subtitle_delay_ms,
                                                current_gen,
                                                &mut video_sink,
                                                Some(&event_tx),
                                                &mut pts_hist,
                                            );
                                            video_decoded_this_iter += 1;
                                        } else {
                                            sess.raw_packet_pool.release(raw_pkt);
                                        }
                                    } else {
                                        sess.pending_raw_video_packets.push_back((raw_pkt, meta));
                                    }
                                } else if sess.external_audio.is_none()
                                    && Some(meta.track_id) == sess.audio_track_id
                                {
                                    sess.last_demuxed_audio_pts_ms = Some(meta.pts_ms);
                                    if let Some(ref mut adec) = sess.audio_decoder {
                                        if let Ok(pcm_frames) = adec
                                            .decode_raw_packet_us_with_gapless(
                                                &raw_pkt,
                                                Some(meta.pts_us),
                                                meta.skip_samples,
                                                meta.discard_padding,
                                            )
                                        {
                                            for pcm in pcm_frames {
                                                if !pcm.samples.is_empty() {
                                                    if pcm.sample_rate > 0
                                                        && pcm.channels > 0
                                                        && (pcm.sample_rate, pcm.channels)
                                                            != last_audio_format
                                                    {
                                                        last_audio_format =
                                                            (pcm.sample_rate, pcm.channels);
                                                        let _ = audio_tx.send(
                                                            AudioWorkerCommand::ConfigureFormat {
                                                                sample_rate: pcm.sample_rate,
                                                                channels: pcm.channels,
                                                            },
                                                        );
                                                    }
                                                    let _ = audio_tx.send(
                                                        AudioWorkerCommand::TimestampedSamples {
                                                            pts_ms: pcm.pts_ms,
                                                            samples: pcm.samples,
                                                            generation: current_audio_generation,
                                                        },
                                                    );
                                                }
                                            }
                                        }
                                    }
                                    sess.raw_packet_pool.release(raw_pkt);
                                } else if let Some(entry) =
                                    sess.subtitle_decoders.get_mut(&meta.track_id)
                                {
                                    if let Some(data) = raw_pkt.data() {
                                        process_embedded_subtitle_packet(
                                            entry,
                                            data,
                                            meta.pts_ms,
                                            meta.duration_ms.unwrap_or(3000),
                                            &mut sess.available_subtitle_tracks,
                                            sess.selected_subtitle_track_index,
                                            Some(&event_tx),
                                        );
                                    }
                                    sess.raw_packet_pool.release(raw_pkt);
                                } else {
                                    sess.raw_packet_pool.release(raw_pkt);
                                }

                                if sess.video_track_id.is_none() {
                                    let now_pts = clock.current_pts(Instant::now());
                                    let effective_pkt =
                                        (pkt_pts_ms as i64 + audio_delay_ms).max(0) as f64;
                                    if effective_pkt > now_pts + 500.0 {
                                        break;
                                    }
                                }

                                if sess.pending_video_packets.len()
                                    + sess.pending_raw_video_packets.len()
                                    >= 64
                                    || sess.unsent_video_packet.is_some()
                                    || sess.unsent_raw_video_packet.is_some()
                                {
                                    break;
                                }
                            }
                            Ok(None) => {
                                sess.raw_packet_pool.release(raw_pkt);
                                if sess.is_live_stream
                                    && !stream_cancel_flag.load(Ordering::Acquire)
                                    && !ui_stream_cancel.load(Ordering::Acquire)
                                    && running.load(Ordering::Acquire)
                                {
                                    stream_dropped_reason =
                                        Some("live stream ended unexpectedly".to_string());
                                    break;
                                }
                                sess.eof_reached = true;
                                if sess.external_audio.is_none() {
                                    if let Some(ref mut adec) = sess.audio_decoder {
                                        if let Ok(flushed_frames) = adec.flush() {
                                            for pcm in flushed_frames {
                                                if !pcm.samples.is_empty() {
                                                    sess.last_demuxed_audio_pts_ms =
                                                        Some(pcm.pts_ms);
                                                    if pcm.sample_rate > 0
                                                        && pcm.channels > 0
                                                        && (pcm.sample_rate, pcm.channels)
                                                            != last_audio_format
                                                    {
                                                        last_audio_format =
                                                            (pcm.sample_rate, pcm.channels);
                                                        let _ = audio_tx.send(
                                                            AudioWorkerCommand::ConfigureFormat {
                                                                sample_rate: pcm.sample_rate,
                                                                channels: pcm.channels,
                                                            },
                                                        );
                                                    }
                                                    let _ = audio_tx.send(
                                                        AudioWorkerCommand::TimestampedSamples {
                                                            pts_ms: pcm.pts_ms,
                                                            samples: pcm.samples,
                                                            generation: current_audio_generation,
                                                        },
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Some(ref mut vdec) = sess.video_decoder {
                                    if !sess.video_eof_sent {
                                        let _ = vdec.send_eof();
                                        sess.video_eof_sent = true;
                                    }
                                    let use_planar = video_sink.is_planar();
                                    while !video_sink.has_overflow() {
                                        let active_sub = sess
                                            .selected_subtitle_track_index
                                            .and_then(|idx| sess.available_subtitle_tracks.get(idx));
                                        if use_planar {
                                            match vdec.receive_frame_planar_pooled(
                                                &sess.planar_pool,
                                                current_gen,
                                            ) {
                                                Ok(Some(planar)) => {
                                                    let pts_ms = planar.pts_ms;
                                                    let (fw, fh) = (planar.width, planar.height);
                                                    video_sink.sync_bitmap_subtitle(
                                                        active_sub,
                                                        pts_ms,
                                                        subtitle_delay_ms,
                                                        fw,
                                                        fh,
                                                        Some(&event_tx),
                                                    );
                                                    if !video_sink.push_stamped(
                                                        DecodedVideoFrame::Planar(planar),
                                                        current_gen,
                                                    ) {
                                                        break;
                                                    }
                                                    pts_hist.push(pts_ms);
                                                }
                                                _ => break,
                                            }
                                        } else {
                                            match vdec.receive_frame_rgba_pooled(
                                                &sess.rgba_pool,
                                                current_gen,
                                            ) {
                                                Ok(Some(mut rgba)) => {
                                                    let pts_ms = rgba.pts_ms;
                                                    composite_active_bitmap_subtitle(
                                                        &mut rgba,
                                                        active_sub,
                                                        pts_ms,
                                                        subtitle_delay_ms,
                                                    );
                                                    if !video_sink.push_stamped(
                                                        DecodedVideoFrame::Rgba(rgba),
                                                        current_gen,
                                                    ) {
                                                        break;
                                                    }
                                                    pts_hist.push(pts_ms);
                                                }
                                                _ => break,
                                            }
                                        }
                                    }
                                }
                                break;
                            }
                            Err(err) => {
                                sess.raw_packet_pool.release(raw_pkt);
                                if sess.is_network_stream
                                    && !stream_cancel_flag.load(Ordering::Acquire)
                                    && !ui_stream_cancel.load(Ordering::Acquire)
                                    && running.load(Ordering::Acquire)
                                {
                                    stream_dropped_reason = Some(err.to_string());
                                }
                                break;
                            }
                        }
                    }
                }
                // Stream frames from active external audio sidecar track synchronized to MasterClock
                if sess.external_audio.is_some() && stream_dropped_reason.is_none() {
                    let clock_pts_ms = clock.current_pts(Instant::now());
                    if sess.pump_external_audio(
                        clock_pts_ms,
                        &audio_tx,
                        current_audio_generation,
                        audio_delay_ms,
                        &mut last_audio_format,
                    ) {
                        did_work = true;
                    }
                }

                // Mid-stream drop recovery for network/live streams: pause MasterClock, emit HUD
                // reconnect toast, run bounded backoff reconnect (max 3 attempts), and never emit
                // PlaybackEofReached on a dropped live stream.
                if let Some(_drop_reason) = stream_dropped_reason {
                    if let Some(reconnect_url) = sess.stream_url.clone() {
                        let was_playing = clock.is_playing();
                        let was_live = sess.is_live_stream;
                        let resume_pts_ms = clock.current_pts(Instant::now()).max(0.0) as u64;
                        clock.set_state(Instant::now(), PlaybackState::Paused);
                        let _ = audio_tx.send(AudioWorkerCommand::Pause);
                        video_ring_starved_since = None;
                        is_video_buffering = false;

                        const MAX_RECONNECT_ATTEMPTS: usize = 3;
                        let backoff_ms: [u64; MAX_RECONNECT_ATTEMPTS] = [500, 1000, 2000];
                        let mut reconnected: Option<PlaybackSession> = None;
                        let mut aborted = false;

                        for (idx, delay_ms) in backoff_ms.iter().enumerate() {
                            let attempt = idx + 1;
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: format!(
                                    "🔄 Stream interrupted — reconnecting ({attempt}/{MAX_RECONNECT_ATTEMPTS})..."
                                ),
                                timestamp: Instant::now(),
                            });

                            // Interruptible backoff wait so Stop / OpenFile / shutdown abort immediately.
                            let deadline = Instant::now() + Duration::from_millis(*delay_ms);
                            while Instant::now() < deadline {
                                if !running.load(Ordering::Acquire)
                                    || stream_cancel_flag.load(Ordering::Acquire)
                                    || ui_stream_cancel.load(Ordering::Acquire)
                                {
                                    aborted = true;
                                    break;
                                }
                                while let Ok(next_cmd) = command_rx.try_recv() {
                                    let interrupts = matches!(
                                        next_cmd,
                                        PlayerCommand::Stop | PlayerCommand::OpenFile(_)
                                    );
                                    deferred_commands.push_back(next_cmd);
                                    if interrupts {
                                        stream_cancel_flag.store(true, Ordering::Release);
                                        aborted = true;
                                    }
                                }
                                if aborted {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(20));
                            }
                            if aborted {
                                break;
                            }

                            let attempt_cancel = Arc::clone(&stream_cancel_flag);
                            let attempt_shared = Arc::clone(&ui_stream_cancel);
                            let attempt_running = Arc::clone(&running);
                            let url_owned = reconnect_url.clone();
                            let (rc_tx, rc_rx) = channel();
                            if thread::Builder::new()
                                .name("syncverse-stream-reconnect".to_string())
                                .spawn(move || {
                                    let res = UniversalDemuxer::open_url_with_interrupts(
                                        &url_owned,
                                        attempt_cancel,
                                        Some(attempt_shared),
                                        Some(attempt_running),
                                    )
                                    .map_err(CoreError::from);
                                    let _ = rc_tx.send(res);
                                })
                                .is_ok()
                            {
                                let mut demux_res: Option<Result<UniversalDemuxer, CoreError>> =
                                    None;
                                loop {
                                    if !running.load(Ordering::Acquire)
                                        || stream_cancel_flag.load(Ordering::Acquire)
                                        || ui_stream_cancel.load(Ordering::Acquire)
                                    {
                                        stream_cancel_flag.store(true, Ordering::Release);
                                        aborted = true;
                                        break;
                                    }
                                    while let Ok(next_cmd) = command_rx.try_recv() {
                                        let interrupts = matches!(
                                            next_cmd,
                                            PlayerCommand::Stop | PlayerCommand::OpenFile(_)
                                        );
                                        deferred_commands.push_back(next_cmd);
                                        if interrupts {
                                            stream_cancel_flag.store(true, Ordering::Release);
                                            aborted = true;
                                        }
                                    }
                                    if aborted {
                                        break;
                                    }
                                    match rc_rx.recv_timeout(Duration::from_millis(20)) {
                                        Ok(res) => {
                                            demux_res = Some(res);
                                            break;
                                        }
                                        Err(RecvTimeoutError::Timeout) => {}
                                        Err(RecvTimeoutError::Disconnected) => break,
                                    }
                                }
                                if aborted {
                                    break;
                                }
                                if let Some(Ok(demuxer)) = demux_res {
                                    let path_buf = PathBuf::from(&reconnect_url);
                                    if let Ok(mut new_sess) = PlaybackSession::from_demuxer(
                                        demuxer,
                                        &path_buf,
                                        true,
                                        &hwdec_config,
                                        &preferred_audio_langs,
                                        &preferred_sub_langs,
                                    ) {
                                        new_sess.audio_output_mode = audio_output_mode;
                                        new_sess.preserve_native_sample_rate =
                                            preserve_native_sample_rate;
                                        new_sess.apply_audio_decoder_settings();
                                        reconnected = Some(new_sess);
                                        break;
                                    }
                                }
                            }
                        }

                        if !aborted {
                            if let Some(mut new_sess) = reconnected {
                                current_audio_generation = current_audio_generation.wrapping_add(1);
                                let _ = audio_tx.send(AudioWorkerCommand::Reset);
                                let _ = audio_tx.send(AudioWorkerCommand::SetVolume(volume));
                                let _ = audio_tx.send(AudioWorkerCommand::SetMuted(is_muted));
                                let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                                let _ =
                                    audio_tx.send(AudioWorkerCommand::SetAudioDelay(audio_delay_ms));
                                video_sink.clear_overflow();
                                if !was_live && !new_sess.is_live_stream && resume_pts_ms > 0 {
                                    let _ = perform_session_seek(
                                        &mut new_sess,
                                        resume_pts_ms,
                                        was_playing,
                                        &clock,
                                        &mut video_sink,
                                        &audio_tx,
                                        &mut current_audio_generation,
                                        audio_delay_ms,
                                        subtitle_delay_ms,
                                        &event_tx,
                                        &exchange,
                                        &mut last_published_snapshot,
                                        Some(&command_rx),
                                        Some(&mut deferred_commands),
                                        Some(&running),
                                    );
                                } else if was_playing {
                                    let rc_now = Instant::now();
                                    clock.set_state(rc_now, PlaybackState::Playing);
                                    let _ = audio_tx.send(AudioWorkerCommand::Resume);
                                }
                                *sess = new_sess;
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: "✅ Stream reconnected".to_string(),
                                    timestamp: Instant::now(),
                                });
                            } else {
                                // Exhausted bounded reconnect budget: stay paused cleanly without
                                // setting `eof_reached = true` on a live stream (no false playlist advance).
                                if !was_live {
                                    sess.eof_reached = true;
                                }
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: "❌ Stream connection lost after 3 reconnect attempts"
                                        .to_string(),
                                    timestamp: Instant::now(),
                                });
                            }
                        }
                    }
                }
            }
        }

        // 3. Process watch-party networking and synchronize clocks
        if poll_host_upnp_status(&mut party_role, &clock, &event_tx) {
            did_work = true;
        }
        match &mut party_role {
            WatchPartyRole::Host {
                server,
                _room: _,
                local_username,
                client_names,
                last_state_broadcast,
                last_member_update,
                last_peer_count,
                last_probe_sent,
                upnp_rx: _,
                upnp_guard: _,
                last_upnp_error: _,
                last_upnp_poll: _,
                upnp_port,
                _crypto: host_crypto,
                pending_commit_unpause_ms,
                barrier_committed,
                room_sequence,
                lan_announcer,
            } => {
                // Poll incoming UDP datagrams
                while let Ok(Some((pkt, sender_addr))) = server.poll_and_process() {
                    did_work = true;
                    if server.clients().contains_key(&sender_addr) {
                        match &pkt.payload {
                            PacketPayload::PeerStatus(status) if !status.username.is_empty() => {
                                client_names.insert(sender_addr, status.username.clone());
                            }
                            PacketPayload::Hello(hello) if !hello.username.is_empty() => {
                                client_names.insert(sender_addr, hello.username.clone());
                            }
                            PacketPayload::ChatMessage(msg) => {
                                let rec = ChatRecord::from_chat_message(msg);
                                if !rec.sender_name.is_empty()
                                    && (!client_names.contains_key(&sender_addr)
                                        || client_names
                                            .get(&sender_addr)
                                            .is_some_and(|s| s.starts_with("Peer-")))
                                {
                                    client_names.insert(sender_addr, rec.sender_name);
                                }
                            }
                            _ => {
                                client_names
                                    .entry(sender_addr)
                                    .or_insert_with(|| format!("Peer-{}", sender_addr.port()));
                            }
                        }
                    }
                    if matches!(
                        pkt.payload,
                        PacketPayload::PeerStatus(ref status) if status.has_media && status.is_ready
                    ) {
                        host_peers_awaiting_new_file_ready.remove(&sender_addr);
                    }
                }

                // Immediately push cached host status + peer statuses + room state to new joiners
                if let Ok(welcomed) = server.flush_welcome_to_new_peers() {
                    if welcomed > 0 {
                        did_work = true;
                    }
                }

                // Advance reliable ControlAck retransmissions on HostServer.
                server.tick_control_retransmits();

                // Drain bidirectional PeerControl commands sent by clients (gated by DJ / host lock)
                let peer_controls = server.poll_peer_controls();
                for (addr, ctrl) in peer_controls {
                    if !server.can_peer_control(addr) {
                        continue;
                    }
                    did_work = true;
                    let ctrl_now = Instant::now();
                    match ctrl.action {
                        PeerControlAction::Seek => {
                            auto_paused_for_buffering = false;
                            server.reset_barrier();
                            *pending_commit_unpause_ms = None;
                            *barrier_committed = false;
                            let was_playing = clock.is_playing();
                            video_ring_starved_since = None;
                            is_video_buffering = false;
                            let landed_pts = if let Some(ref mut sess) = session {
                                let clamped_target =
                                    clamp_remote_seek_target(ctrl.media_pts_ms, sess.duration_ms);
                                perform_session_seek(
                                    sess,
                                    clamped_target,
                                    was_playing,
                                    &clock,
                                    &mut video_sink,
                                    &audio_tx,
                                    &mut current_audio_generation,
                                    audio_delay_ms,
                                    subtitle_delay_ms,
                                    &event_tx,
                                    &exchange,
                                    &mut last_published_snapshot,
                                    Some(&command_rx),
                                    Some(&mut deferred_commands),
                                    Some(&running),
                                )
                            } else {
                                clock.seek_to(ctrl.media_pts_ms as f64, ctrl_now);
                                ctrl.media_pts_ms
                            };
                            server.set_media_state(landed_pts, speed, !was_playing);
                            broadcast_host_room_state(server, room_sequence);
                        }
                        PeerControlAction::Pause => {
                            gate_blocked = false;
                            auto_paused_for_buffering = false;
                            clock.set_state(ctrl_now, PlaybackState::Paused);
                            let _ = audio_tx.send(AudioWorkerCommand::Pause);
                            server.reset_barrier();
                            *pending_commit_unpause_ms = None;
                            *barrier_committed = false;
                            let cur_pts = clock.current_pts(ctrl_now).max(0.0) as u64;
                            server.set_media_state(cur_pts, speed, true);
                            broadcast_host_room_state(server, room_sequence);
                        }
                        PeerControlAction::Play => {
                            auto_paused_for_buffering = false;
                            let mut unready: Vec<String> = Vec::new();
                            if !local_ready || session.is_none() {
                                unready.push(local_username.clone());
                            }
                            for (c_addr, c_sess) in server.clients() {
                                if !is_host_peer_effectively_ready(
                                    c_addr,
                                    c_sess.has_media,
                                    c_sess.is_user_ready,
                                    &host_peers_awaiting_new_file_ready,
                                ) {
                                    let name = if !c_sess.username.is_empty() {
                                        c_sess.username.clone()
                                    } else {
                                        client_names
                                            .get(c_addr)
                                            .cloned()
                                            .unwrap_or_else(|| format!("Peer-{}", c_sess.client_id))
                                    };
                                    unready.push(name);
                                }
                            }
                            let unready_exists = !force_play && !unready.is_empty();
                            if unready_exists {
                                clock.set_state(ctrl_now, PlaybackState::Paused);
                                let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                gate_blocked = true;
                                let msg = RoomAnnouncement::gate_waiting(&unready);
                                let _ = event_tx.send(UiEvent::UnpauseBlocked {
                                    unready_peers: unready,
                                    message: msg,
                                });
                            } else {
                                gate_blocked = false;
                                let cur_pts = clock.current_pts(ctrl_now).max(0.0) as u64;
                                if server.clients().is_empty() {
                                    resync_embedded_audio_if_needed(
                                        &mut session,
                                        cur_pts,
                                        &audio_tx,
                                        current_audio_generation,
                                        audio_delay_ms,
                                    );
                                    clock.set_state(ctrl_now, PlaybackState::Playing);
                                    let _ = audio_tx.send(AudioWorkerCommand::Resume);
                                    server.set_media_state(cur_pts, speed, false);
                                    broadcast_host_room_state(server, room_sequence);
                                } else if pending_commit_unpause_ms.is_none() {
                                    clock.set_state(ctrl_now, PlaybackState::Paused);
                                    let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                    server.set_media_state(cur_pts, speed, true);
                                    *pending_commit_unpause_ms =
                                        server.prepare_barrier_unpause(50).ok();
                                    *barrier_committed = false;
                                    broadcast_host_room_state(server, room_sequence);
                                }
                            }
                        }
                        PeerControlAction::SetSpeed => {
                            speed = ctrl.rate_f64().clamp(0.2, 4.0);
                            clock.reanchor(ctrl_now, speed);
                            let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                            let cur_pts = clock.current_pts(ctrl_now).max(0.0) as u64;
                            server.set_media_state(cur_pts, speed, !clock.is_playing());
                            broadcast_host_room_state(server, room_sequence);
                        }
                        PeerControlAction::RequestSyncSnapshot => {}
                    }
                }

                // Progress two-phase barrier unpause commit -> scheduled synchronized resumption
                if let Some(target_ms) = *pending_commit_unpause_ms {
                    if !*barrier_committed
                        && (server.are_all_clients_ready()
                            || server.is_barrier_prepare_timed_out(Duration::from_millis(800)))
                    {
                        let _ = server.commit_barrier_unpause(target_ms);
                        *barrier_committed = true;
                        did_work = true;
                    }
                    if *barrier_committed && server.current_server_wall_ms() >= target_ms {
                        *pending_commit_unpause_ms = None;
                        *barrier_committed = false;
                        let _ = server.check_scheduled_unpause();
                        let unpause_now = Instant::now();
                        let current_pts = clock.current_pts(unpause_now).max(0.0) as u64;
                        resync_embedded_audio_if_needed(
                            &mut session,
                            current_pts,
                            &audio_tx,
                            current_audio_generation,
                            audio_delay_ms,
                        );
                        clock.set_state(unpause_now, PlaybackState::Playing);
                        let _ = audio_tx.send(AudioWorkerCommand::Resume);
                        server.set_media_state(current_pts, speed, false);
                        broadcast_host_room_state(server, room_sequence);
                        did_work = true;
                    }
                }

                // Process pending chat messages (deduplicating UDP retransmits via ChatDeduplicator)
                let chat_msgs = server.poll_chat_messages();
                for msg in chat_msgs {
                    let rec = ChatRecord::from_chat_message(&msg);
                    if matches!(chat_store.append_deduplicated(&rec, &mut chat_dedup), Ok(None)) {
                        continue;
                    }
                    let is_bookmark = rec.is_bookmark();
                    let body = String::from_utf8_lossy(&rec.payload);
                    let trimmed = body.trim();
                    let poll_payload = if trimmed.starts_with("/poll")
                        || parse_vote_command(trimmed).is_some()
                    {
                        let sender_id = if rec.sender_id == [0u8; 16] {
                            derive_sender_id(&rec.sender_name)
                        } else {
                            rec.sender_id
                        };
                        chat_store
                            .dispatcher_mut()
                            .dispatch_for_sender(trimmed, Some(rec.media_timestamp_ms), sender_id)
                            .ok()
                            .and_then(|action| match action {
                                DispatchAction::Poll(poll) => {
                                    let is_closed =
                                        chat_store.dispatcher().is_active_poll_closed();
                                    let payload = active_poll_to_payload(&poll, is_closed);
                                    let _ = server.broadcast_poll_state(payload.clone());
                                    Some(payload)
                                }
                                _ => None,
                            })
                    } else {
                        None
                    };
                    let tally_wall = rec.wall_timestamp_utc_ms;
                    let tally_media = rec.media_timestamp_ms;
                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                    if is_bookmark {
                        let _ = event_tx.send(UiEvent::BookmarksUpdated(
                            chat_store.bookmarks_for_media(current_media_hash),
                        ));
                    }
                    if let Some(payload) = poll_payload {
                        last_announced_poll_state = Some(payload.clone());
                        let tally = format_poll_state_tally(&payload);
                        let tally_rec =
                            RoomAnnouncement::create_record(tally_wall, tally_media, &tally);
                        let _ = event_tx.send(UiEvent::NewChatRecord(tally_rec));
                    }
                }

                // Process pending reactions
                for reaction in server.poll_reactions() {
                    let _ = event_tx.send(UiEvent::FloatingReaction {
                        emoji: reaction.emoji,
                        username: reaction.username,
                    });
                }

                // Prune stale / disconnected peers
                server.prune_stale();
                for departed in server.drain_departed_peers() {
                    host_peers_awaiting_new_file_ready.remove(&departed.addr);
                    let departed_name = client_names
                        .remove(&departed.addr)
                        .filter(|n| !n.is_empty())
                        .or_else(|| (!departed.username.is_empty()).then_some(departed.username))
                        .unwrap_or_else(|| departed.addr.to_string());
                    let wall_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let rec = ChatRecord::new_text(
                        wall_ms,
                        clock.current_pts(Instant::now()).max(0.0) as u64,
                        [0u8; 16],
                        "System".to_string(),
                        &format!("👋 {} left the room", departed_name),
                    );
                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                }
                client_names.retain(|addr, _| server.clients().contains_key(addr));

                // Auto-pause on peer buffering and barrier auto-resume once buffering clears
                if clock.is_playing() {
                    if let Some(buffering_peer) = server.any_peer_buffering() {
                        let pause_now = Instant::now();
                        clock.set_state(pause_now, PlaybackState::Paused);
                        let _ = audio_tx.send(AudioWorkerCommand::Pause);
                        server.reset_barrier();
                        *pending_commit_unpause_ms = None;
                        *barrier_committed = false;
                        let cur_pts = clock.current_pts(pause_now).max(0.0) as u64;
                        server.set_media_state(cur_pts, speed, true);
                        broadcast_host_room_state(server, room_sequence);
                        auto_paused_for_buffering = true;
                        let msg = format!("⏳ Paused — waiting for {} to buffer", buffering_peer);
                        let _ = event_tx.send(UiEvent::HudNotification {
                            text: msg.clone(),
                            timestamp: pause_now,
                        });
                        let wall_ms = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis() as u64)
                            .unwrap_or(0);
                        let rec = RoomAnnouncement::create_record(wall_ms, cur_pts, &msg);
                        let _ = server.broadcast_chat_message(&rec.to_network_bytes());
                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                        did_work = true;
                    }
                } else if auto_paused_for_buffering
                    && server.any_peer_buffering().is_none()
                    && session.is_some()
                {
                    auto_paused_for_buffering = false;
                    let resume_now = Instant::now();
                    let cur_pts = clock.current_pts(resume_now).max(0.0) as u64;
                    if server.clients().is_empty() {
                        clock.set_state(resume_now, PlaybackState::Playing);
                        let _ = audio_tx.send(AudioWorkerCommand::Resume);
                        server.set_media_state(cur_pts, speed, false);
                        broadcast_host_room_state(server, room_sequence);
                    } else if pending_commit_unpause_ms.is_none() {
                        clock.set_state(resume_now, PlaybackState::Paused);
                        let _ = audio_tx.send(AudioWorkerCommand::Pause);
                        server.set_media_state(cur_pts, speed, true);
                        *pending_commit_unpause_ms = server.prepare_barrier_unpause(50).ok();
                        *barrier_committed = false;
                        broadcast_host_room_state(server, room_sequence);
                    }
                    did_work = true;
                }

                let now = Instant::now();
                // Broadcast zero-config SVLAN1 LAN discovery beacon every 1500ms (never carries secrets)
                if let Some(ref mut announcer) = lan_announcer {
                    let host_port = server
                        .local_addr()
                        .map(|a| a.port())
                        .unwrap_or(*upnp_port);
                    let peer_count = (server.clients().len() + 1).min(usize::from(u16::MAX)) as u16;
                    let beacon = LanBeaconPacket::new(
                        host_port,
                        peer_count,
                        server.is_room_locked(),
                        host_crypto.is_some(),
                        server.is_relay_active(),
                        local_username.as_str(),
                        current_file_name.as_deref().unwrap_or(""),
                    );
                    announcer.announce_if_due(&beacon, now, DEFAULT_ANNOUNCE_INTERVAL);
                }

                // Send NTP probes to clients (~1 Hz) to measure RTT
                if now.duration_since(*last_probe_sent) >= Duration::from_millis(1000) {
                    *last_probe_sent = now;
                    let targets: Vec<SocketAddr> = server.clients().keys().copied().collect();
                    for target in targets {
                        let _ = server.send_ntp_probe_to(target);
                    }
                }

                // Periodic room state broadcast (~4 Hz); suppressed while barrier unpause is
                // pending (including `pending_commit_unpause_ms.is_some() && !*barrier_committed`).
                if pending_commit_unpause_ms.is_none()
                    && now.duration_since(*last_state_broadcast) >= Duration::from_millis(250)
                {
                    *last_state_broadcast = now;
                    let current_pts = clock.current_pts(now).max(0.0) as u64;
                    let is_paused = !clock.is_playing();
                    server.set_media_state(current_pts, speed, is_paused);
                    broadcast_host_room_state(server, room_sequence);
                }

                // Member list update (immediate on peer count change, otherwise ~2 Hz)
                let current_peer_count = server.clients().len();
                if current_peer_count != *last_peer_count
                    || now.duration_since(*last_member_update) >= Duration::from_millis(500)
                {
                    *last_peer_count = current_peer_count;
                    *last_member_update = now;
                    let local_dur = session.as_ref().map(|s| s.duration_ms);
                    let local_hash = if current_media_hash != [0u8; 32] {
                        Some(current_media_hash)
                    } else {
                        None
                    };
                    let mut members = vec![RoomMember::with_media_and_hash(
                        local_username.clone(),
                        true,
                        true,
                        0.0,
                        current_file_name.clone(),
                        local_dur,
                        if session.is_some() {
                            Some(current_file_size)
                        } else {
                            None
                        },
                        local_ready,
                        local_hash,
                    )];

                    for (addr, client_session) in server.clients() {
                        if client_session.last_seen.elapsed() < Duration::from_secs(15) {
                            let name = if !client_session.username.is_empty() {
                                client_session.username.clone()
                            } else {
                                client_names
                                    .get(addr)
                                    .cloned()
                                    .unwrap_or_else(|| format!("Peer-{}", client_session.client_id))
                            };
                            let peer_hash = if client_session.media_hash != [0u8; 32] {
                                Some(client_session.media_hash)
                            } else {
                                None
                            };
                            members.push(RoomMember::with_media_and_hash(
                                name,
                                false,
                                false,
                                client_session.rtt_ms as f64,
                                if client_session.has_media && !client_session.filename.is_empty() {
                                    Some(client_session.filename.clone())
                                } else {
                                    None
                                },
                                if client_session.has_media {
                                    Some(client_session.duration_ms)
                                } else {
                                    None
                                },
                                if client_session.has_media {
                                    Some(client_session.file_size_bytes)
                                } else {
                                    None
                                },
                                client_session.is_user_ready
                                    && !host_peers_awaiting_new_file_ready.contains(addr),
                                peer_hash,
                            ));
                        }
                    }
                    let _ = event_tx.send(UiEvent::RoomMembersUpdated(members));
                }

                // Surface live barrier countdown & peer buffering telemetry to SidebarState
                let barrier_countdown = server
                    .barrier_countdown(server.current_server_wall_ms())
                    .map(|c| (c.eta_ms, c.ready_count, c.total_peers));
                let buffering_peers: Vec<String> = server
                    .buffering_peers()
                    .into_iter()
                    .map(|(_, name)| name)
                    .collect();
                let barrier_active = barrier_countdown.is_some();
                let should_emit_telemetry = buffering_peers != last_sent_buffering_peers
                    || barrier_active != last_sent_barrier_active
                    || (barrier_active
                        && now.duration_since(last_barrier_telemetry_sent)
                            >= Duration::from_millis(100));
                if should_emit_telemetry {
                    last_barrier_telemetry_sent = now;
                    last_sent_barrier_active = barrier_active;
                    last_sent_buffering_peers = buffering_peers.clone();
                    let _ = event_tx.send(UiEvent::WatchPartyTelemetryUpdated {
                        barrier_countdown,
                        buffering_peers,
                    });
                }
            }
            WatchPartyRole::Client {
                client,
                _room: room_name,
                local_username,
                host_username,
                last_probe_sent,
                last_member_update,
                last_peer_count,
                _crypto: crypto,
                initial_sync_locked,
                last_pll_update,
            } => {
                // Poll incoming UDP datagrams and advance reliable ControlAck retransmissions.
                while let Ok(Some(_)) = client.poll_and_process() {
                    did_work = true;
                }
                client.tick_control_retransmits_at(Instant::now());

                // Drain departed peers reported by host Bye/RoomState
                let _ = client.poll_departed_peers();

                // Process WP3 client connection state machine events & host moderation notices
                let now_conn = Instant::now();
                let mut reset_party_to_none = false;
                let mut moderation_disconnect_announced = false;

                for notice in client.poll_moderation_notices() {
                    did_work = true;
                    let mod_wall_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let mod_media_ms = clock.current_pts(now_conn).max(0.0) as u64;
                    match notice.action {
                        ModerationAction::RoomLocked => {
                            if !last_emitted_room_locked {
                                last_emitted_room_locked = true;
                                let _ = event_tx.send(UiEvent::RoomLockChanged(true));
                            }
                            let msg = "🔐 Host locked the room against new joiners";
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: msg.to_string(),
                                timestamp: now_conn,
                            });
                            let rec =
                                RoomAnnouncement::create_record(mod_wall_ms, mod_media_ms, msg);
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                        }
                        ModerationAction::RoomUnlocked => {
                            if last_emitted_room_locked {
                                last_emitted_room_locked = false;
                                let _ = event_tx.send(UiEvent::RoomLockChanged(false));
                            }
                            let msg = "🔓 Host unlocked the room";
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: msg.to_string(),
                                timestamp: now_conn,
                            });
                            let rec =
                                RoomAnnouncement::create_record(mod_wall_ms, mod_media_ms, msg);
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                        }
                        ModerationAction::Kicked => {
                            let reason_trim = notice.reason.trim();
                            let msg = if reason_trim.is_empty() {
                                "👢 You were kicked from the room by the host.".to_string()
                            } else {
                                format!("👢 You were kicked by the host: {reason_trim}")
                            };
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: msg.clone(),
                                timestamp: now_conn,
                            });
                            let rec =
                                RoomAnnouncement::create_record(mod_wall_ms, mod_media_ms, &msg);
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            let _ = event_tx.send(UiEvent::PartyConnectionState {
                                state: PartyConnectionState::Closed,
                            });
                            moderation_disconnect_announced = true;
                            reset_party_to_none = true;
                        }
                        ModerationAction::Banned => {
                            let reason_trim = notice.reason.trim();
                            let msg = if reason_trim.is_empty() {
                                "🔨 You were banned from the room by the host.".to_string()
                            } else {
                                format!("🔨 You were banned by the host: {reason_trim}")
                            };
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: msg.clone(),
                                timestamp: now_conn,
                            });
                            let rec =
                                RoomAnnouncement::create_record(mod_wall_ms, mod_media_ms, &msg);
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            let _ = event_tx.send(UiEvent::PartyConnectionState {
                                state: PartyConnectionState::Failed {
                                    reason: PartyFailReason::Banned,
                                },
                            });
                            moderation_disconnect_announced = true;
                            reset_party_to_none = true;
                        }
                    }
                }
                struct PendingHostPromotion {
                    client_local_port: Option<u16>,
                    fallback_host_port: u16,
                    room_name: String,
                    local_username: String,
                    crypto: Option<Arc<RoomCryptoSession>>,
                    timeline: MigrationTimelineSnapshot,
                    now_conn: Instant,
                    current_pts: u64,
                    relay_route: Option<(SocketAddr, [u8; 16])>,
                    relay_active: bool,
                    relay_addr_raw: Option<String>,
                }
                let mut pending_host_promotion: Option<PendingHostPromotion> = None;
                for ev in client.poll_connection_events() {
                    match ev {
                        ConnectionEvent::StateChanged(ClientConnectionState::Connecting) => {
                            let _ = event_tx.send(UiEvent::PartyConnectionState {
                                state: PartyConnectionState::Connecting,
                            });
                        }
                        ConnectionEvent::StateChanged(ClientConnectionState::Connected) => {
                            let _ = event_tx.send(UiEvent::PartyConnectionState {
                                state: PartyConnectionState::Connected,
                            });
                            if !client_initial_connected_announced {
                                client_initial_connected_announced = true;
                                let wall_ms = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0);
                                let current_pts = clock.current_pts(now_conn).max(0.0) as u64;
                                let dur_ms = session.as_ref().map(|s| s.duration_ms);
                                let _ = client.send_peer_status_with_hash(
                                    session.is_some(),
                                    local_ready,
                                    dur_ms.unwrap_or(0),
                                    current_file_size,
                                    local_username,
                                    current_file_name.as_deref().unwrap_or(""),
                                    current_media_hash,
                                );
                                let _ = client.send_ntp_probe();
                                let _ = client.request_sync_snapshot();
                                let join_rec = ChatRecord::new_text(
                                    wall_ms,
                                    current_pts,
                                    [0u8; 16],
                                    local_username.clone(),
                                    &format!("👋 Joined room '{}'", room_name),
                                );
                                let _ = client.send_chat_message_with_pts(
                                    &join_rec.to_network_bytes(),
                                    current_pts,
                                );
                                let enc_notice = if crypto.is_some() {
                                    " [E2E Encrypted 🔒]"
                                } else {
                                    ""
                                };
                                let rec = ChatRecord::new_text(
                                    wall_ms,
                                    current_pts,
                                    [0u8; 16],
                                    "System".to_string(),
                                    &format!(
                                        "🔗 Connected to {} (Room '{}'{})",
                                        client_connect_addr, room_name, enc_notice
                                    ),
                                );
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            }
                        }
                        ConnectionEvent::LegacyHostFallback => {
                            let wall_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);
                            let rec = ChatRecord::new_text(
                                wall_ms,
                                clock.current_pts(now_conn).max(0.0) as u64,
                                [0u8; 16],
                                "System".to_string(),
                                "ℹ️ Legacy v0.4 host detected; connected in compatibility mode.",
                            );
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                        }
                        ConnectionEvent::StateChanged(ClientConnectionState::Reconnecting {
                            attempt,
                        }) => {
                            if let Some(ref mut racer) = direct_relay_racer {
                                if !client.is_relay_active() {
                                    let kind = if client.host_addr().is_ipv6() {
                                        PathKind::DirectV6
                                    } else {
                                        PathKind::DirectV4
                                    };
                                    racer.record_miss(kind);
                                }
                            }
                            speed = 1.0;
                            clock.reanchor(now_conn, speed);
                            let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                            let _ = event_tx.send(UiEvent::PartyConnectionState {
                                state: PartyConnectionState::Reconnecting { attempt },
                            });
                        }
                        ConnectionEvent::Rejoined { .. } => {
                            let dur_ms = session.as_ref().map(|s| s.duration_ms);
                            let _ = client.send_peer_status_with_hash(
                                session.is_some(),
                                local_ready,
                                dur_ms.unwrap_or(0),
                                current_file_size,
                                local_username,
                                current_file_name.as_deref().unwrap_or(""),
                                current_media_hash,
                            );
                            let _ = client.send_ntp_probe();
                            let _ = client.request_sync_snapshot();
                            let wall_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);
                            let rec = ChatRecord::new_text(
                                wall_ms,
                                clock.current_pts(now_conn).max(0.0) as u64,
                                [0u8; 16],
                                "System".to_string(),
                                "🔄 Rejoined watch-party room.",
                            );
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                        }
                        ConnectionEvent::StateChanged(ClientConnectionState::Failed(r)) => {
                            if r == ConnectFailReason::HostLost {
                                let current_pts = clock.current_pts(now_conn).max(0.0) as u64;
                                let timeline = MigrationTimelineSnapshot {
                                    ref_media_pts_ms: current_pts,
                                    target_speed: speed,
                                    is_paused: !clock.is_playing(),
                                    last_room_sequence: client
                                        .latest_room_state()
                                        .map(|rs| rs.seq)
                                        .unwrap_or(0),
                                };
                                let local_nat_mapping =
                                    match cached_local_nat_mapping.load(Ordering::Acquire) {
                                        1 => NatMapping::Open,
                                        2 => NatMapping::EndpointIndependent,
                                        3 => NatMapping::Symmetric,
                                        _ => NatMapping::Unknown,
                                    };
                                match evaluate_host_lost_migration_with_metrics(
                                    client.client_id(),
                                    local_username,
                                    client.local_addr().ok(),
                                    session.is_some(),
                                    client.median_rtt_ms(),
                                    local_nat_mapping,
                                    client.peer_statuses(),
                                    client.host_epoch(),
                                    timeline,
                                ) {
                                    HostLostDecision::PromoteToHost { timeline, .. } => {
                                        // Defer HostServer::bind until after the client socket
                                        // (`party_role`, `nat_mux`, `nat_keepalive`) is dropped so
                                        // we can reuse the client's exact local UDP port (matching
                                        // peers' `observed_addr`).
                                        pending_host_promotion = Some(PendingHostPromotion {
                                            client_local_port: client
                                                .local_addr()
                                                .ok()
                                                .map(|a| a.port()),
                                            fallback_host_port: client.host_addr().port(),
                                            room_name: room_name.clone(),
                                            local_username: local_username.clone(),
                                            crypto: crypto.clone(),
                                            timeline,
                                            now_conn,
                                            current_pts,
                                            relay_route: nat_mux.as_ref().and_then(|m| m.relay()),
                                            relay_active: client.is_relay_active(),
                                            relay_addr_raw: active_relay_addr.clone(),
                                        });
                                        break;
                                    }
                                    HostLostDecision::ReconnectToNewHost {
                                        new_host_addr,
                                        new_host_name,
                                    } => {
                                        client.migrate_host(new_host_addr);
                                        *host_username = new_host_name.clone();
                                        client_connect_addr = new_host_addr.to_string();
                                        client_initial_connected_announced = false;
                                        *initial_sync_locked = false;
                                        nat_keepalive = nat_mux.as_ref().map(|mux| {
                                            mux.start_keepalive(new_host_addr, KEEPALIVE_INTERVAL)
                                        });
                                        let msg = format!(
                                            "🔄 Host lost — reconnecting to new host {new_host_name} ({new_host_addr})..."
                                        );
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.clone(),
                                            timestamp: now_conn,
                                        });
                                        let wall_ms = SystemTime::now()
                                            .duration_since(UNIX_EPOCH)
                                            .map(|d| d.as_millis() as u64)
                                            .unwrap_or(0);
                                        let rec = ChatRecord::new_text(
                                            wall_ms,
                                            current_pts,
                                            [0u8; 16],
                                            "System".to_string(),
                                            &msg,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                        let _ = event_tx.send(UiEvent::PartyConnectionState {
                                            state: PartyConnectionState::Connecting,
                                        });
                                    }
                                    HostLostDecision::FallbackToSolo { reason_message } => {
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: reason_message.clone(),
                                            timestamp: now_conn,
                                        });
                                        let wall_ms = SystemTime::now()
                                            .duration_since(UNIX_EPOCH)
                                            .map(|d| d.as_millis() as u64)
                                            .unwrap_or(0);
                                        let rec = ChatRecord::new_text(
                                            wall_ms,
                                            current_pts,
                                            [0u8; 16],
                                            "System".to_string(),
                                            &reason_message,
                                        );
                                        let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                        let _ = event_tx.send(UiEvent::PartyConnectionState {
                                            state: PartyConnectionState::Failed {
                                                reason: PartyFailReason::HostLost,
                                            },
                                        });
                                        reset_party_to_none = true;
                                    }
                                }
                            } else if r == ConnectFailReason::Timeout
                                && !client.is_relay_active()
                                && nat_mux.as_ref().and_then(|m| m.relay()).is_some()
                            {
                                // Transparent automatic fallback to SVREL1 encrypted UDP relay
                                // when direct UDP handshake times out (e.g. Symmetric NAT / CGNAT).
                                client.set_relay_active(true);
                                if let Some(mux) = nat_mux.as_ref() {
                                    let _ = mux.send_relay_register();
                                    last_relay_register_sent = now_conn;
                                }
                                client.begin_join(local_username);
                                let msg =
                                    "🔄 Direct UDP timed out — falling back to encrypted UDP relay";
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: msg.to_string(),
                                    timestamp: now_conn,
                                });
                                let wall_ms = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0);
                                let rec = ChatRecord::new_text(
                                    wall_ms,
                                    clock.current_pts(now_conn).max(0.0) as u64,
                                    [0u8; 16],
                                    "System".to_string(),
                                    msg,
                                );
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                let _ = event_tx.send(UiEvent::PartyConnectionState {
                                    state: PartyConnectionState::Connecting,
                                });
                            } else {
                                let reason = match r {
                                    ConnectFailReason::Banned => PartyFailReason::Banned,
                                    ConnectFailReason::RoomLocked => PartyFailReason::RoomLocked,
                                    ConnectFailReason::Timeout => match client.last_hello_reject_status() {
                                        Some(HelloStatus::Banned) => PartyFailReason::Banned,
                                        Some(HelloStatus::RoomLocked) => PartyFailReason::RoomLocked,
                                        _ => PartyFailReason::HandshakeTimeout,
                                    },
                                    ConnectFailReason::AuthFailed => PartyFailReason::AuthFailed,
                                    ConnectFailReason::HostFull => PartyFailReason::HostFull,
                                    ConnectFailReason::VersionUnsupported => {
                                        match client.last_hello_reject_status() {
                                            Some(HelloStatus::Banned) => PartyFailReason::Banned,
                                            Some(HelloStatus::RoomLocked) => PartyFailReason::RoomLocked,
                                            _ => PartyFailReason::VersionUnsupported,
                                        }
                                    }
                                    ConnectFailReason::HostLost => PartyFailReason::HostLost,
                                };
                                let fail_msg = format!("Watch party failed: {reason}");
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: fail_msg.clone(),
                                    timestamp: now_conn,
                                });
                                if matches!(
                                    reason,
                                    PartyFailReason::Banned | PartyFailReason::RoomLocked
                                ) {
                                    let wall_ms = SystemTime::now()
                                        .duration_since(UNIX_EPOCH)
                                        .map(|d| d.as_millis() as u64)
                                        .unwrap_or(0);
                                    let rec = RoomAnnouncement::create_record(
                                        wall_ms,
                                        clock.current_pts(now_conn).max(0.0) as u64,
                                        &fail_msg,
                                    );
                                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                }
                                let _ = event_tx.send(UiEvent::PartyConnectionState {
                                    state: PartyConnectionState::Failed { reason },
                                });
                                reset_party_to_none = true;
                            }
                        }
                        ConnectionEvent::StateChanged(ClientConnectionState::Closed(
                            close_reason,
                        )) => {
                            if !moderation_disconnect_announced {
                                match close_reason {
                                    CloseReason::Kicked => {
                                        let msg = "👢 You were kicked from the room by the host.";
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.to_string(),
                                            timestamp: now_conn,
                                        });
                                        let _ = event_tx.send(UiEvent::PartyConnectionState {
                                            state: PartyConnectionState::Closed,
                                        });
                                    }
                                    CloseReason::Banned => {
                                        let msg = "🔨 You were banned from the room by the host.";
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: msg.to_string(),
                                            timestamp: now_conn,
                                        });
                                        let _ = event_tx.send(UiEvent::PartyConnectionState {
                                            state: PartyConnectionState::Failed {
                                                reason: PartyFailReason::Banned,
                                            },
                                        });
                                    }
                                    CloseReason::HostClosed | CloseReason::LocalLeave => {
                                        let _ = event_tx.send(UiEvent::HudNotification {
                                            text: "Host closed the room".to_string(),
                                            timestamp: now_conn,
                                        });
                                        let _ = event_tx.send(UiEvent::PartyConnectionState {
                                            state: PartyConnectionState::Closed,
                                        });
                                    }
                                }
                            }
                            reset_party_to_none = true;
                        }
                        ConnectionEvent::StateChanged(ClientConnectionState::Idle) => {}
                    }
                }
                // Check for voluntary HostHandoff (`0x0C`) broadcast by outgoing host
                if pending_host_promotion.is_none() && !reset_party_to_none {
                    if let Some(handoff) = client.poll_host_handoff() {
                        // Validate outgoing host_epoch to prevent stale or spoofed handoffs.
                        if client
                            .host_epoch()
                            .is_some_and(|expected| handoff.host_epoch == expected)
                        {
                            did_work = true;
                            let handoff_speed =
                                (handoff.target_speed_q16 as f64 / 65536.0).clamp(0.2, 4.0);
                            let timeline = MigrationTimelineSnapshot {
                                ref_media_pts_ms: handoff.ref_media_pts_ms,
                                target_speed: handoff_speed,
                                is_paused: handoff.is_paused,
                                last_room_sequence: handoff.room_sequence,
                            };
                            if handoff.target_client_id == client.client_id() {
                                pending_host_promotion = Some(PendingHostPromotion {
                                    client_local_port: client.local_addr().ok().map(|a| a.port()),
                                    fallback_host_port: handoff.target_addr.port(),
                                    room_name: room_name.clone(),
                                    local_username: local_username.clone(),
                                    crypto: crypto.clone(),
                                    timeline,
                                    now_conn,
                                    current_pts: handoff.ref_media_pts_ms,
                                    relay_route: nat_mux.as_ref().and_then(|m| m.relay()),
                                    relay_active: client.is_relay_active(),
                                    relay_addr_raw: active_relay_addr.clone(),
                                });
                            } else {
                                let new_host_name = client
                                    .peer_statuses()
                                    .get(&handoff.target_client_id)
                                    .map(|s| s.username.clone())
                                    .filter(|n| !n.is_empty())
                                    .unwrap_or_else(|| {
                                        format!("Peer #{}", handoff.target_client_id)
                                    });
                                client.migrate_host(handoff.target_addr);
                                *host_username = new_host_name.clone();
                                client_connect_addr = handoff.target_addr.to_string();
                                client_initial_connected_announced = false;
                                *initial_sync_locked = false;
                                nat_keepalive = nat_mux.as_ref().map(|mux| {
                                    mux.start_keepalive(handoff.target_addr, KEEPALIVE_INTERVAL)
                                });
                                let msg = format!(
                                    "👑 Host transferred to {new_host_name} ({}) — reconnecting...",
                                    handoff.target_addr
                                );
                                let _ = event_tx.send(UiEvent::HudNotification {
                                    text: msg.clone(),
                                    timestamp: now_conn,
                                });
                                let wall_ms = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0);
                                let rec = ChatRecord::new_text(
                                    wall_ms,
                                    handoff.ref_media_pts_ms,
                                    [0u8; 16],
                                    "System".to_string(),
                                    &msg,
                                );
                                let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                                let _ = event_tx.send(UiEvent::PartyConnectionState {
                                    state: PartyConnectionState::Connecting,
                                });
                            }
                        }
                    }
                }
                if let Some(promo) = pending_host_promotion {
                    // Drop the departing client socket, keepalive, and NAT mux FIRST so the
                    // client's local UDP port is immediately reusable by `HostServer::bind`.
                    nat_keepalive = None;
                    nat_mux = None;
                    party_role = WatchPartyRole::None;
                    host_peers_awaiting_new_file_ready.clear();

                    match bind_promoted_host_server(
                        promo.client_local_port,
                        promo.fallback_host_port,
                    ) {
                        Ok(mut server) => {
                            let bound_port = server
                                .local_addr()
                                .map(|a| a.port())
                                .unwrap_or_else(|_| {
                                    promo.client_local_port.unwrap_or(promo.fallback_host_port)
                                });
                            server.set_crypto(promo.crypto.clone());
                            server.seed_from_migration(&promo.timeline);
                            if let Some(ref playlist) = cached_shared_playlist {
                                server.set_shared_playlist(Some(playlist.clone()));
                            }
                            if let Some(ref poll) = last_announced_poll_state {
                                server.set_active_poll(Some(poll.clone()));
                            }
                            if let Ok(mux) = NatMux::from_socket(server.socket()) {
                                server.set_datagram_interceptor(Some(Box::new(mux.interceptor())));
                                nat_mux = Some(mux);
                            }
                            // Spawn background UPnP port mapping on the promoted host's bound port.
                            let upnp_rx = Some(spawn_upnp_mapping(bound_port));
                            // Restore nominal speed (clearing any active client PLL micro-speed).
                            clock.reanchor(promo.now_conn, speed);
                            let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));

                            let dur_ms = session.as_ref().map(|s| s.duration_ms);
                            server.set_host_peer_status(PeerStatusPayload::with_hash(
                                0,
                                session.is_some(),
                                local_ready,
                                dur_ms.unwrap_or(0),
                                current_file_size,
                                promo.local_username.clone(),
                                current_file_name.clone().unwrap_or_default(),
                                current_media_hash,
                            ));
                            let _ = event_tx.send(UiEvent::RoomMembersUpdated(vec![
                                RoomMember::with_media(
                                    promo.local_username.clone(),
                                    true,
                                    true,
                                    0.0,
                                    current_file_name.clone(),
                                    dur_ms,
                                    if session.is_some() {
                                        Some(current_file_size)
                                    } else {
                                        None
                                    },
                                    local_ready,
                                ),
                            ]));
                            last_emitted_host_locked = false;
                            let _ = event_tx.send(UiEvent::HostLockChanged(false));
                            last_emitted_room_locked = false;
                            let _ = event_tx.send(UiEvent::RoomLockChanged(false));
                            let _ = event_tx.send(UiEvent::PartyConnectionState {
                                state: PartyConnectionState::Connected,
                            });
                            let promo_msg = "👑 Promoted to room host";
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: promo_msg.to_string(),
                                timestamp: promo.now_conn,
                            });
                            let wall_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);
                            let rec = ChatRecord::new_text(
                                wall_ms,
                                promo.current_pts,
                                [0u8; 16],
                                "System".to_string(),
                                promo_msg,
                            );
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));

                            let room_for_relay = promo.room_name.clone();
                            party_role = WatchPartyRole::Host {
                                server,
                                _room: promo.room_name,
                                local_username: promo.local_username,
                                client_names: HashMap::new(),
                                last_state_broadcast: promo.now_conn,
                                last_member_update: promo.now_conn,
                                last_peer_count: 0,
                                last_probe_sent: promo.now_conn,
                                upnp_rx,
                                upnp_guard: None,
                                last_upnp_error: None,
                                last_upnp_poll: promo.now_conn,
                                upnp_port: bound_port,
                                _crypto: promo.crypto,
                                pending_commit_unpause_ms: None,
                                barrier_committed: false,
                                room_sequence: 1u64
                                    .max(promo.timeline.last_room_sequence.saturating_add(1)),
                                lan_announcer: LanRoomAnnouncer::new().ok(),
                            };
                            active_relay_room = Some(room_for_relay.clone());
                            active_relay_addr = promo.relay_addr_raw.clone();
                            if let Some((relay_sock, room_token)) = promo.relay_route {
                                apply_resolved_relay(
                                    relay_sock,
                                    room_token,
                                    &nat_mux,
                                    &party_role,
                                    &mut last_relay_register_sent,
                                );
                                if promo.relay_active {
                                    if let WatchPartyRole::Host { ref mut server, .. } = party_role
                                    {
                                        server.set_relay_active(true);
                                    }
                                }
                            } else if promo.relay_addr_raw.is_some() {
                                let _ = schedule_relay_configuration(
                                    promo.relay_addr_raw.as_deref(),
                                    &room_for_relay,
                                    active_relay_secret.as_deref(),
                                    &nat_mux,
                                    &party_role,
                                    &mut relay_dns_gen,
                                    &mut relay_dns_in_flight,
                                    &relay_dns_tx,
                                    &mut last_relay_register_sent,
                                );
                            }
                            direct_relay_racer = None;
                            gate_blocked = false;
                            auto_paused_for_buffering = false;
                            if last_sent_barrier_active || !last_sent_buffering_peers.is_empty() {
                                last_sent_barrier_active = false;
                                last_sent_buffering_peers.clear();
                                let _ = event_tx.send(UiEvent::WatchPartyTelemetryUpdated {
                                    barrier_countdown: None,
                                    buffering_peers: Vec::new(),
                                });
                            }
                            broadcast_local_peer_status(
                                session.is_some(),
                                local_ready,
                                dur_ms.unwrap_or(0),
                                current_file_size,
                                current_file_name.as_deref().unwrap_or(""),
                                current_media_hash,
                                &mut party_role,
                            );
                            continue;
                        }
                        Err(bind_err) => {
                            let msg = format!(
                                "Host lost — host promotion failed ({bind_err}); returned to solo playback."
                            );
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: msg.clone(),
                                timestamp: promo.now_conn,
                            });
                            let wall_ms = SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0);
                            let rec = ChatRecord::new_text(
                                wall_ms,
                                promo.current_pts,
                                [0u8; 16],
                                "System".to_string(),
                                &msg,
                            );
                            let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                            let _ = event_tx.send(UiEvent::PartyConnectionState {
                                state: PartyConnectionState::Failed {
                                    reason: PartyFailReason::HostLost,
                                },
                            });
                            // Restore nominal playback speed and solo UI state.
                            let disconnect_now = Instant::now();
                            clock.reanchor(disconnect_now, speed);
                            let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                            if last_sent_barrier_active || !last_sent_buffering_peers.is_empty() {
                                last_sent_barrier_active = false;
                                last_sent_buffering_peers.clear();
                                let _ = event_tx.send(UiEvent::WatchPartyTelemetryUpdated {
                                    barrier_countdown: None,
                                    buffering_peers: Vec::new(),
                                });
                            }
                            resume_tracker.set_in_party(false);
                            gate_blocked = false;
                            auto_paused_for_buffering = false;
                            let local_name =
                                std::env::var("USER").unwrap_or_else(|_| "You".to_string());
                            let dur_ms = session.as_ref().map(|s| s.duration_ms);
                            let _ = event_tx.send(UiEvent::RoomMembersUpdated(vec![
                                RoomMember::with_media(
                                    local_name,
                                    true,
                                    false,
                                    0.0,
                                    current_file_name.clone(),
                                    dur_ms,
                                    if session.is_some() {
                                        Some(current_file_size)
                                    } else {
                                        None
                                    },
                                    local_ready,
                                ),
                            ]));
                            continue;
                        }
                    }
                }
                if reset_party_to_none {
                    party_role = WatchPartyRole::None;
                    host_peers_awaiting_new_file_ready.clear();
                    nat_keepalive = None;
                    nat_mux = None;
                    pending_relay_addr = None;
                    active_relay_addr = None;
                    active_relay_room = None;
                    active_relay_secret = None;
                    direct_relay_racer = None;
                    cached_shared_playlist = None;
                    last_announced_poll_state = None;
                    relay_dns_gen = relay_dns_gen.wrapping_add(1);
                    relay_dns_in_flight = false;
                    relay_fallback_requested.store(false, Ordering::Release);
                    last_emitted_host_locked = false;
                    let _ = event_tx.send(UiEvent::HostLockChanged(false));
                    last_emitted_room_locked = false;
                    let _ = event_tx.send(UiEvent::RoomLockChanged(false));
                    let _ = event_tx.send(UiEvent::SharedPlaylistUpdated(Vec::new()));
                    // Restore nominal playback speed (clears any active client PLL micro-speed like 1.035x).
                    let disconnect_now = Instant::now();
                    clock.reanchor(disconnect_now, speed);
                    let _ = audio_tx.send(AudioWorkerCommand::SetSpeed(speed));
                    if last_sent_barrier_active || !last_sent_buffering_peers.is_empty() {
                        last_sent_barrier_active = false;
                        last_sent_buffering_peers.clear();
                        let _ = event_tx.send(UiEvent::WatchPartyTelemetryUpdated {
                            barrier_countdown: None,
                            buffering_peers: Vec::new(),
                        });
                    }
                    resume_tracker.set_in_party(false);
                    gate_blocked = false;
                    auto_paused_for_buffering = false;
                    let local_name = std::env::var("USER").unwrap_or_else(|_| "You".to_string());
                    let dur_ms = session.as_ref().map(|s| s.duration_ms);
                    let _ = event_tx.send(UiEvent::RoomMembersUpdated(vec![RoomMember::with_media(
                        local_name,
                        true,
                        false,
                        0.0,
                        current_file_name.clone(),
                        dur_ms,
                        if session.is_some() {
                            Some(current_file_size)
                        } else {
                            None
                        },
                        local_ready,
                    )]));
                    continue;
                }

                // Process pending chat messages (deduplicating UDP retransmits via ChatDeduplicator)
                let chat_msgs = client.poll_chat_messages();
                for msg in chat_msgs {
                    let rec = ChatRecord::from_chat_message(&msg);
                    if matches!(chat_store.append_deduplicated(&rec, &mut chat_dedup), Ok(None)) {
                        continue;
                    }
                    let is_bookmark = rec.is_bookmark();
                    let body = String::from_utf8_lossy(&rec.payload);
                    let trimmed = body.trim();
                    let poll_payload = if trimmed.starts_with("/poll")
                        || parse_vote_command(trimmed).is_some()
                    {
                        let sender_id = if rec.sender_id == [0u8; 16] {
                            derive_sender_id(&rec.sender_name)
                        } else {
                            rec.sender_id
                        };
                        chat_store
                            .dispatcher_mut()
                            .dispatch_for_sender(trimmed, Some(rec.media_timestamp_ms), sender_id)
                            .ok()
                            .and_then(|action| match action {
                                DispatchAction::Poll(poll) => {
                                    let is_closed =
                                        chat_store.dispatcher().is_active_poll_closed();
                                    Some(active_poll_to_payload(&poll, is_closed))
                                }
                                _ => None,
                            })
                    } else {
                        None
                    };
                    if *host_username == "Host" && rec.sender_name != *local_username {
                        *host_username = rec.sender_name.clone();
                    }
                    let tally_wall = rec.wall_timestamp_utc_ms;
                    let tally_media = rec.media_timestamp_ms;
                    let _ = event_tx.send(UiEvent::NewChatRecord(rec));
                    if is_bookmark {
                        let _ = event_tx.send(UiEvent::BookmarksUpdated(
                            chat_store.bookmarks_for_media(current_media_hash),
                        ));
                    }
                    if let Some(payload) = poll_payload {
                        if last_announced_poll_state.as_ref() != Some(&payload) {
                            last_announced_poll_state = Some(payload.clone());
                            let tally = format_poll_state_tally(&payload);
                            let tally_rec =
                                RoomAnnouncement::create_record(tally_wall, tally_media, &tally);
                            let _ = event_tx.send(UiEvent::NewChatRecord(tally_rec));
                        }
                    }
                }

                // Process authoritative PollState (`0x0B`) updates from Host (including late-joiner replay & `/poll close`)
                for poll_state in client.poll_poll_states() {
                    did_work = true;
                    let poll_now = Instant::now();
                    let poll_wall_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let poll_media_ms = clock.current_pts(poll_now).max(0.0) as u64;

                    let needs_seed = match chat_store.dispatcher().active_poll() {
                        Some(active) => {
                            active.question != poll_state.question
                                || active.options != poll_state.options
                        }
                        None => true,
                    };
                    if needs_seed && !poll_state.options.is_empty() {
                        let _ = chat_store.dispatcher_mut().dispatch_parsed(
                            &ParsedSlashCommand::Poll {
                                question: poll_state.question.clone(),
                                options: poll_state.options.clone(),
                            },
                            Some(poll_media_ms),
                        );
                    }
                    if poll_state.is_closed && !chat_store.dispatcher().is_active_poll_closed() {
                        let _ = chat_store.dispatcher_mut().close_poll();
                    }
                    if last_announced_poll_state.as_ref() != Some(&poll_state) {
                        last_announced_poll_state = Some(poll_state.clone());
                        let tally = format_poll_state_tally(&poll_state);
                        let tally_rec =
                            RoomAnnouncement::create_record(poll_wall_ms, poll_media_ms, &tally);
                        let _ = event_tx.send(UiEvent::NewChatRecord(tally_rec));
                        if poll_state.is_closed {
                            let _ = event_tx.send(UiEvent::HudNotification {
                                text: "🔒 Poll closed".to_string(),
                                timestamp: poll_now,
                            });
                        }
                    }
                }

                // Process pending reactions
                for reaction in client.poll_reactions() {
                    let _ = event_tx.send(UiEvent::FloatingReaction {
                        emoji: reaction.emoji,
                        username: reaction.username,
                    });
                }

                // Propagate Host DJ-lock & Room-lock state transitions to the sidebar UI.
                let host_locked_now = client.is_host_locked();
                if host_locked_now != last_emitted_host_locked {
                    last_emitted_host_locked = host_locked_now;
                    let _ = event_tx.send(UiEvent::HostLockChanged(host_locked_now));
                }
                let room_locked_now = client.is_room_locked();
                if room_locked_now != last_emitted_room_locked {
                    last_emitted_room_locked = room_locked_now;
                    let _ = event_tx.send(UiEvent::RoomLockChanged(room_locked_now));
                }

                // Process synchronized shared playlist queue (`0x0F`) updates from Host.
                for playlist in client.poll_playlist_states() {
                    did_work = true;
                    cached_shared_playlist = Some(playlist.clone());
                    let entries: Vec<(String, u64, bool)> = playlist
                        .items
                        .iter()
                        .map(|item| {
                            let found_locally = check_shared_playlist_item_local(
                                item,
                                current_media_hash,
                                current_file_name.as_deref(),
                                current_file_path.as_deref(),
                                &local_playlist_items,
                            );
                            (item.title.clone(), item.duration_ms, found_locally)
                        })
                        .collect();
                    let _ = event_tx.send(UiEvent::SharedPlaylistUpdated(entries));
                }

                let now = Instant::now();
                // Dynamic NTP probe cadence: 75ms startup burst -> 1000ms steady state
                if now.duration_since(*last_probe_sent) >= client.recommended_ntp_probe_interval() {
                    *last_probe_sent = now;
                    let _ = client.send_ntp_probe();
                }

                // Check two-phase barrier scheduled unpause instant
                if client.check_scheduled_unpause() {
                    if session.is_some() || force_play {
                        clock.set_state(now, PlaybackState::Playing);
                        let _ = audio_tx.send(AudioWorkerCommand::Resume);
                    } else {
                        clock.set_state(now, PlaybackState::Paused);
                        let _ = audio_tx.send(AudioWorkerCommand::Pause);
                    }
                    did_work = true;
                }

                // Synchronize playback timeline from host's RoomState
                if let Some(room_state) = client.latest_room_state().cloned() {
                    if client.scheduled_unpause_local_ms().is_some() {
                        // Armed in barrier prepare: stay paused and snap within <= 25ms before unpause
                        if clock.is_playing() {
                            clock.set_state(now, PlaybackState::Paused);
                            let _ = audio_tx.send(AudioWorkerCommand::Pause);
                        }
                        let clamped_ref_ms = match session.as_ref() {
                            Some(sess) => {
                                clamp_remote_seek_target(room_state.tau_ref_media_ms, sess.duration_ms)
                            }
                            None => room_state.tau_ref_media_ms,
                        };
                        let local_pts_ms = clock.current_pts(now).max(0.0) as u64;
                        let drift_ms =
                            (clamped_ref_ms as i64 - local_pts_ms as i64).unsigned_abs();
                        if drift_ms > 25 {
                            if let Some(ref mut sess) = session {
                                let already_at_eof = sess.eof_reached
                                    && sess.duration_ms > 0
                                    && room_state.tau_ref_media_ms >= sess.duration_ms
                                    && clamped_ref_ms >= local_pts_ms;
                                if !already_at_eof {
                                    video_ring_starved_since = None;
                                    is_video_buffering = false;
                                    perform_session_seek(
                                        sess,
                                        clamped_ref_ms,
                                        false,
                                        &clock,
                                        &mut video_sink,
                                        &audio_tx,
                                        &mut current_audio_generation,
                                        audio_delay_ms,
                                        subtitle_delay_ms,
                                        &event_tx,
                                        &exchange,
                                        &mut last_published_snapshot,
                                        Some(&command_rx),
                                        Some(&mut deferred_commands),
                                        Some(&running),
                                    );
                                }
                            } else {
                                clock.seek_to(clamped_ref_ms as f64, now);
                            }
                        }
                    } else {
                        let raw_target_pts_ms = compute_client_open_target_ms(client, &room_state);
                        let (target_pts_ms, past_shorter_cut_eof, sess_at_eof) =
                            match session.as_ref() {
                                Some(sess) => (
                                    clamp_remote_seek_target(raw_target_pts_ms, sess.duration_ms),
                                    sess.duration_ms > 0 && raw_target_pts_ms >= sess.duration_ms,
                                    sess.eof_reached,
                                ),
                                None => (raw_target_pts_ms, false, false),
                            };

                        // While session.is_none() (and !force_play), NEVER allow RoomState to set
                        // clock to Playing or send AudioWorkerCommand::Resume. Also keep a client
                        // with a shorter cut cleanly paused once Host has passed the client's EOF.
                        let allow_play =
                            (session.is_some() || force_play) && !past_shorter_cut_eof;

                        // Sync pause/play state without echoing back.
                        // Wait for at least one accepted NTP sample before unpausing on late join
                        // so initial playback does not flash ahead before clock calibration.
                        if (room_state.is_paused || !allow_play) && clock.is_playing() {
                            clock.set_state(now, PlaybackState::Paused);
                            let _ = audio_tx.send(AudioWorkerCommand::Pause);
                        } else if !room_state.is_paused
                            && allow_play
                            && client.ntp_accepted_count() >= 1
                            && !clock.is_playing()
                        {
                            clock.set_state(now, PlaybackState::Playing);
                            let _ = audio_tx.send(AudioWorkerCommand::Resume);
                        }

                        let local_pts_ms = clock.current_pts(now).max(0.0) as u64;
                        client.set_local_pts_ms(local_pts_ms);

                        let drift_ms =
                            (target_pts_ms as i64 - local_pts_ms as i64).unsigned_abs();

                        if client.ntp_accepted_count() >= 1 {
                            let already_clamped_at_eof = past_shorter_cut_eof
                                && sess_at_eof
                                && target_pts_ms >= local_pts_ms;
                            if !already_clamped_at_eof
                                && client.should_snap_immediately(
                                    drift_ms,
                                    clock.is_playing(),
                                    *initial_sync_locked,
                                )
                            {
                                let was_playing = clock.is_playing();
                                if let Some(ref mut sess) = session {
                                    video_ring_starved_since = None;
                                    is_video_buffering = false;
                                    perform_session_seek(
                                        sess,
                                        target_pts_ms,
                                        was_playing,
                                        &clock,
                                        &mut video_sink,
                                        &audio_tx,
                                        &mut current_audio_generation,
                                        audio_delay_ms,
                                        subtitle_delay_ms,
                                        &event_tx,
                                        &exchange,
                                        &mut last_published_snapshot,
                                        Some(&command_rx),
                                        Some(&mut deferred_commands),
                                        Some(&running),
                                    );
                                } else {
                                    clock.seek_to(target_pts_ms as f64, now);
                                }
                                if session.is_some() || force_play {
                                    *initial_sync_locked = true;
                                }
                            } else {
                                if session.is_some() || force_play {
                                    *initial_sync_locked = true;
                                }
                                if drift_ms > 15 && clock.is_playing() {
                                    // Zone 2: 5Hz gated micro-speed PLL steering
                                    if now.duration_since(*last_pll_update)
                                        >= Duration::from_millis(200)
                                    {
                                        let actual_dt = now
                                            .duration_since(*last_pll_update)
                                            .as_secs_f64()
                                            .clamp(0.05, 1.0);
                                        *last_pll_update = now;
                                        if let Some(corr) = client.update_pll(actual_dt) {
                                            let target_speed = room_state.r_target;
                                            let steered_speed = corr
                                                .speed_multiplier
                                                .clamp(target_speed * 0.96, target_speed * 1.04);
                                            clock.reanchor(now, steered_speed);
                                            let _ = audio_tx
                                                .send(AudioWorkerCommand::SetSpeed(steered_speed));
                                        }
                                    }
                                } else if drift_ms <= 15 && clock.is_playing() {
                                    // Zone 1: Deadband - restore target rate
                                    let target_speed = room_state.r_target;
                                    if (clock.speed() - target_speed).abs() > 1e-4 {
                                        speed = target_speed;
                                        clock.reanchor(now, target_speed);
                                        let _ = audio_tx
                                            .send(AudioWorkerCommand::SetSpeed(target_speed));
                                    }
                                }
                            }
                        }
                    }
                }

                // Drive DirectRelayRacer failover / direct-upgrade steering when both direct and
                // relay candidates are configured for this client session.
                if let Some(ref mut racer) = direct_relay_racer {
                    if client.ntp_accepted_count() > 0 {
                        let rtt = client.median_rtt_ms();
                        let kind = if client.is_relay_active() {
                            PathKind::Relay
                        } else if client.host_addr().is_ipv6() {
                            PathKind::DirectV6
                        } else {
                            PathKind::DirectV4
                        };
                        let _ = racer.record_rtt(kind, rtt, now);
                    }
                    match racer.tick(now) {
                        RacerAction::FallbackToRelay => {
                            if !client.is_relay_active()
                                && nat_mux.as_ref().and_then(|m| m.relay()).is_some()
                            {
                                client.set_relay_active(true);
                                if let Some(mux) = nat_mux.as_ref() {
                                    let _ = mux.send_relay_register();
                                    last_relay_register_sent = now;
                                }
                            }
                        }
                        RacerAction::ProbeDirect { .. } => {
                            let _ = client.send_ntp_probe();
                        }
                        RacerAction::UseDirect { .. } => {
                            if client.is_relay_active() {
                                client.set_relay_active(false);
                            }
                        }
                        RacerAction::None => {}
                    }
                }

                // Member list update (immediate on peer status arrival/change, otherwise ~2 Hz)
                let current_peer_count = client.peer_statuses().len();
                if current_peer_count != *last_peer_count
                    || now.duration_since(*last_member_update) >= Duration::from_millis(500)
                {
                    *last_peer_count = current_peer_count;
                    *last_member_update = now;
                    let local_dur = session.as_ref().map(|s| s.duration_ms);
                    let local_hash = if current_media_hash != [0u8; 32] {
                        Some(current_media_hash)
                    } else {
                        None
                    };
                    let mut members = vec![RoomMember::with_media_and_hash(
                        local_username.clone(),
                        true,
                        false,
                        0.0,
                        current_file_name.clone(),
                        local_dur,
                        if session.is_some() {
                            Some(current_file_size)
                        } else {
                            None
                        },
                        local_ready,
                        local_hash,
                    )];

                    let peer_stats = client.peer_statuses().clone();
                    if peer_stats.is_empty() {
                        // Host status not yet received; add placeholder
                        members.push(RoomMember::new(
                            host_username.clone(),
                            false,
                            true,
                            client.median_rtt_ms() as f64,
                        ));
                    } else {
                        for status in peer_stats.values() {
                            let is_host_peer = status.client_id == 0;
                            let rtt = if is_host_peer {
                                client.median_rtt_ms() as f64
                            } else {
                                0.0
                            };
                            let peer_hash = if status.media_hash != [0u8; 32] {
                                Some(status.media_hash)
                            } else {
                                None
                            };
                            members.push(RoomMember::with_media_and_hash(
                                status.username.clone(),
                                false,
                                is_host_peer,
                                rtt,
                                if status.has_media && !status.filename.is_empty() {
                                    Some(status.filename.clone())
                                } else {
                                    None
                                },
                                if status.has_media {
                                    Some(status.duration_ms)
                                } else {
                                    None
                                },
                                if status.has_media {
                                    Some(status.file_size_bytes)
                                } else {
                                    None
                                },
                                status.is_ready,
                                peer_hash,
                            ));
                        }
                    }
                    let _ = event_tx.send(UiEvent::RoomMembersUpdated(members));
                }

                // Surface client-side barrier unpause countdown to SidebarState
                let client_barrier = client.scheduled_unpause_local_ms().map(|target_ms| {
                    let eta_ms = target_ms.saturating_sub(client.current_local_wall_ms());
                    let total_peers = client.peer_statuses().len().saturating_add(1);
                    let ready_count = client
                        .peer_statuses()
                        .values()
                        .filter(|p| p.is_ready)
                        .count()
                        .saturating_add(usize::from(local_ready));
                    (eta_ms, ready_count, total_peers)
                });
                let client_barrier_active = client_barrier.is_some();
                if client_barrier_active != last_sent_barrier_active
                    || (client_barrier_active
                        && now.duration_since(last_barrier_telemetry_sent)
                            >= Duration::from_millis(100))
                {
                    last_barrier_telemetry_sent = now;
                    last_sent_barrier_active = client_barrier_active;
                    let _ = event_tx.send(UiEvent::WatchPartyTelemetryUpdated {
                        barrier_countdown: client_barrier,
                        buffering_peers: Vec::new(),
                    });
                }
            }
            WatchPartyRole::None => {}
        }

        // 4. Publish atomic telemetry snapshot to UI (~40 Hz)
        let now = Instant::now();
        if now.duration_since(last_snapshot_instant) >= Duration::from_millis(25) {
            last_snapshot_instant = now;
            let mut current_pts_ms = clock.current_pts(now);
            let dur_ms = session.as_ref().map(|s| s.duration_ms).unwrap_or(0);
            let mut is_playing = clock.is_playing();

            // EOF handling: wait for buffered video frames to drain (and for duration_ms == 0
            // audio-only files, wait for queued audio_sink frames up to last_demuxed_audio_pts_ms
            // to drain), never trigger PlaybackEofReached on live streams, and prevent
            // WatchPartyRole::Client from independently looping or advancing the playlist.
            let (demux_eof, has_video_track, video_drained, audio_only_drained, is_live_session) =
                match session.as_ref() {
                    Some(s) => {
                        let audio_drained = s.video_track_id.is_some()
                            || s.duration_ms > 0
                            || s.last_demuxed_audio_pts_ms.is_none_or(|last_pts| {
                                let effective_last =
                                    (last_pts as i64 + audio_delay_ms).max(0) as f64;
                                current_pts_ms >= effective_last + 50.0
                            });
                        (
                            s.eof_reached,
                            s.video_track_id.is_some(),
                            video_sink.is_empty()
                                && s.pending_video_packets.is_empty()
                                && s.unsent_video_packet.is_none()
                                && s.pending_raw_video_packets.is_empty()
                                && s.unsent_raw_video_packet.is_none(),
                            audio_drained,
                            s.is_live_stream,
                        )
                    }
                    None => (false, false, true, true, false),
                };
            if session.is_some()
                && !is_live_session
                && audio_only_drained
                && is_playback_eof_reached(
                    dur_ms,
                    current_pts_ms,
                    demux_eof,
                    has_video_track,
                    video_drained,
                    video_sink.has_overflow(),
                )
            {
                let is_party_client = matches!(party_role, WatchPartyRole::Client { .. });
                match resolve_eof_action(is_party_client, is_loop_enabled) {
                    EofAction::LoopToStart => {
                        if let Some(ref mut sess) = session {
                            video_ring_starved_since = None;
                            is_video_buffering = false;
                            perform_session_seek(
                                sess,
                                0,
                                is_playing,
                                &clock,
                                &mut video_sink,
                                &audio_tx,
                                &mut current_audio_generation,
                                audio_delay_ms,
                                subtitle_delay_ms,
                                &event_tx,
                                &exchange,
                                &mut last_published_snapshot,
                                Some(&command_rx),
                                Some(&mut deferred_commands),
                                Some(&running),
                            );
                        } else {
                            clock.seek_to(0.0, now);
                        }
                        current_pts_ms = 0.0;
                        if let WatchPartyRole::Host {
                            server,
                            room_sequence,
                            ..
                        } = &mut party_role
                        {
                            server.set_media_state(0, speed, false);
                            broadcast_host_room_state(server, room_sequence);
                        }
                    }
                    EofAction::PauseAndNotifyUi | EofAction::PauseOnlyForPartyClient => {
                        let eof_pos_ms = if dur_ms > 0 {
                            current_pts_ms = dur_ms as f64;
                            dur_ms
                        } else {
                            current_pts_ms.max(0.0) as u64
                        };
                        if is_playing {
                            // Attempt seamless solo gapless transition if a preloaded next track is
                            // ready and its audio `(sample_rate, channels)` matches the current track:
                            // swap `session` in-place WITHOUT `AudioWorkerCommand::Reset` or CPAL flush.
                            let cur_fmt = session
                                .as_ref()
                                .and_then(|s| s.expected_audio_output_format())
                                .or_else(|| {
                                    (last_audio_format.0 > 0 && last_audio_format.1 > 0)
                                        .then_some(last_audio_format)
                                });
                            let can_gapless = matches!(party_role, WatchPartyRole::None)
                                && preload_state.ready.as_ref().is_some_and(|pre| {
                                    audio_formats_match_for_gapless(cur_fmt, pre.audio_format)
                                });

                            if can_gapless {
                                if let Some(ReadyPreloadSession {
                                    path: next_path,
                                    session: mut next_sess,
                                    audio_format: next_fmt,
                                }) = preload_state.ready.take()
                                {
                                    preload_state.requested_path = None;
                                    let eof_mem = current_file_memory(
                                        &session,
                                        audio_delay_ms,
                                        subtitle_delay_ms,
                                        &current_aspect,
                                    );
                                    resume_tracker.on_stop(
                                        eof_pos_ms,
                                        &eof_mem,
                                        true,
                                        worker_start.elapsed().as_millis() as u64,
                                    );

                                    let next_dur_ms = next_sess.duration_ms;
                                    let next_title = next_path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("media")
                                        .to_string();
                                    let next_size = std::fs::metadata(&next_path)
                                        .map(|m| m.len())
                                        .unwrap_or(0);
                                    let next_hash =
                                        MediaFingerprint::compute(&next_path, next_dur_ms)
                                            .map(|fp| fp.hash)
                                            .unwrap_or([0u8; 32]);
                                    if let Some(fmt) = next_fmt {
                                        last_audio_format = fmt;
                                    }

                                    current_file_path = Some(next_path.clone());
                                    current_file_name = Some(next_title.clone());
                                    current_file_size = next_size;
                                    current_media_hash = next_hash;
                                    current_file_key = FileKey::from_path(&next_path).ok();
                                    pts_hist.clear();
                                    video_ring_starved_since = None;
                                    is_video_buffering = false;
                                    auto_paused_for_buffering = false;
                                    last_emitted_secondary_cues.clear();
                                    video_sink.clear_overflow();
                                    video_sink.clear_bitmap_subtitle(&event_tx);

                                    let audio_tracks_info: Vec<String> = next_sess
                                        .available_audio_tracks
                                        .iter()
                                        .map(format_track_info)
                                        .collect();
                                    let subtitle_tracks_info: Vec<String> = next_sess
                                        .available_subtitle_tracks
                                        .iter()
                                        .map(|t| t.display_label())
                                        .collect();
                                    let ui_subtitle_tracks = to_ui_subtitle_tracks(
                                        &next_sess.available_subtitle_tracks,
                                    );
                                    let audio_items: Vec<
                                        syncverse_ui::gui::dialogs::AudioTrackItem,
                                    > = next_sess
                                        .available_audio_tracks
                                        .iter()
                                        .map(|t| syncverse_ui::gui::dialogs::AudioTrackItem {
                                            id: t.track_id,
                                            title: t
                                                .title
                                                .clone()
                                                .unwrap_or_else(|| format!("Track {}", t.track_id)),
                                            language: t.language.clone(),
                                            codec: t.codec_id.clone(),
                                            channels: t.channels,
                                            sample_rate: t.sample_rate,
                                        })
                                        .collect();
                                    let _ = event_tx.send(UiEvent::TracksDiscovered {
                                        audio_tracks: audio_tracks_info,
                                        subtitle_tracks: subtitle_tracks_info,
                                    });
                                    let _ = event_tx.send(UiEvent::AudioDataDiscovered(audio_items));
                                    let _ = event_tx.send(UiEvent::VideoMetadataDiscovered(
                                        next_sess.video_metadata.clone(),
                                    ));
                                    let _ = event_tx
                                        .send(UiEvent::SubtitleDataDiscovered(ui_subtitle_tracks));
                                    let _ = event_tx
                                        .send(UiEvent::ChaptersDiscovered(next_sess.chapters.clone()));
                                    let cover_art = next_sess
                                        .demuxer
                                        .attached_pic()
                                        .map(Arc::<[u8]>::from);
                                    let _ = event_tx.send(UiEvent::CoverArtDiscovered(cover_art));
                                    let _ = event_tx.send(UiEvent::BookmarksUpdated(
                                        chat_store.bookmarks_for_media(current_media_hash),
                                    ));
                                    let _ = audio_tx.send(AudioWorkerCommand::SetReplayGain(
                                        next_sess.active_audio_replay_gain(replay_gain_mode),
                                    ));
                                    media_is_audio_only = next_sess.video_decoder.is_none()
                                        && next_sess.audio_track_id.is_some();
                                    let _ = audio_tx.send(AudioWorkerCommand::SetVisualizerEnabled(
                                        user_visualizer_enabled || media_is_audio_only,
                                    ));

                                    // Smoothly re-anchor MasterClock at 0 ms without flushing CPAL.
                                    next_sess.embedded_audio_needs_resync = false;
                                    session = Some(next_sess);
                                    clock.seek_to(0.0, now);
                                    clock.set_state(now, PlaybackState::Playing);
                                    current_pts_ms = 0.0;
                                    let _ = event_tx.send(UiEvent::GaplessTrackTransitioned {
                                        path: next_path,
                                        duration_ms: next_dur_ms,
                                        title: next_title,
                                    });
                                }
                            } else {
                                auto_paused_for_buffering = false;
                                clock.seek_to(eof_pos_ms as f64, now);
                                clock.set_state(now, PlaybackState::Paused);
                                let _ = audio_tx.send(AudioWorkerCommand::Pause);
                                is_playing = false;
                                let eof_mem = current_file_memory(
                                    &session,
                                    audio_delay_ms,
                                    subtitle_delay_ms,
                                    &current_aspect,
                                );
                                resume_tracker.on_stop(
                                    eof_pos_ms,
                                    &eof_mem,
                                    true,
                                    worker_start.elapsed().as_millis() as u64,
                                );
                                if !is_party_client {
                                    let _ = event_tx.send(UiEvent::PlaybackEofReached);
                                }
                                if let WatchPartyRole::Host {
                                    server,
                                    room_sequence,
                                    ..
                                } = &mut party_role
                                {
                                    server.set_media_state(eof_pos_ms, 1.0, true);
                                    broadcast_host_room_state(server, room_sequence);
                                }
                            }
                        }
                    }
                }
            }

            // Poll active clip export progress and resolve active secondary subtitle cues.
            if let Some(ref mut exp) = active_clip_export {
                let pct = exp.progress_pct.load(Ordering::Relaxed);
                if pct > exp.last_emitted_pct && pct < 100 {
                    exp.last_emitted_pct = pct;
                    let _ = event_tx.send(UiEvent::ClipExportProgress {
                        percent: pct,
                        frame_accurate: exp.frame_accurate,
                    });
                }
                if !exp.in_flight.load(Ordering::Acquire) {
                    active_clip_export = None;
                }
            }

            if let Some(ref sess) = session {
                if let Some(sec_idx) = sess.selected_secondary_subtitle_track_index {
                    let sec_track = sess.available_subtitle_tracks.get(sec_idx);
                    let cur_pts_u64 = current_pts_ms.max(0.0) as u64;
                    let resolved =
                        resolve_active_subtitle_cues(sec_track, cur_pts_u64, subtitle_delay_ms);
                    if resolved != last_emitted_secondary_cues {
                        last_emitted_secondary_cues = resolved.clone();
                        let _ = event_tx.send(UiEvent::SecondarySubtitleCues(resolved));
                    }
                }
            }

            let (
                peer_count,
                peers_ready,
                rtt_nanos,
                offset_nanos,
                phase_err_nanos,
                pll_ratio,
                has_mismatch,
            ) = match &party_role {
                WatchPartyRole::Host { server, .. } => {
                    let total = (server.clients().len() + 1).min(u16::MAX as usize) as u16;
                    let mut ready_count = if local_ready && session.is_some() {
                        1u16
                    } else {
                        0u16
                    };
                    let mut mismatch = false;
                    let local_dur = session.as_ref().map(|s| s.duration_ms);
                    let local_file = current_file_name.as_deref();

                    for (addr, client_sess) in server.clients() {
                        if is_host_peer_effectively_ready(
                            addr,
                            client_sess.has_media,
                            client_sess.is_user_ready,
                            &host_peers_awaiting_new_file_ready,
                        ) {
                            ready_count = ready_count.saturating_add(1);
                        }
                        if client_sess.has_media {
                            let st = evaluate_file_match(
                                local_file,
                                local_dur,
                                Some(&client_sess.filename),
                                Some(client_sess.duration_ms),
                            );
                            if st == FileMatchStatus::Mismatch {
                                mismatch = true;
                            }
                        }
                    }
                    let rtt_ns = server.max_rtt_ms() * 1_000_000;
                    (
                        total,
                        ready_count,
                        rtt_ns,
                        0i64,
                        0i64,
                        (speed * 65536.0) as u32,
                        mismatch,
                    )
                }
                WatchPartyRole::Client { client, .. } => {
                    let total = (client.peer_statuses().len() + 1).min(u16::MAX as usize) as u16;
                    let mut ready_count = if local_ready && session.is_some() {
                        1u16
                    } else {
                        0u16
                    };
                    let mut mismatch = false;
                    let local_dur = session.as_ref().map(|s| s.duration_ms);
                    let local_file = current_file_name.as_deref();

                    for status in client.peer_statuses().values() {
                        if status.is_ready && status.has_media {
                            ready_count = ready_count.saturating_add(1);
                        }
                        if status.has_media {
                            let st = evaluate_file_match(
                                local_file,
                                local_dur,
                                Some(&status.filename),
                                Some(status.duration_ms),
                            );
                            if st == FileMatchStatus::Mismatch {
                                mismatch = true;
                            }
                        }
                    }

                    let rtt_ns = client.median_rtt_nanos() as u64;
                    let offset_ns = client.filtered_offset_nanos().unwrap_or(0.0) as i64;
                    let phase_err_ms = if let Some(room) = client.latest_room_state() {
                        let target = room.compute_target_media_pts(
                            client.current_local_nanos(),
                            offset_ns as f64,
                        );
                        (target as i64) - (current_pts_ms.max(0.0) as i64)
                    } else {
                        0
                    };
                    (
                        total,
                        ready_count,
                        rtt_ns,
                        offset_ns,
                        phase_err_ms * 1_000_000,
                        (clock.speed() * 65536.0) as u32,
                        mismatch,
                    )
                }
                WatchPartyRole::None => (
                    1u16,
                    if local_ready && session.is_some() {
                        1u16
                    } else {
                        0u16
                    },
                    0,
                    0,
                    0,
                    (speed * 65536.0) as u32,
                    false,
                ),
            };

            // Detect video ring starvation during active playback to surface PLAYBACK_STATE_BUFFERING (3)
            // and automatically restore PLAYING (1) or PAUSED (0) once frames refill or playback pauses.
            let ring_starved = is_playing
                && session
                    .as_ref()
                    .is_some_and(|s| s.video_track_id.is_some() && !s.eof_reached)
                && video_sink.is_empty()
                && !video_sink.has_overflow();
            if ring_starved {
                let since = *video_ring_starved_since.get_or_insert(now);
                if now.duration_since(since) >= Duration::from_millis(VIDEO_BUFFERING_STARVATION_MS)
                {
                    is_video_buffering = true;
                }
            } else {
                video_ring_starved_since = None;
                is_video_buffering = false;
            }

            let clock_state = if is_playing {
                clock.state()
            } else {
                PlaybackState::Paused
            };
            let mut playback_state_flags =
                resolve_snapshot_playback_state(clock_state, is_video_buffering);
            if gate_blocked {
                playback_state_flags |= SNAPSHOT_FLAG_GATE_BLOCKED;
            }
            if force_play {
                playback_state_flags |= SNAPSHOT_FLAG_FORCE_PLAY;
            }
            if local_ready {
                playback_state_flags |= SNAPSHOT_FLAG_LOCAL_READY;
            }
            if has_mismatch {
                playback_state_flags |= SNAPSHOT_FLAG_HAS_MISMATCH;
            }
            if is_muted {
                playback_state_flags |= SNAPSHOT_FLAG_MUTED;
            }
            if is_loop_enabled {
                playback_state_flags |= SNAPSHOT_FLAG_LOOP_ENABLED;
            }
            if is_live_session {
                playback_state_flags |= SNAPSHOT_FLAG_LIVE_STREAM;
            }

            let snap = PlayerUiSnapshot {
                monotonic_timestamp: worker_start.elapsed().as_nanos() as u64,
                media_position_pts: (current_pts_ms.max(0.0) * 1_000_000.0) as u64,
                media_duration_pts: dur_ms * 1_000_000,
                playback_state: playback_state_flags,
                network_rtt_nanos: rtt_nanos,
                clock_offset_nanos: offset_nanos,
                phase_error_nanos: phase_err_nanos,
                pll_speed_ratio_q16: pll_ratio,
                peer_count,
                peers_ready,
                room_sequence: current_room_sequence(&party_role),
            };
            last_published_snapshot = snap;
            exchange.publish(snap);

            // Throttled (~4 Hz) hardware decode & surface-transfer telemetry (emitted only on change).
            if now.duration_since(last_video_telemetry_instant) >= Duration::from_millis(250) {
                last_video_telemetry_instant = now;
                if let Some(vdec) = session.as_ref().and_then(|s| s.video_decoder.as_ref()) {
                    let backend_label = vdec.active_backend().label();
                    let xfer_us = vdec.hw_transfer_stats().average_transfer_us();
                    if backend_label != last_video_telemetry_backend
                        || xfer_us != last_video_telemetry_xfer_us
                    {
                        last_video_telemetry_backend = backend_label;
                        last_video_telemetry_xfer_us = xfer_us;
                        let _ = event_tx.send(UiEvent::VideoTelemetryUpdated {
                            hwdec_backend: backend_label.to_string(),
                            hw_transfer_avg_us: xfer_us,
                        });
                    }
                }
            }

            if session
                .as_ref()
                .is_some_and(|s| !s.is_network_stream && !s.is_live_stream)
            {
                let tick_mem = current_file_memory(
                    &session,
                    audio_delay_ms,
                    subtitle_delay_ms,
                    &current_aspect,
                );
                let now_ms = worker_start.elapsed().as_millis() as u64;
                resume_tracker.record_progress(
                    current_pts_ms.max(0.0) as u64,
                    is_playing,
                    &tick_mem,
                    current_file_path.as_deref(),
                    now_ms,
                );
                if let Some(err) = resume_tracker.take_error() {
                    let _ = event_tx.send(UiEvent::HudNotification {
                        text: format!("Resume save failed: {err}"),
                        timestamp: Instant::now(),
                    });
                }
            }
        }

        // 5. Event-driven wait when idle so CPU/battery draw drops to near zero while UI commands wake instantaneously
        if !did_work && deferred_commands.is_empty() {
            let in_party = !matches!(party_role, WatchPartyRole::None);
            let mut idle_timeout =
                compute_playback_idle_timeout(clock.is_playing(), session.is_some(), in_party);
            if connect_dns_in_flight || relay_dns_in_flight {
                idle_timeout = idle_timeout.min(Duration::from_millis(20));
            }
            match command_rx.recv_timeout(idle_timeout) {
                Ok(cmd) => deferred_commands.push_back(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    if !running.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(idle_timeout.min(Duration::from_millis(20)));
                }
            }
        }
    }

    // Abort any active or in-flight network stream immediately on worker shutdown.
    stream_cancel_flag.store(true, Ordering::Release);

    // Cleanly leave/close watch party on worker exit.
    match &mut party_role {
        WatchPartyRole::Client { client, .. } => {
            client.leave();
            let _ = event_tx.send(UiEvent::PartyConnectionState {
                state: PartyConnectionState::Closed,
            });
        }
        WatchPartyRole::Host { server, .. } => {
            server.close_room();
        }
        WatchPartyRole::None => {}
    }
    drop(nat_keepalive);
    drop(nat_mux);

    // Flush resume position and persist global settings on worker exit.
    let exit_pos_ms = clock.current_pts(Instant::now()).max(0.0) as u64;
    let exit_mem = current_file_memory(
        &session,
        audio_delay_ms,
        subtitle_delay_ms,
        &current_aspect,
    );
    if !session
        .as_ref()
        .is_some_and(|s| s.is_network_stream || s.is_live_stream)
    {
        resume_tracker.on_stop(
            exit_pos_ms,
            &exit_mem,
            false,
            worker_start.elapsed().as_millis() as u64,
        );
    }
    if let Some(ref dirs) = user_dirs {
        let mut s = Settings::load(&dirs.settings_path());
        s.set_bool(keys::REMEMBER_SETTINGS, remember_settings);
        s.set_bool(keys::REMEMBER_PER_FILE, remember_per_file);
        s.set(keys::RESUME_POLICY, resume_policy.as_str());
        if remember_settings {
            s.set(keys::VOLUME, format!("{volume:.4}"));
            s.set_bool(keys::MUTED, is_muted);
            s.set(keys::HWDEC_MODE, hwdec_config.policy.as_str());
        }
        let _ = s.save(&dirs.settings_path());
    }
}

/// Launches the full desktop graphical player with integrated background decoding and presentation runtime.
pub fn launch_desktop_player_app(
    initial_file: Option<PathBuf>,
) -> Result<(), CoreError> {
    launch_desktop_player_app_with_hwdec(initial_file, None)
}

/// Launches the full desktop graphical player with an explicit hardware decoding configuration,
/// using the zero-copy planar GPU video pipeline (`PlanarFramePool` + `VideoFramePlanar` ring)
/// and GPU/egui bitmap subtitle overlay events.
pub fn launch_desktop_player_app_with_hwdec(
    initial_file: Option<PathBuf>,
    hwdec: Option<HwdecConfig>,
) -> Result<(), CoreError> {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFramePlanar, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (command_tx, command_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let audio_shutdown_tx = audio_tx.clone();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let audio_event_tx = event_tx.clone();
    let running = Arc::new(AtomicBool::new(true));
    let stream_cancel = Arc::new(AtomicBool::new(false));

    // Spawn dedicated audio sink worker thread
    let audio_running = Arc::clone(&running);
    let audio_clock = Arc::clone(&clock);
    let audio_handle = thread::Builder::new()
        .name("syncverse-audio-worker".to_string())
        .spawn(move || {
            run_audio_sink_worker(audio_rx, audio_clock, audio_running, audio_event_tx);
        })
        .map_err(|e| CoreError::Runtime(format!("Failed to spawn audio worker thread: {e}")))?;

    // Spawn dedicated background playback coordinator thread (planar GPU video pipeline)
    let thread_exchange = Arc::clone(&exchange);
    let thread_video_ring = Arc::clone(&video_ring);
    let thread_clock = Arc::clone(&clock);
    let thread_running = Arc::clone(&running);
    let thread_stream_cancel = Arc::clone(&stream_cancel);

    let worker_handle = thread::Builder::new()
        .name("syncverse-playback-worker".to_string())
        .spawn(move || {
            run_playback_worker_planar_with_hw_dirs_and_cancel(
                command_rx,
                audio_tx,
                event_tx,
                thread_exchange,
                thread_video_ring,
                thread_clock,
                thread_running,
                thread_stream_cancel,
                UserDirs::from_env().ok(),
                hwdec,
            );
        })
        .map_err(|e| CoreError::Runtime(format!("Failed to spawn playback worker thread: {e}")))?;

    // Run native graphical player on main thread (blocks until window is closed)
    let gui_res = syncverse_ui::run_desktop_player_planar_with_cancel(
        initial_file,
        exchange,
        video_ring,
        clock,
        command_tx,
        event_rx,
        Arc::clone(&stream_cancel),
    );

    // Stop background workers cleanly on exit — raise stream cancel BEFORE joining worker_handle
    // so any stalled FFmpeg HTTP/HLS/RTSP read aborts immediately via AVIOInterruptCB.
    running.store(false, Ordering::Release);
    stream_cancel.store(true, Ordering::Release);
    let _ = audio_shutdown_tx.send(AudioWorkerCommand::Shutdown);
    let _ = worker_handle.join();
    let _ = audio_handle.join();

    gui_res.map_err(|e| CoreError::Runtime(format!("GUI presentation error: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_track_info() {
        let t1 = TrackInfo {
            track_id: 1,
            track_type: TrackType::Audio,
            codec_id: "aac".to_string(),
            language: Some("eng".to_string()),
            title: Some("English Commentary".to_string()),
            width: None,
            height: None,
            sample_rate: Some(48000.0),
            channels: Some(2),
            codec_private: None,
            ..Default::default()
        };
        let desc1 = format_track_info(&t1);
        assert_eq!(desc1, "English Commentary - ENG - aac - Stereo");

        let t2 = TrackInfo {
            track_id: 2,
            track_type: TrackType::Audio,
            codec_id: "opus".to_string(),
            language: None,
            title: None,
            width: None,
            height: None,
            sample_rate: Some(48000.0),
            channels: Some(6),
            codec_private: None,
            ..Default::default()
        };
        let desc2 = format_track_info(&t2);
        assert_eq!(desc2, "Track 2 - opus - 6ch");

        let t3 = TrackInfo {
            track_id: 3,
            track_type: TrackType::Audio,
            codec_id: "pcm_s16le".to_string(),
            language: Some("jpn".to_string()),
            title: None,
            width: None,
            height: None,
            sample_rate: Some(44100.0),
            channels: Some(1),
            codec_private: None,
            ..Default::default()
        };
        let desc3 = format_track_info(&t3);
        assert_eq!(desc3, "JPN - pcm_s16le - Mono");
    }

    #[test]
    fn test_audio_track_cycling_and_selection_logic() {
        let tracks = [
            TrackInfo {
                track_id: 1,
                track_type: TrackType::Audio,
                codec_id: "aac".to_string(),
                language: Some("eng".to_string()),
                title: Some("English Stereo".to_string()),
                width: None,
                height: None,
                sample_rate: Some(48000.0),
                channels: Some(2),
                codec_private: None,
                ..Default::default()
            },
            TrackInfo {
                track_id: 2,
                track_type: TrackType::Audio,
                codec_id: "opus".to_string(),
                language: Some("jpn".to_string()),
                title: Some("Japanese 5.1 Surround".to_string()),
                width: None,
                height: None,
                sample_rate: Some(48000.0),
                channels: Some(6),
                codec_private: None,
                ..Default::default()
            },
            TrackInfo {
                track_id: 5,
                track_type: TrackType::Audio,
                codec_id: "flac".to_string(),
                language: Some("fre".to_string()),
                title: None,
                width: None,
                height: None,
                sample_rate: Some(48000.0),
                channels: Some(2),
                codec_private: None,
                ..Default::default()
            },
        ];

        // Simulate cycling index math
        let mut current_id = Some(1u64);

        // Cycle 1 -> 2
        let cur_idx = tracks.iter().position(|t| Some(t.track_id) == current_id).unwrap();
        let next_idx = (cur_idx + 1) % tracks.len();
        current_id = Some(tracks[next_idx].track_id);
        assert_eq!(current_id, Some(2));
        assert_eq!(format_track_info(&tracks[next_idx]), "Japanese 5.1 Surround - JPN - opus - 6ch");

        // Cycle 2 -> 5
        let cur_idx = tracks.iter().position(|t| Some(t.track_id) == current_id).unwrap();
        let next_idx = (cur_idx + 1) % tracks.len();
        current_id = Some(tracks[next_idx].track_id);
        assert_eq!(current_id, Some(5));
        assert_eq!(format_track_info(&tracks[next_idx]), "FRE - flac - Stereo");

        // Cycle 5 -> 1 (wraps around)
        let cur_idx = tracks.iter().position(|t| Some(t.track_id) == current_id).unwrap();
        let next_idx = (cur_idx + 1) % tracks.len();
        current_id = Some(tracks[next_idx].track_id);
        assert_eq!(current_id, Some(1));
        assert_eq!(format_track_info(&tracks[next_idx]), "English Stereo - ENG - aac - Stereo");
    }

    #[test]
    fn test_audio_delay_and_volume_math() {
        let mut audio_delay_ms: i64 = 0;
        assert_eq!(audio_delay_ms, 0);

        // Set delay
        audio_delay_ms = 120;
        assert_eq!(audio_delay_ms, 120);

        // Adjust delay positive
        audio_delay_ms = audio_delay_ms.saturating_add(50);
        assert_eq!(audio_delay_ms, 170);

        // Adjust delay negative
        audio_delay_ms = audio_delay_ms.saturating_add(-200);
        assert_eq!(audio_delay_ms, -30);

        // Delayed PTS calculation
        let packet_pts: u64 = 1000;
        let delayed_pts = (packet_pts as i64 + audio_delay_ms).max(0) as u64;
        assert_eq!(delayed_pts, 970);

        let early_pts: u64 = 20;
        let delayed_early = (early_pts as i64 + audio_delay_ms).max(0) as u64;
        assert_eq!(delayed_early, 0); // clamped to 0

        // Volume clamping and scaling
        let vol = 1.2f32.clamp(0.0, 1.0);
        assert_eq!(vol, 1.0);

        let vol_low = (-0.5f32).clamp(0.0, 1.0);
        assert_eq!(vol_low, 0.0);

        let sample = 0.8f32;
        let scaled = (sample * 0.5f32).clamp(-1.0, 1.0);
        assert!((scaled - 0.4f32).abs() < 1e-6);

        // Overscaled sample clamped
        let hot_sample = 1.5f32;
        let clamped = (hot_sample * 1.0).clamp(-1.0, 1.0);
        assert_eq!(clamped, 1.0);
    }

    #[test]
    fn test_playback_eof_and_volume_unmute_invariants() {
        // 1. Volume setting unmuting invariant
        let mut volume: f32;
        let mut is_muted = true;
        let new_vol = 0.5f32.clamp(0.0, 1.0);
        volume = new_vol;
        if volume > 0.0 {
            is_muted = false;
        }
        assert_eq!(volume, 0.5);
        assert!(!is_muted);

        // Setting volume 0 keeps muted if already muted
        let mut is_muted_zero = true;
        let zero_vol = 0.0f32.clamp(0.0, 1.0);
        volume = zero_vol;
        if volume > 0.0 {
            is_muted_zero = false;
        }
        assert_eq!(volume, 0.0);
        assert!(is_muted_zero);

        // 2. Audio and Subtitle delay clamping to [-5000, 5000]
        let mut audio_delay: i64 = 4900;
        audio_delay = (audio_delay + 200).clamp(-5000, 5000);
        assert_eq!(audio_delay, 5000);

        let mut sub_delay: i64 = -4950;
        sub_delay = (sub_delay - 100).clamp(-5000, 5000);
        assert_eq!(sub_delay, -5000);

        // 3. EOF boundary clamping and replay detection
        let dur_ms: u64 = 60_000;
        let mut current_pts_ms: f64 = 60_050.0;
        let mut is_playing = true;

        if dur_ms > 0 && current_pts_ms >= dur_ms as f64 {
            current_pts_ms = dur_ms as f64;
            if is_playing {
                is_playing = false;
            }
        }
        assert_eq!(current_pts_ms, 60_000.0);
        assert!(!is_playing);

        // When user unpauses while positioned at EOF, target resets to 0
        let will_play = !is_playing;
        let mut target_reset_to_zero = false;
        if will_play && current_pts_ms >= dur_ms as f64 {
            target_reset_to_zero = true;
            current_pts_ms = 0.0;
        }
        assert!(target_reset_to_zero);
        assert_eq!(current_pts_ms, 0.0);
    }

    #[test]
    fn test_wsola_activation_threshold_and_pll_separation() {
        // Unity and subtle +/-4% watch-party PLL steering stay on linear resampler
        assert!(!should_use_wsola(1.0));
        assert!(!should_use_wsola(0.96));
        assert!(!should_use_wsola(1.04));
        assert!(!should_use_wsola(1.05));
        assert!(!should_use_wsola(0.95));

        // User playback speeds engage pitch-preserving WSOLA
        assert!(should_use_wsola(0.25));
        assert!(should_use_wsola(0.5));
        assert!(should_use_wsola(0.75));
        assert!(should_use_wsola(1.25));
        assert!(should_use_wsola(1.5));
        assert!(should_use_wsola(2.0));
        assert!(should_use_wsola(4.0));

        // Edge / invalid inputs never engage WSOLA
        assert!(!should_use_wsola(0.2));
        assert!(!should_use_wsola(f64::NAN));
        assert!(!should_use_wsola(f64::INFINITY));
    }

    #[test]
    fn test_resolve_snapshot_playback_state_transitions() {
        assert_eq!(
            resolve_snapshot_playback_state(PlaybackState::Paused, false),
            PLAYBACK_STATE_PAUSED
        );
        assert_eq!(
            resolve_snapshot_playback_state(PlaybackState::Paused, true),
            PLAYBACK_STATE_PAUSED
        );
        assert_eq!(
            resolve_snapshot_playback_state(PlaybackState::Playing, false),
            PLAYBACK_STATE_PLAYING
        );
        assert_eq!(
            resolve_snapshot_playback_state(PlaybackState::Playing, true),
            PLAYBACK_STATE_BUFFERING
        );
        assert_eq!(
            resolve_snapshot_playback_state(PlaybackState::Seeking, false),
            PLAYBACK_STATE_SEEKING
        );
        assert_eq!(
            resolve_snapshot_playback_state(PlaybackState::Buffering, false),
            PLAYBACK_STATE_BUFFERING
        );
    }

    #[test]
    fn test_poll_seek_interrupt_coalesces_seeks_and_preserves_other_commands() {
        let (tx, rx) = channel::<PlayerCommand>();
        let mut deferred = VecDeque::new();
        let running = AtomicBool::new(true);

        // No pending commands -> None
        assert!(poll_seek_interrupt(Some(&rx), Some(&mut deferred), Some(&running)).is_none());

        // Interleaved seeks and non-seek commands -> returns latest seek and preserves non-seeks
        tx.send(PlayerCommand::SetVolume(0.7)).unwrap();
        tx.send(PlayerCommand::Seek(10_000)).unwrap();
        tx.send(PlayerCommand::ToggleMute).unwrap();
        tx.send(PlayerCommand::Seek(25_000)).unwrap();
        tx.send(PlayerCommand::Seek(42_000)).unwrap();

        match poll_seek_interrupt(Some(&rx), Some(&mut deferred), Some(&running)) {
            Some(SeekPrerollOutcome::SupersededBySeek(ts)) => assert_eq!(ts, 42_000),
            _ => panic!("expected SupersededBySeek(42_000)"),
        }
        assert_eq!(deferred.len(), 2);
        assert!(matches!(deferred.pop_front(), Some(PlayerCommand::SetVolume(_))));
        assert!(matches!(deferred.pop_front(), Some(PlayerCommand::ToggleMute)));

        // Stop aborts in-flight seek and queues Stop
        tx.send(PlayerCommand::Seek(50_000)).unwrap();
        tx.send(PlayerCommand::Stop).unwrap();
        assert!(matches!(
            poll_seek_interrupt(Some(&rx), Some(&mut deferred), Some(&running)),
            Some(SeekPrerollOutcome::Aborted)
        ));
        assert!(matches!(deferred.pop_front(), Some(PlayerCommand::Stop)));

        // Shutdown flag aborts immediately
        running.store(false, Ordering::Relaxed);
        assert!(matches!(
            poll_seek_interrupt(Some(&rx), Some(&mut deferred), Some(&running)),
            Some(SeekPrerollOutcome::Aborted)
        ));
    }

    #[test]
    fn test_handle_audio_worker_command_switches_wsola_and_resampler() {
        let mut sink: Box<dyn AudioSink> =
            Box::new(crate::audio_sink::NullAudioSink::default_48k_stereo());
        let mut local_gen = 0u64;
        let mut pending = VecDeque::new();
        let mut needs_fade_in = false;
        let mut eq = syncverse_codecs::audio::AudioEqualizer10Band::default();
        let mut comp = None;
        let mut night_mode = NightModeProcessor::new(48_000);
        night_mode.set_enabled(false);
        let mut spatializer = StereoSpatializer::default();
        let mut loudness_leveler = DynamicLoudnessLeveler::new(48_000, LoudnessTarget::Off);
        let mut lufs_meter = MomentaryLoudnessMeter::new(48_000);
        let mut spectrum_analyzer = AudioSpectrumAnalyzer::new(48_000);
        let visualizer_active = AtomicBool::new(false);
        let mut spectrum_has_energy = false;
        let mut active_sr = 48_000u32;
        let mut active_ch = 2u16;
        let mut pan = 0.0f32;
        let mut vol = 1.0f32;
        let mut replay_gain = 1.0f32;
        let mut muted = false;
        let mut speed = 1.0f64;
        let mut delay_ms = 0i64;
        let mut resampler = LinearResampler::new(48_000, 48_000, 2).unwrap();
        let mut wsola = WsolaTimeStretcher::new(48_000, 2);
        let clock = MasterClock::new(0.0, 1.0, PlaybackState::Playing);

        assert!(handle_audio_worker_command(
            AudioWorkerCommand::SetSpeed(1.5),
            &mut sink,
            &mut local_gen,
            &mut pending,
            &mut needs_fade_in,
            &mut eq,
            &mut comp,
            &mut night_mode,
            &mut spatializer,
            &mut loudness_leveler,
            &mut lufs_meter,
            &mut spectrum_analyzer,
            &visualizer_active,
            &mut spectrum_has_energy,
            &mut active_sr,
            &mut active_ch,
            &mut pan,
            &mut vol,
            &mut replay_gain,
            &mut muted,
            &mut speed,
            &mut delay_ms,
            &mut resampler,
            &mut wsola,
            &clock,
            None,
        ));
        assert!((speed - 1.5).abs() < 1e-6);
        assert!((wsola.speed() - 1.5).abs() < 1e-6);
        assert!(should_use_wsola(speed));

        assert!(handle_audio_worker_command(
            AudioWorkerCommand::SetSpeed(1.03),
            &mut sink,
            &mut local_gen,
            &mut pending,
            &mut needs_fade_in,
            &mut eq,
            &mut comp,
            &mut night_mode,
            &mut spatializer,
            &mut loudness_leveler,
            &mut lufs_meter,
            &mut spectrum_analyzer,
            &visualizer_active,
            &mut spectrum_has_energy,
            &mut active_sr,
            &mut active_ch,
            &mut pan,
            &mut vol,
            &mut replay_gain,
            &mut muted,
            &mut speed,
            &mut delay_ms,
            &mut resampler,
            &mut wsola,
            &clock,
            None,
        ));
        assert!(!should_use_wsola(speed));

        assert!(handle_audio_worker_command(
            AudioWorkerCommand::SetNightMode(true),
            &mut sink,
            &mut local_gen,
            &mut pending,
            &mut needs_fade_in,
            &mut eq,
            &mut comp,
            &mut night_mode,
            &mut spatializer,
            &mut loudness_leveler,
            &mut lufs_meter,
            &mut spectrum_analyzer,
            &visualizer_active,
            &mut spectrum_has_energy,
            &mut active_sr,
            &mut active_ch,
            &mut pan,
            &mut vol,
            &mut replay_gain,
            &mut muted,
            &mut speed,
            &mut delay_ms,
            &mut resampler,
            &mut wsola,
            &clock,
            None,
        ));
        assert!(night_mode.is_enabled());

        assert!(handle_audio_worker_command(
            AudioWorkerCommand::SetReplayGain(0.5),
            &mut sink,
            &mut local_gen,
            &mut pending,
            &mut needs_fade_in,
            &mut eq,
            &mut comp,
            &mut night_mode,
            &mut spatializer,
            &mut loudness_leveler,
            &mut lufs_meter,
            &mut spectrum_analyzer,
            &visualizer_active,
            &mut spectrum_has_energy,
            &mut active_sr,
            &mut active_ch,
            &mut pan,
            &mut vol,
            &mut replay_gain,
            &mut muted,
            &mut speed,
            &mut delay_ms,
            &mut resampler,
            &mut wsola,
            &clock,
            None,
        ));
        assert!((replay_gain - 0.5).abs() < 1e-6);

        assert!(handle_audio_worker_command(
            AudioWorkerCommand::Reset,
            &mut sink,
            &mut local_gen,
            &mut pending,
            &mut needs_fade_in,
            &mut eq,
            &mut comp,
            &mut night_mode,
            &mut spatializer,
            &mut loudness_leveler,
            &mut lufs_meter,
            &mut spectrum_analyzer,
            &visualizer_active,
            &mut spectrum_has_energy,
            &mut active_sr,
            &mut active_ch,
            &mut pan,
            &mut vol,
            &mut replay_gain,
            &mut muted,
            &mut speed,
            &mut delay_ms,
            &mut resampler,
            &mut wsola,
            &clock,
            None,
        ));
        assert_eq!(local_gen, 1);
        assert!(needs_fade_in);
        assert!((replay_gain - 0.5).abs() < 1e-6);
    }

    #[test]
    fn test_worker_video_sink_planar_bitmap_subtitle_dedup_and_clear() {
        use syncverse_common::subtitles::{
            SubtitleBitmap, SubtitleCue as CommonSubtitleCue, SubtitleSource,
            SubtitleTrack as CommonSubtitleTrack,
        };
        use syncverse_common::time::MediaTime;

        let ring = Arc::new(SpscRingBuffer::<VideoFramePlanar, VIDEO_RING_CAPACITY>::new());
        let mut sink = WorkerVideoSink::Planar {
            ring,
            overflow: None,
            last_emitted_bitmap: None,
        };
        let (tx, rx) = channel::<UiEvent>();

        let rgba: Arc<[u8]> = Arc::from(vec![255u8; 4 * 4 * 2]);
        let rgba_ptr = Arc::as_ptr(&rgba) as *const u8 as usize;
        let bmp = SubtitleBitmap {
            x: 100,
            y: 800,
            width: 4,
            height: 2,
            canvas_width: 1920,
            canvas_height: 1080,
            rgba,
        };
        let cue = CommonSubtitleCue::new_bitmap(
            MediaTime::from_millis(1000),
            MediaTime::from_millis(3000),
            bmp,
        );
        let track = CommonSubtitleTrack::new(
            0,
            SubtitleSource::Embedded,
            "hdmv_pgs_subtitle",
            Some("eng".to_string()),
            "English PGS",
            vec![cue],
        );

        // Inside cue window -> emits BitmapSubtitleOverlay(Some(_)) sharing exact Arc buffer (zero-copy).
        sink.sync_bitmap_subtitle(Some(&track), 1500, 0, 1920, 1080, Some(&tx));
        match rx.try_recv().expect("must emit initial bitmap overlay") {
            UiEvent::BitmapSubtitleOverlay(Some(ov)) => {
                assert_eq!(ov.width, 4);
                assert_eq!(ov.height, 2);
                assert_eq!(ov.x, 100);
                assert_eq!(ov.y, 800);
                assert_eq!(Arc::as_ptr(&ov.rgba) as *const u8 as usize, rgba_ptr);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // Same cue on subsequent frame -> deduplicated (no redundant event emitted).
        sink.sync_bitmap_subtitle(Some(&track), 2000, 0, 1920, 1080, Some(&tx));
        assert!(rx.try_recv().is_err(), "duplicate bitmap overlay must be suppressed");

        // Past cue end -> emits BitmapSubtitleOverlay(None) once.
        sink.sync_bitmap_subtitle(Some(&track), 3500, 0, 1920, 1080, Some(&tx));
        assert!(matches!(
            rx.try_recv().expect("must emit clear event"),
            UiEvent::BitmapSubtitleOverlay(None)
        ));

        // Staying outside cue window -> no redundant None event.
        sink.sync_bitmap_subtitle(Some(&track), 4000, 0, 1920, 1080, Some(&tx));
        assert!(rx.try_recv().is_err(), "redundant None clear must be suppressed");
    }
}
