//! Headless Developer CLI Media Toolkit (`probe`, `clip`, `contact-sheet`).
//!
//! Provides pure-Rust argument parsers, usage formatters, and execution backends for
//! standalone media inspection, lossless or frame-accurate clip export, and contact sheet
//! storyboard generation without launching a graphical window.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use syncverse_codecs::{
    export_smart_clip, ClipExportError, ClipExportMode, ClipExportOptions, ClipExportResult,
};
use syncverse_common::normalize_target_path;
use syncverse_demux::{is_network_stream_url, TrackType, UniversalDemuxer};
use syncverse_ui::gui::contact_sheet::{
    export_contact_sheet_png, ContactSheetConfig, ContactSheetError, ContactSheetResult,
    MAX_GRID_DIM, MAX_TILE_HEIGHT, MAX_TILE_WIDTH, MIN_GRID_DIM, MIN_TILE_HEIGHT, MIN_TILE_WIDTH,
};

/// Maximum timestamp accepted by the CLI timestamp parser (10 years in seconds).
const MAX_CLI_TIMESTAMP_SECS: f64 = 315_360_000.0;

/// Strongly typed errors returned by the headless CLI media toolkit (`probe`, `clip`, `contact-sheet`).
#[derive(Debug, thiserror::Error)]
pub enum CliToolError {
    /// Invalid CLI flag, unexpected argument, malformed timestamp, or invalid numeric/range value.
    #[error("invalid CLI arguments: {0}")]
    InvalidArguments(String),

    /// Required positional argument or CLI option was omitted.
    #[error("missing required argument: {0}")]
    MissingArgument(String),

    /// Media container inspection failed.
    #[error("media probe failed: {0}")]
    ProbeFailed(String),

    /// Smart clip export failed.
    #[error("clip export failed: {0}")]
    ClipExport(#[from] ClipExportError),

    /// Contact sheet PNG export failed.
    #[error("contact sheet export failed: {0}")]
    ContactSheet(#[from] ContactSheetError),

    /// Filesystem I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

// =============================================================================
// Shared Timestamp & Formatting Utilities
// =============================================================================

/// Formats a millisecond duration or timestamp as `HH:MM:SS`.
pub fn format_hms(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let hours = total_secs / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let seconds = total_secs % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}

/// Parses a non-negative CLI timestamp into absolute milliseconds.
///
/// Supported formats:
/// - Milliseconds: `<N>ms` (e.g. `1500ms`, `250.5ms`)
/// - Seconds: `<N>` or `<N>s` (e.g. `12.5`, `45s`, `0`)
/// - Minutes and seconds: `MM:SS` or `MM:SS.mmm` (e.g. `01:30`, `02:15.250`)
/// - Hours, minutes, and seconds: `HH:MM:SS` or `HH:MM:SS.mmm` (e.g. `01:02:03.500`)
///
/// Rejects empty strings, negative/relative offsets (`+`/`-`), non-finite values, and
/// out-of-range components (`minutes >= 60` in `HH:MM:SS`, `seconds >= 60`).
pub fn parse_cli_timestamp_ms(raw: &str) -> Result<u64, CliToolError> {
    let s = raw.trim();
    if s.is_empty() {
        return Err(CliToolError::InvalidArguments(
            "timestamp must not be empty".into(),
        ));
    }
    if s.starts_with('+') || s.starts_with('-') {
        return Err(CliToolError::InvalidArguments(format!(
            "invalid timestamp '{raw}': expected a non-negative absolute timestamp"
        )));
    }

    // Explicit millisecond suffix (`1500ms`, `250MS`).
    if s.len() >= 2 && s[s.len() - 2..].eq_ignore_ascii_case("ms") {
        let num_part = s[..s.len() - 2].trim();
        if num_part.is_empty() {
            return Err(CliToolError::InvalidArguments(format!(
                "invalid millisecond timestamp '{raw}'"
            )));
        }
        if let Ok(exact_ms) = num_part.parse::<u64>() {
            return Ok(exact_ms);
        }
        let val: f64 = num_part.parse().map_err(|_| {
            CliToolError::InvalidArguments(format!("invalid millisecond timestamp '{raw}'"))
        })?;
        if !val.is_finite() || val < 0.0 || val > MAX_CLI_TIMESTAMP_SECS * 1_000.0 {
            return Err(CliToolError::InvalidArguments(format!(
                "millisecond timestamp out of range: '{raw}'"
            )));
        }
        return Ok(val.round() as u64);
    }

    // Colon-separated `MM:SS(.mmm)` or `HH:MM:SS(.mmm)`.
    if s.contains(':') {
        let parts: Vec<&str> = s.split(':').collect();
        match parts.len() {
            2 => {
                let mins: u64 = parts[0].parse().map_err(|_| {
                    CliToolError::InvalidArguments(format!("invalid minutes in timestamp '{raw}'"))
                })?;
                if mins > 5_256_000 {
                    return Err(CliToolError::InvalidArguments(format!(
                        "minutes out of range in timestamp '{raw}'"
                    )));
                }
                let secs: f64 = parts[1].parse().map_err(|_| {
                    CliToolError::InvalidArguments(format!("invalid seconds in timestamp '{raw}'"))
                })?;
                if !secs.is_finite() || !(0.0..60.0).contains(&secs) {
                    return Err(CliToolError::InvalidArguments(format!(
                        "seconds must be in [0, 60) in timestamp '{raw}'"
                    )));
                }
                let sec_ms = (secs * 1_000.0).round() as u64;
                return Ok(mins.saturating_mul(60_000).saturating_add(sec_ms));
            }
            3 => {
                let hours: u64 = parts[0].parse().map_err(|_| {
                    CliToolError::InvalidArguments(format!("invalid hours in timestamp '{raw}'"))
                })?;
                if hours > 87_600 {
                    return Err(CliToolError::InvalidArguments(format!(
                        "hours out of range in timestamp '{raw}'"
                    )));
                }
                let mins: u64 = parts[1].parse().map_err(|_| {
                    CliToolError::InvalidArguments(format!("invalid minutes in timestamp '{raw}'"))
                })?;
                if mins >= 60 {
                    return Err(CliToolError::InvalidArguments(format!(
                        "minutes must be < 60 in timestamp '{raw}'"
                    )));
                }
                let secs: f64 = parts[2].parse().map_err(|_| {
                    CliToolError::InvalidArguments(format!("invalid seconds in timestamp '{raw}'"))
                })?;
                if !secs.is_finite() || !(0.0..60.0).contains(&secs) {
                    return Err(CliToolError::InvalidArguments(format!(
                        "seconds must be in [0, 60) in timestamp '{raw}'"
                    )));
                }
                let sec_ms = (secs * 1_000.0).round() as u64;
                return Ok(hours
                    .saturating_mul(3_600_000)
                    .saturating_add(mins.saturating_mul(60_000))
                    .saturating_add(sec_ms));
            }
            _ => {
                return Err(CliToolError::InvalidArguments(format!(
                    "malformed timestamp '{raw}' (expected HH:MM:SS, MM:SS, seconds, or <N>ms)"
                )));
            }
        }
    }

    // Raw seconds (`12.5`, `45`, `12.5s`).
    let num_str = s
        .strip_suffix('s')
        .or_else(|| s.strip_suffix('S'))
        .unwrap_or(s)
        .trim();
    if num_str.is_empty() {
        return Err(CliToolError::InvalidArguments(format!(
            "invalid numeric timestamp '{raw}'"
        )));
    }
    let secs: f64 = num_str.parse().map_err(|_| {
        CliToolError::InvalidArguments(format!(
            "invalid timestamp '{raw}' (expected HH:MM:SS, MM:SS, seconds, or <N>ms)"
        ))
    })?;
    if !secs.is_finite() || secs < 0.0 || secs > MAX_CLI_TIMESTAMP_SECS {
        return Err(CliToolError::InvalidArguments(format!(
            "timestamp out of range: '{raw}'"
        )));
    }
    Ok((secs * 1_000.0).round() as u64)
}

/// Appends an RFC 8259 escaped JSON string literal (including surrounding double quotes) to `out`.
fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) <= 0x1F => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Appends an optional RFC 8259 JSON string or `null` to `out`.
fn push_json_opt_str(out: &mut String, val: Option<&str>) {
    match val {
        Some(s) => push_json_str(out, s),
        None => out.push_str("null"),
    }
}

/// Appends an optional unsigned 32-bit integer or `null` to `out`.
fn push_json_opt_u32(out: &mut String, val: Option<u32>) {
    match val {
        Some(n) => {
            let _ = write!(out, "{n}");
        }
        None => out.push_str("null"),
    }
}

// =============================================================================
// 1. Media Probe Utility (`probe`)
// =============================================================================

/// Default network timeout in seconds for `syncverse probe <url>`.
pub const DEFAULT_PROBE_TIMEOUT_SECS: u64 = 15;

/// Minimum allowed network probe timeout in seconds.
const MIN_PROBE_TIMEOUT_SECS: u64 = 1;

/// Maximum allowed network probe timeout in seconds.
const MAX_PROBE_TIMEOUT_SECS: u64 = 300;

/// Parsed CLI options for the `syncverse probe` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeCliOptions {
    /// Local media file path or network stream URL to probe.
    pub target: String,
    /// Emit RFC 8259 JSON output instead of a human-readable summary table.
    pub json: bool,
    /// Display subcommand usage help and exit without probing.
    pub show_help: bool,
    /// Network probe timeout in seconds (`1..=300`, default `15`).
    pub timeout_secs: u64,
}

impl Default for ProbeCliOptions {
    fn default() -> Self {
        Self {
            target: String::new(),
            json: false,
            show_help: false,
            timeout_secs: DEFAULT_PROBE_TIMEOUT_SECS,
        }
    }
}

/// Returns the formatted CLI usage manual for `syncverse probe`.
pub fn format_probe_usage() -> &'static str {
    "\
USAGE:
  syncverse probe <FILE|URL> [OPTIONS]

OPTIONS:
  --json, -j          Emit machine-readable RFC 8259 JSON metadata
  --timeout <SECS>    Network stream probe timeout in seconds (1..=300, default: 15)
  -h, --help          Display this help message

EXAMPLES:
  syncverse probe movie.mkv
  syncverse probe movie.mkv --json
  syncverse probe https://example.com/stream.m3u8 --json --timeout 10
"
}

