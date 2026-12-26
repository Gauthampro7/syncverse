//! Deterministic conversation history and bookmark export in Markdown, PlainText, JSON Lines,
//! and JSON formats.

use std::path::Path;

use syncverse_common::{atomic_write, MediaTime};
use crate::error::ChatError;
use crate::record::{ChatRecord, UNANCHORED_MEDIA_PTS};

/// Supported transcript export formats for the legacy `/export [md|json]` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptFormat {
    /// Machine-readable structured JSON array.
    Json,
    /// Human-readable chronological Markdown transcript.
    Markdown,
}

/// Supported export formats for watch-party chat transcripts and bookmark cue sheets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatExportFormat {
    /// Markdown table/timeline with `[HH:MM:SS]` media timecode, sender, and escaped message.
    #[default]
    Markdown,
    /// Plain-text transcript formatted as `[HH:MM:SS] <sender>: <message>`.
    PlainText,
    /// RFC 8259 compliant JSON Lines (one compact JSON object per line).
    JsonLines,
    /// Chronologically sorted Markdown cue sheet listing bookmarked timestamps.
    BookmarksCueSheet,
}

impl ChatExportFormat {
    /// Parses a case-insensitive format token into a [`ChatExportFormat`].
    ///
    /// Supported tokens:
    /// - `"md"` / `"markdown"` -> [`Self::Markdown`]
    /// - `"txt"` / `"text"` -> [`Self::PlainText`]
    /// - `"jsonl"` / `"json"` -> [`Self::JsonLines`]
    /// - `"bookmarks"` / `"cue"` -> [`Self::BookmarksCueSheet`]
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "md" | "markdown" => Some(Self::Markdown),
            "txt" | "text" => Some(Self::PlainText),
            "jsonl" | "json" => Some(Self::JsonLines),
            "bookmarks" | "cue" => Some(Self::BookmarksCueSheet),
            _ => None,
        }
    }

    /// Returns the default file extension (without leading dot) for this export format.
    pub fn extension(&self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::PlainText => "txt",
            Self::JsonLines => "jsonl",
            Self::BookmarksCueSheet => "md",
        }
    }
}

/// Formats a media presentation timestamp in milliseconds as `HH:MM:SS`.
///
/// Unanchored timestamps ([`UNANCHORED_MEDIA_PTS`]) are rendered as `"--:--:--"`.
pub fn format_media_timecode(ms: u64) -> String {
    if ms == UNANCHORED_MEDIA_PTS {
        return "--:--:--".to_string();
    }
    let total_secs = ms / 1000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    format!("{:02}:{:02}:{:02}", hours, mins, secs)
}

