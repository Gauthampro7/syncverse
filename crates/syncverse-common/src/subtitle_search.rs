//! Unicode/CJK-safe subtitle dialogue search and pure-Rust subtitle exporters
//! (SubRip `.srt`, WebVTT `.vtt`, and plain-text `.txt` transcripts).

use std::fmt::Write as _;
use std::path::Path;

use crate::subtitles::SubtitleCue;
use crate::userdata::{atomic_write, UserDataError};

/// A single ranked subtitle cue hit returned by [`search_subtitle_cues`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleSearchHit {
    /// Zero-based index of the matching cue in the input slice.
    pub cue_index: usize,
    /// Cue presentation start timestamp in milliseconds.
    pub start_ms: u64,
    /// Cue presentation end timestamp in milliseconds.
    pub end_ms: u64,
    /// Clean single-line preview text with line breaks normalized to `" / "`.
    pub text: String,
    /// Formatted `HH:MM:SS` start timecode for display in the search palette.
    pub timecode: String,
    /// Relevance score (higher is more relevant; `0` for empty-query chronological browse).
    pub score: i32,
}

/// Supported pure-Rust subtitle export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SubtitleExportFormat {
    /// SubRip (`.srt`): 1-based cue index, `HH:MM:SS,mmm --> HH:MM:SS,mmm`, cue text.
    #[default]
    Srt,
    /// WebVTT (`.vtt`): `WEBVTT` header, `HH:MM:SS.mmm --> HH:MM:SS.mmm`, cue text.
    WebVtt,
    /// Plain-text readable transcript (`.txt`): `[HH:MM:SS] cue text` per cue.
    PlainTranscript,
}

impl SubtitleExportFormat {
    /// All supported export formats in canonical UI display order.
    pub const ALL: [Self; 3] = [Self::Srt, Self::WebVtt, Self::PlainTranscript];

    /// File extension (without leading dot) associated with this format.
    #[inline]
    pub const fn extension(&self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::WebVtt => "vtt",
            Self::PlainTranscript => "txt",
        }
    }

    /// Human-readable display label for menus and file export dialogs.
    #[inline]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Srt => "SubRip (.srt)",
            Self::WebVtt => "WebVTT (.vtt)",
            Self::PlainTranscript => "Plain Transcript (.txt)",
        }
    }
}

/// Formats a millisecond timestamp as SubRip `HH:MM:SS,mmm`.
pub fn format_srt_timestamp(ms: u64) -> String {
    let millis = ms % 1_000;
    let total_secs = ms / 1_000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3_600;
    format!("{hours:02}:{mins:02}:{secs:02},{millis:03}")
}

/// Formats a millisecond timestamp as WebVTT `HH:MM:SS.mmm`.
pub fn format_vtt_timestamp(ms: u64) -> String {
    let millis = ms % 1_000;
    let total_secs = ms / 1_000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3_600;
    format!("{hours:02}:{mins:02}:{secs:02}.{millis:03}")
}

/// Formats a millisecond timestamp as `HH:MM:SS`.
pub fn format_hms_timestamp(ms: u64) -> String {
    let total_secs = ms / 1_000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3_600;
    format!("{hours:02}:{mins:02}:{secs:02}")
}