/// Parses and validates CLI arguments passed after `syncverse probe`.
pub fn parse_probe_cli_args(args: &[String]) -> Result<ProbeCliOptions, CliToolError> {
    let mut target: Option<String> = None;
    let mut json = false;
    let mut timeout_secs = DEFAULT_PROBE_TIMEOUT_SECS;
    let mut positional_only = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        if positional_only {
            if target.is_some() {
                return Err(CliToolError::InvalidArguments(format!(
                    "unexpected extra argument '{arg}' for 'probe'"
                )));
            }
            target = Some(arg.clone());
            i += 1;
            continue;
        }

        if arg == "-h" || arg == "--help" {
            return Ok(ProbeCliOptions {
                show_help: true,
                ..ProbeCliOptions::default()
            });
        } else if arg == "--json" || arg == "-j" {
            json = true;
            i += 1;
        } else if arg == "--" {
            positional_only = true;
            i += 1;
        } else if let Some(val) = arg.strip_prefix("--timeout=") {
            let parsed: u64 = val.trim().parse().map_err(|_| {
                CliToolError::InvalidArguments(format!(
                    "invalid --timeout value '{val}' (expected integer seconds in 1..=300)"
                ))
            })?;
            timeout_secs = parsed.clamp(MIN_PROBE_TIMEOUT_SECS, MAX_PROBE_TIMEOUT_SECS);
            i += 1;
        } else if arg == "--timeout" {
            let val = args.get(i + 1).ok_or_else(|| {
                CliToolError::MissingArgument("missing seconds value for '--timeout'".into())
            })?;
            let parsed: u64 = val.trim().parse().map_err(|_| {
                CliToolError::InvalidArguments(format!(
                    "invalid --timeout value '{val}' (expected integer seconds in 1..=300)"
                ))
            })?;
            timeout_secs = parsed.clamp(MIN_PROBE_TIMEOUT_SECS, MAX_PROBE_TIMEOUT_SECS);
            i += 2;
        } else if arg.starts_with('-') {
            return Err(CliToolError::InvalidArguments(format!(
                "unknown flag '{arg}' for 'probe'"
            )));
        } else {
            if target.is_some() {
                return Err(CliToolError::InvalidArguments(format!(
                    "unexpected extra argument '{arg}' for 'probe'"
                )));
            }
            target = Some(arg.clone());
            i += 1;
        }
    }

    let raw_target = target.ok_or_else(|| {
        CliToolError::MissingArgument("missing <FILE|URL> target for 'probe'".into())
    })?;
    let trimmed = raw_target.trim();
    if trimmed.is_empty() {
        return Err(CliToolError::MissingArgument(
            "empty <FILE|URL> target for 'probe'".into(),
        ));
    }

    Ok(ProbeCliOptions {
        target: normalize_target_path(trimmed),
        json,
        show_help: false,
        timeout_secs,
    })
}

/// Per-stream summary entry inside a [`MediaProbeReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTrackSummary {
    /// Zero-based container stream identifier.
    pub id: u64,
    /// Track media kind (`"video"`, `"audio"`, `"subtitle"`, or `"unknown"`).
    pub kind: String,
    /// Codec identifier string (e.g. `"h264"`, `"hevc"`, `"aac"`, `"opus"`, `"ass"`).
    pub codec: String,
    /// Optional ISO language tag (e.g. `"eng"`, `"jpn"`).
    pub language: Option<String>,
    /// Optional track title or handler description.
    pub title: Option<String>,
    /// Video frame dimensions `(width, height)` in pixels, if applicable.
    pub dimensions: Option<(u32, u32)>,
    /// Audio sampling rate in Hz, if applicable.
    pub sample_rate: Option<u32>,
    /// Audio channel count, if applicable.
    pub channels: Option<u32>,
}

