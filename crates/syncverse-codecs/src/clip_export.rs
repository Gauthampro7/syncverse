//! Lossless media clip exporter using zero-reencode FFmpeg packet remuxing.
//!
//! Extracts `[start_ms, end_ms]` slices from any supported container (MP4, MKV, MOV, WebM, TS,
//! etc.) by stream-copying compressed video and audio packets directly into the output container
//! with rebased, monotonically guarded PTS/DTS timestamps.

use std::path::{Path, PathBuf};

use ffmpeg_next as ffmpeg;
use ffmpeg::{codec, encoder, format, media, Rational};

/// Strongly typed errors returned by [`export_lossless_clip`].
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
    /// Input container has no copyable video or audio streams.
    #[error("input container contains no copyable video or audio streams")]
    NoCopyableStreams,
    /// No packets fell within the requested clip time window.
    #[error("no media packets found in requested range [{start_ms}ms, {end_ms}ms]")]
    NoPacketsInRange {
        /// Requested clip start in milliseconds.
        start_ms: u64,
        /// Requested clip end in milliseconds.
        end_ms: u64,
    },
    /// Underlying FFmpeg demuxing or muxing failure.
    #[error("FFmpeg remux failure: {0}")]
    Ffmpeg(String),
    /// Filesystem I/O failure.
    #[error("I/O error: {0}")]
    Io(String),
}

/// Summary metrics for a completed lossless clip export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipExportResult {
    /// Destination path of the written clip file.
    pub output_path: PathBuf,
    /// Caller-requested start timestamp in milliseconds.
    pub requested_start_ms: u64,
    /// Caller-requested end timestamp in milliseconds.
    pub requested_end_ms: u64,
    /// Actual start timestamp in milliseconds (snapped to the preceding video keyframe when video is present).
    pub actual_start_ms: u64,
    /// Exported clip duration in milliseconds.
    pub actual_duration_ms: u64,
    /// Number of video packets stream-copied into the output container.
    pub video_packets: u64,
    /// Number of audio packets stream-copied into the output container.
    pub audio_packets: u64,
    /// Number of subtitle packets stream-copied into the output container.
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
    Ok(())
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
    validate_arguments(input_path, output_path, start_ms, end_ms)?;

    ffmpeg::init().map_err(|e| ClipExportError::Ffmpeg(format!("FFmpeg init failed: {e}")))?;
    ffmpeg::util::log::set_level(ffmpeg::util::log::level::Level::Error);

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent).map_err(|e| ClipExportError::Io(e.to_string()))?;
        }
    }

    let export_result = run_remux(input_path, output_path, start_ms, end_ms);
    if export_result.is_err() {
        let _ = std::fs::remove_file(output_path);
    }
    export_result
}

/// Core FFmpeg remuxing implementation separated so errors cleanly delete partial output files.
fn run_remux(
    input_path: &Path,
    output_path: &Path,
    start_ms: u64,
    end_ms: u64,
) -> Result<ClipExportResult, ClipExportError> {
    let mut ictx = format::input(input_path)
        .map_err(|e| ClipExportError::Ffmpeg(format!("failed to open input: {e}")))?;
    let mut octx = format::output(output_path)
        .map_err(|e| ClipExportError::Ffmpeg(format!("failed to open output: {e}")))?;

    let is_mp4_family = {
        let ext_mp4 = output_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "mp4" | "m4v" | "m4a" | "mov"
                )
            })
            .unwrap_or(false);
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
            media::Type::Video | media::Type::Audio => {}
            media::Type::Subtitle => {
                // MP4/MOV muxers only accept compatible subtitle codecs (`mov_text`, `dvd_subtitle`, `eia_608`).
                if is_mp4_family
                    && !matches!(
                        params.id(),
                        codec::Id::MOV_TEXT | codec::Id::DVD_SUBTITLE | codec::Id::EIA_608
                    )
                {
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

    let start_time_us = if min_start_us != i64::MAX {
        min_start_us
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
    };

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

    if start_ms > 0 && ictx.seek(window_start_us, ..window_start_us).is_err() {
        let _ = ictx.seek(window_start_us, ..);
    }

    let mut clip_origin_us: Option<i64> = None;
    let mut last_written_dts: Vec<Option<i64>> = vec![None; mapped_count];
    let mut stream_finished: Vec<bool> = vec![false; mapped_count];
    let mut max_written_us: i64 = 0;
    let mut video_packets = 0u64;
    let mut audio_packets = 0u64;
    let mut subtitle_packets = 0u64;

    for (stream, mut packet) in ictx.packets() {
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
                    if medium != media::Type::Video || !packet.is_key() {
                        continue;
                    }
                    if pkt_pts_us > window_end_us {
                        break;
                    }
                    let origin = pkt_pts_us.min(pkt_dts_us);
                    clip_origin_us = Some(origin);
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

        // Drop packets preceding the established clip origin (e.g., pre-keyframe audio packets).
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
        if pkt_end_us > max_written_us {
            max_written_us = pkt_end_us;
        }

        packet.set_position(-1);
        packet.set_stream(ost_idx);
        packet
            .write_interleaved(&mut octx)
            .map_err(|e| ClipExportError::Ffmpeg(format!("failed to write packet: {e}")))?;

        match medium {
            media::Type::Video => video_packets += 1,
            media::Type::Audio => audio_packets += 1,
            media::Type::Subtitle => subtitle_packets += 1,
            _ => {}
        }
    }

    if video_packets == 0 && audio_packets == 0 && subtitle_packets == 0 {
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