/// Collects trimmed, non-empty lines from raw subtitle cue text, normalizing CRLF/CR/LF.
fn clean_cue_lines(raw: &str) -> Vec<&str> {
    raw.split(['\r', '\n'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

/// Returns a clean single-line preview with line breaks normalized to `" / "`.
fn normalize_preview_text(raw: &str) -> String {
    clean_cue_lines(raw).join(" / ")
}

/// Returns true if `byte_idx` is at a word boundary in `haystack` (start of string or
/// preceded by a non-alphanumeric character).
fn is_word_boundary_start(haystack: &str, byte_idx: usize) -> bool {
    if byte_idx == 0 {
        return true;
    }
    haystack[..byte_idx]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_alphanumeric())
}

/// Scores a single cue against a normalized lowercase query and its whitespace-split tokens.
/// Returns `None` when the cue does not match.
fn score_cue(haystack_space: &str, preview_lower: &str, query_lower: &str, tokens: &[&str]) -> Option<i32> {
    if haystack_space == query_lower || preview_lower == query_lower {
        return Some(1_000);
    }

    if let Some(pos) = haystack_space.find(query_lower) {
        let mut score = 500;
        if pos == 0 {
            score += 100;
        } else if is_word_boundary_start(haystack_space, pos) {
            score += 50;
        }
        return Some(score);
    }

    if let Some(pos) = preview_lower.find(query_lower) {
        let mut score = 480;
        if pos == 0 {
            score += 80;
        } else if is_word_boundary_start(preview_lower, pos) {
            score += 40;
        }
        return Some(score);
    }

    if tokens.len() <= 1 {
        return None;
    }

    // Multi-word AND token matching (supports punctuation between words and CJK tokens).
    let mut all_on_boundary = true;
    for token in tokens {
        let pos = haystack_space.find(token)?;
        if !is_word_boundary_start(haystack_space, pos) {
            all_on_boundary = false;
        }
    }

    let mut score = 200 + (tokens.len().min(20) as i32) * 10;

    // Bonus when all tokens appear in the same left-to-right order as the query.
    let mut cursor = 0usize;
    let mut in_order = true;
    for token in tokens {
        if let Some(rel_pos) = haystack_space[cursor..].find(token) {
            cursor += rel_pos + token.len();
        } else {
            in_order = false;
            break;
        }
    }
    if in_order {
        score += 50;
    }
    if all_on_boundary {
        score += 25;
    }

    Some(score)
}

/// Searches subtitle cues with Unicode/CJK-safe case-insensitive matching.
///
/// - An empty or whitespace-only `query` returns up to `max_results` non-empty cues in
///   chronological order (`score = 0`), enabling immediate dialogue browsing.
/// - Non-empty queries match exact phrases (highest score), multi-word AND token queries
///   (e.g., `"hello world"` matching `"Hello, cruel world!"`), and CJK substrings.
/// - Results are ordered deterministically by descending `score`, then ascending `start_ms`,
///   then ascending `cue_index`.
pub fn search_subtitle_cues(
    cues: &[SubtitleCue],
    query: &str,
    max_results: usize,
) -> Vec<SubtitleSearchHit> {
    if max_results == 0 || cues.is_empty() {
        return Vec::new();
    }

    let trimmed = query.trim();
    if trimmed.is_empty() {
        let mut hits: Vec<SubtitleSearchHit> = cues
            .iter()
            .enumerate()
            .filter_map(|(cue_index, cue)| {
                let preview = normalize_preview_text(&cue.text);
                if preview.is_empty() {
                    return None;
                }
                let start_ms = cue.start.as_millis();
                let end_ms = cue.end.as_millis().max(start_ms);
                Some(SubtitleSearchHit {
                    cue_index,
                    start_ms,
                    end_ms,
                    text: preview,
                    timecode: format_hms_timestamp(start_ms),
                    score: 0,
                })
            })
            .collect();

        hits.sort_by(|a, b| {
            a.start_ms
                .cmp(&b.start_ms)
                .then_with(|| a.cue_index.cmp(&b.cue_index))
        });
        hits.truncate(max_results);
        return hits;
    }

    let query_lower = trimmed.to_lowercase();
    let tokens: Vec<&str> = query_lower.split_whitespace().collect();

    let mut hits = Vec::new();
    for (cue_index, cue) in cues.iter().enumerate() {
        let lines = clean_cue_lines(&cue.text);
        if lines.is_empty() {
            continue;
        }
        let preview = lines.join(" / ");
        let haystack_space = lines.join(" ").to_lowercase();
        let preview_lower = preview.to_lowercase();

        if let Some(score) = score_cue(&haystack_space, &preview_lower, &query_lower, &tokens) {
            let start_ms = cue.start.as_millis();
            let end_ms = cue.end.as_millis().max(start_ms);
            hits.push(SubtitleSearchHit {
                cue_index,
                start_ms,
                end_ms,
                text: preview,
                timecode: format_hms_timestamp(start_ms),
                score,
            });
        }
    }

    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.start_ms.cmp(&b.start_ms))
            .then_with(|| a.cue_index.cmp(&b.cue_index))
    });
    hits.truncate(max_results);
    hits
}

/// Internal helper returning `(formatted_output, exported_cue_count)` so both
/// [`export_subtitles`] and [`export_subtitles_to_path`] share identical filtering and ordering.
fn export_subtitles_with_count(
    cues: &[SubtitleCue],
    format: SubtitleExportFormat,
) -> (String, usize) {
    let mut prepared: Vec<(usize, u64, u64, Vec<&str>)> = cues
        .iter()
        .enumerate()
        .filter_map(|(idx, cue)| {
            let lines = clean_cue_lines(&cue.text);
            if lines.is_empty() {
                return None;
            }
            let start_ms = cue.start.as_millis();
            let end_ms = cue.end.as_millis().max(start_ms);
            Some((idx, start_ms, end_ms, lines))
        })
        .collect();

    // Preserve monotonic presentation order while breaking ties by original index.
    prepared.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)).then_with(|| a.0.cmp(&b.0)));

    let count = prepared.len();
    let mut out = String::new();

    match format {
        SubtitleExportFormat::Srt => {
            for (seq, (_, start_ms, end_ms, lines)) in prepared.iter().enumerate() {
                if seq > 0 {
                    out.push('\n');
                }
                let _ = writeln!(out, "{}", seq + 1);
                let _ = writeln!(
                    out,
                    "{} --> {}",
                    format_srt_timestamp(*start_ms),
                    format_srt_timestamp(*end_ms)
                );
                for line in lines {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        SubtitleExportFormat::WebVtt => {
            out.push_str("WEBVTT\n");
            for (_, start_ms, end_ms, lines) in &prepared {
                out.push('\n');
                let _ = writeln!(
                    out,
                    "{} --> {}",
                    format_vtt_timestamp(*start_ms),
                    format_vtt_timestamp(*end_ms)
                );
                for line in lines {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        SubtitleExportFormat::PlainTranscript => {
            for (_, start_ms, _, lines) in &prepared {
                let _ = writeln!(out, "[{}] {}", format_hms_timestamp(*start_ms), lines.join(" "));
            }
        }
    }

    (out, count)
}

/// Exports subtitle cues to a UTF-8 string in the requested [`SubtitleExportFormat`].
///
/// Empty/whitespace-only cues are skipped safely, and output cues are emitted in monotonic
/// chronological order.
pub fn export_subtitles(cues: &[SubtitleCue], format: SubtitleExportFormat) -> String {
    export_subtitles_with_count(cues, format).0
}

/// Exports subtitle cues to `path` using crash-safe [`atomic_write`].
///
/// Returns the number of non-empty cues written to the file.
pub fn export_subtitles_to_path(
    path: &Path,
    cues: &[SubtitleCue],
    format: SubtitleExportFormat,
) -> Result<usize, UserDataError> {
    let (content, count) = export_subtitles_with_count(cues, format);
    atomic_write(path, content.as_bytes())?;
    Ok(count)
}
