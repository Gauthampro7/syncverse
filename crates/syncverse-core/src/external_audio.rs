//! External audio track playback engine and sibling audio track auto-scanner.
//!
//! Provides:
//! - [`scan_external_audio_tracks`]: Deterministic filesystem scanner discovering sibling external
//!   audio sidecar files adjacent to a media file, with ISO language tag and descriptive label
//!   extraction.
//! - [`ExternalAudioSource`]: Standalone synchronized external audio demux + decode source backed
//!   by [`UniversalDemuxer`] and [`UniversalAudioDecoder`], designed to integrate cleanly into
//!   `PlaybackSession` with random-access seeking, live output layout/sample-rate switching,
//!   gapless trimming, and clean EOF draining.

use std::collections::VecDeque;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use syncverse_codecs::audio::{AudioOutputMode, UniversalAudioError};
use syncverse_codecs::frame::AudioFramePCM;
use syncverse_codecs::UniversalAudioDecoder;
use syncverse_demux::subtitles::lookup_language;
use syncverse_demux::{DemuxError, Demuxer, TrackType, UniversalDemuxer};

/// Supported external audio sidecar file extensions (lowercase, without leading dot).
pub const EXTERNAL_AUDIO_EXTENSIONS: &[&str] = &[
    "mka", "flac", "aac", "m4a", "mp3", "opus", "ogg", "wav", "ac3", "dts", "eac3",
];

/// Metadata describing a discovered sibling external audio track on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalAudioTrackInfo {
    /// Filesystem path to the external audio sidecar file.
    pub path: PathBuf,
    /// Human-readable display label (e.g., `"English (MKA)"`, `"Commentary (FLAC)"`).
    pub label: String,
    /// Optional normalized ISO language tag extracted from the filename (e.g., `"en"`, `"ja"`).
    pub language: Option<String>,
    /// Uppercase container/codec hint derived from the file extension (e.g., `"MKA"`, `"FLAC"`).
    pub codec_hint: String,
}

/// Strongly typed errors returned by [`ExternalAudioSource`].
#[derive(thiserror::Error, Debug)]
pub enum ExternalAudioError {
    /// Container opening or packet demuxing failure.
    #[error("external audio demux error: {0}")]
    Demux(#[from] DemuxError),

    /// Audio bitstream decoding or resampling failure.
    #[error("external audio decode error: {0}")]
    Decode(#[from] UniversalAudioError),

    /// The opened container does not contain any decodable audio stream.
    #[error("external audio file contains no audio stream: {0}")]
    NoAudioStream(String),

    /// Seeking the external audio stream to a target timestamp failed.
    #[error("external audio seek to {target_ms}ms failed: {source}")]
    SeekFailed {
        /// Requested seek target timestamp in milliseconds.
        target_ms: u64,
        /// Underlying demuxer seek error.
        #[source]
        source: DemuxError,
    },
}

/// Strips `media_stem` (ASCII case-insensitive) from `candidate_stem` when `candidate_stem`
/// either equals `media_stem` exactly or begins with `media_stem` followed immediately by a
/// supported delimiter (`.`, `-`, `_`, or space).
///
/// Prevents false prefix matches such as `Movie.mkv` matching `Movie2.flac` or `Movies.mka`.
fn strip_media_stem_prefix<'a>(candidate_stem: &'a str, media_stem: &str) -> Option<&'a str> {
    if media_stem.is_empty() || candidate_stem.len() < media_stem.len() {
        return None;
    }
    if !candidate_stem.is_char_boundary(media_stem.len()) {
        return None;
    }
    let (prefix, rest) = candidate_stem.split_at(media_stem.len());
    if !prefix.eq_ignore_ascii_case(media_stem) {
        return None;
    }
    if rest.is_empty() {
        return Some("");
    }
    if matches!(rest.chars().next(), Some('.' | '-' | '_' | ' ')) {
        return Some(rest);
    }
    None
}

/// Formats a descriptive filename token for display, capitalizing all-lowercase ASCII words
/// (e.g. `"commentary"` -> `"Commentary"`) while preserving mixed-case or uppercase tokens
/// (e.g. `"DTS"`, `"Director"`, `"5.1"`).
fn format_descriptor_token(token: &str) -> String {
    let is_all_lower_ascii_alpha =
        !token.is_empty() && token.bytes().all(|b| b.is_ascii_lowercase());
    if is_all_lower_ascii_alpha {
        let mut chars = token.chars();
        if let Some(first) = chars.next() {
            let mut out = String::with_capacity(token.len());
            out.push(first.to_ascii_uppercase());
            out.push_str(chars.as_str());
            return out;
        }
    }
    token.to_string()
}

