//! Universal container demuxer powered by FFmpeg bindings (`ffmpeg-next`).
//!
//! Provides container probing, metadata extraction, sequential packet demuxing,
//! and random-access keyframe seeking across all standard multimedia containers:
//! - Matroska (`.mkv`, `.webm`)
//! - ISOBMFF / QuickTime (`.mp4`, `.m4v`, `.mov`)
//! - AVI (`.avi`)
//! - MPEG Transport Stream (`.ts`)
//! - Flash Video (`.flv`)
//! - Ogg (`.ogg`, `.ogv`)

use std::ffi::{CStr, CString};
use std::io::SeekFrom;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use ffmpeg_next as ffmpeg;
use ffmpeg::packet::{Mut as _, Ref as _};

use crate::error::DemuxError;
use crate::traits::{
    ContainerInfo, DemuxPacket, Demuxer, FontAttachment, ReadSeek, ReplayGainTags, TrackInfo,
    TrackType,
};

/// Maximum consecutive `ffmpeg::Error::InvalidData` reads tolerated before aborting with
/// [`DemuxError::CorruptedBlock`] (prevents infinite 100% CPU loops on truncated/corrupt streams).
const MAX_CONSECUTIVE_INVALID_DATA_RETRIES: usize = 128;

/// Maximum consecutive 0-byte packets skipped before aborting with [`DemuxError::CorruptedBlock`]
/// (prevents infinite loops on malformed containers emitting unbounded empty packets).
const MAX_CONSECUTIVE_EMPTY_PACKETS: usize = 1024;

/// Maximum embedded cover-art payload size (`AVStream::attached_pic`) retained in memory (16 MiB).
const MAX_ATTACHED_PIC_BYTES: usize = 16 * 1024 * 1024;

/// Maximum cumulative embedded font attachment bytes retained per container (16 MiB).
const MAX_TOTAL_FONT_ATTACHMENT_BYTES: usize = 16 * 1024 * 1024;

/// Maximum per-stream codec extradata payload size copied into [`TrackInfo::codec_private`] (16 MiB).
const MAX_EXTRADATA_BYTES: usize = 16 * 1024 * 1024;

/// Parses a ReplayGain dB tag value such as `"-6.42 dB"` or `"+1.5"`.
fn parse_rg_db(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    let numeric = trimmed
        .strip_suffix("dB")
        .or_else(|| trimmed.strip_suffix("db"))
        .or_else(|| trimmed.strip_suffix("DB"))
        .unwrap_or(trimmed)
        .trim();
    let val = numeric.parse::<f32>().ok()?;
    if val.is_finite() { Some(val) } else { None }
}

/// Parses a ReplayGain peak value such as `"0.988541"`.
fn parse_rg_peak(raw: &str) -> Option<f32> {
    let val = raw.trim().parse::<f32>().ok()?;
    if val.is_finite() && val > 0.0 {
        Some(val)
    } else {
        None
    }
}

/// Parses an RFC 7845 / Matroska R128 Q7.8 integer gain tag (e.g., `"-512"` -> `-2.0` dB).
fn parse_r128_db(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if let Ok(q78) = trimmed.parse::<i32>() {
        return Some((q78 as f32) / 256.0);
    }
    parse_rg_db(trimmed)
}

/// Extracts ReplayGain / EBU R128 loudness metadata from an FFmpeg dictionary (case-insensitive).
fn extract_replay_gain_from_dict(dict: ffmpeg::DictionaryRef<'_>) -> Option<ReplayGainTags> {
    let mut tags = ReplayGainTags::default();
    for (k, v) in dict.iter() {
        let key = k.trim().to_ascii_lowercase();
        match key.as_str() {
            "replaygain_track_gain" | "replaygain track gain" => {
                tags.track_gain_db = parse_rg_db(v);
            }
            "replaygain_track_peak" | "replaygain track peak" => {
                tags.track_peak = parse_rg_peak(v);
            }
            "replaygain_album_gain" | "replaygain album gain" => {
                tags.album_gain_db = parse_rg_db(v);
            }
            "replaygain_album_peak" | "replaygain album peak" => {
                tags.album_peak = parse_rg_peak(v);
            }
            "r128_track_gain" => {
                tags.r128_track_gain_db = parse_r128_db(v);
            }
            "r128_album_gain" => {
                tags.r128_album_gain_db = parse_r128_db(v);
            }
            _ => {}
        }
    }
    if tags.is_empty() { None } else { Some(tags) }
}

/// Merges stream-level ReplayGain tags over container-level fallback tags.
fn merge_replay_gain(
    stream_rg: Option<ReplayGainTags>,
    container_rg: Option<&ReplayGainTags>,
) -> Option<ReplayGainTags> {
    match (stream_rg, container_rg) {
        (Some(mut s), Some(c)) => {
            if s.track_gain_db.is_none() {
                s.track_gain_db = c.track_gain_db;
            }
            if s.track_peak.is_none() {
                s.track_peak = c.track_peak;
            }
            if s.album_gain_db.is_none() {
                s.album_gain_db = c.album_gain_db;
            }
            if s.album_peak.is_none() {
                s.album_peak = c.album_peak;
            }
            if s.r128_track_gain_db.is_none() {
                s.r128_track_gain_db = c.r128_track_gain_db;
            }
            if s.r128_album_gain_db.is_none() {
                s.r128_album_gain_db = c.r128_album_gain_db;
            }
            Some(s)
        }
        (Some(s), None) => Some(s),
        (None, Some(c)) => Some(c.clone()),
        (None, None) => None,
    }
}

