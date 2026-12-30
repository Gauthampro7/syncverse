//! Smart media clip exporter supporting instant lossless remuxing and frame-accurate re-encoding.
//!
//! Supports two export modes via [`export_smart_clip`]:
//! - [`ClipExportMode::LosslessKeyframe`]: Instant zero-reencode stream copy starting at the nearest
//!   preceding video keyframe with rebased, monotonically guarded PTS/DTS timestamps.
//! - [`ClipExportMode::FrameAccurate`]: Exact `[start_ms, end_ms]` cut that decodes from the
//!   preceding keyframe, drops pre-roll frames before `start_ms`, stops cleanly at `end_ms`, and
//!   re-encodes video and audio with PTS rebased to `0`.
//!
//! Both modes support cooperative cancellation via [`ClipExportOptions::cancel_flag`], monotonic
//! `0..=100` progress reporting via [`ClipExportOptions::progress_pct`], and automatic cleanup of
//! partial output files on error or cancellation.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;

use ffmpeg_next as ffmpeg;
use ffmpeg::format::sample::Type as SampleType;
use ffmpeg::format::{Pixel, Sample};
use ffmpeg::software::resampling::Context as ResamplerContext;
use ffmpeg::software::scaling::{context::Context as ScalerContext, flag::Flags as ScalingFlags};
use ffmpeg::{codec, encoder, format, media, ChannelLayout, Rational};

/// Maximum number of pre-keyframe non-video packets buffered while waiting for the first video
/// keyframe to establish the clip origin (prevents unbounded memory growth on corrupt streams).
const MAX_PRE_KEYFRAME_BUFFER_PACKETS: usize = 512;

/// Target audio sample rate (48 kHz) used for frame-accurate re-encoding.
const TARGET_ENCODE_SAMPLE_RATE: u32 = 48_000;

/// Clip export mode selecting between instant keyframe-aligned stream copy and exact re-encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClipExportMode {
    /// Instant zero-reencode stream copy starting at the nearest preceding keyframe.
    #[default]
    LosslessKeyframe,
    /// Exact `[start_ms, end_ms]` cut via decode, pre-roll trim, and re-encode with PTS rebased to `0`.
    FrameAccurate,
}

/// Configuration options for [`export_smart_clip`].
#[derive(Debug, Clone, Default)]
pub struct ClipExportOptions {
    /// Export strategy (`LosslessKeyframe` or `FrameAccurate`).
    pub mode: ClipExportMode,
    /// Optional cooperative cancellation flag checked per packet/frame.
    ///
    /// When set to `true`, export aborts promptly, removes any partial output file, and returns
    /// [`ClipExportError::Cancelled`].
    pub cancel_flag: Option<Arc<AtomicBool>>,
    /// Optional monotonic progress counter updated in `0..=100` as packets/frames are exported.
    ///
    /// Reaches `100` upon successful completion.
    pub progress_pct: Option<Arc<AtomicU8>>,
}

/// Strongly typed errors returned by [`export_smart_clip`] and [`export_lossless_clip`].
#[derive(Debug, thiserror::Error)]
pub enum ClipExportError {
    /// Requested clip bounds are invalid (`end_ms <= start_ms`).
    #[error("invalid clip range: end_ms ({end_ms}) must be greater than start_ms ({start_ms})")]
    InvalidRange {
        /// Requested clip start in milliseconds.
        start_ms: u64,
        /// Requested clip end in milliseconds.
        end_ms: u64,
    },
    /// Input media file does not exist or cannot be accessed.
    #[error("input media file not found: {0}")]
    InputNotFound(String),
    /// Output path resolves to the same file as the input path (preventing in-place truncation).
    #[error("output path must differ from input path")]
    SameInputAndOutput,
    /// Input container has no copyable or decodable video or audio streams.
    #[error("input container contains no copyable video or audio streams")]
    NoCopyableStreams,
    /// One of the source media codecs is incompatible with the target output container format.
    #[error("codec '{codec}' is incompatible with target container '{container}' for lossless stream-copy")]
    IncompatibleCodec {
        /// Target container format name or extension (e.g. `"webm"`, `"mp4"`).
        container: String,
        /// Source codec identifier (e.g. `"h264"`, `"aac"`).
        codec: String,
    },
    /// No packets or frames fell within the requested clip time window.
    #[error("no media packets found in requested range [{start_ms}ms, {end_ms}ms]")]
    NoPacketsInRange {
        /// Requested clip start in milliseconds.
        start_ms: u64,
        /// Requested clip end in milliseconds.
        end_ms: u64,
    },
    /// Clip export was cancelled via [`ClipExportOptions::cancel_flag`].
    #[error("clip export cancelled")]
    Cancelled,
    /// No compatible FFmpeg encoder was available for the requested stream and output container.
    #[error("no compatible {medium} encoder available for target container '{container}'")]
    NoCompatibleEncoder {
        /// Media type (`"video"` or `"audio"`).
        medium: String,
        /// Target container format name or extension.
        container: String,
    },
    /// Underlying FFmpeg encoding or decoding failure during frame-accurate export.
    #[error("FFmpeg encode/decode failure: {0}")]
    Encode(String),
    /// Underlying FFmpeg demuxing or muxing failure.
    #[error("FFmpeg remux failure: {0}")]
    Ffmpeg(String),
    /// Filesystem I/O failure.
    #[error("I/O error: {0}")]
    Io(String),
}

/// Summary metrics for a completed clip export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipExportResult {
    /// Destination path of the written clip file.
    pub output_path: PathBuf,
    /// Caller-requested start timestamp in milliseconds.
    pub requested_start_ms: u64,
    /// Caller-requested end timestamp in milliseconds.
    pub requested_end_ms: u64,
    /// Actual start timestamp in milliseconds (snapped to the preceding video keyframe in
    /// lossless mode, or the first retained frame in frame-accurate mode).
    pub actual_start_ms: u64,
    /// Exported clip duration in milliseconds.
    pub actual_duration_ms: u64,
    /// Number of video packets written into the output container.
    pub video_packets: u64,
    /// Number of audio packets written into the output container.
    pub audio_packets: u64,
    /// Number of subtitle packets written into the output container.
    pub subtitle_packets: u64,
    /// Final output file size in bytes.
    pub bytes_written: u64,
}

/// Converts a timestamp in `tb` units to microseconds using 128-bit integer arithmetic.
#[inline]
fn ts_to_us(ts: i64, tb: Rational) -> i64 {
    let den = if tb.denominator() != 0 {
        tb.denominator() as i128
    } else {
        1
    };
    ((ts as i128 * tb.numerator() as i128 * 1_000_000) / den)
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// Converts a microsecond timestamp to `tb` units using 128-bit integer arithmetic.
#[inline]
fn us_to_ts(us: i64, tb: Rational) -> i64 {
    let num = if tb.numerator() != 0 {
        tb.numerator() as i128
    } else {
        1
    };
    ((us as i128 * tb.denominator() as i128) / (1_000_000 * num))
        .clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// Checks whether the cooperative cancellation flag has been raised.
#[inline]
fn check_cancelled(options: &ClipExportOptions) -> Result<(), ClipExportError> {
    if let Some(flag) = &options.cancel_flag {
        if flag.load(Ordering::Acquire) {
            return Err(ClipExportError::Cancelled);
        }
    }
    Ok(())
}

/// Monotonically advances the optional progress percentage counter within `0..=99` during export.
#[inline]
fn update_progress_us(options: &ClipExportOptions, elapsed_us: i64, total_us: i64) {
    if let Some(progress) = &options.progress_pct {
        if total_us > 0 {
            let pct = ((elapsed_us.max(0) as i128 * 99) / total_us as i128).clamp(0, 99) as u8;
            progress.fetch_max(pct, Ordering::Relaxed);
        }
    }
}

/// Marks the optional progress counter as complete (`100`).
#[inline]
fn mark_progress_complete(options: &ClipExportOptions) {
    if let Some(progress) = &options.progress_pct {
        progress.store(100, Ordering::Release);
    }
}

/// Validates export arguments before invoking FFmpeg.
fn validate_arguments(
    input_path: &Path,
    output_path: &Path,
    start_ms: u64,
    end_ms: u64,
) -> Result<(), ClipExportError> {
    if end_ms <= start_ms {
        return Err(ClipExportError::InvalidRange { start_ms, end_ms });
    }
    if !input_path.exists() {
        return Err(ClipExportError::InputNotFound(
            input_path.display().to_string(),
        ));
    }
    if input_path == output_path {
        return Err(ClipExportError::SameInputAndOutput);
    }
    if let (Ok(in_canon), Ok(out_canon)) = (input_path.canonicalize(), output_path.canonicalize()) {
        if in_canon == out_canon {
            return Err(ClipExportError::SameInputAndOutput);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(in_meta), Ok(out_meta)) =
            (std::fs::metadata(input_path), std::fs::metadata(output_path))
        {
            if in_meta.dev() == out_meta.dev() && in_meta.ino() == out_meta.ino() {
                return Err(ClipExportError::SameInputAndOutput);
            }
        }
    }
    Ok(())
}

/// Exports a `[start_ms, end_ms]` clip from `input_path` to `output_path` using the configured
/// [`ClipExportOptions`].
///
/// - [`ClipExportMode::LosslessKeyframe`]: Stream-copies compressed packets without re-encoding,
///   starting at the nearest preceding video keyframe.
/// - [`ClipExportMode::FrameAccurate`]: Decodes from the preceding keyframe, trims pre-roll frames
///   strictly before `start_ms`, stops at `end_ms`, and re-encodes using the highest-priority
///   container-compatible video and audio encoders available in the host FFmpeg build.
///
/// Any partial output file created during export is removed if an error occurs or if cancellation
/// is requested via [`ClipExportOptions::cancel_flag`].
pub fn export_smart_clip(
    input_path: &Path,
    output_path: &Path,
    start_ms: u64,
    end_ms: u64,
    options: &ClipExportOptions,
) -> Result<ClipExportResult, ClipExportError> {
    validate_arguments(input_path, output_path, start_ms, end_ms)?;

    if let Some(progress) = &options.progress_pct {
        progress.store(0, Ordering::Relaxed);
    }

    check_cancelled(options)?;

    ffmpeg::init().map_err(|e| ClipExportError::Ffmpeg(format!("FFmpeg init failed: {e}")))?;
    ffmpeg::util::log::set_level(ffmpeg::util::log::level::Level::Error);

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent).map_err(|e| ClipExportError::Io(e.to_string()))?;
        }
    }

    let export_result = match options.mode {
        ClipExportMode::LosslessKeyframe => {
            run_remux(input_path, output_path, start_ms, end_ms, options)
        }
        ClipExportMode::FrameAccurate => {
            run_frame_accurate(input_path, output_path, start_ms, end_ms, options)
        }
    };

    match export_result {
        Ok(result) => {
            mark_progress_complete(options);
            Ok(result)
        }
        Err(err) => {
            let _ = std::fs::remove_file(output_path);
            Err(err)
        }
    }
}