/// Extracts an optional normalized ISO language tag and human-readable display label from
/// the filename suffix following the media stem.
fn extract_audio_metadata(suffix: &str, codec_hint: &str) -> (Option<String>, String) {
    let trimmed = suffix.trim_matches(['.', '-', '_', ' ']);
    if trimmed.is_empty() {
        return (None, format!("External Audio ({codec_hint})"));
    }

    let mut detected_lang_code: Option<String> = None;
    let mut detected_lang_name: Option<&'static str> = None;
    let mut descriptors: Vec<String> = Vec::new();

    for raw_token in trimmed
        .split(['.', '_', ' '])
        .filter(|tok| !tok.is_empty())
    {
        let parts: Vec<&str> = raw_token.split('-').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            continue;
        }

        // Check for a standalone language token or BCP-47 language-region pair (e.g. "en-US").
        if detected_lang_code.is_none() {
            if let Some((norm_code, lang_name)) = lookup_language(parts[0]) {
                if parts.len() == 2
                    && parts[1].len() == 2
                    && parts[1].bytes().all(|b| b.is_ascii_alphabetic())
                    && lookup_language(parts[1]).is_none()
                {
                    detected_lang_code = Some(format!(
                        "{norm_code}-{}",
                        parts[1].to_ascii_uppercase()
                    ));
                    detected_lang_name = Some(lang_name);
                    continue;
                }

                detected_lang_code = Some(norm_code.to_string());
                detected_lang_name = Some(lang_name);
                for extra in &parts[1..] {
                    descriptors.push(format_descriptor_token(extra));
                }
                continue;
            }
        }

        // Scan sub-parts in hyphenated tokens (e.g. "director-en" or "commentary-jpn").
        let mut remaining_parts: Vec<String> = Vec::new();
        for part in parts {
            if detected_lang_code.is_none() {
                if let Some((norm_code, lang_name)) = lookup_language(part) {
                    detected_lang_code = Some(norm_code.to_string());
                    detected_lang_name = Some(lang_name);
                    continue;
                }
            }
            remaining_parts.push(format_descriptor_token(part));
        }
        if !remaining_parts.is_empty() {
            descriptors.push(remaining_parts.join("-"));
        }
    }

    let descriptor_text = descriptors.join(" ");
    let base_label = match (detected_lang_name, descriptor_text.is_empty()) {
        (Some(lang_name), true) => lang_name.to_string(),
        (Some(lang_name), false) => format!("{lang_name} - {descriptor_text}"),
        (None, false) => descriptor_text,
        (None, true) => "External Audio".to_string(),
    };

    (detected_lang_code, format!("{base_label} ({codec_hint})"))
}

/// Scans the parent directory of `media_path` for sibling external audio sidecar files.
///
/// Matches regular files whose extension is in [`EXTERNAL_AUDIO_EXTENSIONS`] (case-insensitive)
/// and whose filename stem either equals `media_path`'s stem or starts with it followed by a
/// delimiter (`.`, `-`, `_`, or space), such as `Movie.en.mka`, `Movie.commentary.flac`, or
/// `Movie_jpn.opus`.
///
/// Always skips `media_path` itself and non-audio files, sorts matches deterministically by
/// filename, and returns an empty `Vec` gracefully if the parent directory is missing or
/// unreadable.
pub fn scan_external_audio_tracks(media_path: &Path) -> Vec<ExternalAudioTrackInfo> {
    let parent_dir = match media_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() && dir.is_dir() => dir,
        _ => return Vec::new(),
    };

    let media_stem = match media_path.file_stem().and_then(|s| s.to_str()) {
        Some(stem) if !stem.is_empty() => stem,
        _ => return Vec::new(),
    };

    let read_dir = match fs::read_dir(parent_dir) {
        Ok(rd) => rd,
        Err(_) => return Vec::new(),
    };

    let media_file_name = media_path.file_name();
    let media_canon = media_path.canonicalize().ok();

    let mut tracks = Vec::new();

    for entry in read_dir.flatten() {
        let entry_path = entry.path();
        if !entry_path.is_file() {
            continue;
        }

        // Skip the media file itself (by path, filename, or canonical target).
        if entry_path == media_path
            || (media_file_name.is_some() && entry_path.file_name() == media_file_name)
            || media_canon
                .as_ref()
                .is_some_and(|mc| entry_path.canonicalize().ok().as_ref() == Some(mc))
        {
            continue;
        }

        let ext = match entry_path.extension().and_then(|s| s.to_str()) {
            Some(ext) => ext.to_ascii_lowercase(),
            None => continue,
        };
        if !EXTERNAL_AUDIO_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }

        let candidate_stem = match entry_path.file_stem().and_then(|s| s.to_str()) {
            Some(stem) => stem,
            None => continue,
        };

        let Some(suffix) = strip_media_stem_prefix(candidate_stem, media_stem) else {
            continue;
        };

        let codec_hint = ext.to_ascii_uppercase();
        let (language, label) = extract_audio_metadata(suffix, &codec_hint);

        tracks.push(ExternalAudioTrackInfo {
            path: entry_path,
            label,
            language,
            codec_hint,
        });
    }

    tracks.sort_by(|a, b| {
        let a_name = a
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let b_name = b
            .path
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        a_name.cmp(&b_name).then_with(|| a.path.cmp(&b.path))
    });

    tracks
}