/// Escapes Markdown table cell delimiters and inline formatting characters.
fn escape_markdown_cell(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '|' => out.push_str("\\|"),
            '*' => out.push_str("\\*"),
            '_' => out.push_str("\\_"),
            '`' => out.push_str("\\`"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn sender_id_hex(sender_id: [u8; 16]) -> String {
    let mut hex = String::with_capacity(32);
    for b in sender_id {
        hex.push_str(&format!("{:02x}", b));
    }
    hex
}

fn record_display_text(rec: &ChatRecord) -> String {
    if rec.is_bookmark() {
        rec.bookmark_label().unwrap_or_default()
    } else {
        String::from_utf8_lossy(&rec.payload).into_owned()
    }
}

/// Exports bookmarked records as a chronologically sorted Markdown chapter/cue sheet.
pub fn export_bookmarks_markdown(records: &[ChatRecord], media_title: &str) -> String {
    let title = media_title.trim();
    let mut out = if title.is_empty() {
        String::from("# Bookmarks\n\n")
    } else {
        format!("# Bookmarks: {}\n\n", title)
    };

    let mut bookmarks: Vec<&ChatRecord> = records.iter().filter(|rec| rec.is_bookmark()).collect();
    bookmarks.sort_by_key(|rec| rec.media_timestamp_ms);

    if bookmarks.is_empty() {
        out.push_str("_No bookmarks recorded._\n");
        return out;
    }

    for rec in bookmarks {
        let timecode = format_media_timecode(rec.media_timestamp_ms);
        let label = rec
            .bookmark_label()
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_else(|| "Bookmark".to_string());
        out.push_str(&format!("- [{}] - {}\n", timecode, label));
    }
    out
}

/// Exports chat records into the requested [`ChatExportFormat`] using a caller-supplied
/// sender display-name resolver.
///
/// Tombstoned (deleted) records are excluded from all formats. If `resolve_sender` returns an
/// empty string, the record's embedded `sender_name` is used as a fallback.
pub fn export_chat_records(
    records: &[ChatRecord],
    format: ChatExportFormat,
    room_title: Option<&str>,
    resolve_sender: impl Fn([u8; 16]) -> String,
) -> String {
    match format {
        ChatExportFormat::BookmarksCueSheet => {
            export_bookmarks_markdown(records, room_title.unwrap_or("Syncverse Media"))
        }
        ChatExportFormat::Markdown => {
            let heading = room_title
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("Syncverse Chat Transcript");
            let mut out = format!("# {}\n\n", heading);
            out.push_str("| Time | Sender | Message |\n| --- | --- | --- |\n");
            for rec in records {
                if rec.is_tombstoned() {
                    continue;
                }
                let timecode = format_media_timecode(rec.media_timestamp_ms);
                let resolved = resolve_sender(rec.sender_id);
                let sender = if resolved.is_empty() {
                    &rec.sender_name
                } else {
                    &resolved
                };
                let text = record_display_text(rec);
                out.push_str(&format!(
                    "| [{}] | {} | {} |\n",
                    timecode,
                    escape_markdown_cell(sender),
                    escape_markdown_cell(&text),
                ));
            }
            out
        }
        ChatExportFormat::PlainText => {
            let mut out = String::new();
            if let Some(title) = room_title.map(str::trim).filter(|t| !t.is_empty()) {
                out.push_str(&format!("# {}\n", title));
            }
            for rec in records {
                if rec.is_tombstoned() {
                    continue;
                }
                let timecode = format_media_timecode(rec.media_timestamp_ms);
                let resolved = resolve_sender(rec.sender_id);
                let sender = if resolved.is_empty() {
                    &rec.sender_name
                } else {
                    &resolved
                };
                let text = record_display_text(rec);
                out.push_str(&format!("[{}] {}: {}\n", timecode, sender, text));
            }
            out
        }
        ChatExportFormat::JsonLines => {
            let mut out = String::new();
            for rec in records {
                if rec.is_tombstoned() {
                    continue;
                }
                let resolved = resolve_sender(rec.sender_id);
                let sender = if resolved.is_empty() {
                    &rec.sender_name
                } else {
                    &resolved
                };
                let text = record_display_text(rec);
                let (media_ts_json, timecode) = if rec.media_timestamp_ms == UNANCHORED_MEDIA_PTS {
                    ("null".to_string(), "unanchored".to_string())
                } else {
                    (
                        rec.media_timestamp_ms.to_string(),
                        format_media_timecode(rec.media_timestamp_ms),
                    )
                };
                out.push_str(&format!(
                    "{{\"record_type\":{},\"sender_id\":\"{}\",\"sender\":\"{}\",\"wall_timestamp_utc_ms\":{},\"media_timestamp_ms\":{},\"media_timecode\":\"{}\",\"text\":\"{}\"}}\n",
                    rec.record_type,
                    sender_id_hex(rec.sender_id),
                    escape_json_string(sender),
                    rec.wall_timestamp_utc_ms,
                    media_ts_json,
                    timecode,
                    escape_json_string(&text),
                ));
            }
            out
        }
    }
}

/// Atomically exports chat records to `path` and returns the number of exported records.
pub fn export_chat_to_path(
    path: &Path,
    records: &[ChatRecord],
    format: ChatExportFormat,
    room_title: Option<&str>,
    resolve_sender: impl Fn([u8; 16]) -> String,
) -> Result<usize, ChatError> {
    let exported_count = match format {
        ChatExportFormat::BookmarksCueSheet => records.iter().filter(|r| r.is_bookmark()).count(),
        _ => records.iter().filter(|r| !r.is_tombstoned()).count(),
    };
    let rendered = export_chat_records(records, format, room_title, resolve_sender);
    atomic_write(path, rendered.as_bytes()).map_err(|e| ChatError::Io(e.to_string()))?;
    Ok(exported_count)
}

/// Exports a collection of chat records in Markdown transcript format.
pub fn export_transcript_markdown(records: &[ChatRecord]) -> String {
    let mut out = String::from("# Syncverse Room Chat Transcript\n\n");
    for rec in records {
        if rec.flags & 1 != 0 {
            continue; // Skip deleted/tombstone records
        }
        let timecode = if rec.media_timestamp_ms == u64::MAX {
            "--:--:--.---".to_string()
        } else {
            MediaTime::from_millis(rec.media_timestamp_ms).to_timecode_string()
        };
        let text = String::from_utf8_lossy(&rec.payload);
        out.push_str(&format!("[{}] <{}>: {}\n", timecode, rec.sender_name, text));
    }
    out
}

/// Escapes a string according to RFC 8259 JSON string rules, including `\n`, `\r`, `\t`,
/// and all ASCII control characters (`U+0000..=U+001F` as `\u00XX`).
fn escape_json_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0C' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) <= 0x1F => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// Exports a collection of chat records in standard JSON array format.
pub fn export_history_json(records: &[ChatRecord]) -> String {
    let mut items = Vec::new();
    for rec in records {
        if rec.flags & 1 != 0 {
            continue;
        }
        let timecode = if rec.media_timestamp_ms == u64::MAX {
            "unanchored".to_string()
        } else {
            MediaTime::from_millis(rec.media_timestamp_ms).to_timecode_string()
        };
        let text = String::from_utf8_lossy(&rec.payload);
        let sender_uuid_hex = rec
            .sender_id
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<String>();

        let escaped_text = escape_json_string(&text);
        let escaped_name = escape_json_string(&rec.sender_name);

        items.push(format!(
            "  {{\n    \"sender_id\": \"{}\",\n    \"sender_name\": \"{}\",\n    \"wall_timestamp_utc_ms\": {},\n    \"media_timecode\": \"{}\",\n    \"text\": \"{}\"\n  }}",
            sender_uuid_hex, escaped_name, rec.wall_timestamp_utc_ms, timecode, escaped_text
        ));
    }

    format!("[\n{}\n]", items.join(",\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_export_markdown_transcript() {
        let sid = [0u8; 16];
        let records = vec![
            ChatRecord::new_text(1000, 14320, sid, "Alice".into(), "Hello!"),
            ChatRecord::new_text(1020, 18500, sid, "Bob".into(), "Welcome!"),
        ];

        let md = export_transcript_markdown(&records);
        assert!(md.contains("# Syncverse Room Chat Transcript"));
        assert!(md.contains("[00:00:14.320] <Alice>: Hello!"));
        assert!(md.contains("[00:00:18.500] <Bob>: Welcome!"));

        let json = export_history_json(&records);
        assert!(json.contains("\"sender_name\": \"Alice\""));
        assert!(json.contains("\"media_timecode\": \"00:00:14.320\""));
    }

    #[test]
    fn test_export_history_json_escapes_control_chars() {
        let sid = [1u8; 16];
        let records = vec![ChatRecord::new_text(
            1000,
            1000,
            sid,
            "Al\tice\n".into(),
            "line1\nline2\r\ttab\x00\x1f",
        )];
        let json = export_history_json(&records);
        assert!(json.contains("\"sender_name\": \"Al\\tice\\n\""));
        assert!(json.contains("\"text\": \"line1\\nline2\\r\\ttab\\u0000\\u001f\""));
    }
}