/// Exports a lossless `[start_ms, end_ms]` clip from `input_path` to `output_path` by
/// stream-copying video and audio packets with rebased PTS/DTS timestamps and zero re-encoding.
///
/// When a video stream is present, the clip starts on the nearest video keyframe at or preceding
/// `start_ms` so the resulting file begins with a clean decodable intra frame. Audio packets are
/// aligned to the exact same origin timestamp so A/V synchronization is preserved.
pub fn export_lossless_clip(
    input_path: &Path,
    output_path: &Path,
    start_ms: u64,
    end_ms: u64,
) -> Result<ClipExportResult, ClipExportError> {
    export_smart_clip(
        input_path,
        output_path,
        start_ms,
        end_ms,
        &ClipExportOptions::default(),
    )
}

/// Validates whether `codec_id` (of `medium`) is compatible with the output container described
/// by `octx` and `output_path`.
fn is_codec_compatible_with_container(
    octx: &format::context::Output,
    output_path: &Path,
    medium: media::Type,
    codec_id: codec::Id,
) -> bool {
    let ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let fmt_name = octx.format().name().to_ascii_lowercase();

    let is_webm = ext == "webm" || fmt_name.contains("webm");
    if is_webm {
        return match medium {
            media::Type::Video => matches!(codec_id, codec::Id::VP8 | codec::Id::VP9 | codec::Id::AV1),
            media::Type::Audio => matches!(codec_id, codec::Id::VORBIS | codec::Id::OPUS),
            media::Type::Subtitle => matches!(codec_id, codec::Id::WEBVTT),
            _ => false,
        };
    }

    let is_ogg = matches!(ext.as_str(), "ogg" | "ogv" | "oga") || fmt_name == "ogg";
    if is_ogg {
        return match medium {
            media::Type::Video => matches!(
                codec_id,
                codec::Id::THEORA | codec::Id::VP8 | codec::Id::VP9 | codec::Id::AV1
            ),
            media::Type::Audio => matches!(
                codec_id,
                codec::Id::VORBIS | codec::Id::OPUS | codec::Id::FLAC | codec::Id::SPEEX
            ),
            _ => false,
        };
    }

    let is_mp4_family = matches!(ext.as_str(), "mp4" | "m4v" | "m4a" | "mov")
        || fmt_name.contains("mp4")
        || fmt_name.contains("mov");
    if is_mp4_family && medium == media::Type::Subtitle {
        return matches!(
            codec_id,
            codec::Id::MOV_TEXT | codec::Id::DVD_SUBTITLE | codec::Id::EIA_608
        );
    }

    // Query FFmpeg's muxer codec table when available (`0` = explicitly unsupported, `1` = supported, `< 0` = unknown).
    // SAFETY: `octx.format().as_ptr()` returns a valid `AVOutputFormat` pointer owned by `octx`.
    let query = unsafe {
        let ofmt = octx.format().as_ptr();
        if !ofmt.is_null() {
            ffmpeg::ffi::avformat_query_codec(
                ofmt,
                codec_id.into(),
                ffmpeg::ffi::FF_COMPLIANCE_NORMAL,
            )
        } else {
            -1
        }
    };
    query != 0
}

/// Computes the container's baseline start time in microseconds.
fn resolve_container_start_time_us(ictx: &format::context::Input, min_stream_start_us: i64) -> i64 {
    if min_stream_start_us != i64::MAX {
        min_stream_start_us
    } else {
        // Fallback to container-level `AVFormatContext::start_time` when per-stream `start_time`
        // is `AV_NOPTS_VALUE` (common in MKV/MPEG-TS containers).
        // SAFETY: `ictx.as_ptr()` points to a valid open `AVFormatContext`.
        let ctx_start = unsafe { (*ictx.as_ptr()).start_time };
        if ctx_start != ffmpeg::ffi::AV_NOPTS_VALUE && ctx_start > 0 {
            ctx_start
        } else {
            0
        }
    }
}

