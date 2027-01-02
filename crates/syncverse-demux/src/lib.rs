//! Container demuxing subsystem for Matroska (MKV/EBML) and ISOBMFF (MP4) containers.

#![deny(warnings)]
#![deny(missing_docs)]

pub mod ebml;
pub mod error;
pub mod isobmff;
pub mod subtitles;
pub mod synthetic;
pub mod traits;
pub mod universal;
pub mod vint;

pub use ebml::{
    compute_simpleblock_pts, unpack_lacing, CueEntry, EbmlDemuxer, MAX_EBML_ELEMENT_ALLOC_BYTES,
    SYNTHETIC_EBML_VECTOR,
};
pub use error::{DemuxError, VintError};
pub use isobmff::{
    BoxHeader, FourCc, IsoBmffDemuxer, Mp4TrackState, SampleTableResolver, StscEntry,
    SYNTHETIC_MP4_VECTOR,
};
pub use subtitles::{
    clean_ass_text, clean_srt_text, clean_vtt_text, detect_subtitle_language, parse_ass,
    parse_ass_color, parse_ass_document, parse_ass_styled_text,
    parse_ass_styled_text_with_defaults, parse_html_color, parse_markup_styled_text, parse_srt,
    parse_srt_styled_text, parse_subtitle_file, parse_vtt, parse_vtt_styled_text,
    scan_external_subtitles, AssDocument, AssScriptInfo, AssStyle, AssStyleDefaults,
    StyledSubtitleText, SubtitleAlignment, SubtitleParseError, SubtitleStyleSpan,
};
pub use synthetic::{
    build_synthetic_full_mkv, build_synthetic_full_mp4, get_synthetic_full_mkv,
    get_synthetic_full_mp4,
};
pub use traits::{
    ContainerInfo, DemuxPacket, Demuxer, FontAttachment, MediaChapter, ReadSeek, ReplayGainTags,
    TrackInfo, TrackType,
};
pub use universal::{
    is_network_stream_url, safe_av_pixel_format, validate_stream_url, RawPacketMeta,
    UniversalDemuxer,
};
pub use vint::parse_vint;