/// Structured container, track, chapter, and attachment report produced by [`probe_media`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaProbeReport {
    /// Normalized local path or network stream URL that was probed.
    pub target: String,
    /// Detected container format name (e.g. `"matroska,webm"`, `"mov,mp4,m4a,3gp,3g2,mj2"`, `"wav"`).
    pub container_format: String,
    /// Total presentation duration in milliseconds, or `None` if unknown/unbounded.
    pub duration_ms: Option<u64>,
    /// `true` when the probed source is an unbounded live network stream.
    pub is_live_stream: bool,
    /// Ordered list of media streams discovered in the container.
    pub tracks: Vec<ProbeTrackSummary>,
    /// Ordered list of container chapters as `(start_ms, end_ms, title)`.
    pub chapters: Vec<(u64, u64, String)>,
    /// Count of embedded font attachments (e.g. TrueType/OpenType subtitle fonts in Matroska).
    pub embedded_fonts_count: usize,
}

impl MediaProbeReport {
    /// Renders a clean, human-readable text table summarizing container metadata, tracks, and chapters.
    pub fn format_human(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "Target:         {}", self.target);
        let _ = writeln!(out, "Container:      {}", self.container_format);
        match (self.is_live_stream, self.duration_ms) {
            (true, _) => {
                let _ = writeln!(out, "Duration:       LIVE (unbounded)");
            }
            (false, Some(ms)) => {
                let _ = writeln!(out, "Duration:       {} ({} ms)", format_hms(ms), ms);
            }
            (false, None) => {
                let _ = writeln!(out, "Duration:       unknown");
            }
        }
        let _ = writeln!(
            out,
            "Live Stream:    {}",
            if self.is_live_stream { "yes" } else { "no" }
        );
        let _ = writeln!(out, "Embedded Fonts: {}", self.embedded_fonts_count);

        let _ = writeln!(out, "\nTracks ({}):", self.tracks.len());
        if self.tracks.is_empty() {
            let _ = writeln!(out, "  (none)");
        } else {
            let rows: Vec<(String, &str, &str, String, &str, &str)> = self
                .tracks
                .iter()
                .map(|t| {
                    let details = format_track_details(t);
                    (
                        t.id.to_string(),
                        t.kind.as_str(),
                        t.codec.as_str(),
                        details,
                        t.language.as_deref().unwrap_or("-"),
                        t.title.as_deref().unwrap_or("-"),
                    )
                })
                .collect();

            let w_id = rows.iter().map(|r| r.0.len()).max().unwrap_or(2).max(2);
            let w_kind = rows.iter().map(|r| r.1.len()).max().unwrap_or(4).max(4);
            let w_codec = rows.iter().map(|r| r.2.len()).max().unwrap_or(5).max(5);
            let w_det = rows.iter().map(|r| r.3.len()).max().unwrap_or(7).max(7);
            let w_lang = rows.iter().map(|r| r.4.len()).max().unwrap_or(8).max(8);

            let _ = writeln!(
                out,
                "  {:<w_id$}  {:<w_kind$}  {:<w_codec$}  {:<w_det$}  {:<w_lang$}  Title",
                "ID", "Kind", "Codec", "Details", "Language"
            );
            let _ = writeln!(
                out,
                "  {}  {}  {}  {}  {}  -----",
                "-".repeat(w_id),
                "-".repeat(w_kind),
                "-".repeat(w_codec),
                "-".repeat(w_det),
                "-".repeat(w_lang),
            );
            for (id, kind, codec, details, lang, title) in &rows {
                let _ = writeln!(
                    out,
                    "  {id:<w_id$}  {kind:<w_kind$}  {codec:<w_codec$}  {details:<w_det$}  {lang:<w_lang$}  {title}"
                );
            }
        }

        if !self.chapters.is_empty() {
            let _ = writeln!(out, "\nChapters ({}):", self.chapters.len());
            let _ = writeln!(out, "  {:<3}  {:<8}  {:<8}  Title", "#", "Start", "End");
            let _ = writeln!(out, "  ---  --------  --------  -----");
            for (idx, (start_ms, end_ms, title)) in self.chapters.iter().enumerate() {
                let _ = writeln!(
                    out,
                    "  {:<3}  {}  {}  {}",
                    idx + 1,
                    format_hms(*start_ms),
                    format_hms(*end_ms),
                    title
                );
            }
        }

        out
    }

    /// Serializes this report as pure-Rust RFC 8259 compliant JSON without external JSON crates.
    pub fn format_json(&self) -> String {
        let mut out = String::with_capacity(512);
        out.push_str("{\n");

        out.push_str("  \"target\": ");
        push_json_str(&mut out, &self.target);
        out.push_str(",\n");

        out.push_str("  \"container_format\": ");
        push_json_str(&mut out, &self.container_format);
        out.push_str(",\n");

        out.push_str("  \"duration_ms\": ");
        match self.duration_ms {
            Some(ms) => {
                let _ = write!(out, "{ms}");
            }
            None => out.push_str("null"),
        }
        out.push_str(",\n");

        out.push_str("  \"duration_hms\": ");
        match self.duration_ms {
            Some(ms) => push_json_str(&mut out, &format_hms(ms)),
            None => out.push_str("null"),
        }
        out.push_str(",\n");

        let _ = writeln!(out, "  \"is_live_stream\": {},", self.is_live_stream);
        let _ = writeln!(
            out,
            "  \"embedded_fonts_count\": {},",
            self.embedded_fonts_count
        );

        out.push_str("  \"tracks\": [");
        for (i, t) in self.tracks.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("\n    {\n");
            let _ = writeln!(out, "      \"id\": {},", t.id);

            out.push_str("      \"kind\": ");
            push_json_str(&mut out, &t.kind);
            out.push_str(",\n");

            out.push_str("      \"codec\": ");
            push_json_str(&mut out, &t.codec);
            out.push_str(",\n");

            out.push_str("      \"language\": ");
            push_json_opt_str(&mut out, t.language.as_deref());
            out.push_str(",\n");

            out.push_str("      \"title\": ");
            push_json_opt_str(&mut out, t.title.as_deref());
            out.push_str(",\n");

            out.push_str("      \"dimensions\": ");
            match t.dimensions {
                Some((w, h)) => {
                    let _ = write!(out, "[{w}, {h}]");
                }
                None => out.push_str("null"),
            }
            out.push_str(",\n");

            out.push_str("      \"sample_rate\": ");
            push_json_opt_u32(&mut out, t.sample_rate);
            out.push_str(",\n");

            out.push_str("      \"channels\": ");
            push_json_opt_u32(&mut out, t.channels);
            out.push_str("\n    }");
        }
        if !self.tracks.is_empty() {
            out.push_str("\n  ");
        }
        out.push_str("],\n");

        out.push_str("  \"chapters\": [");
        for (i, (start_ms, end_ms, title)) in self.chapters.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("\n    {\n");
            let _ = writeln!(out, "      \"start_ms\": {start_ms},");
            let _ = writeln!(out, "      \"end_ms\": {end_ms},");
            out.push_str("      \"start_hms\": ");
            push_json_str(&mut out, &format_hms(*start_ms));
            out.push_str(",\n");
            out.push_str("      \"end_hms\": ");
            push_json_str(&mut out, &format_hms(*end_ms));
            out.push_str(",\n");
            out.push_str("      \"title\": ");
            push_json_str(&mut out, title);
            out.push_str("\n    }");
        }
        if !self.chapters.is_empty() {
            out.push_str("\n  ");
        }
        out.push_str("]\n}\n");

        out
    }
}