/// Synchronized external audio track playback source owning an independent container demuxer
/// and universal audio decoder.
///
/// Designed to slot directly into `PlaybackSession` so external sidecar audio files
/// (`.mka`, `.flac`, `.opus`, `.aac`, `.wav`, etc.) stay synchronized across seeks, live
/// channel-layout changes, and sample-rate switches without disturbing the primary video container.
pub struct ExternalAudioSource {
    path: PathBuf,
    demuxer: UniversalDemuxer,
    decoder: UniversalAudioDecoder,
    audio_track_index: usize,
    duration_ms: u64,
    replay_gain: Option<syncverse_demux::ReplayGainTags>,
    pending_frames: VecDeque<AudioFramePCM>,
    eof: bool,
}

impl fmt::Debug for ExternalAudioSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalAudioSource")
            .field("path", &self.path)
            .field("audio_track_index", &self.audio_track_index)
            .field("duration_ms", &self.duration_ms)
            .field("source_sample_rate", &self.source_sample_rate())
            .field("source_channels", &self.source_channels())
            .field("pending_frames", &self.pending_frames.len())
            .field("eof", &self.is_eof())
            .finish()
    }
}

impl ExternalAudioSource {
    /// Opens an external audio file, selects its default (or first) audio stream, and configures
    /// the decoder with `output_mode` and `target_sample_rate`.
    ///
    /// Pass `target_sample_rate = Some(48_000)` to normalize output to 48 kHz, or `None` to
    /// preserve the source stream's native sample rate (Hi-Res mode).
    pub fn open(
        path: &Path,
        output_mode: AudioOutputMode,
        target_sample_rate: Option<u32>,
    ) -> Result<Self, ExternalAudioError> {
        let mut demuxer = UniversalDemuxer::open_file(path)?;
        let info = demuxer
            .container_info()
            .ok_or_else(|| ExternalAudioError::NoAudioStream(path.display().to_string()))?;

        let selected_track = info
            .tracks
            .iter()
            .find(|t| t.track_type == TrackType::Audio && t.is_default)
            .or_else(|| info.tracks.iter().find(|t| t.track_type == TrackType::Audio))
            .cloned()
            .ok_or_else(|| ExternalAudioError::NoAudioStream(path.display().to_string()))?;

        let duration_ms = info.duration_ms.unwrap_or(0);
        let replay_gain = selected_track
            .replay_gain
            .clone()
            .or_else(|| info.replay_gain.clone());
        let audio_track_id = selected_track.track_id;
        let audio_track_index = usize::try_from(audio_track_id)
            .map_err(|_| ExternalAudioError::NoAudioStream(path.display().to_string()))?;

        // Discard any non-selected streams (e.g. attached cover art or video) at demuxer level.
        demuxer.set_active_streams(None, Some(audio_track_id), false);

        let time_base = demuxer.stream_time_base(audio_track_index);
        let mut decoder = if let Some(params) = demuxer.stream_parameters(audio_track_index) {
            UniversalAudioDecoder::from_parameters(params, time_base)?
        } else {
            UniversalAudioDecoder::from_codec_name(
                &selected_track.codec_id,
                time_base,
                selected_track.codec_private.as_deref(),
            )?
        };

        // Guard against extension-guessed raw demuxers (e.g., plain text renamed to `.flac`)
        // where FFmpeg creates a placeholder stream with 0 Hz / 0 channels.
        let src_rate = decoder.source_sample_rate();
        let src_channels = decoder.source_channels();
        if src_rate == 0 || src_channels == 0 {
            return Err(ExternalAudioError::Demux(DemuxError::InvalidHeader(
                format!(
                    "invalid or unreadable audio stream parameters in {} (sample_rate={src_rate}, channels={src_channels})",
                    path.display()
                ),
            )));
        }

        decoder.set_output_mode(output_mode);
        decoder.set_target_sample_rate(target_sample_rate);

        Ok(Self {
            path: path.to_path_buf(),
            demuxer,
            decoder,
            audio_track_index,
            duration_ms,
            replay_gain,
            pending_frames: VecDeque::new(),
            eof: false,
        })
    }

