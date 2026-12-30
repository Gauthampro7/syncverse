//! Persistent per-media bookmarks store and unified chapter + bookmark timeline jump-list.
//!
//! Bookmarks are stored in an in-tree atomic TSV file (`media_bookmarks.tsv` under
//! [`UserDirs::state`]) keyed by canonical media key (such as [`crate::FileKey::to_text`] or a
//! stream URL), with zero external database dependencies.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::chapters::{classify_chapter_title, ChapterCategory};
use crate::subtitle_search::format_hms_timestamp;
use crate::userdata::{
    atomic_write, read_to_string_capped, UserDataError, UserDirs, MAX_TEXT_STORE_BYTES,
};

/// Maximum number of bookmarks retained per media key.
pub const MAX_BOOKMARKS_PER_MEDIA: usize = 256;

/// Maximum number of distinct media keys retained in a [`MediaBookmarkStore`].
pub const MAX_BOOKMARK_MEDIA_KEYS: usize = 512;

/// Deduplication window (in milliseconds) within which adding a bookmark updates the existing
/// nearby bookmark rather than inserting a duplicate.
const DEDUPE_WINDOW_MS: u64 = 500;

/// Header comment written at the top of `media_bookmarks.tsv`.
const TSV_HEADER: &str = "# syncverse_media_bookmarks_v1\n";

/// A user-saved bookmark anchored to a media presentation timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaBookmark {
    /// Presentation timestamp of the bookmark in milliseconds.
    pub timestamp_ms: u64,
    /// Single-line user label describing the bookmarked moment.
    pub label: String,
    /// Creation timestamp in seconds since the Unix epoch.
    pub created_epoch_secs: u64,
}

/// Persistent per-media bookmark store backed by an atomic tab-separated file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaBookmarkStore {
    entries: BTreeMap<String, Vec<MediaBookmark>>,
}

impl MediaBookmarkStore {
    /// Returns the default on-disk path (`<state>/media_bookmarks.tsv`), if user directories can
    /// be resolved from the environment.
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        UserDirs::from_env()
            .ok()
            .map(|dirs| dirs.state.join("media_bookmarks.tsv"))
    }

    /// Loads a bookmark store from `path`, returning an empty store if the file does not exist or
    /// cannot be read.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        match read_to_string_capped(path, MAX_TEXT_STORE_BYTES) {
            Ok(text) => Self::parse(&text),
            Err(_) => Self::default(),
        }
    }

    /// Atomically persists the bookmark store to `path` in TSV format via [`atomic_write`].
    pub fn save(&self, path: &Path) -> Result<(), UserDataError> {
        atomic_write(path, self.to_tsv().as_bytes())
    }

    /// Parses a TSV-encoded bookmark store, gracefully skipping corrupt or malformed lines.
    ///
    /// Tolerates a leading UTF-8 BOM, CRLF line endings, blank lines, and `#` comment lines.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut store = Self::default();
        let body = text.strip_prefix('\u{feff}').unwrap_or(text);

        for raw_line in body.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let mut fields = line.splitn(4, '\t');
            let (Some(media_key), Some(ts_str), Some(epoch_str), Some(label)) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                continue;
            };
            let Ok(timestamp_ms) = ts_str.trim().parse::<u64>() else {
                continue;
            };
            let Ok(created_epoch_secs) = epoch_str.trim().parse::<u64>() else {
                continue;
            };
            let _ = store.add(media_key, timestamp_ms, label, created_epoch_secs);
        }

        store
    }

    /// Serializes the bookmark store to deterministic TSV text with `\t`, `\r`, and `\n`
    /// sanitized out of keys and labels.
    #[must_use]
    pub fn to_tsv(&self) -> String {
        let mut out = String::from(TSV_HEADER);
        for (media_key, bookmarks) in &self.entries {
            let clean_key = sanitize_field(media_key);
            if clean_key.is_empty() {
                continue;
            }
            for bm in bookmarks {
                let clean_label = sanitize_field(&bm.label);
                let label = if clean_label.is_empty() {
                    "Bookmark"
                } else {
                    clean_label.as_str()
                };
                let _ = writeln!(
                    out,
                    "{clean_key}\t{}\t{}\t{label}",
                    bm.timestamp_ms, bm.created_epoch_secs
                );
            }
        }
        out
    }

    /// Adds a bookmark for `media_key`, merging into any existing bookmark within 500 ms or
    /// inserting in chronological order by `timestamp_ms`.
    ///
    /// Returns `false` if `media_key` is empty after sanitization, if adding a new media key
    /// would exceed [`MAX_BOOKMARK_MEDIA_KEYS`], or if adding a new bookmark would exceed
    /// [`MAX_BOOKMARKS_PER_MEDIA`].
    pub fn add(
        &mut self,
        media_key: &str,
        timestamp_ms: u64,
        label: &str,
        created_epoch_secs: u64,
    ) -> bool {
        let clean_key = sanitize_field(media_key);
        if clean_key.is_empty() {
            return false;
        }
        let clean_label = sanitize_field(label);
        let final_label = if clean_label.is_empty() {
            "Bookmark".to_string()
        } else {
            clean_label
        };

        if !self.entries.contains_key(&clean_key) && self.entries.len() >= MAX_BOOKMARK_MEDIA_KEYS {
            return false;
        }

        let list = self.entries.entry(clean_key).or_default();

        if let Some(existing) = list
            .iter_mut()
            .find(|bm| bm.timestamp_ms.abs_diff(timestamp_ms) <= DEDUPE_WINDOW_MS)
        {
            existing.timestamp_ms = timestamp_ms;
            existing.label = final_label;
            existing.created_epoch_secs = created_epoch_secs;
            list.sort_by_key(|bm| bm.timestamp_ms);
            return true;
        }

        if list.len() >= MAX_BOOKMARKS_PER_MEDIA {
            return false;
        }

        list.push(MediaBookmark {
            timestamp_ms,
            label: final_label,
            created_epoch_secs,
        });
        list.sort_by_key(|bm| bm.timestamp_ms);
        true
    }

    /// Removes the bookmark matching `timestamp_ms` for `media_key`.
    ///
    /// Drops the media key entry from the store if its last bookmark is removed.
    /// Returns `true` if a bookmark was removed.
    pub fn remove(&mut self, media_key: &str, timestamp_ms: u64) -> bool {
        let clean_key = sanitize_field(media_key);
        let Some(list) = self.entries.get_mut(&clean_key) else {
            return false;
        };
        let Some(idx) = list.iter().position(|bm| bm.timestamp_ms == timestamp_ms) else {
            return false;
        };
        list.remove(idx);
        if list.is_empty() {
            self.entries.remove(&clean_key);
        }
        true
    }

    /// Renames the bookmark matching `timestamp_ms` for `media_key`.
    ///
    /// Returns `false` if `new_label` is empty after sanitization or if no matching bookmark
    /// exists.
    pub fn rename(&mut self, media_key: &str, timestamp_ms: u64, new_label: &str) -> bool {
        let clean_key = sanitize_field(media_key);
        let clean_label = sanitize_field(new_label);
        if clean_label.is_empty() {
            return false;
        }
        let Some(list) = self.entries.get_mut(&clean_key) else {
            return false;
        };
        let Some(bm) = list.iter_mut().find(|bm| bm.timestamp_ms == timestamp_ms) else {
            return false;
        };
        bm.label = clean_label;
        true
    }

    /// Returns the chronologically sorted slice of bookmarks stored for `media_key`.
    #[must_use]
    pub fn bookmarks_for(&self, media_key: &str) -> &[MediaBookmark] {
        let clean_key = sanitize_field(media_key);
        self.entries
            .get(&clean_key)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Exports the bookmarks for `media_key` as a Markdown jump sheet with `[HH:MM:SS] - Label`
    /// lines.
    #[must_use]
    pub fn export_markdown(&self, media_key: &str, title: &str) -> String {
        let clean_title = sanitize_field(title);
        let heading = if clean_title.is_empty() {
            "Bookmarks"
        } else {
            clean_title.as_str()
        };
        let mut out = String::new();
        let _ = writeln!(out, "# {heading}\n");
        let bookmarks = self.bookmarks_for(media_key);
        if bookmarks.is_empty() {
            out.push_str("_No bookmarks saved._\n");
            return out;
        }
        for bm in bookmarks {
            let tc = format_hms_timestamp(bm.timestamp_ms);
            let _ = writeln!(out, "- [{tc}] - {}", bm.label);
        }
        out
    }
}