/// Core FFmpeg remuxing implementation separated so errors cleanly delete partial output files.
fn run_remux(
    input_path: &Path,
    output_path: &Path,
    start_ms: u64,
    end_ms: u64,
    options: &ClipExportOptions,
) -> Result<ClipExportResult, ClipExportError> {
    check_cancelled(options)?;

    let mut ictx = format::input(input_path)
        .map_err(|e| ClipExportError::Ffmpeg(format!("failed to open input: {e}")))?;
    let mut octx = format::output(output_path)
        .map_err(|e| ClipExportError::Ffmpeg(format!("failed to open output: {e}")))?;

    let container_label = output_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| octx.format().name().to_string());

    let is_mp4_family = {
        let ext_mp4 = matches!(container_label.as_str(), "mp4" | "m4v" | "m4a" | "mov");
        let fmt_name = octx.format().name().to_ascii_lowercase();
        ext_mp4 || fmt_name.contains("mp4") || fmt_name.contains("mov")
    };

    let nb_streams = ictx.nb_streams() as usize;
    let mut stream_mapping: Vec<Option<usize>> = vec![None; nb_streams];
    let mut ist_time_bases: Vec<Rational> = vec![Rational(1, 1_000); nb_streams];
    let mut ist_media_types: Vec<media::Type> = vec![media::Type::Unknown; nb_streams];
    let mut ost_is_continuous: Vec<bool> = Vec::new();

    let mut has_video = false;
    let mut mapped_count = 0usize;
    let mut min_start_us = i64::MAX;

    for ist in ictx.streams() {
        let ist_idx = ist.index();
        let params = ist.parameters();
        let medium = params.medium();
        let is_attached_pic = ist
            .disposition()
            .contains(format::stream::Disposition::ATTACHED_PIC);

        if is_attached_pic {
            continue;
        }
        match medium {
            media::Type::Video | media::Type::Audio => {
                if !is_codec_compatible_with_container(&octx, output_path, medium, params.id()) {
                    return Err(ClipExportError::IncompatibleCodec {
                        container: container_label,
                        codec: params.id().name().to_string(),
                    });
                }
            }
            media::Type::Subtitle => {
                if !is_codec_compatible_with_container(&octx, output_path, medium, params.id()) {
                    continue;
                }
            }
            _ => continue,
        }

        let tb = ist.time_base();
        ist_time_bases[ist_idx] = tb;
        ist_media_types[ist_idx] = medium;

        let s_start = ist.start_time();
        if s_start != ffmpeg::ffi::AV_NOPTS_VALUE && s_start > 0 {
            let s_us = ts_to_us(s_start, tb);
            if s_us < min_start_us {
                min_start_us = s_us;
            }
        }

        let mut ost = octx
            .add_stream(encoder::find(codec::Id::None))
            .map_err(|e| ClipExportError::Ffmpeg(format!("failed to add output stream: {e}")))?;
        ost.set_parameters(params);
        ost.set_avg_frame_rate(ist.avg_frame_rate());
        ost.set_metadata(ist.metadata().to_owned());

        // Reset codec_tag to 0 so FFmpeg selects a container-compatible FourCC when remuxing
        // across different container formats (e.g., MP4 <-> MKV).
        // SAFETY: `ost` is a valid, freshly added `AVStream` owned by `octx`; `ost.parameters()`
        // wraps its non-null `AVCodecParameters` pointer, and writing `codec_tag = 0` is the
        // documented FFmpeg stream-copy idiom with no aliasing or lifetime hazard.
        unsafe {
            let raw_params = ost.parameters().as_mut_ptr();
            if !raw_params.is_null() {
                (*raw_params).codec_tag = 0;
            }
        }

        if medium == media::Type::Video {
            has_video = true;
        }
        ost_is_continuous.push(medium != media::Type::Subtitle);
        stream_mapping[ist_idx] = Some(mapped_count);
        mapped_count += 1;
    }

    if mapped_count == 0 {
        return Err(ClipExportError::NoCopyableStreams);
    }

    let start_time_us = resolve_container_start_time_us(&ictx, min_start_us);

    check_cancelled(options)?;

    octx.set_metadata(ictx.metadata().to_owned());
    if is_mp4_family {
        let mut opts = ffmpeg::Dictionary::new();
        opts.set("movflags", "+faststart");
        octx.write_header_with(opts)
            .map_err(|e| ClipExportError::Ffmpeg(format!("failed to write output header: {e}")))?;
    } else {
        octx.write_header()
            .map_err(|e| ClipExportError::Ffmpeg(format!("failed to write output header: {e}")))?;
    }

    let ost_time_bases: Vec<Rational> = octx.streams().map(|s| s.time_base()).collect();

    let window_start_us = start_time_us.saturating_add((start_ms as i64).saturating_mul(1_000));
    let window_end_us = start_time_us.saturating_add((end_ms as i64).saturating_mul(1_000));
    let window_span_us = window_end_us.saturating_sub(window_start_us).max(1);

    if start_ms > 0 && ictx.seek(window_start_us, ..window_start_us).is_err() {
        let _ = ictx.seek(window_start_us, ..);
    }

    let mut clip_origin_us: Option<i64> = None;
    let mut pre_keyframe_buffer: VecDeque<(usize, usize, media::Type, ffmpeg::Packet)> =
        VecDeque::new();
    let mut last_written_dts: Vec<Option<i64>> = vec![None; mapped_count];
    let mut stream_finished: Vec<bool> = vec![false; mapped_count];
    let mut max_written_us: i64 = 0;
    let mut video_packets = 0u64;
    let mut audio_packets = 0u64;
    let mut subtitle_packets = 0u64;
    let mut reached_window_start = false;

    /// Rebases a packet relative to `origin_us`, enforces monotonic DTS, and writes it interleaved.
    #[allow(clippy::too_many_arguments)]
    fn write_rebased_packet(
        octx: &mut format::context::Output,
        mut packet: ffmpeg::Packet,
        ost_idx: usize,
        ist_tb: Rational,
        ost_tb: Rational,
        medium: media::Type,
        origin_us: i64,
        last_written_dts: &mut [Option<i64>],
        max_written_us: &mut i64,
        video_packets: &mut u64,
        audio_packets: &mut u64,
        subtitle_packets: &mut u64,
    ) -> Result<(), ClipExportError> {
        let raw_pts = packet.pts().or_else(|| packet.dts()).unwrap_or(0);
        let raw_dts = packet.dts().unwrap_or(raw_pts);
        let pkt_pts_us = ts_to_us(raw_pts, ist_tb);

        // Rebase PTS/DTS relative to `origin_us` in input time base, then rescale to output time base.
        let origin_in_ist = us_to_ts(origin_us, ist_tb);
        let rebased_pts = raw_pts.saturating_sub(origin_in_ist);
        let rebased_dts = raw_dts.saturating_sub(origin_in_ist);

        packet.set_pts(Some(rebased_pts));
        packet.set_dts(Some(rebased_dts));
        packet.rescale_ts(ist_tb, ost_tb);

        // Enforce strictly monotonic DTS per output stream after rational rescaling.
        let mut out_dts = packet.dts().or_else(|| packet.pts()).unwrap_or(0).max(0);
        let mut out_pts = packet.pts().unwrap_or(out_dts);
        if let Some(prev_dts) = last_written_dts[ost_idx] {
            if out_dts <= prev_dts {
                out_dts = prev_dts.saturating_add(1);
            }
        }
        if out_pts < out_dts {
            out_pts = out_dts;
        }
        packet.set_dts(Some(out_dts));
        packet.set_pts(Some(out_pts));
        last_written_dts[ost_idx] = Some(out_dts);

        let pkt_end_us = pkt_pts_us
            .saturating_sub(origin_us)
            .saturating_add(if packet.duration() > 0 {
                ts_to_us(packet.duration(), ost_tb).max(0)
            } else {
                0
            });
        if pkt_end_us > *max_written_us {
            *max_written_us = pkt_end_us;
        }

        packet.set_position(-1);
        packet.set_stream(ost_idx);
        packet
            .write_interleaved(octx)
            .map_err(|e| ClipExportError::Ffmpeg(format!("failed to write packet: {e}")))?;

        match medium {
            media::Type::Video => *video_packets += 1,
            media::Type::Audio => *audio_packets += 1,
            media::Type::Subtitle => *subtitle_packets += 1,
            _ => {}
        }
        Ok(())
    }

    for (stream, packet) in ictx.packets() {
        check_cancelled(options)?;

        let ist_idx = stream.index();
        let Some(ost_idx) = stream_mapping.get(ist_idx).copied().flatten() else {
            continue;
        };

        let ist_tb = ist_time_bases[ist_idx];
        let ost_tb = ost_time_bases[ost_idx];
        let medium = ist_media_types[ist_idx];

        let raw_pts = packet.pts().or_else(|| packet.dts()).unwrap_or(0);
        let raw_dts = packet.dts().unwrap_or(raw_pts);
        let pkt_pts_us = ts_to_us(raw_pts, ist_tb);
        let pkt_dts_us = ts_to_us(raw_dts, ist_tb);

        // Establish clip origin on the first video keyframe (or first audio packet in audio-only media).
        let origin_us = match clip_origin_us {
            Some(origin) => origin,
            None => {
                if has_video {
                    if medium != media::Type::Video {
                        // Buffer pre-keyframe audio/subtitle packets so audio interleaved ahead of
                        // the first video keyframe with PTS >= keyframe origin is preserved!
                        if pre_keyframe_buffer.len() >= MAX_PRE_KEYFRAME_BUFFER_PACKETS {
                            pre_keyframe_buffer.pop_front();
                        }
                        pre_keyframe_buffer.push_back((ist_idx, ost_idx, medium, packet));
                        continue;
                    }
                    if !packet.is_key() {
                        continue;
                    }
                    if pkt_pts_us > window_end_us {
                        break;
                    }
                    let origin = pkt_pts_us.min(pkt_dts_us);
                    clip_origin_us = Some(origin);

                    // Flush any buffered audio/subtitle packets whose PTS falls inside [origin, window_end_us].
                    while let Some((b_ist_idx, b_ost_idx, b_medium, b_pkt)) =
                        pre_keyframe_buffer.pop_front()
                    {
                        check_cancelled(options)?;
                        let b_ist_tb = ist_time_bases[b_ist_idx];
                        let b_ost_tb = ost_time_bases[b_ost_idx];
                        let b_raw_pts = b_pkt.pts().or_else(|| b_pkt.dts()).unwrap_or(0);
                        let b_pts_us = ts_to_us(b_raw_pts, b_ist_tb);
                        if b_pts_us >= origin && b_pts_us <= window_end_us {
                            if b_pts_us >= window_start_us
                                && matches!(b_medium, media::Type::Video | media::Type::Audio)
                            {
                                reached_window_start = true;
                            }
                            write_rebased_packet(
                                &mut octx,
                                b_pkt,
                                b_ost_idx,
                                b_ist_tb,
                                b_ost_tb,
                                b_medium,
                                origin,
                                &mut last_written_dts,
                                &mut max_written_us,
                                &mut video_packets,
                                &mut audio_packets,
                                &mut subtitle_packets,
                            )?;
                        }
                    }

                    origin
                } else {
                    if pkt_pts_us < window_start_us {
                        continue;
                    }
                    if pkt_pts_us > window_end_us {
                        break;
                    }
                    let origin = pkt_pts_us.min(pkt_dts_us);
                    clip_origin_us = Some(origin);
                    origin
                }
            }
        };

        // Drop packets preceding the established clip origin.
        if pkt_pts_us < origin_us {
            continue;
        }

        if pkt_pts_us > window_end_us {
            stream_finished[ost_idx] = true;
            // Only require continuous (video/audio) streams to reach `window_end_us` so sparse
            // subtitle tracks never force scanning to EOF of long containers.
            let all_continuous_done = stream_finished
                .iter()
                .zip(ost_is_continuous.iter())
                .all(|(&done, &cont)| !cont || done);
            if all_continuous_done {
                break;
            }
            continue;
        }

        if pkt_pts_us >= window_start_us && matches!(medium, media::Type::Video | media::Type::Audio)
        {
            reached_window_start = true;
        }

        write_rebased_packet(
            &mut octx,
            packet,
            ost_idx,
            ist_tb,
            ost_tb,
            medium,
            origin_us,
            &mut last_written_dts,
            &mut max_written_us,
            &mut video_packets,
            &mut audio_packets,
            &mut subtitle_packets,
        )?;

        update_progress_us(
            options,
            pkt_pts_us.saturating_sub(window_start_us),
            window_span_us,
        );
    }

    check_cancelled(options)?;

    if !reached_window_start
        || (video_packets == 0 && audio_packets == 0 && subtitle_packets == 0)
    {
        return Err(ClipExportError::NoPacketsInRange { start_ms, end_ms });
    }

    octx.write_trailer()
        .map_err(|e| ClipExportError::Ffmpeg(format!("failed to write output trailer: {e}")))?;
    drop(octx);

    let bytes_written = std::fs::metadata(output_path)
        .map_err(|e| ClipExportError::Io(e.to_string()))?
        .len();

    let actual_start_ms = clip_origin_us
        .map(|o| (o.saturating_sub(start_time_us).max(0) / 1_000) as u64)
        .unwrap_or(start_ms);
    let actual_duration_ms = (max_written_us.max(0) / 1_000) as u64;

    Ok(ClipExportResult {
        output_path: output_path.to_path_buf(),
        requested_start_ms: start_ms,
        requested_end_ms: end_ms,
        actual_start_ms,
        actual_duration_ms,
        video_packets,
        audio_packets,
        subtitle_packets,
        bytes_written,
    })
}