    /// Returns container or track-level ReplayGain / EBU R128 loudness tags captured from the
    /// external audio stream at [`Self::open`], if present.
    #[inline]
    pub fn replay_gain_tags(&self) -> Option<&syncverse_demux::ReplayGainTags> {
        self.replay_gain.as_ref()
    }

    /// Returns the filesystem path of the opened external audio file.
    #[inline]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the reported container duration in milliseconds (or `0` if unknown).
    #[inline]
    pub fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    /// Returns the detected source stream sample rate in Hz.
    #[inline]
    pub fn source_sample_rate(&self) -> u32 {
        self.decoder.source_sample_rate()
    }

    /// Returns the detected source stream channel count.
    #[inline]
    pub fn source_channels(&self) -> u16 {
        self.decoder.source_channels()
    }

    /// Returns the container stream index of the active external audio track.
    #[inline]
    pub fn audio_track_index(&self) -> usize {
        self.audio_track_index
    }

    /// Returns `true` once the stream has reached end-of-file and all buffered/flushed frames
    /// have been drained.
    #[inline]
    pub fn is_eof(&self) -> bool {
        self.eof && self.pending_frames.is_empty()
    }

    /// Updates the decoder output channel layout mode (`Stereo`, `StereoDialogueBoost`,
    /// `SurroundPassthrough`, or `Mono`).
    ///
    /// Clears any queued frames formatted under the previous layout when the mode changes so
    /// the next frame returned by [`Self::next_frame`] immediately reflects the new layout.
    pub fn set_output_mode(&mut self, mode: AudioOutputMode) {
        let prev = self.decoder.output_mode();
        self.decoder.set_output_mode(mode);
        if self.decoder.output_mode() != prev {
            self.pending_frames.clear();
        }
    }

    /// Updates the target output sample rate (`Some(hz)` to resample, `None` to preserve the
    /// stream's native sample rate).
    ///
    /// Clears any queued frames formatted under the previous sample rate when the target changes
    /// so the next frame returned by [`Self::next_frame`] immediately reflects the new rate.
    pub fn set_target_sample_rate(&mut self, rate: Option<u32>) {
        let prev = self.decoder.target_sample_rate();
        self.decoder.set_target_sample_rate(rate);
        if self.decoder.target_sample_rate() != prev {
            self.pending_frames.clear();
        }
    }

    /// Seeks the external audio stream to `target_ms`, flushing decoder buffers, clearing queued
    /// frames, and resetting EOF state so subsequent [`Self::next_frame`] calls resume cleanly.
    pub fn seek_ms(&mut self, target_ms: u64) -> Result<(), ExternalAudioError> {
        self.pending_frames.clear();
        self.demuxer
            .seek_to(target_ms)
            .map_err(|source| ExternalAudioError::SeekFailed { target_ms, source })?;
        self.decoder.flush_buffers();
        self.eof = false;
        Ok(())
    }

    /// Pulls and decodes the next PCM audio frame from the active external audio track.
    ///
    /// Handles Opus/AAC gapless trim side-data (`skip_samples` / `discard_padding`) when present,
    /// flushes residual decoder and resampler delay frames upon container EOF, and returns
    /// `Ok(None)` once all audio frames have been drained.
    pub fn next_frame(&mut self) -> Result<Option<AudioFramePCM>, ExternalAudioError> {
        if let Some(frame) = self.pending_frames.pop_front() {
            return Ok(Some(frame));
        }

        if self.eof {
            return Ok(None);
        }

        let expected_track_id = self.audio_track_index as u64;

        loop {
            match self.demuxer.read_packet()? {
                Some(packet) => {
                    if packet.track_id != expected_track_id {
                        continue;
                    }

                    let decoded = if packet.skip_samples > 0 || packet.discard_padding > 0 {
                        self.decoder.decode_packet_with_gapless(
                            &packet.data,
                            Some(packet.pts_us),
                            packet.skip_samples,
                            packet.discard_padding,
                        )?
                    } else {
                        self.decoder.decode_packet_us(&packet.data, packet.pts_us)?
                    };

                    if !decoded.is_empty() {
                        self.pending_frames.extend(decoded);
                        if let Some(frame) = self.pending_frames.pop_front() {
                            return Ok(Some(frame));
                        }
                    }
                }
                None => {
                    self.eof = true;
                    let flushed = self.decoder.flush()?;
                    if !flushed.is_empty() {
                        self.pending_frames.extend(flushed);
                        if let Some(frame) = self.pending_frames.pop_front() {
                            return Ok(Some(frame));
                        }
                    }
                    return Ok(None);
                }
            }
        }
    }
}