/// Formats concise stream detail metadata for a single track row in [`MediaProbeReport::format_human`].
fn format_track_details(track: &ProbeTrackSummary) -> String {
    if let Some((w, h)) = track.dimensions {
        return format!("{w}x{h}");
    }
    match (track.sample_rate, track.channels) {
        (Some(sr), Some(ch)) => format!("{sr} Hz, {ch} ch"),
        (Some(sr), None) => format!("{sr} Hz"),
        (None, Some(ch)) => format!("{ch} ch"),
        (None, None) => "-".to_string(),
    }
}

/// Queries FFmpeg's detected demuxer format name for a local media file.
fn detect_local_container_format(path: &Path) -> Option<String> {
    let ictx = ffmpeg_next::format::input(path).ok()?;
    let fmt = ictx.format();
    let name = fmt.name().trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// Fallback container format inference from path extension or network stream URL scheme.
fn infer_container_format_from_target(target: &str, is_network: bool) -> String {
    let path_part = target.split(['?', '#']).next().unwrap_or(target);
    if let Some(ext) = Path::new(path_part)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
    {
        let label = match ext.as_str() {
            "mkv" => "matroska",
            "webm" => "webm",
            "mp4" | "m4v" | "m4a" => "mp4",
            "mov" => "mov",
            "avi" => "avi",
            "ts" | "m2ts" => "mpegts",
            "flv" => "flv",
            "ogg" | "ogv" | "oga" => "ogg",
            "wav" => "wav",
            "flac" => "flac",
            "mp3" => "mp3",
            "m3u8" => "hls",
            "mpd" => "dash",
            other if !other.is_empty() => return other.to_string(),
            _ => "",
        };
        if !label.is_empty() {
            return label.to_string();
        }
    }

    if is_network {
        let lower = target.to_ascii_lowercase();
        if lower.starts_with("rtsp://") {
            return "rtsp".to_string();
        }
        if lower.starts_with("rtmp://") {
            return "rtmp".to_string();
        }
        return "network-stream".to_string();
    }

    "unknown".to_string()
}

/// Probes a local media file or network stream URL (`http://`, `https://`, `rtsp://`, `rtmp://`)
/// via [`UniversalDemuxer`] with the default network timeout ([`DEFAULT_PROBE_TIMEOUT_SECS`])
/// and returns a structured [`MediaProbeReport`].
pub fn probe_media(target: &str) -> Result<MediaProbeReport, CliToolError> {
    probe_media_with_timeout(target, DEFAULT_PROBE_TIMEOUT_SECS)
}

/// Probes a local media file or network stream URL via [`UniversalDemuxer`] with an explicit
/// network timeout in seconds (clamped to `1..=300`) enforced via a cancellable watchdog thread.
pub fn probe_media_with_timeout(
    target: &str,
    timeout_secs: u64,
) -> Result<MediaProbeReport, CliToolError> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(CliToolError::MissingArgument(
            "media probe target must not be empty".into(),
        ));
    }

    let normalized = normalize_target_path(trimmed);
    let is_network = is_network_stream_url(&normalized);

    let (demuxer, container_format) = if is_network {
        let clamped_timeout = timeout_secs.clamp(MIN_PROBE_TIMEOUT_SECS, MAX_PROBE_TIMEOUT_SECS);
        let cancel = Arc::new(AtomicBool::new(false));
        let done_signal = Arc::new((Mutex::new(false), Condvar::new()));

        let watchdog_cancel = Arc::clone(&cancel);
        let watchdog_signal = Arc::clone(&done_signal);
        let watchdog = std::thread::Builder::new()
            .name("syncverse-probe-watchdog".into())
            .spawn(move || {
                let (lock, cvar) = &*watchdog_signal;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                let (done, _) = cvar
                    .wait_timeout_while(guard, Duration::from_secs(clamped_timeout), |done| !*done)
                    .unwrap_or_else(|e| e.into_inner());
                if !*done {
                    watchdog_cancel.store(true, Ordering::Release);
                }
            })
            .ok();

        let open_result = UniversalDemuxer::open_url(&normalized, Arc::clone(&cancel));

        {
            let (lock, cvar) = &*done_signal;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            *done = true;
            cvar.notify_all();
        }
        if let Some(handle) = watchdog {
            let _ = handle.join();
        }

        let demux = open_result.map_err(|e| {
            if cancel.load(Ordering::Acquire) {
                CliToolError::ProbeFailed(format!(
                    "network probe timed out after {clamped_timeout}s: {e}"
                ))
            } else {
                CliToolError::ProbeFailed(e.to_string())
            }
        })?;
        let fmt = infer_container_format_from_target(&normalized, true);
        (demux, fmt)
    } else {
        let path = Path::new(&normalized);
        let demux = UniversalDemuxer::open_file(path)
            .map_err(|e| CliToolError::ProbeFailed(e.to_string()))?;
        let fmt = detect_local_container_format(path)
            .unwrap_or_else(|| infer_container_format_from_target(&normalized, false));
        (demux, fmt)
    };

    let info = demuxer.container_info().ok_or_else(|| {
        CliToolError::ProbeFailed("container metadata unavailable after open".into())
    })?;

    let tracks = info
        .tracks
        .iter()
        .map(|t| {
            let kind = match t.track_type {
                TrackType::Video => "video",
                TrackType::Audio => "audio",
                TrackType::Subtitle => "subtitle",
                TrackType::Unknown => "unknown",
            }
            .to_string();
            let dimensions = match (t.width, t.height) {
                (Some(w), Some(h)) if w > 0 && h > 0 => Some((w, h)),
                _ => None,
            };
            let sample_rate = t
                .sample_rate
                .filter(|sr| sr.is_finite() && *sr > 0.0)
                .map(|sr| sr.round() as u32);
            let channels = t.channels.filter(|&c| c > 0);
            ProbeTrackSummary {
                id: t.track_id,
                kind,
                codec: t.codec_id.clone(),
                language: t.language.clone(),
                title: t.title.clone(),
                dimensions,
                sample_rate,
                channels,
            }
        })
        .collect();

    let chapters = info
        .chapters
        .iter()
        .map(|ch| (ch.start_ms, ch.end_ms, ch.title.clone()))
        .collect();

    Ok(MediaProbeReport {
        target: normalized,
        container_format,
        duration_ms: info.duration_ms,
        is_live_stream: info.is_live_stream,
        tracks,
        chapters,
        embedded_fonts_count: info.font_attachments.len(),
    })
}

