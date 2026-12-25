//! Subtitle demuxing, pure-Rust parsers (SRT, WebVTT, ASS/SSA, MicroDVD), and external file scanner.

pub mod ass;
pub mod microdvd;
pub mod scanner;
pub mod srt;
pub mod style;
pub mod vtt;

pub use ass::{
    clean_ass_text, parse_ass, parse_ass_dialogue_line, parse_ass_document, parse_ass_timestamp,
    parse_matroska_ass_packet, AssDocument, AssScriptInfo, AssStyle,
};
pub use microdvd::{clean_microdvd_text, parse_microdvd, parse_microdvd_line};
pub use scanner::{
    decode_subtitle_bytes, detect_subtitle_language, lookup_language, parse_subtitle_by_extension,
    parse_subtitle_file, parse_subtitle_file_with_fps, read_subtitle_text_lossy,
    read_subtitle_to_string, scan_external_subtitles, scan_external_subtitles_with_fps,
    SUBTITLE_EXTENSIONS,
};
pub use srt::{clean_srt_text, parse_srt, parse_srt_timestamp};
pub use style::{
    parse_ass_color, parse_ass_styled_text, parse_ass_styled_text_with_defaults, parse_html_color,
    parse_markup_styled_text, parse_srt_styled_text, parse_vtt_styled_text, AssStyleDefaults,
    StyledSubtitleText, SubtitleAlignment, SubtitleStyleSpan,
};
pub use vtt::{clean_vtt_text, parse_vtt, parse_vtt_timestamp};

/// Strongly typed errors encountered during subtitle parsing and demuxing.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SubtitleParseError {
    /// Subtitle file violates the expected format specification or is missing required headers.
    #[error("Invalid subtitle format: {0}")]
    InvalidFormat(String),

    /// A timestamp string could not be parsed into valid presentation hours/minutes/seconds/milliseconds.
    #[error("Failed to parse subtitle timestamp: '{0}'")]
    InvalidTimestamp(String),

    /// An I/O error occurred while reading a subtitle file from the filesystem.
    #[error("I/O error reading subtitle file: {0}")]
    Io(String),
}