/// Returns the prioritized list of video encoder names for the target output container.
fn video_encoder_candidates(output_path: &Path, fmt_name: &str) -> &'static [&'static str] {
    let ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let fmt = fmt_name.to_ascii_lowercase();

    if ext == "webm" || fmt.contains("webm") {
        &["libvpx-vp9", "libvpx", "libaom-av1"]
    } else if matches!(ext.as_str(), "ogg" | "ogv") || fmt == "ogg" {
        &["libtheora", "libvpx"]
    } else {
        &["libx264", "libopenh264", "mpeg4", "libvpx", "ffv1"]
    }
}

/// Returns the prioritized list of audio encoder names for the target output container.
fn audio_encoder_candidates(output_path: &Path, fmt_name: &str) -> &'static [&'static str] {
    let ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let fmt = fmt_name.to_ascii_lowercase();

    if ext == "webm" || fmt.contains("webm") {
        &["libopus", "libvorbis"]
    } else if ext == "flac" || fmt == "flac" {
        &["flac"]
    } else if ext == "mp3" || fmt == "mp3" {
        &["libmp3lame", "mp2"]
    } else if ext == "wav" || fmt == "wav" {
        &["pcm_s16le"]
    } else if matches!(ext.as_str(), "opus" | "ogg" | "ogv" | "oga")
        || fmt == "ogg"
        || fmt == "opus"
    {
        &["libopus", "libvorbis", "flac"]
    } else {
        &["aac", "libopus", "mp2", "pcm_s16le"]
    }
}

/// Picks a valid non-empty channel layout from a decoded audio frame or its decoder context.
#[inline]
fn effective_audio_layout(
    frame: &ffmpeg::frame::Audio,
    decoder: &ffmpeg::decoder::Audio,
) -> ChannelLayout {
    let layout = frame.channel_layout();
    if !layout.is_empty() && layout.channels() > 0 {
        return layout;
    }
    let frame_ch = frame.channels();
    if frame_ch > 0 {
        let def = ChannelLayout::default(frame_ch as i32);
        if !def.is_empty() && def.channels() > 0 {
            return def;
        }
    }
    let dec_layout = decoder.channel_layout();
    if !dec_layout.is_empty() && dec_layout.channels() > 0 {
        return dec_layout;
    }
    let dec_ch = decoder.channels();
    if dec_ch > 0 {
        let def = ChannelLayout::default(dec_ch as i32);
        if !def.is_empty() && def.channels() > 0 {
            return def;
        }
    }
    ChannelLayout::STEREO
}

/// Selects a supported sample format for an audio encoder codec.
fn choose_audio_encoder_sample_format(codec: &ffmpeg::Codec) -> Option<Sample> {
    let preferred = [
        Sample::F32(SampleType::Planar),
        Sample::F32(SampleType::Packed),
        Sample::I16(SampleType::Packed),
        Sample::I16(SampleType::Planar),
    ];
    if let Ok(audio_codec) = codec.audio() {
        if let Some(formats) = audio_codec.formats() {
            let supported: Vec<Sample> = formats.collect();
            for cand in preferred {
                if supported.contains(&cand) {
                    return Some(cand);
                }
            }
            return supported.into_iter().next();
        }
    }
    Some(Sample::I16(SampleType::Packed))
}

/// Probes and opens the first working video encoder compatible with the output container.
#[allow(clippy::too_many_arguments)]
fn open_portable_video_encoder(
    octx: &format::context::Output,
    output_path: &Path,
    container_label: &str,
    width: u32,
    height: u32,
    fps: Rational,
    enc_tb: Rational,
    global_header: bool,
) -> Result<(encoder::Video, ffmpeg::Codec), ClipExportError> {
    let fmt = octx.format();
    let candidates = video_encoder_candidates(output_path, fmt.name());
    let gop = ((fps.numerator().max(1) as f64 / fps.denominator().max(1) as f64).round() as u32)
        .clamp(12, 60);

    for &name in candidates {
        let Some(enc_codec) = encoder::find_by_name(name) else {
            continue;
        };
        if !is_codec_compatible_with_container(octx, output_path, media::Type::Video, enc_codec.id())
        {
            continue;
        }

        let ctx = codec::context::Context::new_with_codec(enc_codec);
        let Ok(mut video_enc) = ctx.encoder().video() else {
            continue;
        };

        video_enc.set_width(width);
        video_enc.set_height(height);
        video_enc.set_format(Pixel::YUV420P);
        video_enc.set_time_base(enc_tb);
        video_enc.set_frame_rate(Some(fps));
        video_enc.set_gop(gop);
        video_enc.set_max_b_frames(0);

        if global_header {
            video_enc.set_flags(codec::Flags::GLOBAL_HEADER);
        }

        let mut opts = ffmpeg::Dictionary::new();
        match name {
            "libx264" => {
                opts.set("preset", "ultrafast");
                opts.set("crf", "23");
            }
            "libvpx" | "libvpx-vp9" => {
                opts.set("deadline", "realtime");
                opts.set("cpu-used", "8");
            }
            _ => {}
        }

        if let Ok(opened) = video_enc.open_as_with(enc_codec, opts) {
            return Ok((opened, enc_codec));
        }
    }

    Err(ClipExportError::NoCompatibleEncoder {
        medium: "video".to_string(),
        container: container_label.to_string(),
    })
}

/// Probes and opens the first working audio encoder compatible with the output container.
fn open_portable_audio_encoder(
    octx: &format::context::Output,
    output_path: &Path,
    container_label: &str,
    global_header: bool,
) -> Result<(encoder::Audio, ffmpeg::Codec, Sample, u32), ClipExportError> {
    let fmt = octx.format();
    let candidates = audio_encoder_candidates(output_path, fmt.name());

    for &name in candidates {
        let Some(enc_codec) = encoder::find_by_name(name) else {
            continue;
        };
        if !is_codec_compatible_with_container(octx, output_path, media::Type::Audio, enc_codec.id())
        {
            continue;
        }
        let Some(sample_fmt) = choose_audio_encoder_sample_format(&enc_codec) else {
            continue;
        };

        let ctx = codec::context::Context::new_with_codec(enc_codec);
        let Ok(mut audio_enc) = ctx.encoder().audio() else {
            continue;
        };

        let sample_rate = TARGET_ENCODE_SAMPLE_RATE;
        audio_enc.set_rate(sample_rate as i32);
        audio_enc.set_channel_layout(ChannelLayout::STEREO);
        audio_enc.set_format(sample_fmt);
        audio_enc.set_time_base(Rational(1, sample_rate as i32));
        if name != "pcm_s16le" && name != "flac" {
            audio_enc.set_bit_rate(128_000);
        }
        if global_header {
            audio_enc.set_flags(codec::Flags::GLOBAL_HEADER);
        }

        if let Ok(opened) = audio_enc.open_as(enc_codec) {
            return Ok((opened, enc_codec, sample_fmt, sample_rate));
        }
    }

    Err(ClipExportError::NoCompatibleEncoder {
        medium: "audio".to_string(),
        container: container_label.to_string(),
    })
}