// =============================================================================
// 2. Headless Clip Exporter (`clip`)
// =============================================================================

/// Parsed CLI options for the `syncverse clip` subcommand.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClipCliOptions {
    /// Source media file path.
    pub input: PathBuf,
    /// Destination clip output path.
    pub output: PathBuf,
    /// Clip start timestamp in milliseconds.
    pub start_ms: u64,
    /// Clip end timestamp in milliseconds.
    pub end_ms: u64,
    /// When `true`, performs frame-accurate decode/re-encode instead of lossless keyframe stream copy.
    pub frame_accurate: bool,
    /// Display subcommand usage help and exit without exporting.
    pub show_help: bool,
}

/// Returns the formatted CLI usage manual for `syncverse clip`.
pub fn format_clip_usage() -> &'static str {
    "\
USAGE:
  syncverse clip <INPUT> --start <TS> --end <TS> --output <OUT> [OPTIONS]

OPTIONS:
  -s, --start <TS>     Start timestamp (HH:MM:SS, MM:SS, seconds like 12.5, or <N>ms)
  -e, --end <TS>       End timestamp (must be strictly greater than --start)
  -o, --output <PATH>  Destination clip file path
  --accurate           Use frame-accurate decode/re-encode instead of lossless stream copy
  -h, --help           Display this help message

EXAMPLES:
  syncverse clip movie.mkv --start 00:01:00 --end 00:01:30 -o highlight.mkv
  syncverse clip movie.mkv -s 12.5 -e 25.0 -o exact.mkv --accurate
"
}

/// Parses and validates CLI arguments passed after `syncverse clip`.
pub fn parse_clip_cli_args(args: &[String]) -> Result<ClipCliOptions, CliToolError> {
    let mut input: Option<String> = None;
    let mut output: Option<String> = None;
    let mut start_ms: Option<u64> = None;
    let mut end_ms: Option<u64> = None;
    let mut frame_accurate = false;
    let mut positional_only = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        if positional_only {
            if input.is_some() {
                return Err(CliToolError::InvalidArguments(format!(
                    "unexpected extra argument '{arg}' for 'clip'"
                )));
            }
            input = Some(arg.clone());
            i += 1;
            continue;
        }

        if arg == "-h" || arg == "--help" {
            return Ok(ClipCliOptions {
                show_help: true,
                ..ClipCliOptions::default()
            });
        } else if arg == "--" {
            positional_only = true;
            i += 1;
        } else if arg == "--accurate" || arg == "--frame-accurate" {
            frame_accurate = true;
            i += 1;
        } else if let Some(val) = arg.strip_prefix("--start=") {
            start_ms = Some(parse_cli_timestamp_ms(val)?);
            i += 1;
        } else if arg == "--start" || arg == "-s" {
            let val = args.get(i + 1).ok_or_else(|| {
                CliToolError::MissingArgument(format!("missing timestamp value for '{arg}'"))
            })?;
            start_ms = Some(parse_cli_timestamp_ms(val)?);
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--end=") {
            end_ms = Some(parse_cli_timestamp_ms(val)?);
            i += 1;
        } else if arg == "--end" || arg == "-e" {
            let val = args.get(i + 1).ok_or_else(|| {
                CliToolError::MissingArgument(format!("missing timestamp value for '{arg}'"))
            })?;
            end_ms = Some(parse_cli_timestamp_ms(val)?);
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--output=") {
            if val.trim().is_empty() {
                return Err(CliToolError::MissingArgument(
                    "missing output path for '--output'".into(),
                ));
            }
            output = Some(val.to_string());
            i += 1;
        } else if arg == "--output" || arg == "-o" {
            let val = args.get(i + 1).ok_or_else(|| {
                CliToolError::MissingArgument(format!("missing output path for '{arg}'"))
            })?;
            if val.trim().is_empty() {
                return Err(CliToolError::MissingArgument(format!(
                    "missing output path for '{arg}'"
                )));
            }
            output = Some(val.clone());
            i += 2;
        } else if arg.starts_with('-') {
            return Err(CliToolError::InvalidArguments(format!(
                "unknown flag '{arg}' for 'clip'"
            )));
        } else {
            if input.is_some() {
                return Err(CliToolError::InvalidArguments(format!(
                    "unexpected extra argument '{arg}' for 'clip'"
                )));
            }
            input = Some(arg.clone());
            i += 1;
        }
    }

    let raw_input = input.ok_or_else(|| {
        CliToolError::MissingArgument("missing <INPUT> media path for 'clip'".into())
    })?;
    if raw_input.trim().is_empty() {
        return Err(CliToolError::MissingArgument(
            "empty <INPUT> media path for 'clip'".into(),
        ));
    }

    let raw_output = output.ok_or_else(|| {
        CliToolError::MissingArgument("missing required '--output' / '-o' path for 'clip'".into())
    })?;

    let start = start_ms.ok_or_else(|| {
        CliToolError::MissingArgument("missing required '--start' / '-s' timestamp for 'clip'".into())
    })?;
    let end = end_ms.ok_or_else(|| {
        CliToolError::MissingArgument("missing required '--end' / '-e' timestamp for 'clip'".into())
    })?;

    if start >= end {
        return Err(CliToolError::InvalidArguments(format!(
            "invalid clip range: --start ({start}ms) must be strictly less than --end ({end}ms)"
        )));
    }

    Ok(ClipCliOptions {
        input: PathBuf::from(normalize_target_path(raw_input.trim())),
        output: PathBuf::from(normalize_target_path(raw_output.trim())),
        start_ms: start,
        end_ms: end,
        frame_accurate,
        show_help: false,
    })
}

/// Returns `true` when `input` and `output` resolve to the same filesystem file, preventing
/// destructive in-place truncation during clip export.
fn paths_refer_to_same_file(input: &Path, output: &Path) -> bool {
    if input == output {
        return true;
    }

    let input_canon = fs::canonicalize(input).ok();
    let output_canon = fs::canonicalize(output).ok();

    if let (Some(in_c), Some(out_c)) = (&input_canon, &output_canon) {
        if in_c == out_c {
            return true;
        }
    }

    // When output does not exist yet, resolve its parent directory canonically + filename.
    if output_canon.is_none() {
        if let (Some(in_c), Some(out_name)) = (&input_canon, output.file_name()) {
            let parent = match output.parent() {
                Some(p) if !p.as_os_str().is_empty() => p,
                _ => Path::new("."),
            };
            if let Ok(parent_canon) = fs::canonicalize(parent) {
                if parent_canon.join(out_name) == *in_c {
                    return true;
                }
            }
        }
    }

    // On Unix, compare (dev, ino) to catch hardlinks and symlinks pointing to the same inode.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(in_meta), Ok(out_meta)) = (fs::metadata(input), fs::metadata(output)) {
            if in_meta.dev() == out_meta.dev() && in_meta.ino() == out_meta.ino() {
                return true;
            }
        }
    }

    false
}