/// Converts a static C string pointer returned by FFmpeg metadata-name helpers to an `Option<String>`,
/// filtering out null pointers and `"unknown"`/`"reserved"` placeholders.
///
/// # Safety
/// `ptr` must be either null or point to a valid NUL-terminated static C string.
// SAFETY: Callers must pass either null or a valid NUL-terminated static C string pointer.
unsafe fn optional_av_name(ptr: *const std::os::raw::c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `ptr` is a valid NUL-terminated static C string.
    let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
    let trimmed = s.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("unknown")
        || trimmed.eq_ignore_ascii_case("reserved")
    {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Safely converts a raw FFmpeg `c_int` pixel-format discriminant into an
/// [`ffmpeg::ffi::AVPixelFormat`] if and only if it lies strictly within the valid
/// non-negative range `0..AV_PIX_FMT_NB`.
///
/// Prevents undefined behavior from transmuting `AV_PIX_FMT_NONE` (`-1`), negative
/// sentinel values, or out-of-range discriminants into a Rust enum.
#[inline]
pub fn safe_av_pixel_format(raw: std::os::raw::c_int) -> Option<ffmpeg::ffi::AVPixelFormat> {
    if raw >= 0 && raw < ffmpeg::ffi::AVPixelFormat::AV_PIX_FMT_NB as std::os::raw::c_int {
        // SAFETY: `ffmpeg::ffi::AVPixelFormat` has the same size and representation as `c_int`
        // and FFmpeg defines contiguous valid pixel-format discriminants across `[0, AV_PIX_FMT_NB)`.
        // The bounds check above guarantees `raw` is a valid non-negative `AVPixelFormat` variant.
        Some(unsafe { std::mem::transmute::<std::os::raw::c_int, ffmpeg::ffi::AVPixelFormat>(raw) })
    } else {
        None
    }
}

/// Returns `true` if an attachment stream's MIME type, filename, or codec name identifies a font.
fn is_font_attachment(filename: &str, mime_type: &str, codec_name: &str) -> bool {
    let mime = mime_type.trim().to_ascii_lowercase();
    if mime.starts_with("font/")
        || mime.contains("truetype")
        || mime.contains("opentype")
        || mime.contains("font-sfnt")
        || mime.contains("font-woff")
        || mime.contains("x-font")
    {
        return true;
    }

    let codec = codec_name.trim().to_ascii_lowercase();
    if matches!(codec.as_str(), "ttf" | "otf") {
        return true;
    }

    let lower_name = filename.trim().to_ascii_lowercase();
    for ext in [
        ".ttf", ".otf", ".ttc", ".otc", ".woff", ".woff2", ".pfb", ".pfm", ".fon",
    ] {
        if lower_name.ends_with(ext) {
            return true;
        }
    }

    false
}

/// Performs a case-insensitive metadata dictionary lookup across one or more candidate keys.
fn lookup_metadata_ci(dict: &ffmpeg::DictionaryRef<'_>, keys: &[&str]) -> Option<String> {
    for &wanted in keys {
        for (k, v) in dict.iter() {
            if k.trim().eq_ignore_ascii_case(wanted) {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

/// Normalizes a counter-clockwise angle from `av_display_rotation_get` into clockwise display
/// degrees in `[0, 360)` (e.g. `-90.0` -> `90`, `90.0` -> `270`, `-180.0` -> `180`).
#[inline]
fn normalize_display_rotation_deg(ccw_deg: f64) -> Option<i32> {
    if !ccw_deg.is_finite() {
        return None;
    }
    let cw = (-ccw_deg).rem_euclid(360.0).round() as i32 % 360;
    Some(cw)
}

/// Ensures `avformat_network_init()` is invoked once per process for network streaming.
static FFMPEG_NETWORK_INIT: Once = Once::new();

/// Supported network streaming URL schemes (matched ASCII case-insensitively).
const ALLOWED_NETWORK_SCHEMES: &[&str] = &["http://", "https://", "rtsp://", "rtmp://"];

/// Returns `true` if `input` begins with a supported network streaming URL scheme
/// (`http://`, `https://`, `rtsp://`, or `rtmp://`, matched ASCII case-insensitively).
pub fn is_network_stream_url(input: &str) -> bool {
    let bytes = input.as_bytes();
    ALLOWED_NETWORK_SCHEMES.iter().any(|scheme| {
        let s = scheme.as_bytes();
        bytes
            .get(..s.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(s))
    })
}

/// Validates a network stream URL before passing it to FFmpeg's network demuxer.
///
/// Allows only `http://`, `https://`, `rtsp://`, and `rtmp://` URLs (case-insensitive)
/// with a non-empty authority/host segment, and rejects empty strings, control characters,
/// whitespace, or unsupported/dangerous FFmpeg protocol schemes (`file://`, `pipe:`,
/// `concat:`, `subfile:`, etc.).
pub fn validate_stream_url(input: &str) -> Result<&str, DemuxError> {
    if input.is_empty() {
        return Err(DemuxError::InvalidHeader(
            "stream URL must not be empty".into(),
        ));
    }

    if let Some(ch) = input.chars().find(|c| c.is_control() || c.is_whitespace()) {
        return Err(DemuxError::InvalidHeader(format!(
            "stream URL contains forbidden control or whitespace character (U+{:04X})",
            ch as u32
        )));
    }

    if !is_network_stream_url(input) {
        return Err(DemuxError::InvalidHeader(
            "unsupported or forbidden stream URL scheme (only http://, https://, rtsp://, and rtmp:// are allowed)".into(),
        ));
    }

    let scheme_end = input
        .find("://")
        .map(|idx| idx + 3)
        .unwrap_or(input.len());
    let remainder = &input[scheme_end..];
    let authority = remainder
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    if authority.is_empty() {
        return Err(DemuxError::InvalidHeader(
            "stream URL is missing a host/authority component".into(),
        ));
    }

    Ok(input)
}

/// Compound cancellation flags polled by [`avio_interrupt_callback`].
///
/// Triggers an immediate FFmpeg `AVERROR_EXIT` abort whenever:
/// - `cancel` is set `true` (per-open/session cancellation),
/// - `shared_cancel` is set `true` (UI-side immediate stop/open/shutdown trigger), or
/// - `running` is set `false` (worker shutdown).
struct InterruptFlags {
    cancel: Arc<AtomicBool>,
    shared_cancel: Option<Arc<AtomicBool>>,
    running: Option<Arc<AtomicBool>>,
}

impl InterruptFlags {
    #[inline]
    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
            || self
                .shared_cancel
                .as_ref()
                .is_some_and(|c| c.load(Ordering::Acquire))
            || self
                .running
                .as_ref()
                .is_some_and(|r| !r.load(Ordering::Acquire))
    }
}

/// Owns the heap-allocated [`InterruptFlags`] passed as `AVIOInterruptCB::opaque`.
///
/// MUST be dropped strictly AFTER the owning `AVFormatContext` (`ictx`) is closed so FFmpeg
/// can never invoke [`avio_interrupt_callback`] with a dangling `opaque` pointer during
/// `avformat_close_input` teardown.
struct InterruptOpaque(*mut InterruptFlags);

// SAFETY: `InterruptOpaque` exclusively owns a heap-allocated `Box<InterruptFlags>`.
// All `Arc<AtomicBool>` fields are `Send + Sync`, and the raw pointer is only read via shared
// `&InterruptFlags` inside `avio_interrupt_callback` and reclaimed once in `Drop`.
unsafe impl Send for InterruptOpaque {}

impl InterruptOpaque {
    #[cfg_attr(not(test), allow(dead_code))]
    fn new(flag: Arc<AtomicBool>) -> Self {
        Self::with_flags(flag, None, None)
    }

    fn with_flags(
        cancel: Arc<AtomicBool>,
        shared_cancel: Option<Arc<AtomicBool>>,
        running: Option<Arc<AtomicBool>>,
    ) -> Self {
        Self(Box::into_raw(Box::new(InterruptFlags {
            cancel,
            shared_cancel,
            running,
        })))
    }

    fn as_opaque(&self) -> *mut std::ffi::c_void {
        self.0.cast::<std::ffi::c_void>()
    }
}

impl Drop for InterruptOpaque {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was allocated via `Box::into_raw(Box::new(InterruptFlags { .. }))`
            // in `InterruptOpaque::with_flags` and is reclaimed exactly once here. Callers
            // guarantee `AVFormatContext` has already been closed/freed before `InterruptOpaque::drop`
            // runs, so FFmpeg holds no live reference to this pointer.
            unsafe {
                drop(Box::from_raw(self.0));
            }
            self.0 = std::ptr::null_mut();
        }
    }
}

/// FFmpeg `AVIOInterruptCB` callback polling heap-allocated [`InterruptFlags`].
///
/// Returns `1` when cancellation has been requested so FFmpeg immediately aborts blocking
/// network open/read/seek calls with `AVERROR_EXIT`, or `0` to continue normally.
///
/// # Safety
/// `opaque` must be either null or a valid pointer allocated via `InterruptOpaque::new` /
/// `InterruptOpaque::with_flags` whose owning `InterruptOpaque` outlives the associated
/// `AVFormatContext`.
// SAFETY: Installed only by `open_url_with_interrupts` where `InterruptOpaque` outlives `ictx`.
unsafe extern "C" fn avio_interrupt_callback(opaque: *mut std::ffi::c_void) -> std::ffi::c_int {
    if opaque.is_null() {
        return 0;
    }
    // SAFETY: `open_url_with_interrupts` installs `opaque` from `InterruptOpaque::as_opaque` and
    // guarantees `InterruptOpaque` outlives `AVFormatContext` (freed strictly after `avformat_close_input`).
    let flags = unsafe { &*opaque.cast::<InterruptFlags>() };
    if flags.is_cancelled() { 1 } else { 0 }
}

/// Zero-copy metadata describing a raw FFmpeg packet populated by
/// [`UniversalDemuxer::read_raw_packet_into`].
///
/// Carries normalized timestamps, stream/track routing, keyframe flag, and Opus/AAC
/// gapless trim counts without copying the packet's compressed payload bytes into a Rust `Vec<u8>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawPacketMeta {
    /// FFmpeg stream index (`AVPacket::stream_index`).
    pub stream_index: usize,
    /// Container-assigned track identifier matching [`TrackInfo::track_id`].
    pub track_id: u64,
    /// Media type of the stream (`Video`, `Audio`, `Subtitle`, or `Unknown`).
    pub media_type: TrackType,
    /// Zero-based presentation timestamp in milliseconds.
    pub pts_ms: u64,
    /// Zero-based presentation timestamp in microseconds (preserving signed edit-list offsets).
    pub pts_us: i64,
    /// Decode timestamp in milliseconds, if present.
    pub dts_ms: Option<u64>,
    /// Packet presentation duration in milliseconds, if known.
    pub duration_ms: Option<u64>,
    /// Whether this packet is an independent random-access keyframe.
    pub is_keyframe: bool,
    /// Number of leading decoded audio samples to skip (from `AV_PKT_DATA_SKIP_SAMPLES`).
    pub skip_samples: u32,
    /// Number of trailing decoded audio samples to discard (from `AV_PKT_DATA_SKIP_SAMPLES`).
    pub discard_padding: u32,
}

/// Universal container demuxer delegating container demuxing and packet parsing
/// to system FFmpeg shared libraries via `ffmpeg-next`.
pub struct UniversalDemuxer {
    /// Underlying FFmpeg format input context.
    ictx: Option<ffmpeg::format::context::Input>,
    /// Heap-allocated cancellation flag backing `AVIOInterruptCB::opaque` for network streams.
    /// Dropped strictly after `ictx` in `Drop`.
    interrupt_opaque: Option<InterruptOpaque>,
    /// Container-level metadata and track inventory.
    info: Option<ContainerInfo>,
    /// Per-stream rational time bases indexed by stream index.
    time_bases: Vec<ffmpeg::Rational>,
    /// Per-stream media types indexed by stream index.
    stream_types: Vec<TrackType>,
    /// Per-stream detected frame rates indexed by stream index.
    frame_rates: Vec<Option<f64>>,
    /// Per-stream last normalized PTS in microseconds (used for zero-alloc monotonic NOPTS fallback).
    last_stream_pts_us: Vec<Option<i64>>,
    /// Per-stream last observed or FPS-derived packet duration in microseconds.
    last_stream_dur_us: Vec<i64>,
    /// Fallback normalized PTS when stream index exceeds `last_stream_pts_us` (unit tests / dynamic streams).
    fallback_pts_us: Option<i64>,
    /// Fallback packet duration in microseconds when stream index exceeds `last_stream_dur_us`.
    fallback_dur_us: i64,
    /// Optional embedded cover-art bytes captured from `AV_DISPOSITION_ATTACHED_PIC` stream at open.
    attached_pic_data: Option<Vec<u8>>,
    /// Buffered raw packet and normalized metadata retained after a keyframe seek to determine landed PTS.
    peeked_packet: Option<(ffmpeg::Packet, RawPacketMeta)>,
    /// Container presentation start time offset in microseconds (AV_TIME_BASE units).
    start_time_us: i64,
    /// Preferred stream index for keyframe-targeted seeking (first active video, or audio fallback).
    preferred_seek_stream_index: Option<usize>,
}

impl Drop for UniversalDemuxer {
    fn drop(&mut self) {
        // Explicitly close `AVFormatContext` (`avformat_close_input`) BEFORE freeing
        // `interrupt_opaque` so FFmpeg never invokes `avio_interrupt_callback` with a
        // dangling `opaque` pointer during teardown.
        self.ictx = None;
        self.interrupt_opaque = None;
    }
}

impl Default for UniversalDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl UniversalDemuxer {
    /// Constructs a new, uninitialized universal demuxer.
    pub fn new() -> Self {
        // Initialize FFmpeg library components once.
        let _ = ffmpeg::init();
        ffmpeg::util::log::set_level(ffmpeg::util::log::level::Level::Error);
        Self {
            ictx: None,
            interrupt_opaque: None,
            info: None,
            time_bases: Vec::new(),
            stream_types: Vec::new(),
            frame_rates: Vec::new(),
            last_stream_pts_us: Vec::new(),
            last_stream_dur_us: Vec::new(),
            fallback_pts_us: None,
            fallback_dur_us: 0,
            attached_pic_data: None,
            peeked_packet: None,
            start_time_us: 0,
            preferred_seek_stream_index: None,
        }
    }

    /// Opens a media file directly from the filesystem by file path.
    pub fn open_file<P: AsRef<Path>>(path: P) -> Result<Self, DemuxError> {
        ffmpeg::init().map_err(|e| DemuxError::Io(format!("FFmpeg init failure: {}", e)))?;
        ffmpeg::util::log::set_level(ffmpeg::util::log::level::Level::Error);
        let ictx = ffmpeg::format::input(&path)
            .map_err(|e| DemuxError::Io(format!("FFmpeg input open failure: {}", e)))?;
        let mut demuxer = Self::new();
        demuxer.init_from_context(ictx)?;
        Ok(demuxer)
    }

    /// Opens a network media stream (`http://`, `https://`, `rtsp://`, `rtmp://`, including
    /// HLS `.m3u8` and DASH `.mpd`) with safe FFmpeg network options and a cancellable
    /// `AVIOInterruptCB` backed by `cancel`.
    ///
    /// Setting `cancel.store(true, Ordering::Release)` from another thread immediately
    /// unblocks any stalled network open, packet read, or seek operation.
    pub fn open_url(url: &str, cancel: Arc<AtomicBool>) -> Result<Self, DemuxError> {
        Self::open_url_with_interrupts(url, cancel, None, None)
    }

    /// Opens a network media stream (`http://`, `https://`, `rtsp://`, `rtmp://`, including
    /// HLS `.m3u8` and DASH `.mpd`) with an `AVIOInterruptCB` tied to a per-open `cancel` flag,
    /// an optional shared UI-side `shared_cancel` trigger, and an optional worker `running` flag.
    pub fn open_url_with_interrupts(
        url: &str,
        cancel: Arc<AtomicBool>,
        shared_cancel: Option<Arc<AtomicBool>>,
        running: Option<Arc<AtomicBool>>,
    ) -> Result<Self, DemuxError> {
        let validated_url = validate_stream_url(url)?;
        let pre_cancelled = cancel.load(Ordering::Acquire)
            || shared_cancel
                .as_ref()
                .is_some_and(|c| c.load(Ordering::Acquire))
            || running
                .as_ref()
                .is_some_and(|r| !r.load(Ordering::Acquire));
        if pre_cancelled {
            return Err(DemuxError::Io("network stream open cancelled".into()));
        }

        ffmpeg::init().map_err(|e| DemuxError::Io(format!("FFmpeg init failure: {}", e)))?;
        ffmpeg::util::log::set_level(ffmpeg::util::log::level::Level::Error);
        FFMPEG_NETWORK_INIT.call_once(ffmpeg::format::network::init);

        let c_url = CString::new(validated_url)
            .map_err(|_| DemuxError::InvalidHeader("stream URL contains interior NUL byte".into()))?;

        let mut options = ffmpeg::Dictionary::new();
        options.set("reconnect", "1");
        options.set("reconnect_streamed", "1");
        options.set("reconnect_on_network_error", "1");
        options.set("reconnect_delay_max", "5");
        options.set("rw_timeout", "10000000");
        options.set(
            "user_agent",
            concat!("Syncverse/", env!("CARGO_PKG_VERSION")),
        );

        let interrupt_opaque = InterruptOpaque::with_flags(cancel, shared_cancel, running);

        // SAFETY:
        // 1. `avformat_alloc_context` allocates a fresh `AVFormatContext`; we verify it is non-null.
        // 2. `interrupt_opaque` owns a heap-allocated `Box<Arc<AtomicBool>>` whose raw pointer
        //    is installed into `(*ps).interrupt_callback.opaque`. It remains alive on the stack
        //    throughout `avformat_open_input` and `avformat_find_stream_info`, and is moved into
        //    `UniversalDemuxer::interrupt_opaque` (dropped strictly AFTER `ictx` closes).
        // 3. On `avformat_open_input` failure, FFmpeg frees `ps` and sets it to null before we
        //    return, so `interrupt_opaque` drops strictly after `AVFormatContext` is freed.
        // 4. On `avformat_find_stream_info` failure, we explicitly call `avformat_close_input(&mut ps)`
        //    before returning, so `interrupt_opaque` drops strictly after `AVFormatContext` closes.
        // 5. `opts` is disowned from `ffmpeg::Dictionary` and immediately re-owned via
        //    `ffmpeg::Dictionary::own(opts)` right after `avformat_open_input` to prevent leaks.
        let ictx = unsafe {
            let mut ps = ffmpeg::ffi::avformat_alloc_context();
            if ps.is_null() {
                return Err(DemuxError::Io(
                    "FFmpeg avformat_alloc_context returned null".into(),
                ));
            }
            (*ps).interrupt_callback = ffmpeg::ffi::AVIOInterruptCB {
                callback: Some(avio_interrupt_callback),
                opaque: interrupt_opaque.as_opaque(),
            };

            let mut opts = options.disown();
            let open_res = ffmpeg::ffi::avformat_open_input(
                &mut ps,
                c_url.as_ptr(),
                std::ptr::null_mut(),
                &mut opts,
            );
            let _remaining_opts = ffmpeg::Dictionary::own(opts);

            if open_res != 0 {
                return Err(DemuxError::Io(format!(
                    "FFmpeg network input open failure: {}",
                    ffmpeg::Error::from(open_res)
                )));
            }

            let info_res = ffmpeg::ffi::avformat_find_stream_info(ps, std::ptr::null_mut());
            if info_res < 0 {
                ffmpeg::ffi::avformat_close_input(&mut ps);
                return Err(DemuxError::Io(format!(
                    "FFmpeg network stream info failure: {}",
                    ffmpeg::Error::from(info_res)
                )));
            }

            ffmpeg::format::context::Input::wrap(ps)
        };

        let mut demuxer = Self::new();
        demuxer.interrupt_opaque = Some(interrupt_opaque);
        demuxer.init_from_context_with_source(ictx, true)?;
        Ok(demuxer)
    }

    /// Internal helper initializing track state and time bases from an open `Input` context.
    fn init_from_context(
        &mut self,
        ictx: ffmpeg::format::context::Input,
    ) -> Result<ContainerInfo, DemuxError> {
        self.init_from_context_with_source(ictx, false)
    }

    /// Internal helper initializing track state and time bases from an open `Input` context,
    /// recording whether the container was opened from a network URL.
    fn init_from_context_with_source(
        &mut self,
        mut ictx: ffmpeg::format::context::Input,
        is_network_source: bool,
    ) -> Result<ContainerInfo, DemuxError> {
        let mut tracks = Vec::new();
        let mut font_attachments = Vec::new();
        let mut total_font_bytes: usize = 0;
        let mut time_bases = Vec::new();
        let mut stream_types = Vec::new();
        let mut frame_rates = Vec::new();
        let mut last_stream_pts_us = Vec::new();
        let mut last_stream_dur_us = Vec::new();
        let mut discard_indices = Vec::new();
        let mut has_attached_pic = false;
        let mut attached_pic_data: Option<Vec<u8>> = None;
        let container_replay_gain = extract_replay_gain_from_dict(ictx.metadata());

        for s in ictx.streams() {
            let s_idx = s.index();
            let tb = s.time_base();
            time_bases.push(tb);

            let r = s.avg_frame_rate();
            let fps = if r.denominator() > 0 && r.numerator() > 0 {
                let f = r.numerator() as f64 / r.denominator() as f64;
                if f.is_finite() && f > 0.0 {
                    Some(f)
                } else {
                    None
                }
            } else {
                let r2 = s.rate();
                if r2.denominator() > 0 && r2.numerator() > 0 {
                    let f = r2.numerator() as f64 / r2.denominator() as f64;
                    if f.is_finite() && f > 0.0 {
                        Some(f)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            frame_rates.push(fps);
            last_stream_pts_us.push(None);
            let default_dur_us = fps
                .filter(|&f| f.is_finite() && f > 0.0)
                .map(|f| (1_000_000.0 / f).round().clamp(1.0, 10_000_000.0) as i64)
                .unwrap_or(0);
            last_stream_dur_us.push(default_dur_us);

            let disp = s.disposition();
            let is_attached_pic = disp.contains(ffmpeg::format::stream::Disposition::ATTACHED_PIC);
            if is_attached_pic {
                has_attached_pic = true;
                if attached_pic_data.is_none() {
                    // SAFETY: `s.as_ptr()` points to a valid `AVStream` owned by `ictx` for the
                    // duration of this loop. We check `attached_pic.data` for non-null and bound
                    // `attached_pic.size` to `1..=MAX_ATTACHED_PIC_BYTES` before slicing.
                    unsafe {
                        let raw_stream = s.as_ptr();
                        if !raw_stream.is_null() {
                            let pkt = &(*raw_stream).attached_pic;
                            if !pkt.data.is_null()
                                && pkt.size > 0
                                && (pkt.size as usize) <= MAX_ATTACHED_PIC_BYTES
                            {
                                let slice = std::slice::from_raw_parts(pkt.data, pkt.size as usize);
                                attached_pic_data = Some(slice.to_vec());
                            }
                        }
                    }
                }
                discard_indices.push(s_idx);
                stream_types.push(TrackType::Unknown);
                continue;
            }

            let is_default = disp.contains(ffmpeg::format::stream::Disposition::DEFAULT);
            let is_forced = disp.contains(ffmpeg::format::stream::Disposition::FORCED);

            let params = s.parameters();
            let track_type = match params.medium() {
                ffmpeg::media::Type::Video => TrackType::Video,
                ffmpeg::media::Type::Audio => TrackType::Audio,
                ffmpeg::media::Type::Subtitle => TrackType::Subtitle,
                ffmpeg::media::Type::Attachment => {
                    let meta = s.metadata();
                    let filename = lookup_metadata_ci(&meta, &["filename", "title"])
                        .unwrap_or_else(|| format!("attachment_{s_idx}"));
                    let mime_type = lookup_metadata_ci(&meta, &["mimetype", "mime_type"])
                        .unwrap_or_default();
                    let codec_name = params.id().name();
                    // SAFETY: `params.as_ptr()` points to a valid `AVCodecParameters` owned by
                    // `ictx` for the duration of this loop; `extradata` is checked non-null and
                    // bounded by `extradata_size` and `MAX_TOTAL_FONT_ATTACHMENT_BYTES`.
                    let (size_bytes, font_data) = unsafe {
                        let raw = params.as_ptr();
                        if !raw.is_null() && (*raw).extradata_size > 0 {
                            let sz = (*raw).extradata_size as usize;
                            let bytes = if is_font_attachment(&filename, &mime_type, codec_name)
                                && !(*raw).extradata.is_null()
                                && total_font_bytes.saturating_add(sz)
                                    <= MAX_TOTAL_FONT_ATTACHMENT_BYTES
                            {
                                let slice = std::slice::from_raw_parts((*raw).extradata, sz);
                                total_font_bytes = total_font_bytes.saturating_add(sz);
                                Some(std::sync::Arc::<[u8]>::from(slice))
                            } else {
                                None
                            };
                            (sz, bytes)
                        } else {
                            (0, None)
                        }
                    };
                    if is_font_attachment(&filename, &mime_type, codec_name) {
                        font_attachments.push(FontAttachment {
                            filename,
                            mime_type,
                            size_bytes,
                            data: font_data,
                        });
                    }
                    discard_indices.push(s_idx);
                    stream_types.push(TrackType::Unknown);
                    continue;
                }
                _ => {
                    discard_indices.push(s_idx);
                    stream_types.push(TrackType::Unknown);
                    continue;
                }
            };
            stream_types.push(track_type);

            let codec_id = params.id().name().to_string();

            // SAFETY: `params.as_ptr()` and `s.as_ptr()` point to valid FFmpeg structs owned by
            // `ictx` for the duration of this loop. All raw pointers (`extradata`, `coded_side_data`,
            // `av_pix_fmt_desc_get`, `av_*_name`) are checked for null and byte-size bounds before access.
            let (
                width,
                height,
                sample_rate,
                channels,
                codec_private,
                sample_aspect_ratio,
                rotation_deg,
                bit_depth,
                pixel_format,
                color_space,
                color_primaries,
                color_transfer,
                color_range,
            ) =
                // SAFETY: `params.as_ptr()` and `s.as_ptr()` point to valid FFmpeg structs owned by
                // `ictx` for the duration of this loop; all nested raw pointers and pixel format
                // discriminants are validated before dereference.
                unsafe {
                let raw = params.as_ptr();
                let raw_stream = s.as_ptr();
                let w = if track_type == TrackType::Video && (*raw).width > 0 {
                    Some((*raw).width as u32)
                } else {
                    None
                };
                let h = if track_type == TrackType::Video && (*raw).height > 0 {
                    Some((*raw).height as u32)
                } else {
                    None
                };
                let sr = if track_type == TrackType::Audio && (*raw).sample_rate > 0 {
                    Some((*raw).sample_rate as f64)
                } else {
                    None
                };
                let ch = if track_type == TrackType::Audio && (*raw).ch_layout.nb_channels > 0 {
                    Some((*raw).ch_layout.nb_channels as u32)
                } else {
                    None
                };
                let extra = if !(*raw).extradata.is_null()
                    && (*raw).extradata_size > 0
                    && ((*raw).extradata_size as usize) <= MAX_EXTRADATA_BYTES
                {
                    let slice = std::slice::from_raw_parts(
                        (*raw).extradata,
                        (*raw).extradata_size as usize,
                    );
                    Some(slice.to_vec())
                } else {
                    None
                };

                let (sar, rot, depth, pix_fmt, cs, cp, trc, cr) = if track_type == TrackType::Video
                {
                    let stream_sar = if !raw_stream.is_null() {
                        (*raw_stream).sample_aspect_ratio
                    } else {
                        ffmpeg::ffi::AVRational { num: 0, den: 1 }
                    };
                    let codec_sar = (*raw).sample_aspect_ratio;
                    let chosen_sar = if stream_sar.num > 0 && stream_sar.den > 0 {
                        Some((stream_sar.num as u32, stream_sar.den as u32))
                    } else if codec_sar.num > 0 && codec_sar.den > 0 {
                        Some((codec_sar.num as u32, codec_sar.den as u32))
                    } else {
                        None
                    };

                    // Extract rotation angle from AV_PKT_DATA_DISPLAYMATRIX side data on codecpar.
                    let mut rot_deg = None;
                    if !(*raw).coded_side_data.is_null() && (*raw).nb_coded_side_data > 0 {
                        let sd = ffmpeg::ffi::av_packet_side_data_get(
                            (*raw).coded_side_data,
                            (*raw).nb_coded_side_data,
                            ffmpeg::ffi::AVPacketSideDataType::AV_PKT_DATA_DISPLAYMATRIX,
                        );
                        if !sd.is_null()
                            && !(*sd).data.is_null()
                            && (*sd).size >= 9 * std::mem::size_of::<i32>()
                        {
                            let mut matrix = [0i32; 9];
                            std::ptr::copy_nonoverlapping(
                                (*sd).data,
                                matrix.as_mut_ptr() as *mut u8,
                                9 * std::mem::size_of::<i32>(),
                            );
                            let ccw = ffmpeg::ffi::av_display_rotation_get(matrix.as_ptr());
                            rot_deg = normalize_display_rotation_deg(ccw);
                        }
                    }

                    let av_pix_fmt = safe_av_pixel_format((*raw).format);
                    let pix_name = av_pix_fmt.and_then(|fmt| {
                        optional_av_name(ffmpeg::ffi::av_get_pix_fmt_name(fmt))
                    });
                    let pix_depth = if let Some(fmt) = av_pix_fmt {
                        let desc = ffmpeg::ffi::av_pix_fmt_desc_get(fmt);
                        if !desc.is_null()
                            && (*desc).nb_components > 0
                            && (*desc).comp[0].depth > 0
                        {
                            Some((*desc).comp[0].depth.clamp(1, 32) as u8)
                        } else if (*raw).bits_per_raw_sample > 0 {
                            Some((*raw).bits_per_raw_sample.clamp(1, 32) as u8)
                        } else {
                            None
                        }
                    } else if (*raw).bits_per_raw_sample > 0 {
                        Some((*raw).bits_per_raw_sample.clamp(1, 32) as u8)
                    } else {
                        None
                    };

                    let cs_name = optional_av_name(ffmpeg::ffi::av_color_space_name((*raw).color_space));
                    let cp_name = optional_av_name(ffmpeg::ffi::av_color_primaries_name(
                        (*raw).color_primaries,
                    ));
                    let trc_name =
                        optional_av_name(ffmpeg::ffi::av_color_transfer_name((*raw).color_trc));
                    let range_name =
                        optional_av_name(ffmpeg::ffi::av_color_range_name((*raw).color_range));

                    (
                        chosen_sar, rot_deg, pix_depth, pix_name, cs_name, cp_name, trc_name,
                        range_name,
                    )
                } else {
                    (None, None, None, None, None, None, None, None)
                };

                (w, h, sr, ch, extra, sar, rot, depth, pix_fmt, cs, cp, trc, cr)
            };

            let mut language = None;
            let mut title = None;
            let metadata = s.metadata();
            if let Some(lang) = metadata.get("language").or_else(|| metadata.get("lang")) {
                let trimmed = lang.trim();
                if !trimmed.is_empty() {
                    language = Some(trimmed.to_string());
                }
            }
            if let Some(t) = metadata.get("title").or_else(|| metadata.get("handler_name")) {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    title = Some(trimmed.to_string());
                }
            }

            // Fallback: check legacy "rotate" stream metadata tag if display matrix wasn't present.
            let rotation_deg = rotation_deg.or_else(|| {
                if track_type == TrackType::Video {
                    metadata
                        .get("rotate")
                        .and_then(|v| v.trim().parse::<f64>().ok())
                        .map(|deg| (deg.rem_euclid(360.0).round() as i32) % 360)
                } else {
                    None
                }
            });

            let stream_rg = extract_replay_gain_from_dict(metadata);
            let replay_gain = if track_type == TrackType::Audio {
                merge_replay_gain(stream_rg, container_replay_gain.as_ref())
            } else {
                stream_rg
            };

            tracks.push(TrackInfo {
                track_id: s_idx as u64,
                track_type,
                codec_id,
                language,
                title,
                width,
                height,
                sample_rate,
                channels,
                codec_private,
                is_default,
                is_forced,
                sample_aspect_ratio,
                rotation_deg,
                bit_depth,
                pixel_format,
                color_space,
                color_primaries,
                color_transfer,
                color_range,
                replay_gain,
            });
        }

        if !discard_indices.is_empty() {
            // SAFETY: `ictx.as_mut_ptr()` returns a valid, non-null `AVFormatContext` pointer.
            // Every index in `discard_indices` came from `ictx.streams()`, so it is strictly less
            // than `(*raw_ctx).nb_streams as usize` and points to a valid `AVStream`.
            unsafe {
                let raw_ctx = ictx.as_mut_ptr();
                if !raw_ctx.is_null() && !(*raw_ctx).streams.is_null() {
                    let nb_streams = (*raw_ctx).nb_streams as usize;
                    for idx in discard_indices {
                        if idx < nb_streams {
                            let stream_ptr = *(*raw_ctx).streams.add(idx);
                            if !stream_ptr.is_null() {
                                (*stream_ptr).discard = ffmpeg::ffi::AVDiscard::AVDISCARD_ALL;
                            }
                        }
                    }
                }
            }
        }


        // Duration in AV_TIME_BASE units (microseconds).
        let duration_ms = if ictx.duration() > 0 {
            Some((ictx.duration() / 1000) as u64)
        } else {
            None
        };

        // SAFETY: `ictx.as_ptr()` returns a non-null pointer to an open AVFormatContext.
        // We read `start_time` and ensure it is positive and not AV_NOPTS_VALUE.
        let start_time_us = unsafe {
            let raw = ictx.as_ptr();
            let st = (*raw).start_time;
            if st != ffmpeg::ffi::AV_NOPTS_VALUE && st > 0 {
                st
            } else {
                let mut min_st = i64::MAX;
                for s in ictx.streams() {
                    if s.disposition()
                        .contains(ffmpeg::format::stream::Disposition::ATTACHED_PIC)
                    {
                        continue;
                    }
                    let s_st = s.start_time();
                    if s_st != ffmpeg::ffi::AV_NOPTS_VALUE && s_st > 0 {
                        let tb = s.time_base();
                        if tb.numerator() > 0 && tb.denominator() > 0 {
                            let us = ((s_st as i128 * tb.numerator() as i128 * 1_000_000)
                                / tb.denominator() as i128)
                                .clamp(0, i64::MAX as i128) as i64;
                            if us > 0 && us < min_st {
                                min_st = us;
                            }
                        }
                    }
                }
                if min_st != i64::MAX {
                    min_st
                } else {
                    0
                }
            }
        };

        let mut chapters = Vec::new();
        for ch in ictx.chapters() {
            let id = ch.id();
            let tb = ch.time_base();
            let (num, den) = if tb.numerator() > 0 && tb.denominator() > 0 {
                (tb.numerator() as i128, tb.denominator() as i128)
            } else {
                (1i128, 1_000_000i128)
            };
            let raw_start = ch.start();
            let raw_end = ch.end();
            let start_us = if raw_start != ffmpeg::ffi::AV_NOPTS_VALUE {
                (raw_start as i128 * num * 1_000_000) / den
            } else {
                start_time_us as i128
            };
            let end_us = if raw_end != ffmpeg::ffi::AV_NOPTS_VALUE {
                (raw_end as i128 * num * 1_000_000) / den
            } else {
                start_us
            };
            let norm_start_us = (start_us - start_time_us as i128).max(0);
            let norm_end_us = (end_us - start_time_us as i128).max(norm_start_us);
            let start_ms = (norm_start_us / 1000).clamp(0, u64::MAX as i128) as u64;
            let end_ms = (norm_end_us / 1000).clamp(0, u64::MAX as i128) as u64;
            let title = ch
                .metadata()
                .get("title")
                .map(String::from)
                .unwrap_or_else(|| format!("Chapter {}", id));
            chapters.push(crate::traits::MediaChapter {
                id,
                title,
                start_ms,
                end_ms,
            });
        }
        chapters.sort_by_key(|c| (c.start_ms, c.end_ms, c.id));

        let has_video_stream = tracks.iter().any(|t| t.track_type == TrackType::Video);

        let preferred_seek_stream_index = tracks
            .iter()
            .find(|t| t.track_type == TrackType::Video)
            .or_else(|| tracks.iter().find(|t| t.track_type == TrackType::Audio))
            .map(|t| t.track_id as usize);

        let is_live_stream = is_network_source && duration_ms.unwrap_or(0) == 0;

        let info = ContainerInfo {
            duration_ms,
            timescale: 1_000_000,
            tracks,
            chapters,
            replay_gain: container_replay_gain,
            font_attachments,
            has_video_stream,
            has_attached_pic,
            is_live_stream,
        };

        self.time_bases = time_bases;
        self.stream_types = stream_types;
        self.frame_rates = frame_rates;
        self.last_stream_pts_us = last_stream_pts_us;
        self.last_stream_dur_us = last_stream_dur_us;
        self.fallback_pts_us = None;
        self.fallback_dur_us = 0;
        self.attached_pic_data = attached_pic_data;
        self.info = Some(info.clone());
        self.ictx = Some(ictx);
        self.peeked_packet = None;
        self.start_time_us = start_time_us;
        self.preferred_seek_stream_index = preferred_seek_stream_index;

        Ok(info)
    }

    /// Returns the presentation start time offset in microseconds (AV_TIME_BASE units).
    pub fn start_time_us(&self) -> i64 {
        self.start_time_us
    }

    /// Configures which streams remain active during demuxing and discards all others at the
    /// container demuxer level (`AVDISCARD_ALL`).
    ///
    /// - Attached-picture, data, attachment, and unknown streams are always discarded.
    /// - Video streams are kept only if their stream index equals `video_id`.
    /// - Audio streams are kept only if their stream index equals `audio_id`.
    /// - Subtitle streams are kept only if `keep_subtitles` is `true`.
    ///
    /// Any buffered post-seek packet belonging to a newly discarded stream is dropped, and
    /// `preferred_seek_stream_index` is updated to `video_id.or(audio_id)`.
    pub fn set_active_streams(
        &mut self,
        video_id: Option<u64>,
        audio_id: Option<u64>,
        keep_subtitles: bool,
    ) {
        let Some(ictx) = self.ictx.as_mut() else {
            return;
        };

        let mut discarded_tracks = Vec::new();

        // SAFETY: `ictx.as_mut_ptr()` returns a valid, non-null `AVFormatContext` owned by `self.ictx`.
        // `nb_streams` bounds the `streams` pointer array, and each non-null entry points to a valid
        // `AVStream` owned by `ictx`.
        unsafe {
            let raw_ctx = ictx.as_mut_ptr();
            if raw_ctx.is_null() || (*raw_ctx).streams.is_null() {
                return;
            }
            let nb_streams = (*raw_ctx).nb_streams as usize;
            for i in 0..nb_streams {
                let stream_ptr = *(*raw_ctx).streams.add(i);
                if stream_ptr.is_null() {
                    continue;
                }
                let stream_id = (*stream_ptr).index as u64;
                let is_attached_pic =
                    ((*stream_ptr).disposition & ffmpeg::ffi::AV_DISPOSITION_ATTACHED_PIC) != 0;
                let codecpar = (*stream_ptr).codecpar;
                let media_type = if !codecpar.is_null() {
                    ffmpeg::media::Type::from((*codecpar).codec_type)
                } else {
                    ffmpeg::media::Type::Unknown
                };

                let discard = if is_attached_pic {
                    ffmpeg::ffi::AVDiscard::AVDISCARD_ALL
                } else {
                    match media_type {
                        ffmpeg::media::Type::Video => {
                            if Some(stream_id) == video_id {
                                ffmpeg::ffi::AVDiscard::AVDISCARD_DEFAULT
                            } else {
                                ffmpeg::ffi::AVDiscard::AVDISCARD_ALL
                            }
                        }
                        ffmpeg::media::Type::Audio => {
                            if Some(stream_id) == audio_id {
                                ffmpeg::ffi::AVDiscard::AVDISCARD_DEFAULT
                            } else {
                                ffmpeg::ffi::AVDiscard::AVDISCARD_ALL
                            }
                        }
                        ffmpeg::media::Type::Subtitle => {
                            if keep_subtitles {
                                ffmpeg::ffi::AVDiscard::AVDISCARD_DEFAULT
                            } else {
                                ffmpeg::ffi::AVDiscard::AVDISCARD_ALL
                            }
                        }
                        _ => ffmpeg::ffi::AVDiscard::AVDISCARD_ALL,
                    }
                };

                (*stream_ptr).discard = discard;
                if discard == ffmpeg::ffi::AVDiscard::AVDISCARD_ALL {
                    discarded_tracks.push(stream_id);
                }
            }
        }

        if let Some((_, ref meta)) = self.peeked_packet {
            if discarded_tracks.contains(&meta.track_id) {
                self.peeked_packet = None;
            }
        }

        self.preferred_seek_stream_index = video_id.or(audio_id).map(|id| id as usize);
    }

    /// Selects a single active embedded subtitle track (`Some(track_id)`) or disables all
    /// embedded subtitle tracks (`None`) at the demuxer level (`AVDISCARD_ALL`), without
    /// altering active video or audio streams.
    ///
    /// Prevents demuxing dozens of unused Blu-ray PGS/ASS subtitle streams when only one
    /// subtitle track is selected. Clears `peeked_packet` if it belonged to a newly discarded
    /// subtitle stream.
    pub fn set_active_subtitle_track(&mut self, subtitle_id: Option<u64>) {
        self.set_active_subtitle_tracks(subtitle_id, None);
    }

    /// Selects up to two active embedded subtitle tracks (`primary_id` and `secondary_id` for
    /// dual-subtitle playback) while discarding all other embedded subtitle streams via
    /// `AVDISCARD_ALL`, without altering active video or audio streams.
    pub fn set_active_subtitle_tracks(
        &mut self,
        primary_id: Option<u64>,
        secondary_id: Option<u64>,
    ) {
        let Some(ictx) = self.ictx.as_mut() else {
            return;
        };

        let mut discarded_subtitles = Vec::new();

        // SAFETY: `ictx.as_mut_ptr()` returns a valid, non-null `AVFormatContext` owned by `self.ictx`.
        // `nb_streams` bounds `streams`, and each non-null entry points to a valid `AVStream`.
        unsafe {
            let raw_ctx = ictx.as_mut_ptr();
            if raw_ctx.is_null() || (*raw_ctx).streams.is_null() {
                return;
            }
            let nb_streams = (*raw_ctx).nb_streams as usize;
            for i in 0..nb_streams {
                let stream_ptr = *(*raw_ctx).streams.add(i);
                if stream_ptr.is_null() {
                    continue;
                }
                let codecpar = (*stream_ptr).codecpar;
                if codecpar.is_null() {
                    continue;
                }
                if ffmpeg::media::Type::from((*codecpar).codec_type) != ffmpeg::media::Type::Subtitle
                {
                    continue;
                }
                let stream_id = (*stream_ptr).index as u64;
                let keep = Some(stream_id) == primary_id || Some(stream_id) == secondary_id;
                let discard = if keep {
                    ffmpeg::ffi::AVDiscard::AVDISCARD_DEFAULT
                } else {
                    discarded_subtitles.push(stream_id);
                    ffmpeg::ffi::AVDiscard::AVDISCARD_ALL
                };
                (*stream_ptr).discard = discard;
            }
        }

        if let Some((_, ref meta)) = self.peeked_packet {
            if discarded_subtitles.contains(&meta.track_id) {
                self.peeked_packet = None;
            }
        }
    }

    /// Returns `true` if the given stream index currently has `AVDISCARD_ALL` set.
    fn is_stream_discarded(&self, stream_idx: usize) -> bool {
        let Some(ictx) = self.ictx.as_ref() else {
            return false;
        };
        // SAFETY: `ictx.as_ptr()` returns a valid, non-null `AVFormatContext` owned by `self.ictx`.
        // We check `streams` non-null and bounds-check `stream_idx < (*raw).nb_streams as usize`
        // before dereferencing `streams[stream_idx]`.
        unsafe {
            let raw = ictx.as_ptr();
            if raw.is_null() || (*raw).streams.is_null() || stream_idx >= (*raw).nb_streams as usize
            {
                return false;
            }
            let stream_ptr = *(*raw).streams.add(stream_idx);
            if stream_ptr.is_null() {
                return false;
            }
            (*stream_ptr).discard == ffmpeg::ffi::AVDiscard::AVDISCARD_ALL
        }
    }

    /// Normalizes raw packet timestamps and metadata against container start time without copying
    /// the packet's compressed bitstream payload into a Rust `Vec<u8>`.
    ///
    /// When both `PTS` and `DTS` are absent (`AV_NOPTS_VALUE`), synthesizes a monotonic fallback
    /// timestamp from the stream's last emitted PTS plus packet/FPS duration with zero heap
    /// allocations.
    fn normalize_packet_meta(&mut self, packet: &ffmpeg::Packet) -> RawPacketMeta {
        let s_idx = packet.stream();
        let tb = if s_idx < self.time_bases.len() {
            self.time_bases[s_idx]
        } else {
            ffmpeg::Rational(1, 1000)
        };

        let (num, den) = if tb.numerator() > 0 && tb.denominator() > 0 {
            (tb.numerator() as i128, tb.denominator() as i128)
        } else {
            (1i128, 1000i128)
        };

        let dur_us = if packet.duration() > 0 {
            let d = ((packet.duration() as i128 * num * 1_000_000) / den)
                .clamp(0, i64::MAX as i128) as i64;
            if d > 0 {
                if let Some(slot) = self.last_stream_dur_us.get_mut(s_idx) {
                    *slot = d;
                } else {
                    self.fallback_dur_us = d;
                }
                Some(d)
            } else {
                None
            }
        } else {
            None
        };

        let valid_raw_pts = packet
            .pts()
            .filter(|&v| v != ffmpeg::ffi::AV_NOPTS_VALUE)
            .or_else(|| {
                packet
                    .dts()
                    .filter(|&v| v != ffmpeg::ffi::AV_NOPTS_VALUE)
            });

        let pts_us = if let Some(raw_pts) = valid_raw_pts {
            let raw_pts_us = (raw_pts as i128 * num * 1_000_000) / den;
            // Preserve signed negative edit-list/priming PTS offsets in `pts_us` while clamping
            // unsigned `pts_ms` cleanly to `0`.
            let norm_pts_us = raw_pts_us - self.start_time_us as i128;
            let clamped = norm_pts_us.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
            if let Some(slot) = self.last_stream_pts_us.get_mut(s_idx) {
                *slot = Some(clamped);
            } else {
                self.fallback_pts_us = Some(clamped);
            }
            clamped
        } else {
            // Missing / AV_NOPTS_VALUE timestamp: synthesize monotonic fallback PTS without allocating.
            let prev = self
                .last_stream_pts_us
                .get(s_idx)
                .copied()
                .flatten()
                .or(if s_idx >= self.last_stream_pts_us.len() {
                    self.fallback_pts_us
                } else {
                    None
                });
            let step = dur_us
                .or_else(|| {
                    self.last_stream_dur_us
                        .get(s_idx)
                        .copied()
                        .filter(|&d| d > 0)
                })
                .or(if s_idx >= self.last_stream_dur_us.len() && self.fallback_dur_us > 0 {
                    Some(self.fallback_dur_us)
                } else {
                    None
                })
                .unwrap_or(0);
            let synth = match prev {
                Some(prev_us) => prev_us.saturating_add(step),
                None => 0,
            };
            if let Some(slot) = self.last_stream_pts_us.get_mut(s_idx) {
                *slot = Some(synth);
            } else {
                self.fallback_pts_us = Some(synth);
            }
            synth
        };

        let pts_ms = (pts_us.max(0) as u64) / 1000;

        let dts_ms = packet
            .dts()
            .filter(|&dts| dts != ffmpeg::ffi::AV_NOPTS_VALUE)
            .map(|dts| {
                let dts_us = (dts as i128 * num * 1_000_000) / den;
                let norm_dts_us = (dts_us - self.start_time_us as i128).max(0);
                (norm_dts_us / 1000).min(u64::MAX as i128) as u64
            });

        let duration_ms = dur_us.map(|d| (d as u64) / 1000);
        let is_keyframe = packet.is_key();
        let media_type = self
            .stream_types
            .get(s_idx)
            .copied()
            .unwrap_or(TrackType::Unknown);

        // Extract Opus/AAC gapless skip_samples & discard_padding from AV_PKT_DATA_SKIP_SAMPLES
        // (10-byte little-endian struct: [u32 skip_samples, u32 discard_padding, u8 skip_reason, u8 discard_reason]).
        let (skip_samples, discard_padding) = {
            let mut sd_size: usize = 0;
            // SAFETY: `packet.as_ptr()` is a valid `AVPacket` owned by `packet`;
            // `av_packet_get_side_data` returns NULL or a pointer valid for `sd_size` bytes.
            unsafe {
                let sd_ptr = ffmpeg::ffi::av_packet_get_side_data(
                    packet.as_ptr(),
                    ffmpeg::ffi::AVPacketSideDataType::AV_PKT_DATA_SKIP_SAMPLES,
                    &mut sd_size,
                );
                if !sd_ptr.is_null() && sd_size >= 8 {
                    let bytes = std::slice::from_raw_parts(sd_ptr, 8);
                    (
                        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                        u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
                    )
                } else {
                    (0, 0)
                }
            }
        };

        RawPacketMeta {
            stream_index: s_idx,
            track_id: s_idx as u64,
            media_type,
            pts_ms,
            pts_us,
            dts_ms,
            duration_ms,
            is_keyframe,
            skip_samples,
            discard_padding,
        }
    }

    /// Materializes a [`DemuxPacket`] (copying payload bytes into a `Vec<u8>`) from already-computed
    /// [`RawPacketMeta`] and its backing `ffmpeg::Packet`.
    #[inline]
    fn demux_packet_from_raw(meta: RawPacketMeta, packet: &ffmpeg::Packet) -> DemuxPacket {
        DemuxPacket {
            track_id: meta.track_id,
            pts_ms: meta.pts_ms,
            pts_us: meta.pts_us,
            dts_ms: meta.dts_ms,
            duration_ms: meta.duration_ms,
            is_keyframe: meta.is_keyframe,
            data: packet.data().unwrap_or(&[]).to_vec(),
            skip_samples: meta.skip_samples,
            discard_padding: meta.discard_padding,
        }
    }

    /// Normalizes raw packet timestamps against container start time to yield 0-based timestamps.
    ///
    /// When both `PTS` and `DTS` are absent (`AV_NOPTS_VALUE`), synthesizes a monotonic fallback
    /// timestamp from the stream's last emitted PTS plus packet/FPS duration with zero heap
    /// allocations.
    #[cfg_attr(not(test), allow(dead_code))]
    fn normalize_packet(&mut self, packet: &ffmpeg::Packet) -> DemuxPacket {
        let meta = self.normalize_packet_meta(packet);
        Self::demux_packet_from_raw(meta, packet)
    }

    /// Reads the next active media packet directly into caller-owned `pkt` without copying its
    /// compressed payload bytes into a Rust `Vec<u8>`.
    ///
    /// Unreferences any previous contents of `pkt` before reading so callers can reuse a single
    /// `ffmpeg::Packet` across the entire demux loop with zero per-packet Rust heap allocations
    /// and zero `AVBufferRef` leaks. Honors post-seek buffered keyframes, discarded streams,
    /// bounded empty-packet skips, and bounded `InvalidData` resync retries identically to
    /// [`Demuxer::read_packet`].
    pub fn read_raw_packet_into(
        &mut self,
        pkt: &mut ffmpeg::Packet,
    ) -> Result<Option<RawPacketMeta>, DemuxError> {
        if let Some((raw_pkt, meta)) = self.peeked_packet.take() {
            *pkt = raw_pkt;
            return Ok(Some(meta));
        }

        if self.ictx.is_none() {
            return Err(DemuxError::InvalidHeader(
                "UniversalDemuxer not initialized".into(),
            ));
        }

        let mut consecutive_invalid_data = 0usize;
        let mut consecutive_empty_packets = 0usize;
        loop {
            // SAFETY: `pkt.as_mut_ptr()` points to a valid `AVPacket` exclusively borrowed by
            // `pkt`. Unreferencing before `av_read_frame` releases any previous packet's
            // `AVBufferRef`/side-data so reusing `pkt` across iterations never leaks memory.
            unsafe {
                ffmpeg::ffi::av_packet_unref(pkt.as_mut_ptr());
            }
            let read_res = {
                let ictx = self.ictx.as_mut().expect("ictx checked above");
                pkt.read(ictx)
            };
            match read_res {
                Ok(()) => {
                    consecutive_invalid_data = 0;
                    if self.is_stream_discarded(pkt.stream()) {
                        continue;
                    }
                    if pkt.size() == 0 || pkt.data().is_none_or(|d| d.is_empty()) {
                        consecutive_empty_packets += 1;
                        if consecutive_empty_packets > MAX_CONSECUTIVE_EMPTY_PACKETS {
                            return Err(DemuxError::CorruptedBlock(format!(
                                "exceeded {MAX_CONSECUTIVE_EMPTY_PACKETS} consecutive 0-byte packets while demuxing"
                            )));
                        }
                        continue;
                    }
                    return Ok(Some(self.normalize_packet_meta(pkt)));
                }
                Err(ffmpeg::Error::Eof) => {
                    // SAFETY: `pkt.as_mut_ptr()` is a valid `AVPacket`; ensure it is cleanly empty on EOF.
                    unsafe {
                        ffmpeg::ffi::av_packet_unref(pkt.as_mut_ptr());
                    }
                    return Ok(None);
                }
                Err(ffmpeg::Error::InvalidData) => {
                    consecutive_invalid_data += 1;
                    if consecutive_invalid_data > MAX_CONSECUTIVE_INVALID_DATA_RETRIES {
                        return Err(DemuxError::CorruptedBlock(format!(
                            "exceeded {MAX_CONSECUTIVE_INVALID_DATA_RETRIES} consecutive InvalidData packets while demuxing"
                        )));
                    }
                    // Skip corrupt packet and attempt to re-sync within bounded retry cap
                    continue;
                }
                Err(e) => {
                    return Err(DemuxError::Io(format!("FFmpeg demuxing error: {}", e)));
                }
            }
        }
    }

    /// Returns a reference to the active container metadata, if initialized.
    pub fn container_info(&self) -> Option<&ContainerInfo> {
        self.info.as_ref()
    }

    /// Returns embedded album cover-art packet bytes (`AV_DISPOSITION_ATTACHED_PIC`), if present.
    #[inline]
    pub fn attached_pic(&self) -> Option<&[u8]> {
        self.attached_pic_data.as_deref()
    }

    /// Returns the slice of chapters declared in this media container.
    pub fn chapters(&self) -> &[crate::traits::MediaChapter] {
        self.info
            .as_ref()
            .map(|i| i.chapters.as_slice())
            .unwrap_or(&[])
    }

    /// Returns the slice of embedded font attachments declared in this media container.
    pub fn font_attachments(&self) -> &[FontAttachment] {
        self.info
            .as_ref()
            .map(|i| i.font_attachments.as_slice())
            .unwrap_or(&[])
    }

    /// Returns the FFmpeg codec parameters and rational time base for a given track ID, if available.
    pub fn stream_params(
        &self,
        track_id: u64,
    ) -> Option<(ffmpeg::codec::Parameters, ffmpeg::Rational)> {
        self.ictx.as_ref().and_then(|ctx| {
            ctx.streams()
                .find(|s| s.index() as u64 == track_id)
                .map(|s| (s.parameters(), s.time_base()))
        })
    }

    /// Returns the FFmpeg codec parameters and rational time base for a subtitle track ID, if available.
    pub fn subtitle_stream_params(
        &self,
        track_id: u64,
    ) -> Option<(ffmpeg::codec::Parameters, ffmpeg::Rational)> {
        self.ictx.as_ref().and_then(|ctx| {
            ctx.streams()
                .find(|s| {
                    s.index() as u64 == track_id
                        && s.parameters().medium() == ffmpeg::media::Type::Subtitle
                })
                .map(|s| (s.parameters(), s.time_base()))
        })
    }

    /// Returns the FFmpeg codec parameters for a given stream index, if available.
    pub fn stream_parameters(&self, stream_index: usize) -> Option<ffmpeg::codec::Parameters> {
        self.ictx.as_ref().and_then(|ctx| {
            ctx.streams().find(|s| s.index() == stream_index).map(|s| s.parameters())
        })
    }

    /// Returns the rational time base (numerator, denominator) for a given stream index, if available.
    pub fn stream_time_base(&self, stream_index: usize) -> Option<(i32, i32)> {
        self.time_bases.get(stream_index).map(|tb| (tb.numerator(), tb.denominator()))
    }

    /// Returns the detected frame rate (FPS) for a given stream index, if available.
    pub fn stream_frame_rate(&self, stream_index: usize) -> Option<f64> {
        self.frame_rates.get(stream_index).copied().flatten()
    }
}


impl Demuxer for UniversalDemuxer {
    fn probe(reader: &mut (dyn ReadSeek + Send)) -> Result<bool, DemuxError> {
        let start_pos = reader
            .stream_position()
            .map_err(|e| DemuxError::Io(e.to_string()))?;
        let mut buf = vec![0u8; 4096 + 64];
        let n = reader
            .read(&mut buf[..4096])
            .map_err(|e| DemuxError::Io(e.to_string()))?;
        reader
            .seek(SeekFrom::Start(start_pos))
            .map_err(|e| DemuxError::Io(e.to_string()))?;

        if n < 4 {
            return Ok(false);
        }

        // Ensure buffer after `n` bytes contains at least AVPROBE_PADDING_SIZE (32 bytes) of zeroes
        buf[n..n + 64].fill(0);

        // 1. FFmpeg C probe via av_probe_input_format
        let probe_data = ffmpeg::ffi::AVProbeData {
            filename: std::ptr::null(),
            buf: buf.as_mut_ptr(),
            buf_size: n as std::ffi::c_int,
            mime_type: std::ptr::null(),
        };

        // SAFETY: `buf` is a valid heap-allocated byte buffer of length at least `n + 64`,
        // guaranteed to have at least `AVPROBE_PADDING_SIZE` (32 bytes) of zero-padding
        // following the `n` valid bytes indicated by `buf_size`. `av_probe_input_format`
        // inspects the buffer to determine format and does not retain or free the pointer.
        let fmt = unsafe { ffmpeg::ffi::av_probe_input_format(&probe_data, 1) };
        if !fmt.is_null() {
            return Ok(true);
        }

        // 2. Container magic fallback heuristic
        let b = &buf[..n];
        if b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            return Ok(true); // MKV/WebM
        }
        if b.len() >= 8
            && matches!(
                &b[4..8],
                b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free" | b"skip" | b"qt  "
            )
        {
            return Ok(true); // MP4/MOV
        }
        if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"AVI " {
            return Ok(true); // AVI
        }
        if b.len() >= 188 && b[0] == 0x47 {
            return Ok(true); // MPEG-TS
        }
        if b.len() >= 3 && &b[0..3] == b"FLV" {
            return Ok(true); // FLV
        }
        if b.len() >= 4 && &b[0..4] == b"OggS" {
            return Ok(true); // OGG
        }

        Ok(false)
    }

    fn init(&mut self, reader: Box<dyn ReadSeek + Send>) -> Result<ContainerInfo, DemuxError> {
        ffmpeg::init().map_err(|e| DemuxError::Io(format!("FFmpeg init failure: {}", e)))?;
        ffmpeg::util::log::set_level(ffmpeg::util::log::level::Level::Error);
        let stream_io = ffmpeg::format::context::StreamIo::from_read_seek(reader)
            .map_err(|e| DemuxError::Io(format!("StreamIo creation failure: {}", e)))?;
        let ictx = ffmpeg::format::input_from_stream(stream_io, None, None)
            .map_err(|e| DemuxError::Io(format!("FFmpeg input_from_stream failure: {}", e)))?;
        self.init_from_context(ictx)
    }

    fn read_packet(&mut self) -> Result<Option<DemuxPacket>, DemuxError> {
        let mut packet = ffmpeg::Packet::empty();
        match self.read_raw_packet_into(&mut packet)? {
            Some(meta) => Ok(Some(Self::demux_packet_from_raw(meta, &packet))),
            None => Ok(None),
        }
    }

    fn seek_to(&mut self, target_pts_ms: u64) -> Result<u64, DemuxError> {
        self.peeked_packet = None;
        self.last_stream_pts_us.fill(None);
        self.fallback_pts_us = None;

        let is_zero_duration = self
            .info
            .as_ref()
            .is_some_and(|i| i.duration_ms == Some(0));
        let effective_target_ms = if is_zero_duration { 0 } else { target_pts_ms };
        let clamped_target_ms = effective_target_ms.min((i64::MAX / 1000) as u64) as i64;
        let target_us = self
            .start_time_us
            .saturating_add(clamped_target_ms.saturating_mul(1000));

        let preferred_stream = self
            .preferred_seek_stream_index
            .and_then(|idx| self.time_bases.get(idx).copied().map(|tb| (idx, tb)))
            .filter(|(_, tb)| tb.numerator() > 0 && tb.denominator() > 0);

        {
            let ictx = match self.ictx.as_mut() {
                Some(ctx) => ctx,
                None => {
                    return Err(DemuxError::InvalidHeader(
                        "UniversalDemuxer not initialized".into(),
                    ));
                }
            };
            ictx.clear_interrupt();

            let av_time_base_q = ffmpeg::ffi::AVRational {
                num: 1,
                den: ffmpeg::ffi::AV_TIME_BASE,
            };

            let (stream_index, stream_ts) = if let Some((idx, tb)) = preferred_stream {
                // SAFETY: `av_rescale_q` is a pure integer rational scaling function with no pointer arguments.
                let ts = unsafe { ffmpeg::ffi::av_rescale_q(target_us, av_time_base_q, tb.into()) };
                (idx as std::ffi::c_int, ts)
            } else {
                (-1 as std::ffi::c_int, target_us)
            };

            // SAFETY: `ictx.as_mut_ptr()` returns a valid, non-null `AVFormatContext` pointer owned by `self.ictx`.
            // `stream_index` is either `-1` (`AV_TIME_BASE`) or a validated stream index from `self.time_bases`.
            let seek_ret = unsafe {
                let raw_ctx = ictx.as_mut_ptr();
                let mut ret = ffmpeg::ffi::avformat_seek_file(
                    raw_ctx,
                    stream_index,
                    i64::MIN,
                    stream_ts,
                    stream_ts,
                    ffmpeg::ffi::AVSEEK_FLAG_BACKWARD as std::ffi::c_int,
                );
                if ret < 0 {
                    // Fallback: target may precede first keyframe (e.g. priming delay or target == 0).
                    ret = ffmpeg::ffi::avformat_seek_file(
                        raw_ctx,
                        stream_index,
                        stream_ts,
                        stream_ts,
                        i64::MAX,
                        0,
                    );
                }
                if ret < 0 && stream_index != -1 {
                    ret = ffmpeg::ffi::avformat_seek_file(
                        raw_ctx,
                        -1,
                        i64::MIN,
                        target_us,
                        target_us,
                        ffmpeg::ffi::AVSEEK_FLAG_BACKWARD as std::ffi::c_int,
                    );
                    if ret < 0 {
                        ret = ffmpeg::ffi::avformat_seek_file(
                            raw_ctx,
                            -1,
                            target_us,
                            target_us,
                            i64::MAX,
                            0,
                        );
                    }
                }
                if ret < 0 {
                    ret = ffmpeg::ffi::avformat_seek_file(
                        raw_ctx,
                        -1,
                        self.start_time_us,
                        self.start_time_us,
                        i64::MAX,
                        0,
                    );
                }
                if ret < 0 {
                    ret = ffmpeg::ffi::avformat_seek_file(raw_ctx, -1, 0, 0, i64::MAX, 0);
                }
                if ret < 0 {
                    ret = ffmpeg::ffi::avformat_seek_file(
                        raw_ctx,
                        -1,
                        i64::MIN,
                        target_us,
                        i64::MAX,
                        0,
                    );
                }
                ret
            };

            if seek_ret < 0 {
                if is_zero_duration {
                    return Ok(0);
                }
                return Err(DemuxError::Io(format!(
                    "FFmpeg seek failure: {}",
                    ffmpeg::Error::from(seek_ret)
                )));
            }
        }

        // Read the first active packet after seek to establish the exact landed PTS and buffer it
        // in `self.peeked_packet` so the post-seek keyframe is never dropped or unnecessarily copied.
        let mut packet = ffmpeg::Packet::empty();
        let mut consecutive_invalid_data = 0usize;
        let mut consecutive_empty_packets = 0usize;
        loop {
            // SAFETY: `packet.as_mut_ptr()` points to a valid `AVPacket` owned by `packet`;
            // unreferencing before reading prevents buffer leaks when retrying skipped packets.
            unsafe {
                ffmpeg::ffi::av_packet_unref(packet.as_mut_ptr());
            }
            let read_res = {
                let ictx = self.ictx.as_mut().expect("ictx checked above");
                packet.read(ictx)
            };
            match read_res {
                Ok(()) => {
                    consecutive_invalid_data = 0;
                    if self.is_stream_discarded(packet.stream()) {
                        continue;
                    }
                    if packet.size() == 0 || packet.data().is_none_or(|d| d.is_empty()) {
                        consecutive_empty_packets += 1;
                        if consecutive_empty_packets > MAX_CONSECUTIVE_EMPTY_PACKETS {
                            return Err(DemuxError::CorruptedBlock(format!(
                                "exceeded {MAX_CONSECUTIVE_EMPTY_PACKETS} consecutive 0-byte packets after seek"
                            )));
                        }
                        continue;
                    }
                    let meta = self.normalize_packet_meta(&packet);
                    let landed_pts = meta.pts_ms;
                    self.peeked_packet = Some((packet, meta));
                    return Ok(landed_pts);
                }
                Err(ffmpeg::Error::InvalidData) => {
                    consecutive_invalid_data += 1;
                    if consecutive_invalid_data > MAX_CONSECUTIVE_INVALID_DATA_RETRIES {
                        return Err(DemuxError::CorruptedBlock(format!(
                            "exceeded {MAX_CONSECUTIVE_INVALID_DATA_RETRIES} consecutive InvalidData packets after seek"
                        )));
                    }
                    continue;
                }
                Err(ffmpeg::Error::Eof) => return Ok(effective_target_ms),
                Err(e) => return Err(DemuxError::Io(format!("FFmpeg read post-seek error: {e}"))),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_display_rotation_and_replay_gain_tag_parsers() {
        // FFmpeg av_display_rotation_get returns CCW degrees; display needs CW degrees in [0, 360)
        assert_eq!(normalize_display_rotation_deg(0.0), Some(0));
        assert_eq!(normalize_display_rotation_deg(-90.0), Some(90));
        assert_eq!(normalize_display_rotation_deg(90.0), Some(270));
        assert_eq!(normalize_display_rotation_deg(-180.0), Some(180));
        assert_eq!(normalize_display_rotation_deg(180.0), Some(180));
        assert_eq!(normalize_display_rotation_deg(f64::NAN), None);

        assert!((parse_rg_db("-6.42 dB").unwrap() - (-6.42)).abs() < 1e-4);
        assert!((parse_rg_peak("0.985").unwrap() - 0.985).abs() < 1e-5);
        assert!((parse_r128_db("-512").unwrap() - (-2.0)).abs() < 1e-5);
    }

    #[test]
    fn test_normalize_packet_preserves_negative_edit_list_pts_us() {
        let mut demuxer = UniversalDemuxer::new();
        demuxer.time_bases = vec![ffmpeg::Rational(1, 48_000)];
        demuxer.start_time_us = 0;

        let mut pkt = ffmpeg::Packet::copy(&[1u8, 2, 3, 4]);
        pkt.set_stream(0);
        // -1024 samples at 48 kHz = -21,333 us (standard AAC priming edit-list offset)
        pkt.set_pts(Some(-1024));
        pkt.set_dts(Some(-1024));

        let norm = demuxer.normalize_packet(&pkt);
        assert_eq!(norm.pts_us, -21_333);
        assert_eq!(norm.pts_ms, 0);
    }

    #[test]
    fn test_universal_demuxer_metadata_sar_rotation_colorimetry_replaygain_and_sub_selection() {
        let dir = std::env::temp_dir().join(format!(
            "syncverse_universal_meta_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let mp4_path = dir.join("meta_sar_rot_rg.mp4");
        let sub1 = dir.join("s1.srt");
        let sub2 = dir.join("s2.srt");
        std::fs::write(&sub1, "1\n00:00:00,000 --> 00:00:01,000\nSub One\n").unwrap();
        std::fs::write(&sub2, "1\n00:00:00,000 --> 00:00:01,000\nSub Two\n").unwrap();

        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1.5:size=160x120:rate=25,setsar=4/3",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1.5:sample_rate=48000",
                "-i",
                sub1.to_str().unwrap(),
                "-i",
                sub2.to_str().unwrap(),
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:s",
                "-map",
                "3:s",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-colorspace",
                "bt709",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-color_range",
                "tv",
                "-c:a",
                "aac",
                "-c:s",
                "mov_text",
                "-display_rotation:v:0",
                "90",
                "-metadata",
                "REPLAYGAIN_TRACK_GAIN=-5.25 dB",
                "-metadata",
                "REPLAYGAIN_TRACK_PEAK=0.912",
                mp4_path.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        if !matches!(status, Ok(s) if s.success()) {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let mut demuxer = UniversalDemuxer::open_file(&mp4_path).expect("open mp4");
        let info = demuxer.container_info().expect("container info").clone();

        let v = info
            .tracks
            .iter()
            .find(|t| t.track_type == TrackType::Video)
            .expect("video track");
        assert_eq!(v.sample_aspect_ratio, Some((4, 3)));
        assert_eq!(v.bit_depth, Some(8));
        assert_eq!(v.pixel_format.as_deref(), Some("yuv420p"));
        assert_eq!(v.color_space.as_deref(), Some("bt709"));
        assert_eq!(v.color_primaries.as_deref(), Some("bt709"));
        assert_eq!(v.color_transfer.as_deref(), Some("bt709"));
        assert_eq!(v.color_range.as_deref(), Some("tv"));
        assert!(
            matches!(v.rotation_deg, Some(90) | Some(270)),
            "expected 90/270 rotation from display matrix, got {:?}",
            v.rotation_deg
        );

        let a = info
            .tracks
            .iter()
            .find(|t| t.track_type == TrackType::Audio)
            .expect("audio track");
        if let Some(rg) = info.replay_gain.as_ref().or(a.replay_gain.as_ref()) {
            if let Some(g) = rg.track_gain_db {
                assert!((g - (-5.25)).abs() < 0.01);
            }
            if let Some(p) = rg.track_peak {
                assert!((p - 0.912).abs() < 0.01);
            }
        }

        // Verify selective subtitle track activation discards the other subtitle stream
        let subs: Vec<u64> = info
            .tracks
            .iter()
            .filter(|t| t.track_type == TrackType::Subtitle)
            .map(|t| t.track_id)
            .collect();
        assert_eq!(subs.len(), 2);
        demuxer.set_active_streams(Some(v.track_id), Some(a.track_id), true);
        demuxer.set_active_subtitle_track(Some(subs[1]));
        assert!(demuxer.is_stream_discarded(subs[0] as usize));
        assert!(!demuxer.is_stream_discarded(subs[1] as usize));
        assert!(!demuxer.is_stream_discarded(v.track_id as usize));
        assert!(!demuxer.is_stream_discarded(a.track_id as usize));

        // Disabling subtitle track discards all subtitle streams while keeping V+A active
        demuxer.set_active_subtitle_track(None);
        assert!(demuxer.is_stream_discarded(subs[0] as usize));
        assert!(demuxer.is_stream_discarded(subs[1] as usize));
        assert!(!demuxer.is_stream_discarded(v.track_id as usize));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_font_attachment_classification() {
        assert!(is_font_attachment("DejaVuSans.ttf", "application/x-truetype-font", "ttf"));
        assert!(is_font_attachment("CustomFont.OTF", "", ""));
        assert!(is_font_attachment("font_blob", "font/ttf", ""));
        assert!(is_font_attachment("font_blob", "application/vnd.ms-opentype", ""));
        assert!(is_font_attachment("unnamed", "", "otf"));
        assert!(!is_font_attachment("cover.jpg", "image/jpeg", "mjpeg"));
        assert!(!is_font_attachment("metadata.xml", "application/xml", "bin_data"));
    }

    #[test]
    fn test_universal_demuxer_mkv_font_attachments() {
        let dir = std::env::temp_dir().join(format!(
            "syncverse_mkv_fonts_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let mkv_path = dir.join("with_fonts.mkv");
        let font_path = dir.join("SampleSubFont.ttf");
        let note_path = dir.join("readme.txt");

        // Synthetic TrueType header payload + non-font text attachment
        let font_payload = vec![0x00, 0x01, 0x00, 0x00, b'S', b'Y', b'N', b'C', 0xAA, 0xBB, 0xCC, 0xDD];
        std::fs::write(&font_path, &font_payload).unwrap();
        std::fs::write(&note_path, b"not a font attachment").unwrap();

        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=64x64:d=0.5:r=10",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-attach",
                font_path.to_str().unwrap(),
                "-metadata:s:t:0",
                "mimetype=application/x-truetype-font",
                "-metadata:s:t:0",
                "filename=SampleSubFont.ttf",
                "-attach",
                note_path.to_str().unwrap(),
                "-metadata:s:t:1",
                "mimetype=text/plain",
                "-metadata:s:t:1",
                "filename=readme.txt",
                mkv_path.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        if !matches!(status, Ok(s) if s.success()) {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let demuxer = UniversalDemuxer::open_file(&mkv_path).expect("open mkv with fonts");
        let info = demuxer.container_info().expect("container info");
        assert_eq!(info.font_attachments.len(), 1);
        assert_eq!(demuxer.font_attachments().len(), 1);

        let font = &info.font_attachments[0];
        assert_eq!(font.filename, "SampleSubFont.ttf");
        assert_eq!(font.mime_type, "application/x-truetype-font");
        assert_eq!(font.size_bytes, font_payload.len());

        // Attachment streams must not leak into media tracks
        assert!(info.tracks.iter().all(|t| t.track_type == TrackType::Video));
        assert!(info.has_video_stream);
        assert!(!info.has_attached_pic);
        assert!(demuxer.attached_pic().is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_audio_only_with_attached_pic_cover_art_ignored_as_video() {
        let dir = std::env::temp_dir().join(format!(
            "syncverse_attached_pic_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cover_path = dir.join("cover.jpg");
        let mp3_path = dir.join("audio_with_cover.mp3");

        // 1. Generate a small valid JPEG image for cover art
        let cover_status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x64:d=0.1",
                "-frames:v",
                "1",
                cover_path.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        if !matches!(cover_status, Ok(s) if s.success()) {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        // 2. Mux audio-only MP3 with attached JPEG cover art (ID3v2 APIC -> AV_DISPOSITION_ATTACHED_PIC)
        let mp3_status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1.0:sample_rate=44100",
                "-i",
                cover_path.to_str().unwrap(),
                "-map",
                "0:a",
                "-map",
                "1:v",
                "-c:a",
                "libmp3lame",
                "-c:v",
                "mjpeg",
                "-disposition:v:0",
                "attached_pic",
                "-id3v2_version",
                "3",
                mp3_path.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        if !matches!(mp3_status, Ok(s) if s.success()) {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let mut demuxer = UniversalDemuxer::open_file(&mp3_path).expect("open mp3 with cover");
        let info = demuxer.container_info().expect("container info").clone();

        // Must cleanly distinguish cover art from real video tracks
        assert!(
            !info.has_video_stream,
            "audio-only MP3 with ATTACHED_PIC must report has_video_stream == false"
        );
        assert!(info.is_audio_only(), "must report is_audio_only() == true");
        assert!(
            info.has_attached_pic,
            "must report has_attached_pic == true"
        );
        assert!(
            info.tracks.iter().all(|t| t.track_type == TrackType::Audio),
            "ATTACHED_PIC must not appear as a TrackType::Video track: {:?}",
            info.tracks
        );
        assert!(!info.tracks.is_empty(), "audio track must be present");

        // Cover-art packet bytes should be captured (JPEG starts with 0xFF 0xD8)
        if let Some(pic) = demuxer.attached_pic() {
            assert!(pic.len() >= 2, "cover art bytes should be non-empty");
            assert_eq!(&pic[..2], &[0xFF, 0xD8], "expected JPEG magic header in cover art");
        }

        // Demuxing packets must yield only audio packets (no 1-frame JPEG stalling video pacing)
        let audio_track_id = info.tracks[0].track_id;
        let mut count = 0usize;
        while let Some(pkt) = demuxer.read_packet().expect("read audio packet") {
            assert_eq!(pkt.track_id, audio_track_id);
            assert!(!pkt.data.is_empty());
            count += 1;
        }
        assert!(count >= 10, "expected >= 10 MP3 audio packets, got {count}");

        // Seeking on audio-only container with cover art must succeed cleanly
        let landed = demuxer.seek_to(500).expect("seek audio-only mp3");
        assert!(landed <= 1200);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_normalize_packet_synthesizes_monotonic_pts_on_nopts_and_zero_den() {
        let mut demuxer = UniversalDemuxer::new();
        demuxer.time_bases = vec![ffmpeg::Rational(1, 1000), ffmpeg::Rational(1, 0)];
        demuxer.last_stream_pts_us = vec![None, None];
        demuxer.last_stream_dur_us = vec![40_000, 33_333];
        demuxer.start_time_us = 0;

        // 1. Stream 0 packets with missing PTS & DTS (AV_NOPTS_VALUE) and explicit duration=40ms
        for expected_ms in [0u64, 40, 80, 120] {
            let mut pkt = ffmpeg::Packet::copy(&[0xAA, 0xBB, 0xCC]);
            pkt.set_stream(0);
            pkt.set_pts(None);
            pkt.set_dts(None);
            pkt.set_duration(40);
            let norm = demuxer.normalize_packet(&pkt);
            assert_eq!(norm.pts_ms, expected_ms);
            assert_eq!(norm.pts_us, (expected_ms as i64) * 1000);
            assert_eq!(norm.duration_ms, Some(40));
        }

        // 2. Packet with explicit AV_NOPTS_VALUE and duration=0 still advances using cached duration
        let mut nopts_pkt = ffmpeg::Packet::copy(&[0x11, 0x22]);
        nopts_pkt.set_stream(0);
        nopts_pkt.set_pts(Some(ffmpeg::ffi::AV_NOPTS_VALUE));
        nopts_pkt.set_dts(Some(ffmpeg::ffi::AV_NOPTS_VALUE));
        nopts_pkt.set_duration(0);
        let norm_next = demuxer.normalize_packet(&nopts_pkt);
        assert_eq!(norm_next.pts_ms, 160);

        // 3. Zero-denominator timebase must never divide-by-zero or panic
        let mut zero_den_pkt = ffmpeg::Packet::copy(&[0xDE, 0xAD]);
        zero_den_pkt.set_stream(1);
        zero_den_pkt.set_pts(Some(500));
        let norm_zero_den = demuxer.normalize_packet(&zero_den_pkt);
        assert_eq!(norm_zero_den.pts_ms, 500);

        // 4. Empty packet normalized directly does not panic
        let empty_pkt = ffmpeg::Packet::empty();
        let norm_empty = demuxer.normalize_packet(&empty_pkt);
        assert!(norm_empty.data.is_empty());
    }

    #[test]
    fn test_zero_duration_container_seek_safety() {
        let dir = std::env::temp_dir().join(format!(
            "syncverse_zero_dur_seek_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let mkv_path = dir.join("single_frame.mkv");

        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=64x64:d=0.04:r=25",
                "-frames:v",
                "1",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                mkv_path.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        if !matches!(status, Ok(s) if s.success()) {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let mut demuxer = UniversalDemuxer::open_file(&mkv_path).expect("open single-frame mkv");
        // Explicitly simulate a zero-duration container metadata header
        if let Some(ref mut info) = demuxer.info {
            info.duration_ms = Some(0);
        }

        // Seeking to 0, non-zero, and u64::MAX must never divide by zero, wrap negative, or error
        assert_eq!(demuxer.seek_to(0).expect("seek(0)"), 0);
        assert_eq!(demuxer.seek_to(5_000).expect("seek(5000)"), 0);
        assert_eq!(demuxer.seek_to(u64::MAX).expect("seek(u64::MAX)"), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_network_stream_url() {
        assert!(is_network_stream_url("http://example.com/video.mp4"));
        assert!(is_network_stream_url("https://cdn.example.com/live/master.m3u8"));
        assert!(is_network_stream_url("HTTPS://CDN.EXAMPLE.COM/manifest.mpd"));
        assert!(is_network_stream_url("Http://127.0.0.1:8080/stream"));
        assert!(is_network_stream_url("rtsp://camera.local:554/h264"));
        assert!(is_network_stream_url("RTSP://camera.local/live"));
        assert!(is_network_stream_url("rtmp://ingest.example.com/live/key"));
        assert!(is_network_stream_url("RTMP://ingest.example.com/app/stream"));

        assert!(!is_network_stream_url(""));
        assert!(!is_network_stream_url("/home/user/movie.mkv"));
        assert!(!is_network_stream_url("C:\\Videos\\clip.mp4"));
        assert!(!is_network_stream_url("file:///etc/passwd"));
        assert!(!is_network_stream_url("pipe:0"));
        assert!(!is_network_stream_url("concat:a.ts|b.ts"));
        assert!(!is_network_stream_url("subfile,,start,0,end,1024,,:/etc/passwd"));
        assert!(!is_network_stream_url("ftp://example.com/video.mp4"));
        assert!(!is_network_stream_url("http:/missing-slash"));
    }

    #[test]
    fn test_validate_stream_url() {
        // Valid network streaming URLs (HTTP, HTTPS, HLS, DASH, RTSP, RTMP, IPv6)
        for valid in [
            "http://example.com/video.mp4",
            "https://cdn.example.com/hls/master.m3u8?token=abc123",
            "HTTPS://cdn.example.com/dash/manifest.mpd#segment=1",
            "rtsp://192.168.1.10:554/stream1",
            "rtmp://live.example.com/app/stream_key",
            "http://[::1]:8080/live.m3u8",
        ] {
            assert_eq!(
                validate_stream_url(valid),
                Ok(valid),
                "expected valid stream URL: {valid}"
            );
        }

        // Rejected: empty, missing host, dangerous/unsupported schemes, whitespace, control chars
        for invalid in [
            "",
            "http://",
            "https:///path/only.m3u8",
            "file:///etc/passwd",
            "FILE:///C:/Windows/win.ini",
            "pipe:0",
            "PIPE:1",
            "concat:http://example.com/a.ts|http://example.com/b.ts",
            "subfile,,start,0,end,1024,,:http://example.com/a.mp4",
            "ftp://example.com/video.mp4",
            "crypto:https://example.com/seg.ts",
            "data:text/plain,hello",
            "https://example.com/with space.m3u8",
            " https://example.com/leading.m3u8",
            "https://example.com/trailing.m3u8 ",
            "https://example.com/tab\tchar.m3u8",
            "https://example.com/crlf\r\nX-Injected: 1",
            "https://example.com/newline\n.m3u8",
            "https://example.com/nul\0byte.m3u8",
            "https://example.com/esc\x1b[31m.m3u8",
        ] {
            assert!(
                validate_stream_url(invalid).is_err(),
                "expected invalid stream URL to be rejected: {invalid:?}"
            );
        }
    }

    #[test]
    fn test_avio_interrupt_callback_and_cancellation() {
        // 1. Null opaque pointer must safely return 0 (do not interrupt)
        // SAFETY: `avio_interrupt_callback` explicitly handles null pointers.
        assert_eq!(unsafe { avio_interrupt_callback(std::ptr::null_mut()) }, 0);

        // 2. Non-null InterruptOpaque reflects AtomicBool state and drops cleanly
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let opaque = InterruptOpaque::new(Arc::clone(&cancel));
            assert_eq!(Arc::strong_count(&cancel), 2);
            // SAFETY: `opaque` is live for the duration of this block.
            assert_eq!(unsafe { avio_interrupt_callback(opaque.as_opaque()) }, 0);

            cancel.store(true, Ordering::Release);
            // SAFETY: `opaque` is live for the duration of this block.
            assert_eq!(unsafe { avio_interrupt_callback(opaque.as_opaque()) }, 1);
        }
        assert_eq!(
            Arc::strong_count(&cancel),
            1,
            "InterruptOpaque::drop must release its Arc<AtomicBool> clone"
        );

        // 3. Pre-cancelled open_url returns an error immediately
        let err = UniversalDemuxer::open_url(
            "http://127.0.0.1:9/live.m3u8",
            Arc::new(AtomicBool::new(true)),
        );
        assert!(err.is_err());

        // 4. Stalled loopback TCP server is unblocked promptly when `cancel` is set to true
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback listener");
        let port = listener.local_addr().expect("local_addr").port();
        let live_cancel = Arc::new(AtomicBool::new(false));
        let server_cancel = Arc::clone(&live_cancel);
        let server_done = Arc::new(AtomicBool::new(false));
        let server_done_clone = Arc::clone(&server_done);
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();

        let server = std::thread::spawn(move || {
            if let Ok((_stream, _addr)) = listener.accept() {
                // FFmpeg has connected and is now blocked awaiting HTTP headers.
                // Trigger AVIOInterruptCB cancellation immediately.
                server_cancel.store(true, Ordering::Release);
                // Hold the socket open until `open_url` returns so the abort comes from
                // AVIOInterruptCB rather than an EOF/reset from the peer.
                let _ = done_rx.recv();
            }
            server_done_clone.store(true, Ordering::Release);
        });

        let url = format!("http://127.0.0.1:{port}/stalled_live.m3u8");
        let started = std::time::Instant::now();
        let res = UniversalDemuxer::open_url(&url, Arc::clone(&live_cancel));
        let elapsed = started.elapsed();

        let _ = done_tx.send(());
        let _ = server.join();

        assert!(res.is_err(), "cancelled open_url must return Err");
        assert!(
            server_done.load(Ordering::Acquire),
            "loopback server must have completed"
        );
        // Must unblock well before the 10-second `rw_timeout` (generous 5s CI margin)
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "open_url took too long after cancel ({elapsed:?}); AVIOInterruptCB did not unblock promptly"
        );
    }

    #[test]
    fn test_container_info_is_live_stream() {
        // Default ContainerInfo is not a live stream
        let default_info = ContainerInfo::default();
        assert!(!default_info.is_live_stream);

        // Verify live-stream vs VOD classification over a real loopback HTTP server
        let dir = std::env::temp_dir().join(format!(
            "syncverse_live_stream_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let mp4_path = dir.join("vod.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=64x64:d=1.0:r=10",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
                mp4_path.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        if !matches!(status, Ok(s) if s.success()) {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        // Local file must always report is_live_stream == false
        let local_demuxer = UniversalDemuxer::open_file(&mp4_path).expect("open local vod mp4");
        let local_info = local_demuxer.container_info().expect("local container info");
        assert!(!local_info.is_live_stream);
        assert!(local_info.duration_ms.unwrap_or(0) > 0);

        // Serve the VOD MP4 over loopback HTTP: finite duration => is_live_stream == false
        let payload = std::fs::read(&mp4_path).expect("read vod mp4");
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback HTTP server");
        let port = listener.local_addr().expect("local_addr").port();
        let server_payload = payload.clone();
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    server_payload.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&server_payload);
                let _ = stream.flush();
            }
        });

        let vod_url = format!("http://127.0.0.1:{port}/vod.mp4");
        let vod_demuxer =
            UniversalDemuxer::open_url(&vod_url, Arc::new(AtomicBool::new(false)))
                .expect("open loopback HTTP VOD mp4");
        let vod_info = vod_demuxer.container_info().expect("vod container info");
        assert!(
            !vod_info.is_live_stream,
            "finite-duration HTTP VOD stream must report is_live_stream == false"
        );
        assert!(vod_info.duration_ms.unwrap_or(0) > 0);
        drop(vod_demuxer);
        let _ = server.join();

        // Now verify that opening a zero-duration network source sets is_live_stream == true
        let mut live_demuxer = UniversalDemuxer::new();
        let ictx = ffmpeg::format::input(&mp4_path).expect("open mp4 context");
        // Simulate an unbounded network stream by clearing duration on the AVFormatContext
        // before calling init_from_context_with_source(ictx, true).
        // SAFETY: `ictx.as_mut_ptr()` is a valid, exclusively owned `AVFormatContext`.
        unsafe {
            let mut ictx = ictx;
            (*ictx.as_mut_ptr()).duration = ffmpeg::ffi::AV_NOPTS_VALUE;
            let live_info = live_demuxer
                .init_from_context_with_source(ictx, true)
                .expect("init live network context");
            assert_eq!(live_info.duration_ms, None);
            assert!(
                live_info.is_live_stream,
                "network stream with unknown/zero duration must report is_live_stream == true"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