/// Kind of entry in a unified chapter + bookmark timeline jump-list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineEntryKind {
    /// Embedded container chapter classified via [`classify_chapter_title`].
    Chapter(ChapterCategory),
    /// User-saved bookmark.
    Bookmark,
}

/// A single entry in a merged, chronologically sorted chapter + bookmark jump-list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineJumpEntry {
    /// Whether this entry originates from a container chapter or a user bookmark.
    pub kind: TimelineEntryKind,
    /// Inclusive start timestamp in milliseconds.
    pub start_ms: u64,
    /// Optional exclusive end timestamp in milliseconds (`Some` for chapters, `None` for bookmarks).
    pub end_ms: Option<u64>,
    /// Display title of the chapter or bookmark.
    pub title: String,
    /// Formatted `HH:MM:SS` start timecode.
    pub timecode: String,
}

/// Merges container chapters `(start_ms, end_ms, title)` with user bookmarks into a unified,
/// chronologically sorted jump-list.
///
/// Each chapter is classified via [`classify_chapter_title`]. On exact timestamp ties, chapters
/// are ordered before bookmarks.
#[must_use]
pub fn build_unified_timeline(
    chapters: &[(u64, u64, &str)],
    bookmarks: &[MediaBookmark],
) -> Vec<TimelineJumpEntry> {
    let mut timeline = Vec::with_capacity(chapters.len() + bookmarks.len());

    for &(start_ms, end_ms, title) in chapters {
        timeline.push(TimelineJumpEntry {
            kind: TimelineEntryKind::Chapter(classify_chapter_title(title)),
            start_ms,
            end_ms: Some(end_ms),
            title: title.to_string(),
            timecode: format_hms_timestamp(start_ms),
        });
    }

    for bm in bookmarks {
        timeline.push(TimelineJumpEntry {
            kind: TimelineEntryKind::Bookmark,
            start_ms: bm.timestamp_ms,
            end_ms: None,
            title: bm.label.clone(),
            timecode: format_hms_timestamp(bm.timestamp_ms),
        });
    }

    timeline.sort_by_key(|entry| {
        let tie_rank = match entry.kind {
            TimelineEntryKind::Chapter(_) => 0u8,
            TimelineEntryKind::Bookmark => 1u8,
        };
        (entry.start_ms, tie_rank)
    });

    timeline
}

/// Replaces control delimiters (`\t`, `\r`, `\n`) with ASCII spaces and trims surrounding
/// whitespace so values remain TSV- and single-line-safe.
fn sanitize_field(raw: &str) -> String {
    raw.chars()
        .map(|ch| match ch {
            '\t' | '\r' | '\n' => ' ',
            other => other,
        })
        .collect::<String>()
        .trim()
        .to_string()
}