/// Builds an `ffmpeg::frame::Audio` from interleaved stereo `f32` samples (`2 * samples_per_ch`)
/// in the target encoder's native sample format without `unsafe`.
fn build_audio_encoder_frame(
    interleaved_stereo: &[f32],
    samples_per_ch: usize,
    sample_fmt: Sample,
    sample_rate: u32,
    pts: i64,
) -> Result<ffmpeg::frame::Audio, ClipExportError> {
    let mut frame = ffmpeg::frame::Audio::new(sample_fmt, samples_per_ch, ChannelLayout::STEREO);
    frame.set_rate(sample_rate);
    frame.set_pts(Some(pts));

    match sample_fmt {
        Sample::F32(SampleType::Planar) => {
            for ch in 0..2 {
                let plane = frame.data_mut(ch);
                for i in 0..samples_per_ch {
                    let s = interleaved_stereo.get(i * 2 + ch).copied().unwrap_or(0.0);
                    let bytes = s.to_ne_bytes();
                    let off = i * 4;
                    plane[off..off + 4].copy_from_slice(&bytes);
                }
            }
        }
        Sample::F32(SampleType::Packed) => {
            let plane = frame.data_mut(0);
            for i in 0..(samples_per_ch * 2) {
                let s = interleaved_stereo.get(i).copied().unwrap_or(0.0);
                let bytes = s.to_ne_bytes();
                let off = i * 4;
                plane[off..off + 4].copy_from_slice(&bytes);
            }
        }
        Sample::I16(SampleType::Packed) => {
            let plane = frame.data_mut(0);
            for i in 0..(samples_per_ch * 2) {
                let s = interleaved_stereo
                    .get(i)
                    .copied()
                    .unwrap_or(0.0)
                    .clamp(-1.0, 1.0);
                let q = (s * 32767.0).round() as i16;
                let bytes = q.to_ne_bytes();
                let off = i * 2;
                plane[off..off + 2].copy_from_slice(&bytes);
            }
        }
        Sample::I16(SampleType::Planar) => {
            for ch in 0..2 {
                let plane = frame.data_mut(ch);
                for i in 0..samples_per_ch {
                    let s = interleaved_stereo
                        .get(i * 2 + ch)
                        .copied()
                        .unwrap_or(0.0)
                        .clamp(-1.0, 1.0);
                    let q = (s * 32767.0).round() as i16;
                    let bytes = q.to_ne_bytes();
                    let off = i * 2;
                    plane[off..off + 2].copy_from_slice(&bytes);
                }
            }
        }
        other => {
            return Err(ClipExportError::Encode(format!(
                "unsupported audio encoder sample format: {other:?}"
            )));
        }
    }

    Ok(frame)
}

/// Drains all available encoded packets from a video or audio encoder and writes them interleaved.
#[allow(clippy::too_many_arguments)]
fn drain_encoded_packets(
    mut receive_fn: impl FnMut(&mut ffmpeg::Packet) -> Result<(), ffmpeg::Error>,
    octx: &mut format::context::Output,
    ost_idx: usize,
    enc_tb: Rational,
    ost_tb: Rational,
    last_written_dts: &mut Option<i64>,
    max_written_us: &mut i64,
    packet_counter: &mut u64,
) -> Result<(), ClipExportError> {
    let mut pkt = ffmpeg::Packet::empty();
    loop {
        match receive_fn(&mut pkt) {
            Ok(()) => {
                pkt.rescale_ts(enc_tb, ost_tb);

                let mut out_dts = pkt.dts().or_else(|| pkt.pts()).unwrap_or(0).max(0);
                let mut out_pts = pkt.pts().unwrap_or(out_dts);
                if let Some(prev_dts) = *last_written_dts {
                    if out_dts <= prev_dts {
                        out_dts = prev_dts.saturating_add(1);
                    }
                }
                if out_pts < out_dts {
                    out_pts = out_dts;
                }
                pkt.set_dts(Some(out_dts));
                pkt.set_pts(Some(out_pts));
                *last_written_dts = Some(out_dts);

                let pkt_end_us = ts_to_us(out_pts, ost_tb).saturating_add(if pkt.duration() > 0 {
                    ts_to_us(pkt.duration(), ost_tb).max(0)
                } else {
                    0
                });
                if pkt_end_us > *max_written_us {
                    *max_written_us = pkt_end_us;
                }

                pkt.set_position(-1);
                pkt.set_stream(ost_idx);
                pkt.write_interleaved(octx)
                    .map_err(|e| ClipExportError::Ffmpeg(format!("failed to write packet: {e}")))?;
                *packet_counter += 1;
            }
            Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::ffi::EAGAIN => break,
            Err(ffmpeg::Error::Eof) => break,
            Err(e) => {
                return Err(ClipExportError::Encode(format!(
                    "encoder packet receive failed: {e}"
                )));
            }
        }
    }
    Ok(())
}