/// Executes a headless smart clip export using [`syncverse_codecs::export_smart_clip`].
pub fn run_clip_cli(opts: &ClipCliOptions) -> Result<ClipExportResult, CliToolError> {
    if opts.start_ms >= opts.end_ms {
        return Err(CliToolError::InvalidArguments(format!(
            "invalid clip range: start_ms ({}) must be strictly less than end_ms ({})",
            opts.start_ms, opts.end_ms
        )));
    }

    if paths_refer_to_same_file(&opts.input, &opts.output) {
        return Err(CliToolError::InvalidArguments(
            "output path must differ from input file".into(),
        ));
    }

    let mode = if opts.frame_accurate {
        ClipExportMode::FrameAccurate
    } else {
        ClipExportMode::LosslessKeyframe
    };
    let export_opts = ClipExportOptions {
        mode,
        cancel_flag: None,
        progress_pct: None,
    };

    Ok(export_smart_clip(
        &opts.input,
        &opts.output,
        opts.start_ms,
        opts.end_ms,
        &export_opts,
    )?)
}

// =============================================================================
// 3. Headless Contact Sheet Exporter (`contact-sheet`)
// =============================================================================

/// Parsed CLI options for the `syncverse contact-sheet` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactSheetCliOptions {
    /// Source video media file path.
    pub input: PathBuf,
    /// Destination PNG output path.
    pub output: PathBuf,
    /// Number of thumbnail columns in the grid (`1..=8`, default `4`).
    pub cols: u32,
    /// Number of thumbnail rows in the grid (`1..=8`, default `4`).
    pub rows: u32,
    /// Width of each thumbnail tile in pixels (`64..=640`, default `320`).
    pub tile_width: u32,
    /// Height of each thumbnail tile in pixels (`36..=360`, default `180`).
    pub tile_height: u32,
    /// Display subcommand usage help and exit without exporting.
    pub show_help: bool,
}

impl Default for ContactSheetCliOptions {
    fn default() -> Self {
        let cfg = ContactSheetConfig::default();
        Self {
            input: PathBuf::new(),
            output: PathBuf::new(),
            cols: cfg.columns,
            rows: cfg.rows,
            tile_width: cfg.tile_width,
            tile_height: cfg.tile_height,
            show_help: false,
        }
    }
}

/// Returns the formatted CLI usage manual for `syncverse contact-sheet`.
pub fn format_contact_sheet_usage() -> &'static str {
    "\
USAGE:
  syncverse contact-sheet <INPUT> --output <OUT.png> [OPTIONS]

OPTIONS:
  -o, --output <PATH>      Destination PNG output file path
  --cols <N>               Grid columns (1..=8, default 4)
  --rows <N>               Grid rows (1..=8, default 4)
  --tile-width <PX>        Thumbnail tile width in pixels (64..=640, default 320)
  --tile-height <PX>       Thumbnail tile height in pixels (36..=360, default 180)
  -h, --help               Display this help message

EXAMPLES:
  syncverse contact-sheet movie.mkv -o storyboard.png
  syncverse contact-sheet movie.mkv -o preview.png --cols 3 --rows 3 --tile-width 240 --tile-height 135
"
}

/// Parses a bounded unsigned integer CLI flag value.
fn parse_bounded_u32(flag: &str, raw: &str, min: u32, max: u32) -> Result<u32, CliToolError> {
    let val = raw.trim().parse::<u32>().map_err(|_| {
        CliToolError::InvalidArguments(format!(
            "invalid value '{raw}' for '{flag}' (expected integer in {min}..={max})"
        ))
    })?;
    if !(min..=max).contains(&val) {
        return Err(CliToolError::InvalidArguments(format!(
            "value {val} for '{flag}' is out of supported range {min}..={max}"
        )));
    }
    Ok(val)
}

/// Parses and validates CLI arguments passed after `syncverse contact-sheet`.
pub fn parse_contact_sheet_cli_args(
    args: &[String],
) -> Result<ContactSheetCliOptions, CliToolError> {
    let mut opts = ContactSheetCliOptions::default();
    let mut input: Option<String> = None;
    let mut output: Option<String> = None;
    let mut positional_only = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        if positional_only {
            if input.is_some() {
                return Err(CliToolError::InvalidArguments(format!(
                    "unexpected extra argument '{arg}' for 'contact-sheet'"
                )));
            }
            input = Some(arg.clone());
            i += 1;
            continue;
        }

        if arg == "-h" || arg == "--help" {
            return Ok(ContactSheetCliOptions {
                show_help: true,
                ..ContactSheetCliOptions::default()
            });
        } else if arg == "--" {
            positional_only = true;
            i += 1;
        } else if let Some(val) = arg.strip_prefix("--output=") {
            if val.trim().is_empty() {
                return Err(CliToolError::MissingArgument(
                    "missing output path for '--output'".into(),
                ));
            }
            output = Some(val.to_string());
            i += 1;
        } else if arg == "--output" || arg == "-o" {
            let val = args.get(i + 1).ok_or_else(|| {
                CliToolError::MissingArgument(format!("missing output path for '{arg}'"))
            })?;
            if val.trim().is_empty() {
                return Err(CliToolError::MissingArgument(format!(
                    "missing output path for '{arg}'"
                )));
            }
            output = Some(val.clone());
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--cols=") {
            opts.cols = parse_bounded_u32("--cols", val, MIN_GRID_DIM, MAX_GRID_DIM)?;
            i += 1;
        } else if arg == "--cols" {
            let val = args.get(i + 1).ok_or_else(|| {
                CliToolError::MissingArgument("missing integer value for '--cols'".into())
            })?;
            opts.cols = parse_bounded_u32("--cols", val, MIN_GRID_DIM, MAX_GRID_DIM)?;
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--rows=") {
            opts.rows = parse_bounded_u32("--rows", val, MIN_GRID_DIM, MAX_GRID_DIM)?;
            i += 1;
        } else if arg == "--rows" {
            let val = args.get(i + 1).ok_or_else(|| {
                CliToolError::MissingArgument("missing integer value for '--rows'".into())
            })?;
            opts.rows = parse_bounded_u32("--rows", val, MIN_GRID_DIM, MAX_GRID_DIM)?;
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--tile-width=") {
            opts.tile_width =
                parse_bounded_u32("--tile-width", val, MIN_TILE_WIDTH, MAX_TILE_WIDTH)?;
            i += 1;
        } else if arg == "--tile-width" {
            let val = args.get(i + 1).ok_or_else(|| {
                CliToolError::MissingArgument("missing pixel value for '--tile-width'".into())
            })?;
            opts.tile_width =
                parse_bounded_u32("--tile-width", val, MIN_TILE_WIDTH, MAX_TILE_WIDTH)?;
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--tile-height=") {
            opts.tile_height =
                parse_bounded_u32("--tile-height", val, MIN_TILE_HEIGHT, MAX_TILE_HEIGHT)?;
            i += 1;
        } else if arg == "--tile-height" {
            let val = args.get(i + 1).ok_or_else(|| {
                CliToolError::MissingArgument("missing pixel value for '--tile-height'".into())
            })?;
            opts.tile_height =
                parse_bounded_u32("--tile-height", val, MIN_TILE_HEIGHT, MAX_TILE_HEIGHT)?;
            i += 2;
        } else if arg.starts_with('-') {
            return Err(CliToolError::InvalidArguments(format!(
                "unknown flag '{arg}' for 'contact-sheet'"
            )));
        } else {
            if input.is_some() {
                return Err(CliToolError::InvalidArguments(format!(
                    "unexpected extra argument '{arg}' for 'contact-sheet'"
                )));
            }
            input = Some(arg.clone());
            i += 1;
        }
    }

    let raw_input = input.ok_or_else(|| {
        CliToolError::MissingArgument("missing <INPUT> media path for 'contact-sheet'".into())
    })?;
    if raw_input.trim().is_empty() {
        return Err(CliToolError::MissingArgument(
            "empty <INPUT> media path for 'contact-sheet'".into(),
        ));
    }

    let raw_output = output.ok_or_else(|| {
        CliToolError::MissingArgument(
            "missing required '--output' / '-o' path for 'contact-sheet'".into(),
        )
    })?;

    opts.input = PathBuf::from(normalize_target_path(raw_input.trim()));
    opts.output = PathBuf::from(normalize_target_path(raw_output.trim()));

    Ok(opts)
}

