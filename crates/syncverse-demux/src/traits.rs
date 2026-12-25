//! Container demuxer interface contracts and data models.

use std::io::{Read, Seek};
use crate::error::DemuxError;

/// Trait alias combining `Read` and `Seek` for stream readers.
pub trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

/// Track media type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrackType {
    /// Video track.
    Video,
    /// Audio track.
    Audio,
    /// Subtitle or timed text track.
    Subtitle,
    /// Unknown or unsupported track type.
    #[default]
    Unknown,
}

/// Container or stream-level ReplayGain / EBU R128 loudness metadata tags.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReplayGainTags {
    /// ReplayGain track gain in dB (e.g. `-6.42`).
    pub track_gain_db: Option<f32>,
    /// ReplayGain track linear peak amplitude (e.g. `0.985`).
    pub track_peak: Option<f32>,
    /// ReplayGain album gain in dB.
    pub album_gain_db: Option<f32>,
    /// ReplayGain album linear peak amplitude.
    pub album_peak: Option<f32>,
    /// Opus / EBU R128 track gain in dB (relative to `-23.0` LUFS).
    pub r128_track_gain_db: Option<f32>,
    /// Opus / EBU R128 album gain in dB (relative to `-23.0` LUFS).
    pub r128_album_gain_db: Option<f32>,
}

impl ReplayGainTags {
    /// Returns `true` if at least one loudness tag is populated.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.track_gain_db.is_none()
            && self.track_peak.is_none()
            && self.album_gain_db.is_none()
            && self.album_peak.is_none()
            && self.r128_track_gain_db.is_none()
            && self.r128_album_gain_db.is_none()
    }
}

/// Information describing an individual track within a container.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackInfo {
    /// Container-assigned track identifier.
    pub track_id: u64,
    /// Track media type.
    pub track_type: TrackType,
    /// Codec identifier string (e.g., "V_VP9", "A_OPUS", "avc1").
    pub codec_id: String,
    /// Track language code (e.g., "eng", "en", "jpn"), if specified in container metadata.
    pub language: Option<String>,
    /// Track title or description, if specified in container metadata.
    pub title: Option<String>,
    /// Video width in pixels.
    pub width: Option<u32>,
    /// Video height in pixels.
    pub height: Option<u32>,
    /// Audio sampling rate in Hz.
    pub sample_rate: Option<f64>,
    /// Number of audio channels.
    pub channels: Option<u32>,
    /// Optional binary extradata (AVCDecoderConfigurationRecord, OpusHead, etc.).
    pub codec_private: Option<Vec<u8>>,
    /// Whether the container marks this track as a default track (`AV_DISPOSITION_DEFAULT`).
    pub is_default: bool,
    /// Whether the container marks this track as a forced track (`AV_DISPOSITION_FORCED`).
    pub is_forced: bool,
    /// Sample aspect ratio `(numerator, denominator)` for anamorphic video display scaling.
    pub sample_aspect_ratio: Option<(u32, u32)>,
    /// Clockwise display rotation angle in degrees (`0`, `90`, `180`, `270`) from display matrix.
    pub rotation_deg: Option<i32>,
    /// Component bit depth for video tracks (e.g., `8`, `10`, `12`).
    pub bit_depth: Option<u8>,
    /// Pixel format name for video tracks (e.g., `"yuv420p"`, `"yuv420p10le"`, `"nv12"`).
    pub pixel_format: Option<String>,
    /// YCbCr color space name (e.g., `"bt709"`, `"bt2020nc"`, `"bt470bg"`).
    pub color_space: Option<String>,
    /// Color primaries name (e.g., `"bt709"`, `"bt2020"`).
    pub color_primaries: Option<String>,
    /// Transfer characteristics name (e.g., `"bt709"`, `"smpte2084"`, `"arib-std-b67"`).
    pub color_transfer: Option<String>,
    /// Signal quantization range name (e.g., `"tv"`, `"pc"`).
    pub color_range: Option<String>,
    /// Optional ReplayGain / EBU R128 loudness metadata associated with this track.
    pub replay_gain: Option<ReplayGainTags>,
}

impl Default for TrackInfo {
    fn default() -> Self {
        Self {
            track_id: 0,
            track_type: TrackType::Unknown,
            codec_id: String::new(),
            language: None,
            title: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            codec_private: None,
            is_default: false,
            is_forced: false,
            sample_aspect_ratio: None,
            rotation_deg: None,
            bit_depth: None,
            pixel_format: None,
            color_space: None,
            color_primaries: None,
            color_transfer: None,
            color_range: None,
            replay_gain: None,
        }
    }
}