/// Core frame-accurate FFmpeg decode -> exact PTS trim -> re-encode -> mux pipeline.
fn run_frame_accurate(
    input_path: &Path,
    output_path: &Path,
    start_ms: u64,
    end_ms: u64,
    options: &ClipExportOptions,
) -> Result<ClipExportResult, ClipExportError> {
    check_cancelled(options)?;

    let mut ictx = format::input(input_path)
        .map_err(|e| ClipExportError::Ffmpeg(format!("failed to open input: {e}")))?;
    let mut octx = format::output(output_path)
        .map_err(|e| ClipExportError::Ffmpeg(format!("failed to open output: {e}")))?;

    let container_label = output_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| !e.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| octx.format().name().to_string());

    let is_mp4_family = {
        let ext_mp4 = matches!(container_label.as_str(), "mp4" | "m4v" | "m4a" | "mov");
        let fmt_name = octx.format().name().to_ascii_lowercase();
        ext_mp4 || fmt_name.contains("mp4") || fmt_name.contains("mov")
    };
    let global_header = octx
        .format()
        .flags()
        .contains(format::Flags::GLOBAL_HEADER);

    let is_audio_only_output = matches!(
        container_label.as_str(),
        "wav" | "mp3" | "flac" | "opus" | "oga"
    );

    // Discover primary video and audio streams.
    let mut video_ist_idx: Option<usize> = None;
    let mut audio_ist_idx: Option<usize> = None;
    let mut min_start_us = i64::MAX;

    for ist in ictx.streams() {
        let is_attached_pic = ist
            .disposition()
            .contains(format::stream::Disposition::ATTACHED_PIC);
        if is_attached_pic {
            continue;
        }
        let params = ist.parameters();
        let medium = params.medium();
        if medium == media::Type::Video && video_ist_idx.is_none() && !is_audio_only_output {
            video_ist_idx = Some(ist.index());
        } else if medium == media::Type::Audio && audio_ist_idx.is_none() {
            audio_ist_idx = Some(ist.index());
        } else {
            continue;
        }

        let s_start = ist.start_time();
        if s_start != ffmpeg::ffi::AV_NOPTS_VALUE && s_start > 0 {
            let s_us = ts_to_us(s_start, ist.time_base());
            if s_us < min_start_us {
                min_start_us = s_us;
            }
        }
    }

    if video_ist_idx.is_none() && audio_ist_idx.is_none() {
        return Err(ClipExportError::NoCopyableStreams);
    }

    let start_time_us = resolve_container_start_time_us(&ictx, min_start_us);
    let window_start_us = start_time_us.saturating_add((start_ms as i64).saturating_mul(1_000));
    let window_end_us = start_time_us.saturating_add((end_ms as i64).saturating_mul(1_000));
    let window_span_us = window_end_us.saturating_sub(window_start_us).max(1);

    // State for optional video transcode pipeline.
    struct VideoPipeline {
        ist_idx: usize,
        ost_idx: usize,
        ist_tb: Rational,
        enc_tb: Rational,
        ost_tb: Rational,
        out_width: u32,
        out_height: u32,
        decoder: ffmpeg::decoder::Video,
        encoder: encoder::Video,
        scaler: Option<(Pixel, u32, u32, ScalerContext)>,
        last_enc_pts: Option<i64>,
        last_written_dts: Option<i64>,
        done: bool,
    }

    // State for optional audio transcode pipeline.
    struct AudioPipeline {
        ist_idx: usize,
        ost_idx: usize,
        ist_tb: Rational,
        enc_tb: Rational,
        ost_tb: Rational,
        sample_fmt: Sample,
        sample_rate: u32,
        frame_size: usize,
        decoder: ffmpeg::decoder::Audio,
        encoder: encoder::Audio,
        resampler: Option<(Sample, ChannelLayout, u32, ResamplerContext)>,
        pending_interleaved: VecDeque<f32>,
        encoded_samples: i64,
        last_written_dts: Option<i64>,
        done: bool,
    }

    let mut video_pipe: Option<VideoPipeline> = if let Some(v_idx) = video_ist_idx {
        let ist = ictx
            .stream(v_idx)
            .ok_or_else(|| ClipExportError::Ffmpeg("missing video input stream".to_string()))?;
        let ist_tb = ist.time_base();
        let avg_fps = ist.avg_frame_rate();
        let fps = if avg_fps.numerator() > 0 && avg_fps.denominator() > 0 {
            avg_fps
        } else {
            let r = ist.rate();
            if r.numerator() > 0 && r.denominator() > 0 {
                r
            } else {
                Rational(25, 1)
            }
        };

        let dec_ctx = codec::context::Context::from_parameters(ist.parameters())
            .map_err(|e| ClipExportError::Encode(format!("video decoder context error: {e}")))?;
        let decoder = dec_ctx
            .decoder()
            .video()
            .map_err(|e| ClipExportError::Encode(format!("failed to open video decoder: {e}")))?;

        // Ensure even dimensions for YUV420P encoders (`libx264`, `libopenh264`, `mpeg4`).
        let out_width = (decoder.width() & !1).max(2);
        let out_height = (decoder.height() & !1).max(2);
        let enc_tb = Rational(1, 1_000);

        let (encoder, enc_codec) = open_portable_video_encoder(
            &octx,
            output_path,
            &container_label,
            out_width,
            out_height,
            fps,
            enc_tb,
            global_header,
        )?;

        let mut ost = octx
            .add_stream(enc_codec)
            .map_err(|e| ClipExportError::Ffmpeg(format!("failed to add video stream: {e}")))?;
        ost.set_parameters(&encoder);
        ost.set_avg_frame_rate(fps);
        let ost_idx = ost.index();

        Some(VideoPipeline {
            ist_idx: v_idx,
            ost_idx,
            ist_tb,
            enc_tb,
            ost_tb: enc_tb,
            out_width,
            out_height,
            decoder,
            encoder,
            scaler: None,
            last_enc_pts: None,
            last_written_dts: None,
            done: false,
        })
    } else {
        None
    };

    let mut audio_pipe: Option<AudioPipeline> = if let Some(a_idx) = audio_ist_idx {
        let ist = ictx
            .stream(a_idx)
            .ok_or_else(|| ClipExportError::Ffmpeg("missing audio input stream".to_string()))?;
        let ist_tb = ist.time_base();

        let dec_ctx = codec::context::Context::from_parameters(ist.parameters())
            .map_err(|e| ClipExportError::Encode(format!("audio decoder context error: {e}")))?;
        let decoder = dec_ctx
            .decoder()
            .audio()
            .map_err(|e| ClipExportError::Encode(format!("failed to open audio decoder: {e}")))?;

        let (encoder, enc_codec, sample_fmt, sample_rate) =
            open_portable_audio_encoder(&octx, output_path, &container_label, global_header)?;
        let enc_tb = Rational(1, sample_rate as i32);
        let frame_size = match encoder.frame_size() as usize {
            0 => 1024,
            n => n,
        };

        let mut ost = octx
            .add_stream(enc_codec)
            .map_err(|e| ClipExportError::Ffmpeg(format!("failed to add audio stream: {e}")))?;
        ost.set_parameters(&encoder);
        let ost_idx = ost.index();

        Some(AudioPipeline {
            ist_idx: a_idx,
            ost_idx,
            ist_tb,
            enc_tb,
            ost_tb: enc_tb,
            sample_fmt,
            sample_rate,
            frame_size,
            decoder,
            encoder,
            resampler: None,
            pending_interleaved: VecDeque::new(),
            encoded_samples: 0,
            last_written_dts: None,
            done: false,
        })
    } else {
        None
    };

    check_cancelled(options)?;

    octx.set_metadata(ictx.metadata().to_owned());
    if is_mp4_family {
        let mut opts = ffmpeg::Dictionary::new();
        opts.set("movflags", "+faststart");
        octx.write_header_with(opts)
            .map_err(|e| ClipExportError::Ffmpeg(format!("failed to write output header: {e}")))?;
    } else {
        octx.write_header()
            .map_err(|e| ClipExportError::Ffmpeg(format!("failed to write output header: {e}")))?;
    }

    if let Some(vp) = video_pipe.as_mut() {
        vp.ost_tb = octx
            .stream(vp.ost_idx)
            .map(|s| s.time_base())
            .unwrap_or(vp.enc_tb);
    }
    if let Some(ap) = audio_pipe.as_mut() {
        ap.ost_tb = octx
            .stream(ap.ost_idx)
            .map(|s| s.time_base())
            .unwrap_or(ap.enc_tb);
    }

    // Seek to nearest preceding keyframe before `window_start_us` so pre-roll decoding starts cleanly.
    if start_ms > 0 && ictx.seek(window_start_us, ..window_start_us).is_err() {
        let _ = ictx.seek(window_start_us, ..);
    }

    let mut first_kept_pts_us: Option<i64> = None;
    let mut max_written_us: i64 = 0;
    let mut video_packets = 0u64;
    let mut audio_packets = 0u64;

    // Helper: drains decoded video frames from `vp.decoder`, filters `[window_start_us, window_end_us)`,
    // scales to `YUV420P`, re-encodes, and writes interleaved packets.
    let process_video_frames = |vp: &mut VideoPipeline,
                                octx: &mut format::context::Output,
                                first_kept_pts_us: &mut Option<i64>,
                                max_written_us: &mut i64,
                                video_packets: &mut u64|
     -> Result<(), ClipExportError> {
        let mut decoded = ffmpeg::frame::Video::empty();
        loop {
            match vp.decoder.receive_frame(&mut decoded) {
                Ok(()) => {
                    check_cancelled(options)?;
                    let raw_pts = decoded.timestamp().or_else(|| decoded.pts());
                    let Some(pts_val) = raw_pts else {
                        continue;
                    };
                    let frame_pts_us = ts_to_us(pts_val, vp.ist_tb);

                    if frame_pts_us < window_start_us {
                        continue;
                    }
                    if frame_pts_us >= window_end_us {
                        vp.done = true;
                        continue;
                    }

                    if first_kept_pts_us.is_none() {
                        *first_kept_pts_us = Some(frame_pts_us);
                    }

                    let rebased_us = frame_pts_us.saturating_sub(window_start_us).max(0);
                    let mut enc_pts = us_to_ts(rebased_us, vp.enc_tb).max(0);
                    if let Some(prev) = vp.last_enc_pts {
                        if enc_pts <= prev {
                            enc_pts = prev.saturating_add(1);
                        }
                    }
                    vp.last_enc_pts = Some(enc_pts);

                    let src_fmt = decoded.format();
                    let src_w = decoded.width();
                    let src_h = decoded.height();

                    let need_scaler = match &vp.scaler {
                        Some((f, w, h, _)) => *f != src_fmt || *w != src_w || *h != src_h,
                        None => true,
                    };
                    if need_scaler {
                        let sws = ScalerContext::get(
                            src_fmt,
                            src_w,
                            src_h,
                            Pixel::YUV420P,
                            vp.out_width,
                            vp.out_height,
                            ScalingFlags::BILINEAR,
                        )
                        .map_err(|e| {
                            ClipExportError::Encode(format!("failed to create video scaler: {e}"))
                        })?;
                        vp.scaler = Some((src_fmt, src_w, src_h, sws));
                    }

                    let mut scaled =
                        ffmpeg::frame::Video::new(Pixel::YUV420P, vp.out_width, vp.out_height);
                    if let Some((_, _, _, sws)) = vp.scaler.as_mut() {
                        sws.run(&decoded, &mut scaled).map_err(|e| {
                            ClipExportError::Encode(format!("video scaling failed: {e}"))
                        })?;
                    }
                    scaled.set_pts(Some(enc_pts));

                    vp.encoder.send_frame(&scaled).map_err(|e| {
                        ClipExportError::Encode(format!("video encode send_frame failed: {e}"))
                    })?;

                    drain_encoded_packets(
                        |pkt| vp.encoder.receive_packet(pkt),
                        octx,
                        vp.ost_idx,
                        vp.enc_tb,
                        vp.ost_tb,
                        &mut vp.last_written_dts,
                        max_written_us,
                        video_packets,
                    )?;

                    update_progress_us(options, rebased_us, window_span_us);
                }
                Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::ffi::EAGAIN => break,
                Err(ffmpeg::Error::Eof) => break,
                Err(e) => {
                    return Err(ClipExportError::Encode(format!(
                        "video decode receive_frame failed: {e}"
                    )));
                }
            }
        }
        Ok(())
    };

    // Helper: drains decoded audio frames, trims exact samples to `[window_start_us, window_end_us)`,
    // chunks to encoder `frame_size`, encodes, and writes interleaved packets.
    let process_audio_frames = |ap: &mut AudioPipeline,
                                octx: &mut format::context::Output,
                                first_kept_pts_us: &mut Option<i64>,
                                max_written_us: &mut i64,
                                audio_packets: &mut u64|
     -> Result<(), ClipExportError> {
        let mut decoded = ffmpeg::frame::Audio::empty();
        loop {
            match ap.decoder.receive_frame(&mut decoded) {
                Ok(()) => {
                    check_cancelled(options)?;
                    let raw_pts = decoded.timestamp().or_else(|| decoded.pts());
                    let Some(pts_val) = raw_pts else {
                        continue;
                    };
                    let in_rate = decoded.rate().max(1);
                    let in_samples = decoded.samples();
                    if in_samples == 0 {
                        continue;
                    }

                    let frame_start_us = ts_to_us(pts_val, ap.ist_tb);
                    let frame_dur_us =
                        ((in_samples as i128 * 1_000_000) / in_rate as i128) as i64;
                    let frame_end_us = frame_start_us.saturating_add(frame_dur_us);

                    if frame_end_us <= window_start_us {
                        continue;
                    }
                    if frame_start_us >= window_end_us {
                        ap.done = true;
                        continue;
                    }

                    if first_kept_pts_us.is_none() {
                        *first_kept_pts_us = Some(frame_start_us.max(window_start_us));
                    }

                    let in_fmt = decoded.format();
                    let in_layout = effective_audio_layout(&decoded, &ap.decoder);
                    let need_resampler = match &ap.resampler {
                        Some((f, l, r, _)) => *f != in_fmt || *l != in_layout || *r != in_rate,
                        None => true,
                    };
                    if need_resampler {
                        let swr = ResamplerContext::get(
                            in_fmt,
                            in_layout,
                            in_rate,
                            Sample::F32(SampleType::Packed),
                            ChannelLayout::STEREO,
                            ap.sample_rate,
                        )
                        .map_err(|e| {
                            ClipExportError::Encode(format!(
                                "failed to create audio resampler: {e}"
                            ))
                        })?;
                        ap.resampler = Some((in_fmt, in_layout, in_rate, swr));
                    }

                    let mut resampled = ffmpeg::frame::Audio::empty();
                    if let Some((_, _, _, swr)) = ap.resampler.as_mut() {
                        swr.run(&decoded, &mut resampled).map_err(|e| {
                            ClipExportError::Encode(format!("audio resampling failed: {e}"))
                        })?;
                    }

                    let out_samples = resampled.samples();
                    if out_samples == 0 {
                        continue;
                    }

                    // Compute exact sample-level trim indices within this resampled frame.
                    let trim_start = if frame_start_us < window_start_us {
                        let delta_us = window_start_us.saturating_sub(frame_start_us);
                        (((delta_us as i128) * ap.sample_rate as i128) / 1_000_000)
                            .clamp(0, out_samples as i128) as usize
                    } else {
                        0
                    };
                    let trim_end = if frame_end_us > window_end_us {
                        let keep_us = window_end_us.saturating_sub(frame_start_us).max(0);
                        (((keep_us as i128) * ap.sample_rate as i128) / 1_000_000)
                            .clamp(0, out_samples as i128) as usize
                    } else {
                        out_samples
                    };

                    if trim_end > trim_start {
                        let raw_bytes = resampled.data(0);
                        for s_idx in trim_start..trim_end {
                            let base = s_idx * 8;
                            if base + 8 <= raw_bytes.len() {
                                let l = f32::from_ne_bytes([
                                    raw_bytes[base],
                                    raw_bytes[base + 1],
                                    raw_bytes[base + 2],
                                    raw_bytes[base + 3],
                                ]);
                                let r = f32::from_ne_bytes([
                                    raw_bytes[base + 4],
                                    raw_bytes[base + 5],
                                    raw_bytes[base + 6],
                                    raw_bytes[base + 7],
                                ]);
                                ap.pending_interleaved.push_back(l);
                                ap.pending_interleaved.push_back(r);
                            }
                        }
                    }

                    let needed_floats = ap.frame_size * 2;
                    let mut chunk_buf = Vec::with_capacity(needed_floats);
                    while ap.pending_interleaved.len() >= needed_floats {
                        chunk_buf.clear();
                        for _ in 0..needed_floats {
                            if let Some(v) = ap.pending_interleaved.pop_front() {
                                chunk_buf.push(v);
                            }
                        }
                        let enc_frame = build_audio_encoder_frame(
                            &chunk_buf,
                            ap.frame_size,
                            ap.sample_fmt,
                            ap.sample_rate,
                            ap.encoded_samples,
                        )?;
                        ap.encoded_samples = ap.encoded_samples.saturating_add(ap.frame_size as i64);

                        ap.encoder.send_frame(&enc_frame).map_err(|e| {
                            ClipExportError::Encode(format!("audio encode send_frame failed: {e}"))
                        })?;

                        drain_encoded_packets(
                            |pkt| ap.encoder.receive_packet(pkt),
                            octx,
                            ap.ost_idx,
                            ap.enc_tb,
                            ap.ost_tb,
                            &mut ap.last_written_dts,
                            max_written_us,
                            audio_packets,
                        )?;
                    }

                    let elapsed_us = frame_start_us.saturating_sub(window_start_us).max(0);
                    update_progress_us(options, elapsed_us, window_span_us);
                }
                Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::ffi::EAGAIN => break,
                Err(ffmpeg::Error::Eof) => break,
                Err(e) => {
                    return Err(ClipExportError::Encode(format!(
                        "audio decode receive_frame failed: {e}"
                    )));
                }
            }
        }
        Ok(())
    };

    for (stream, packet) in ictx.packets() {
        check_cancelled(options)?;

        let ist_idx = stream.index();
        if let Some(vp) = video_pipe.as_mut() {
            if ist_idx == vp.ist_idx && !vp.done {
                let mut sent = false;
                for _ in 0..8 {
                    match vp.decoder.send_packet(&packet) {
                        Ok(()) => {
                            sent = true;
                            break;
                        }
                        Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::ffi::EAGAIN => {
                            process_video_frames(
                                vp,
                                &mut octx,
                                &mut first_kept_pts_us,
                                &mut max_written_us,
                                &mut video_packets,
                            )?;
                            if vp.done {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                if sent && !vp.done {
                    process_video_frames(
                        vp,
                        &mut octx,
                        &mut first_kept_pts_us,
                        &mut max_written_us,
                        &mut video_packets,
                    )?;
                }
            }
        }
        if let Some(ap) = audio_pipe.as_mut() {
            if ist_idx == ap.ist_idx && !ap.done {
                let mut sent = false;
                for _ in 0..8 {
                    match ap.decoder.send_packet(&packet) {
                        Ok(()) => {
                            sent = true;
                            break;
                        }
                        Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::ffi::EAGAIN => {
                            process_audio_frames(
                                ap,
                                &mut octx,
                                &mut first_kept_pts_us,
                                &mut max_written_us,
                                &mut audio_packets,
                            )?;
                            if ap.done {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                if sent && !ap.done {
                    process_audio_frames(
                        ap,
                        &mut octx,
                        &mut first_kept_pts_us,
                        &mut max_written_us,
                        &mut audio_packets,
                    )?;
                }
            }
        }

        let v_done = video_pipe.as_ref().is_none_or(|vp| vp.done);
        let a_done = audio_pipe.as_ref().is_none_or(|ap| ap.done);
        if v_done && a_done {
            break;
        }
    }

    // Flush decoders to capture any buffered B-frame or audio lookahead frames inside the window.
    if let Some(vp) = video_pipe.as_mut() {
        let _ = vp.decoder.send_eof();
        process_video_frames(
            vp,
            &mut octx,
            &mut first_kept_pts_us,
            &mut max_written_us,
            &mut video_packets,
        )?;
        vp.encoder
            .send_eof()
            .map_err(|e| ClipExportError::Encode(format!("video encoder flush failed: {e}")))?;
        drain_encoded_packets(
            |pkt| vp.encoder.receive_packet(pkt),
            &mut octx,
            vp.ost_idx,
            vp.enc_tb,
            vp.ost_tb,
            &mut vp.last_written_dts,
            &mut max_written_us,
            &mut video_packets,
        )?;
    }

    if let Some(ap) = audio_pipe.as_mut() {
        let _ = ap.decoder.send_eof();
        process_audio_frames(
            ap,
            &mut octx,
            &mut first_kept_pts_us,
            &mut max_written_us,
            &mut audio_packets,
        )?;

        // Flush residual delay samples buffered inside libswresample's FIR filter so the
        // last ~20-50 ms of clip audio are not truncated at EOF.
        if let Some((_, _, _, swr)) = ap.resampler.as_mut() {
            let max_window_samples =
                (((window_span_us.max(0) as i128) * ap.sample_rate as i128) / 1_000_000) as usize;
            loop {
                check_cancelled(options)?;
                let mut delayed = ffmpeg::frame::Audio::empty();
                let delay = match swr.flush(&mut delayed) {
                    Ok(d) => d,
                    Err(_) => break,
                };
                let out_samples = delayed.samples();
                if out_samples > 0 {
                    let already_queued =
                        ap.encoded_samples.max(0) as usize + ap.pending_interleaved.len() / 2;
                    let keep_samples = max_window_samples
                        .saturating_sub(already_queued)
                        .min(out_samples);
                    let raw_bytes = delayed.data(0);
                    for s_idx in 0..keep_samples {
                        let base = s_idx * 8;
                        if base + 8 <= raw_bytes.len() {
                            let l = f32::from_ne_bytes([
                                raw_bytes[base],
                                raw_bytes[base + 1],
                                raw_bytes[base + 2],
                                raw_bytes[base + 3],
                            ]);
                            let r = f32::from_ne_bytes([
                                raw_bytes[base + 4],
                                raw_bytes[base + 5],
                                raw_bytes[base + 6],
                                raw_bytes[base + 7],
                            ]);
                            ap.pending_interleaved.push_back(l);
                            ap.pending_interleaved.push_back(r);
                        }
                    }
                }

                let needed_floats = ap.frame_size * 2;
                let mut chunk_buf = Vec::with_capacity(needed_floats);
                while ap.pending_interleaved.len() >= needed_floats {
                    chunk_buf.clear();
                    for _ in 0..needed_floats {
                        if let Some(v) = ap.pending_interleaved.pop_front() {
                            chunk_buf.push(v);
                        }
                    }
                    let enc_frame = build_audio_encoder_frame(
                        &chunk_buf,
                        ap.frame_size,
                        ap.sample_fmt,
                        ap.sample_rate,
                        ap.encoded_samples,
                    )?;
                    ap.encoded_samples = ap.encoded_samples.saturating_add(ap.frame_size as i64);
                    ap.encoder.send_frame(&enc_frame).map_err(|e| {
                        ClipExportError::Encode(format!("audio flush send_frame failed: {e}"))
                    })?;
                    drain_encoded_packets(
                        |pkt| ap.encoder.receive_packet(pkt),
                        &mut octx,
                        ap.ost_idx,
                        ap.enc_tb,
                        ap.ost_tb,
                        &mut ap.last_written_dts,
                        &mut max_written_us,
                        &mut audio_packets,
                    )?;
                }

                if delay.is_none() || out_samples == 0 {
                    break;
                }
            }
        }

        // Pad any remaining partial audio frame with trailing silence so fixed-frame encoders accept it.
        if !ap.pending_interleaved.is_empty() {
            let needed_floats = ap.frame_size * 2;
            let mut tail = Vec::with_capacity(needed_floats);
            while let Some(v) = ap.pending_interleaved.pop_front() {
                tail.push(v);
            }
            tail.resize(needed_floats, 0.0);
            let enc_frame = build_audio_encoder_frame(
                &tail,
                ap.frame_size,
                ap.sample_fmt,
                ap.sample_rate,
                ap.encoded_samples,
            )?;
            ap.encoded_samples = ap.encoded_samples.saturating_add(ap.frame_size as i64);
            ap.encoder.send_frame(&enc_frame).map_err(|e| {
                ClipExportError::Encode(format!("audio tail send_frame failed: {e}"))
            })?;
            drain_encoded_packets(
                |pkt| ap.encoder.receive_packet(pkt),
                &mut octx,
                ap.ost_idx,
                ap.enc_tb,
                ap.ost_tb,
                &mut ap.last_written_dts,
                &mut max_written_us,
                &mut audio_packets,
            )?;
        }

        ap.encoder
            .send_eof()
            .map_err(|e| ClipExportError::Encode(format!("audio encoder flush failed: {e}")))?;
        drain_encoded_packets(
            |pkt| ap.encoder.receive_packet(pkt),
            &mut octx,
            ap.ost_idx,
            ap.enc_tb,
            ap.ost_tb,
            &mut ap.last_written_dts,
            &mut max_written_us,
            &mut audio_packets,
        )?;
    }

    check_cancelled(options)?;

    if (video_pipe.is_some() && video_packets == 0) || (video_packets == 0 && audio_packets == 0) {
        return Err(ClipExportError::NoPacketsInRange { start_ms, end_ms });
    }

    octx.write_trailer()
        .map_err(|e| ClipExportError::Ffmpeg(format!("failed to write output trailer: {e}")))?;
    drop(octx);

    let bytes_written = std::fs::metadata(output_path)
        .map_err(|e| ClipExportError::Io(e.to_string()))?
        .len();

    let actual_start_ms = first_kept_pts_us
        .map(|p| (p.saturating_sub(start_time_us).max(0) / 1_000) as u64)
        .unwrap_or(start_ms);
    let actual_duration_ms = (max_written_us.max(0) / 1_000) as u64;

    Ok(ClipExportResult {
        output_path: output_path.to_path_buf(),
        requested_start_ms: start_ms,
        requested_end_ms: end_ms,
        actual_start_ms,
        actual_duration_ms,
        video_packets,
        audio_packets,
        subtitle_packets: 0,
        bytes_written,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_export_lossless_clip_argument_validation() {
        let tmp = std::env::temp_dir().join(format!(
            "syncverse_clip_val_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let dummy_in = tmp.join("in.mp4");
        let dummy_out = tmp.join("out.mp4");
        std::fs::write(&dummy_in, b"placeholder").unwrap();

        // end_ms == start_ms -> InvalidRange
        let err = export_lossless_clip(&dummy_in, &dummy_out, 5000, 5000).unwrap_err();
        assert!(matches!(
            err,
            ClipExportError::InvalidRange {
                start_ms: 5000,
                end_ms: 5000
            }
        ));

        // end_ms < start_ms -> InvalidRange
        let err = export_lossless_clip(&dummy_in, &dummy_out, 8000, 3000).unwrap_err();
        assert!(matches!(
            err,
            ClipExportError::InvalidRange {
                start_ms: 8000,
                end_ms: 3000
            }
        ));

        // Missing input file -> InputNotFound
        let missing = tmp.join("does_not_exist.mp4");
        let err = export_lossless_clip(&missing, &dummy_out, 0, 2000).unwrap_err();
        assert!(matches!(err, ClipExportError::InputNotFound(_)));

        // Identical input & output path -> SameInputAndOutput
        let err = export_lossless_clip(&dummy_in, &dummy_in, 0, 2000).unwrap_err();
        assert!(matches!(err, ClipExportError::SameInputAndOutput));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_export_lossless_clip_synthetic_remux_mp4_and_mkv() {
        let dir = std::env::temp_dir().join(format!(
            "syncverse_clip_remux_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let src_mp4 = dir.join("source.mp4");
        let clip_mp4 = dir.join("clip_2s_4s.mp4");
        let clip_mkv = dir.join("clip_1s_3s.mkv");

        // Generate a 5-second synthetic H.264 + AAC video with 1-second GOP keyframes
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=5:size=160x120:rate=25",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=5:sample_rate=48000",
                "-c:v",
                "libx264",
                "-g",
                "25",
                "-keyint_min",
                "25",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                src_mp4.to_str().unwrap(),
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        if !matches!(status, Ok(s) if s.success()) {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        // 1. Export [2000ms, 4000ms] into MP4
        let res_mp4 = export_lossless_clip(&src_mp4, &clip_mp4, 2000, 4000)
            .expect("lossless MP4 clip export");
        assert!(res_mp4.video_packets >= 25, "expected video packets");
        assert!(res_mp4.audio_packets >= 20, "expected audio packets");
        assert!(res_mp4.bytes_written > 0);
        assert!(
            res_mp4.actual_duration_ms >= 1500 && res_mp4.actual_duration_ms <= 3500,
            "unexpected clip duration: {}ms",
            res_mp4.actual_duration_ms
        );

        // Verify the exported MP4 opens cleanly in FFmpeg and contains both V + A streams
        let probed = format::input(&clip_mp4).expect("re-open exported mp4");
        let v_count = probed
            .streams()
            .filter(|s| s.parameters().medium() == media::Type::Video)
            .count();
        let a_count = probed
            .streams()
            .filter(|s| s.parameters().medium() == media::Type::Audio)
            .count();
        assert_eq!(v_count, 1);
        assert_eq!(a_count, 1);

        // 2. Cross-container lossless remux [1000ms, 3000ms] MP4 -> MKV
        let res_mkv = export_lossless_clip(&src_mp4, &clip_mkv, 1000, 3000)
            .expect("lossless MP4 -> MKV clip export");
        assert!(res_mkv.video_packets >= 25);
        assert!(res_mkv.audio_packets >= 20);
        assert!(res_mkv.bytes_written > 0);
        let probed_mkv = format::input(&clip_mkv).expect("re-open exported mkv");
        assert_eq!(probed_mkv.nb_streams(), 2);

        // 3. Incompatible codec -> WebM rejects H.264/AAC cleanly without leaving a partial file
        let bad_webm = dir.join("incompatible.webm");
        let err = export_lossless_clip(&src_mp4, &bad_webm, 1000, 3000).unwrap_err();
        assert!(
            matches!(err, ClipExportError::IncompatibleCodec { .. }),
            "expected IncompatibleCodec for H.264 -> WebM, got: {err:?}"
        );
        assert!(!bad_webm.exists(), "partial incompatible output must be deleted");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