/// Executes a headless contact sheet PNG export using
/// [`syncverse_ui::gui::contact_sheet::export_contact_sheet_png`].
pub fn run_contact_sheet_cli(
    opts: &ContactSheetCliOptions,
) -> Result<ContactSheetResult, CliToolError> {
    let defaults = ContactSheetConfig::default();
    let cfg = ContactSheetConfig {
        columns: opts.cols,
        rows: opts.rows,
        tile_width: opts.tile_width,
        tile_height: opts.tile_height,
        padding: defaults.padding,
        header_height: defaults.header_height,
    };

    Ok(export_contact_sheet_png(
        &opts.input,
        &opts.output,
        &cfg,
        None,
        None,
    )?)
}

// =============================================================================
// 4. Native Shell Completions (`completions`)
// =============================================================================

/// Target shell for zero-dependency native CLI tab-completion generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionShell {
    /// GNU Bash completion script (`complete -F _syncverse syncverse`).
    Bash,
    /// Zsh completion script (`#compdef syncverse`).
    Zsh,
    /// Fish shell completion script (`complete -c syncverse ...`).
    Fish,
    /// PowerShell completion script (`Register-ArgumentCompleter -CommandName syncverse ...`).
    PowerShell,
}

/// Parses a shell name (`bash`, `zsh`, `fish`, `powershell`, `pwsh`) case-insensitively.
pub fn parse_completion_shell(raw: &str) -> Result<CompletionShell, CliToolError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "bash" => Ok(CompletionShell::Bash),
        "zsh" => Ok(CompletionShell::Zsh),
        "fish" => Ok(CompletionShell::Fish),
        "powershell" | "pwsh" | "ps1" => Ok(CompletionShell::PowerShell),
        other => Err(CliToolError::InvalidArguments(format!(
            "unsupported completion shell '{other}' (expected: bash, zsh, fish, powershell)"
        ))),
    }
}

/// Returns a complete, zero-dependency shell completion script for `syncverse` covering all
/// subcommands (`probe`, `clip`, `contact-sheet`, `party`, `relay`, `chat`, `diagnose`,
/// `inspect`, `verify`, `completions`) and flags.
pub fn generate_shell_completions(shell: CompletionShell) -> &'static str {
    match shell {
        CompletionShell::Bash => BASH_COMPLETIONS,
        CompletionShell::Zsh => ZSH_COMPLETIONS,
        CompletionShell::Fish => FISH_COMPLETIONS,
        CompletionShell::PowerShell => POWERSHELL_COMPLETIONS,
    }
}

const BASH_COMPLETIONS: &str = r#"# Syncverse bash completion
_syncverse() {
    local cur prev words cword
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"

    local subcommands="probe clip contact-sheet party relay chat diagnose inspect verify completions"
    local global_flags="--version --help --headless --terminal --portable --diagnose"

    if [[ ${COMP_CWORD} -eq 1 ]]; then
        COMPREPLY=( $(compgen -W "${subcommands} ${global_flags}" -- "${cur}") )
        return 0
    fi

    case "${COMP_WORDS[1]}" in
        probe)
            COMPREPLY=( $(compgen -W "--json -j --timeout --help -h" -- "${cur}") )
            ;;
        clip)
            COMPREPLY=( $(compgen -W "--start -s --end -e --output -o --accurate --help -h" -- "${cur}") )
            ;;
        contact-sheet)
            COMPREPLY=( $(compgen -W "--output -o --cols --rows --tile-width --tile-height --help -h" -- "${cur}") )
            ;;
        completions)
            COMPREPLY=( $(compgen -W "bash zsh fish powershell" -- "${cur}") )
            ;;
        party|relay|chat|diagnose|inspect|verify)
            COMPREPLY=( $(compgen -W "--help -h --json --timeout" -- "${cur}") )
            ;;
        *)
            COMPREPLY=( $(compgen -W "${global_flags}" -- "${cur}") )
            ;;
    esac
}
complete -o default -F _syncverse syncverse
"#;

const ZSH_COMPLETIONS: &str = r#"#compdef syncverse
# Syncverse zsh completion

