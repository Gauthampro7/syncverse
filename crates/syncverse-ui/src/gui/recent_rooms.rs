//! Atomic TSV persistence for saved watch-party rooms and favorite servers.
//!
//! # Security Invariant
//! [`RecentRoom`] stores **only non-secret endpoint metadata** (host address, friendly
//! room name, optional CGNAT relay address, last username, pin state, and last-joined
//! timestamp). Room passcodes, shared keys, and authentication secrets are **never**
//! persisted to disk.
//!
//! Entries are sanitized against tab/newline/control-character injection, deduplicated
//! case-insensitively by `host_addr`, ordered pinned-first then most-recently-joined,
//! capped at [`MAX_RECENT_ROOMS`] (evicting oldest unpinned entries first), and persisted
//! atomically via [`syncverse_common::atomic_write`].

use std::path::{Path, PathBuf};

use syncverse_common::{atomic_write, UserDataError, UserDirs};

/// Maximum number of recent watch-party room entries retained after pruning oldest unpinned entries.
pub const MAX_RECENT_ROOMS: usize = 32;

/// Non-secret endpoint metadata for a saved or recently joined watch-party room.
///
/// **Security invariant**: Never stores room passcodes or authentication secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentRoom {
    /// Normalized trimmed host endpoint (`host:port` or `[ipv6]:port`).
    pub host_addr: String,
    /// Friendly room name (e.g. `"Friday Movie Night"`) or `host_addr` default.
    pub name: String,
    /// Optional CGNAT relay server endpoint (`host:port` or `[ipv6]:port`).
    pub relay_addr: Option<String>,
    /// Last username used when joining this room.
    pub username: String,
    /// Whether this room is pinned to the top and protected from capacity eviction.
    pub pinned: bool,
    /// Unix timestamp (seconds since epoch) when this room was last joined.
    pub last_joined_epoch_secs: u64,
}

/// Persistent, bounded store of saved watch-party rooms and favorite servers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecentRoomStore {
    entries: Vec<RecentRoom>,
}

impl RecentRoomStore {
    /// Creates an empty [`RecentRoomStore`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolves the default persistence path (`<state_dir>/recent_rooms.tsv`).
    ///
    /// Uses [`UserDirs::from_env`] to follow platform conventions (`$XDG_STATE_HOME/syncverse`
    /// on Linux, `%LOCALAPPDATA%\syncverse` on Windows).
    pub fn default_path() -> Option<PathBuf> {
        UserDirs::from_env()
            .ok()
            .map(|dirs| dirs.state.join("recent_rooms.tsv"))
    }

    /// Loads a recent-room store from `path`.
    ///
    /// Missing or unreadable files yield an empty store. Corrupt, truncated, or malformed
    /// lines are skipped individually without discarding valid entries, and duplicate
    /// rooms are merged case-insensitively by `host_addr`.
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

