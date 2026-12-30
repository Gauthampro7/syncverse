//! Atomic TSV persistence for saved network stream bookmarks and recent URL history.
//!
//! Entries are validated against [`syncverse_demux::validate_stream_url`], sanitized against
//! tab/newline/control-character injection, deduplicated by URL, ordered pinned-first then
//! most-recently-played, and persisted atomically via [`syncverse_common::atomic_write`].

use std::path::{Path, PathBuf};

use syncverse_common::{atomic_write, UserDataError, UserDirs};
use syncverse_demux::validate_stream_url;

/// Maximum number of stream bookmark entries retained after pruning oldest unpinned entries.
pub const MAX_STREAM_BOOKMARKS: usize = 64;

/// A single saved or recently played network stream entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamBookmark {
    /// Validated network stream URL (`http://`, `https://`, `rtsp://`, or `rtmp://`).
    pub url: String,
    /// Human-readable display label (user-supplied or auto-derived from host/path).
    pub name: String,
    /// Whether this entry is pinned to the top and protected from eviction.
    pub pinned: bool,
    /// Unix timestamp (seconds since epoch) when this stream was last played.
    pub last_played_epoch_secs: u64,
}

/// Persistent, bounded store of saved stream bookmarks and recent network stream URLs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamBookmarkStore {
    entries: Vec<StreamBookmark>,
}

impl StreamBookmarkStore {
    /// Creates an empty [`StreamBookmarkStore`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolves the default persistence path (`<state_dir>/stream_bookmarks.tsv`).
    ///
    /// Uses [`UserDirs::from_env`] to follow platform conventions (`$XDG_STATE_HOME/syncverse`
    /// on Linux, `%LOCALAPPDATA%\syncverse` on Windows).
    pub fn default_path() -> Option<PathBuf> {
        UserDirs::from_env()
            .ok()
            .map(|dirs| dirs.state.join("stream_bookmarks.tsv"))
    }

    /// Loads a bookmark store from `path`.
    ///
    /// Missing or unreadable files yield an empty store. Corrupt, malformed, or unsafe lines
    /// are skipped individually without discarding valid entries.
    pub fn load(path: &Path) -> Self {
        match syncverse_common::userdata::read_to_string_capped(
            path,
            syncverse_common::userdata::MAX_TEXT_STORE_BYTES,
        ) {
            Ok(text) => Self::parse(&text),
            Err(_) => Self::new(),
        }
    }

    /// Atomically persists the store as TSV to `path` using [`atomic_write`].
    pub fn save(&self, path: &Path) -> Result<(), UserDataError> {
        atomic_write(path, self.to_tsv().as_bytes())
    }