_syncverse() {
    local -a subcommands
    subcommands=(
        'probe:Inspect media container, tracks, and chapters'
        'clip:Export a lossless or frame-accurate media clip'
        'contact-sheet:Generate a PNG storyboard contact sheet'
        'party:Host or join a synchronized watch party'
        'relay:Run a lightweight UDP watch-party relay'
        'chat:Inspect or search persisted smart chat logs'
        'diagnose:Run audio/video/GPU/network self-diagnostics'
        'inspect:Inspect media container internals'
        'verify:Verify media integrity and synchronization'
        'completions:Generate shell completion scripts'
    )

    _arguments -C \
        '--version[Print version information]' \
        '--help[Display help information]' \
        '--headless[Run without launching a graphical window]' \
        '--terminal[Run in terminal fallback mode]' \
        '--portable[Store user data alongside the executable]' \
        '--diagnose[Run system diagnostics]' \
        '1:subcommand:->subcmd' \
        '*::arg:->args'

    case "$state" in
        subcmd)
            _describe -t commands 'syncverse subcommand' subcommands
            ;;
        args)
            case "${words[1]}" in
                probe)
                    _arguments '--json[Emit JSON output]' '--timeout[Network timeout in seconds]:secs:' '--help[Show help]' '*:file:_files'
                    ;;
                clip)
                    _arguments '--start[Clip start timestamp]:ts:' '--end[Clip end timestamp]:ts:' '--output[Output file]:file:_files' '--accurate[Frame-accurate re-encode]' '--help[Show help]' '*:file:_files'
                    ;;
                contact-sheet)
                    _arguments '--output[Output PNG path]:file:_files' '--cols[Grid columns]:cols:' '--rows[Grid rows]:rows:' '--tile-width[Tile width]:px:' '--tile-height[Tile height]:px:' '--help[Show help]' '*:file:_files'
                    ;;
                completions)
                    _values 'shell' bash zsh fish powershell
                    ;;
                *)
                    _arguments '--help[Show help]' '--json[Emit JSON output]' '--timeout[Timeout in seconds]:secs:' '*:file:_files'
                    ;;
            esac
            ;;
    esac
}
_syncverse "$@"
"#;

const FISH_COMPLETIONS: &str = r#"# Syncverse fish completion
complete -c syncverse -f -n "__fish_use_subcommand" -a "probe" -d "Inspect media container, tracks, and chapters"
complete -c syncverse -f -n "__fish_use_subcommand" -a "clip" -d "Export a lossless or frame-accurate media clip"
complete -c syncverse -f -n "__fish_use_subcommand" -a "contact-sheet" -d "Generate a PNG storyboard contact sheet"
complete -c syncverse -f -n "__fish_use_subcommand" -a "party" -d "Host or join a synchronized watch party"
complete -c syncverse -f -n "__fish_use_subcommand" -a "relay" -d "Run a lightweight UDP watch-party relay"
complete -c syncverse -f -n "__fish_use_subcommand" -a "chat" -d "Inspect or search persisted smart chat logs"
complete -c syncverse -f -n "__fish_use_subcommand" -a "diagnose" -d "Run system diagnostics"
complete -c syncverse -f -n "__fish_use_subcommand" -a "inspect" -d "Inspect media container internals"
complete -c syncverse -f -n "__fish_use_subcommand" -a "verify" -d "Verify media integrity"
complete -c syncverse -f -n "__fish_use_subcommand" -a "completions" -d "Generate shell completion scripts"

complete -c syncverse -l version -d "Print version information"
complete -c syncverse -l help -d "Display help information"
complete -c syncverse -l headless -d "Run without graphical window"
complete -c syncverse -l terminal -d "Run in terminal fallback mode"
complete -c syncverse -l portable -d "Use portable user data directory"
complete -c syncverse -l diagnose -d "Run system diagnostics"

complete -c syncverse -n "__fish_seen_subcommand_from probe" -l json -d "Emit RFC 8259 JSON"
complete -c syncverse -n "__fish_seen_subcommand_from probe" -l timeout -r -d "Network probe timeout (seconds)"
complete -c syncverse -n "__fish_seen_subcommand_from clip" -l start -r -d "Clip start timestamp"
complete -c syncverse -n "__fish_seen_subcommand_from clip" -l end -r -d "Clip end timestamp"
complete -c syncverse -n "__fish_seen_subcommand_from clip" -l output -r -d "Output clip path"
complete -c syncverse -n "__fish_seen_subcommand_from clip" -l accurate -d "Frame-accurate re-encode"
complete -c syncverse -n "__fish_seen_subcommand_from contact-sheet" -l output -r -d "Output PNG path"
complete -c syncverse -n "__fish_seen_subcommand_from contact-sheet" -l cols -r -d "Grid columns"
complete -c syncverse -n "__fish_seen_subcommand_from contact-sheet" -l rows -r -d "Grid rows"
complete -c syncverse -n "__fish_seen_subcommand_from contact-sheet" -l tile-width -r -d "Tile width in pixels"
complete -c syncverse -n "__fish_seen_subcommand_from contact-sheet" -l tile-height -r -d "Tile height in pixels"
complete -c syncverse -n "__fish_seen_subcommand_from completions" -f -a "bash zsh fish powershell"
"#;

const POWERSHELL_COMPLETIONS: &str = r#"# Syncverse PowerShell completion
Register-ArgumentCompleter -Native -CommandName syncverse -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)
    $subcommands = @('probe', 'clip', 'contact-sheet', 'party', 'relay', 'chat', 'diagnose', 'inspect', 'verify', 'completions')
    $flags = @('--version', '--help', '--headless', '--terminal', '--portable', '--diagnose', '--timeout', '--json', '--accurate', '--start', '--end', '--cols', '--rows', '--output', '--tile-width', '--tile-height')
    $elements = $commandAst.CommandElements
    $candidates = if ($elements.Count -le 2) {
        $subcommands + $flags
    } elseif ($elements[1].Extent.Text -eq 'completions') {
        @('bash', 'zsh', 'fish', 'powershell')
    } else {
        $flags
    }
    $candidates | Where-Object { $_ -like "$wordToComplete*" } | ForEach-Object {
        [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', $_)
    }
}
"#;

#[cfg(test)]
mod completion_tests {
    use super::*;

    #[test]
    fn test_parse_completion_shell_and_scripts() {
        assert_eq!(parse_completion_shell("bash").unwrap(), CompletionShell::Bash);
        assert_eq!(parse_completion_shell("ZSH").unwrap(), CompletionShell::Zsh);
        assert_eq!(parse_completion_shell("fish").unwrap(), CompletionShell::Fish);
        assert_eq!(
            parse_completion_shell("powershell").unwrap(),
            CompletionShell::PowerShell
        );
        assert_eq!(
            parse_completion_shell("pwsh").unwrap(),
            CompletionShell::PowerShell
        );
        assert!(parse_completion_shell("cmd").is_err());

        let expected_subcommands = [
            "probe",
            "clip",
            "contact-sheet",
            "party",
            "relay",
            "chat",
            "diagnose",
            "inspect",
            "verify",
            "completions",
        ];
        let expected_flags = [
            "--version",
            "--help",
            "--headless",
            "--terminal",
            "--portable",
            "--diagnose",
            "--timeout",
            "--json",
            "--accurate",
            "--start",
            "--end",
            "--cols",
            "--rows",
        ];

        for shell in [
            CompletionShell::Bash,
            CompletionShell::Zsh,
            CompletionShell::Fish,
            CompletionShell::PowerShell,
        ] {
            let script = generate_shell_completions(shell);
            for sub in expected_subcommands {
                assert!(
                    script.contains(sub),
                    "shell {shell:?} missing subcommand '{sub}'"
                );
            }
            for flag in expected_flags {
                let needle = if shell == CompletionShell::Fish {
                    flag.trim_start_matches("--")
                } else {
                    flag
                };
                assert!(
                    script.contains(needle),
                    "shell {shell:?} missing flag '{flag}'"
                );
            }
        }
    }
}