    /// Parses TSV text into a normalized [`RecentRoomStore`].
    ///
    /// Each non-empty, non-comment line has 6 tab-separated columns:
    /// `<pinned:0|1>\t<last_joined_epoch_secs>\t<host_addr>\t<name>\t<relay_addr>\t<username>`.
    /// Malformed or truncated rows are skipped, and entries with matching `host_addr`
    /// (case-insensitive) are merged.
    pub fn parse(text: &str) -> Self {
        let mut store = Self::new();
        for raw_line in text.lines() {
            let line = raw_line.trim_end_matches('\r');
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let mut cols = line.split('\t');
            let (
                Some(pin_str),
                Some(epoch_str),
                Some(host_raw),
                Some(name_raw),
                Some(relay_raw),
                Some(user_raw),
            ) = (
                cols.next(),
                cols.next(),
                cols.next(),
                cols.next(),
                cols.next(),
                cols.next(),
            )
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

            let Some(host_addr) = normalize_addr(host_raw) else {
                continue;
            };

            let relay_trimmed = relay_raw.trim();
            let relay_addr = if relay_trimmed.is_empty() {
                None
            } else {
                match normalize_addr(relay_trimmed) {
                    Some(addr) => Some(addr),
                    None => continue,
                }
            };

            let sanitized_name = sanitize_field(name_raw);
            let name = if sanitized_name.is_empty() {
                host_addr.clone()
            } else {
                sanitized_name
            };
            let username = sanitize_field(user_raw);

            if let Some(existing) = store
                .entries
                .iter_mut()
                .find(|e| e.host_addr.eq_ignore_ascii_case(&host_addr))
            {
                existing.pinned |= pinned;
                if epoch_secs > existing.last_joined_epoch_secs {
                    existing.last_joined_epoch_secs = epoch_secs;
                    existing.host_addr = host_addr;
                    existing.name = name;
                    existing.relay_addr = relay_addr;
                    existing.username = username;
                }
            } else {
                store.entries.push(RecentRoom {
                    host_addr,
                    name,
                    relay_addr,
                    username,
                    pinned,
                    last_joined_epoch_secs: epoch_secs,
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
            let Some(host_addr) = normalize_addr(&entry.host_addr) else {
                continue;
            };
            let pin = if entry.pinned { '1' } else { '0' };
            let clean_name = sanitize_field(&entry.name);
            let display_name = if clean_name.is_empty() {
                host_addr.as_str()
            } else {
                clean_name.as_str()
            };
            let relay = entry
                .relay_addr
                .as_deref()
                .and_then(normalize_addr)
                .unwrap_or_default();
            let username = sanitize_field(&entry.username);

            out.push(pin);
            out.push('\t');
            out.push_str(&entry.last_joined_epoch_secs.to_string());
            out.push('\t');
            out.push_str(&host_addr);
            out.push('\t');
            out.push_str(display_name);
            out.push('\t');
            out.push_str(&relay);
            out.push('\t');
            out.push_str(&username);
            out.push('\n');
        }
        out
    }

    /// Records a joined watch-party room, upserting case-insensitively by `host_addr`.
    ///
    /// Rejects empty/whitespace-only host addresses or addresses containing control
    /// characters or internal whitespace, returning `false`.
    ///
    /// When updating an existing room:
    /// - `pinned` is preserved.
    /// - `name` is preserved if `name` is `None` or empty after sanitization.
    /// - `relay_addr` is updated to the normalized optional relay (`None` clears it).
    /// - `username` is updated when non-empty after sanitization.
    ///
    /// After upsert, entries are sorted pinned-first then most-recently-joined, and
    /// capped at [`MAX_RECENT_ROOMS`] by evicting oldest unpinned entries first.
    pub fn record_joined(
        &mut self,
        host_addr: &str,
        name: Option<&str>,
        relay_addr: Option<&str>,
        username: &str,
        epoch_secs: u64,
    ) -> bool {
        let Some(clean_host) = normalize_addr(host_addr) else {
            return false;
        };

        let clean_name = name.map(sanitize_field).filter(|s| !s.is_empty());
        let clean_relay = relay_addr.and_then(normalize_addr);
        let clean_user = sanitize_field(username);

        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|e| e.host_addr.eq_ignore_ascii_case(&clean_host))
        {
            existing.last_joined_epoch_secs = epoch_secs;
            if let Some(new_name) = clean_name {
                existing.name = new_name;
            }
            existing.relay_addr = clean_relay;
            if !clean_user.is_empty() {
                existing.username = clean_user;
            }
        } else {
            let resolved_name = clean_name.unwrap_or_else(|| clean_host.clone());
            self.entries.push(RecentRoom {
                host_addr: clean_host,
                name: resolved_name,
                relay_addr: clean_relay,
                username: clean_user,
                pinned: false,
                last_joined_epoch_secs: epoch_secs,
            });
        }

        self.normalize();
        true
    }

    /// Toggles the pinned state for the room matching `host_addr` (case-insensitive).
    ///
    /// Returns `Some(new_pinned)` if found, or `None` otherwise.
    pub fn toggle_pin(&mut self, host_addr: &str) -> Option<bool> {
        let key = host_addr.trim();
        let new_state = {
            let entry = self
                .entries
                .iter_mut()
                .find(|e| e.host_addr.eq_ignore_ascii_case(key))?;
            entry.pinned = !entry.pinned;
            entry.pinned
        };
        self.sort_entries();
        Some(new_state)
    }

    /// Renames the room matching `host_addr` (case-insensitive), sanitizing tabs,
    /// newlines, and control characters.
    ///
    /// An empty or whitespace-only sanitized name falls back to `host_addr`.
    /// Returns `true` if the room was found and updated.
    pub fn rename(&mut self, host_addr: &str, new_name: &str) -> bool {
        let key = host_addr.trim();
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.host_addr.eq_ignore_ascii_case(key))
        else {
            return false;
        };
        let clean = sanitize_field(new_name);
        entry.name = if clean.is_empty() {
            entry.host_addr.clone()
        } else {
            clean
        };
        true
    }

    /// Removes the room matching `host_addr` (case-insensitive).
    ///
    /// Returns `true` if an entry was removed.
    pub fn remove(&mut self, host_addr: &str) -> bool {
        let key = host_addr.trim();
        let before = self.entries.len();
        self.entries
            .retain(|e| !e.host_addr.eq_ignore_ascii_case(key));
        self.entries.len() < before
    }

    /// Returns all entries in display order (pinned-first, then most-recently-joined).
    pub fn entries(&self) -> &[RecentRoom] {
        &self.entries
    }

    /// Returns entries matching a case-insensitive substring over `name`, `host_addr`,
    /// `relay_addr`, or `username`.
    pub fn filter(&self, query: &str) -> Vec<&RecentRoom> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return self.entries.iter().collect();
        }
        self.entries
            .iter()
            .filter(|e| {
                e.name.to_lowercase().contains(&needle)
                    || e.host_addr.to_lowercase().contains(&needle)
                    || e.username.to_lowercase().contains(&needle)
                    || e.relay_addr
                        .as_deref()
                        .is_some_and(|r| r.to_lowercase().contains(&needle))
            })
            .collect()
    }

    fn sort_entries(&mut self) {
        self.entries.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.last_joined_epoch_secs.cmp(&a.last_joined_epoch_secs))
                .then_with(|| {
                    a.host_addr
                        .to_ascii_lowercase()
                        .cmp(&b.host_addr.to_ascii_lowercase())
                })
        });
    }

    fn normalize(&mut self) {
        self.sort_entries();
        while self.entries.len() > MAX_RECENT_ROOMS {
            if let Some(idx) = self.entries.iter().rposition(|e| !e.pinned) {
                self.entries.remove(idx);
            } else {
                break;
            }
        }
    }
}

/// Validates and normalizes an endpoint address (`host:port` or `[ipv6]:port`).
///
/// Trims outer whitespace and rejects empty strings, control characters, or internal
/// whitespace so TSV framing and endpoint parsing remain safe.
fn normalize_addr(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Sanitizes a text field (`name`, `username`) so it cannot corrupt TSV framing.
///
/// Replaces tabs, newlines, and control characters with spaces and collapses consecutive
/// whitespace.
fn sanitize_field(raw: &str) -> String {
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