    /// Parses TSV text into a normalized [`StreamBookmarkStore`].
    ///
    /// Each non-empty, non-comment line has 4 tab-separated columns:
    /// `<pinned:0|1>\t<last_played_epoch_secs>\t<name>\t<url>`.
    /// Invalid lines, unsafe URLs, and duplicate URLs are skipped or merged cleanly.
    pub fn parse(text: &str) -> Self {
        let mut store = Self::new();
        for raw_line in text.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let mut cols = line.split('\t');
            let (Some(pin_str), Some(epoch_str), Some(name_raw), Some(url_raw)) =
                (cols.next(), cols.next(), cols.next(), cols.next())
            else {
                continue;
            };
            // Reject rows with extra unexpected tab columns.
            if cols.next().is_some() {
                continue;
            }

            let pinned = match pin_str.trim() {
                "1" | "true" => true,
                "0" | "false" => false,
                _ => continue,
            };

            let Ok(epoch_secs) = epoch_str.trim().parse::<u64>() else {
                continue;
            };

            let url = url_raw.trim();
            if validate_stream_url(url).is_err() {
                continue;
            }

            let sanitized_name = sanitize_label(name_raw);
            let name = if sanitized_name.is_empty() {
                derive_stream_label(url)
            } else {
                sanitized_name
            };

            if let Some(existing) = store.entries.iter_mut().find(|e| e.url == url) {
                existing.pinned |= pinned;
                if epoch_secs > existing.last_played_epoch_secs {
                    existing.last_played_epoch_secs = epoch_secs;
                    existing.name = name;
                }
            } else {
                store.entries.push(StreamBookmark {
                    url: url.to_string(),
                    name,
                    pinned,
                    last_played_epoch_secs: epoch_secs,
                });
            }
        }
        store.normalize();
        store
    }

    /// Serializes the store to TSV format with sanitized fields.
    pub fn to_tsv(&self) -> String {
        let mut out = String::new();
        for entry in &self.entries {
            let pin = if entry.pinned { '1' } else { '0' };
            let name = sanitize_label(&entry.name);
            let display_name = if name.is_empty() {
                derive_stream_label(&entry.url)
            } else {
                name
            };
            out.push(pin);
            out.push('\t');
            out.push_str(&entry.last_played_epoch_secs.to_string());
            out.push('\t');
            out.push_str(&display_name);
            out.push('\t');
            out.push_str(&entry.url);
            out.push('\n');
        }
        out
    }

    /// Records a played stream URL, upserting by exact URL and re-normalizing order/capacity.
    ///
    /// Returns `false` if `url` is rejected by [`validate_stream_url`]. When updating an
    /// existing entry, its `pinned` flag is preserved and its existing `name` is retained if
    /// `name` is `None` or empty after sanitization.
    pub fn record_played(&mut self, url: &str, name: Option<&str>, epoch_secs: u64) -> bool {
        if validate_stream_url(url).is_err() {
            return false;
        }

        let clean_name = name.map(sanitize_label).filter(|s| !s.is_empty());

        if let Some(existing) = self.entries.iter_mut().find(|e| e.url == url) {
            existing.last_played_epoch_secs = epoch_secs;
            if let Some(new_name) = clean_name {
                existing.name = new_name;
            }
        } else {
            let resolved_name = clean_name.unwrap_or_else(|| derive_stream_label(url));
            self.entries.push(StreamBookmark {
                url: url.to_string(),
                name: resolved_name,
                pinned: false,
                last_played_epoch_secs: epoch_secs,
            });
        }

        self.normalize();
        true
    }

    /// Toggles the pinned state for the entry matching `url`.
    ///
    /// Returns `Some(new_pinned)` if the entry was found, or `None` otherwise.
    pub fn toggle_pin(&mut self, url: &str) -> Option<bool> {
        let new_state = {
            let entry = self.entries.iter_mut().find(|e| e.url == url)?;
            entry.pinned = !entry.pinned;
            entry.pinned
        };
        self.sort_entries();
        Some(new_state)
    }

    /// Renames the entry matching `url`, sanitizing tabs, newlines, and control characters.
    ///
    /// An empty/whitespace-only sanitized name falls back to [`derive_stream_label`].
    /// Returns `true` if the entry was found and updated.
    pub fn rename(&mut self, url: &str, new_name: &str) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.url == url) else {
            return false;
        };
        let clean = sanitize_label(new_name);
        entry.name = if clean.is_empty() {
            derive_stream_label(url)
        } else {
            clean
        };
        true
    }

    /// Removes the entry matching `url`. Returns `true` if an entry was removed.
    pub fn remove(&mut self, url: &str) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.url != url);
        self.entries.len() < before
    }

    /// Returns all entries in display order (pinned-first, then most-recently-played).
    pub fn entries(&self) -> &[StreamBookmark] {
        &self.entries
    }

    /// Returns entries matching a case-insensitive substring over `name` or `url`.
    pub fn filter(&self, query: &str) -> Vec<&StreamBookmark> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return self.entries.iter().collect();
        }
        self.entries
            .iter()
            .filter(|e| {
                e.name.to_lowercase().contains(&needle) || e.url.to_lowercase().contains(&needle)
            })
            .collect()
    }

    fn sort_entries(&mut self) {
        self.entries.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.last_played_epoch_secs.cmp(&a.last_played_epoch_secs))
                .then_with(|| a.url.cmp(&b.url))
        });
    }

    fn normalize(&mut self) {
        self.sort_entries();
        while self.entries.len() > MAX_STREAM_BOOKMARKS {
            if let Some(idx) = self.entries.iter().rposition(|e| !e.pinned) {
                self.entries.remove(idx);
            } else {
                break;
            }
        }
    }
}

/// Derives a concise, human-readable display label from a stream URL.
///
/// For example, `"https://example.com/hls/live.m3u8?token=abc"` becomes
/// `"example.com / live.m3u8"`. Any `userinfo@` prefix in the authority is stripped so
/// embedded credentials are never surfaced in labels.
pub fn derive_stream_label(url: &str) -> String {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .find("://")
        .map(|idx| &trimmed[idx + 3..])
        .unwrap_or(trimmed);

    let (authority_raw, rest) = match without_scheme.find(['/', '?', '#']) {
        Some(idx) => (&without_scheme[..idx], &without_scheme[idx..]),
        None => (without_scheme, ""),
    };

    let host = authority_raw
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority_raw);

    let path_only = rest.split(['?', '#']).next().unwrap_or("");
    let tail = path_only.rsplit('/').find(|seg| !seg.is_empty());

    let raw = match (host.is_empty(), tail) {
        (false, Some(segment)) => format!("{host} / {segment}"),
        (false, None) => host.to_string(),
        (true, Some(segment)) => segment.to_string(),
        (true, None) => trimmed.to_string(),
    };
    sanitize_label(&raw)
}

/// Sanitizes a user-supplied or derived label so it cannot corrupt TSV framing.
///
/// Replaces tabs, newlines, and control characters with spaces and collapses consecutive
/// whitespace.
fn sanitize_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch == '\t' || ch == '\r' || ch == '\n' || ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}