/// Media chapter metadata identifying structural boundaries in container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaChapter {
    /// Container-assigned chapter identifier.
    pub id: i64,
    /// Chapter title or name.
    pub title: String,
    /// Chapter start presentation time in milliseconds.
    pub start_ms: u64,
    /// Chapter end presentation time in milliseconds.
    pub end_ms: u64,
}

/// Metadata and bounded embedded bytes for a font attachment (e.g., TrueType or OpenType font in Matroska).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FontAttachment {
    /// Attachment filename declared in container metadata (e.g., `"DejaVuSans.ttf"`).
    pub filename: String,
    /// Attachment MIME type (e.g., `"application/x-truetype-font"`, `"font/ttf"`, `"font/otf"`).
    pub mime_type: String,
    /// Attachment payload size in bytes.
    pub size_bytes: usize,
    /// Bounded raw font file bytes (`None` if unavailable or exceeding the 16 MiB container cap).
    pub data: Option<std::sync::Arc<[u8]>>,
}

/// Global container information and track inventory.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ContainerInfo {
    /// Container-level presentation duration in milliseconds.
    pub duration_ms: Option<u64>,
    /// Container base timescale (ticks per second or nanoseconds per tick).
    pub timescale: u64,
    /// Declared media tracks (excluding `AV_DISPOSITION_ATTACHED_PIC` cover art and attachments).
    pub tracks: Vec<TrackInfo>,
    /// Declared media chapters.
    pub chapters: Vec<MediaChapter>,
    /// Container-level ReplayGain / EBU R128 loudness tags, if present.
    pub replay_gain: Option<ReplayGainTags>,
    /// Embedded font attachments extracted from container attachment streams (e.g., MKV ASS fonts).
    pub font_attachments: Vec<FontAttachment>,
    /// `true` if the container contains at least one playable video track (strictly excluding
    /// `AV_DISPOSITION_ATTACHED_PIC` album cover art so audio-only files never stall video pacing).
    pub has_video_stream: bool,
    /// `true` if the container carries embedded album cover art (`AV_DISPOSITION_ATTACHED_PIC`,
    /// e.g., MP3 APIC, FLAC PICTURE, or M4A `covr`).
    pub has_attached_pic: bool,
    /// `true` if the media source is an unbounded live network stream (e.g., live HLS/DASH/RTSP/RTMP
    /// with unknown or zero duration).
    pub is_live_stream: bool,
}

impl ContainerInfo {
    /// Returns `true` when the container has at least one audio track and no playable video stream.
    #[inline]
    pub fn is_audio_only(&self) -> bool {
        !self.has_video_stream && self.tracks.iter().any(|t| t.track_type == TrackType::Audio)
    }
}

/// A demuxed raw media packet extracted from a container.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DemuxPacket {
    /// ID of the track this packet belongs to.
    pub track_id: u64,
    /// Presentation timestamp in milliseconds.
    pub pts_ms: u64,
    /// Zero-based presentation timestamp in microseconds.
    pub pts_us: i64,
    /// Decode timestamp in milliseconds, if distinct from PTS.
    pub dts_ms: Option<u64>,
    /// Packet presentation duration in milliseconds, if known.
    pub duration_ms: Option<u64>,
    /// Whether this packet is an independent random-access keyframe.
    pub is_keyframe: bool,
    /// Raw compressed bitstream payload.
    pub data: Vec<u8>,
    /// Number of leading decoded audio samples to skip (from `AV_PKT_DATA_SKIP_SAMPLES`).
    pub skip_samples: u32,
    /// Number of trailing decoded audio samples to discard (from `AV_PKT_DATA_SKIP_SAMPLES`).
    pub discard_padding: u32,
}

/// Trait implemented by pure-Rust container demuxers.
pub trait Demuxer: Send {
    /// Probes a byte stream to determine whether it matches this container format.
    fn probe(reader: &mut (dyn ReadSeek + Send)) -> Result<bool, DemuxError>;

    /// Initializes the demuxer, parses headers, and extracts container metadata.
    fn init(&mut self, reader: Box<dyn ReadSeek + Send>) -> Result<ContainerInfo, DemuxError>;

    /// Reads the next sequential media packet from the container.
    fn read_packet(&mut self) -> Result<Option<DemuxPacket>, DemuxError>;

    /// Seeks to the nearest keyframe preceding or at `target_pts_ms`, returning the landed PTS.
    fn seek_to(&mut self, target_pts_ms: u64) -> Result<u64, DemuxError>;
}
