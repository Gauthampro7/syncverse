//! Persistent per-user data store (settings, resume positions) with atomic writes.
//!
//! Everything here is a tiny in-tree text format; there is no external dependency.
//!
//! * [`UserDirs`] resolves the config (`$XDG_CONFIG_HOME`, `%APPDATA%`) and state
//!   (`$XDG_STATE_HOME`, `%LOCALAPPDATA%`) directories.
//! * [`atomic_write`] replaces a file crash-safely: write a PID+nonce temporary file,
//!   `fsync`, atomically replace the target (`rename` on Unix, backup-swap with rollback
//!   on Windows), then `fsync` the directory on Unix. A crash at any point leaves either
//!   the old or the new content, and a leftover `.tmp` is ignored by every reader.
//! * [`Settings`] is a versioned `key=value` file. Unknown keys are preserved on
//!   rewrite; corrupt lines, a UTF-8 BOM and CRLF endings are tolerated.
//! * [`FileKey`] identifies a media file by `size + CRC32(first 64 KiB) +
//!   CRC32(last 64 KiB)`: at most 128 KiB is read, so multi-GB files key instantly
//!   and the key survives rename/move/copy.
//! * [`ResumeStore`] is an LRU (500) map from [`FileKey`] to [`ResumeEntry`].

use crate::crc::Crc32;
use crate::keybindings::{KeyAction, KeyBindings, KeyCombo, KeybindPreset};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

/// Current settings file format version, written as `settings_version=1`.
pub const SETTINGS_VERSION: u32 = 1;
/// Maximum number of per-file resume entries retained (LRU).
pub const RESUME_CAPACITY: usize = 500;
/// Maximum number of per-media playback profile entries retained (LRU).
pub const MEDIA_PROFILE_CAPACITY: usize = 512;
/// Number of bytes hashed at each end of a file by [`FileKey`].
pub const FILE_KEY_SAMPLE: u64 = 64 * 1024;

/// Errors raised by the user-data layer.
#[derive(Error, Debug)]
pub enum UserDataError {
    /// No suitable configuration/state directory could be resolved.
    #[error("no user data directory could be resolved from the environment")]
    NoDirectory,
    /// An I/O operation failed.
    #[error("{op} `{path}` failed: {source}")]
    Io {
        /// Short operation name (`read`, `write`, `rename`, ...).
        op: &'static str,
        /// Path involved.
        path: PathBuf,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },
}

fn io_err<'a>(
    op: &'static str,
    path: &'a Path,
) -> impl FnOnce(std::io::Error) -> UserDataError + 'a {
    move |source| UserDataError::Io {
        op,
        path: path.to_path_buf(),
        source,
    }
}

// ───────────────────────────── paths ─────────────────────────────

/// Resolved per-user directories (each already includes the `syncverse` leaf).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserDirs {
    /// Configuration directory (settings, recent files).
    pub config: PathBuf,
    /// State directory (resume store, queue).
    pub state: PathBuf,
}

impl UserDirs {
    /// Resolves directories from the process environment.
    ///
    /// Config: `XDG_CONFIG_HOME` → `APPDATA` → `USERPROFILE\AppData\Roaming`
    ///         → `HOMEDRIVE+HOMEPATH\AppData\Roaming` → `~/.config`.
    /// State:  `XDG_STATE_HOME` → `LOCALAPPDATA` → `USERPROFILE\AppData\Local`
    ///         → `HOMEDRIVE+HOMEPATH\AppData\Local` → `APPDATA` → `~/.local/state`.
    pub fn from_env() -> Result<Self, UserDataError> {
        Self::from_lookup(|k| std::env::var_os(k))
    }

    /// Resolves directories using a custom variable lookup (used by tests).
    ///
    /// Precedence:
    /// 1. `SYNCVERSE_CONFIG_DIR` (isolates both config and state under that directory via [`Self::portable_at`]).
    /// 2. Platform defaults (`XDG_CONFIG_HOME` / `XDG_STATE_HOME`, `APPDATA` / `LOCALAPPDATA`,
    ///    `USERPROFILE`, `HOMEDRIVE+HOMEPATH`, `HOME`).
    ///
    /// Missing, empty, or whitespace-only environment variables are treated as unset.
    pub fn from_lookup(
        get: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Result<Self, UserDataError> {
        let non_empty = |k: &str| {
            get(k).filter(|v| {
                v.to_str()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| !v.is_empty())
            })
        };
        if let Some(override_dir) = non_empty("SYNCVERSE_CONFIG_DIR") {
            return Ok(Self::portable_at(PathBuf::from(override_dir)));
        }
        let p = |k: &str| non_empty(k).map(PathBuf::from);
        let home = p("HOME");
        let win_profile = p("USERPROFILE").or_else(|| {
            let mut drive = non_empty("HOMEDRIVE")?;
            let home_path = non_empty("HOMEPATH")?;
            drive.push(home_path);
            Some(PathBuf::from(drive))
        });
        let config = p("XDG_CONFIG_HOME")
            .or_else(|| p("APPDATA"))
            .or_else(|| {
                win_profile
                    .clone()
                    .map(|u| u.join("AppData").join("Roaming"))
            })
            .or_else(|| home.clone().map(|h| h.join(".config")))
            .ok_or(UserDataError::NoDirectory)?;
        let state = p("XDG_STATE_HOME")
            .or_else(|| p("LOCALAPPDATA"))
            .or_else(|| win_profile.map(|u| u.join("AppData").join("Local")))
            .or_else(|| p("APPDATA"))
            .or_else(|| home.map(|h| h.join(".local").join("state")))
            .ok_or(UserDataError::NoDirectory)?;
        Ok(Self {
            config: config.join("syncverse"),
            state: state.join("syncverse"),
        })
    }

    /// Returns self-contained portable directories rooted directly under `base_dir`
    /// (`base_dir/config`, `base_dir/state`).
    pub fn portable_at(base_dir: PathBuf) -> Self {
        Self {
            config: base_dir.join("config"),
            state: base_dir.join("state"),
        }
    }

    /// Detects whether portable mode should be activated relative to the executable directory.
    ///
    /// Returns `Some(exe_dir.join("portable"))` when:
    /// - `force_portable` is `true` (e.g. `--portable` CLI flag), OR
    /// - a `.syncverse-portable` marker file exists in `exe_dir`, OR
    /// - a `portable/` directory exists inside `exe_dir`.
    ///
    /// Returns `None` if `exe_dir` is `None` or no portable trigger is present.
    pub fn detect_portable_dir(exe_dir: Option<&Path>, force_portable: bool) -> Option<PathBuf> {
        let dir = exe_dir?;
        let portable_subdir = dir.join("portable");
        if force_portable || dir.join(".syncverse-portable").exists() || portable_subdir.is_dir() {
            Some(portable_subdir)
        } else {
            None
        }
    }

    /// Directories rooted under one base directory (`base/config`, `base/state`).
    pub fn under(base: impl AsRef<Path>) -> Self {
        Self {
            config: base.as_ref().join("config").join("syncverse"),
            state: base.as_ref().join("state").join("syncverse"),
        }
    }

    /// `settings.conf` path.
    pub fn settings_path(&self) -> PathBuf {
        self.config.join("settings.conf")
    }

    /// `recent_files.txt` path (format unchanged since v0.4).
    pub fn recent_files_path(&self) -> PathBuf {
        self.config.join("recent_files.txt")
    }

    /// `resume.tsv` path.
    pub fn resume_path(&self) -> PathBuf {
        self.state.join("resume.tsv")
    }

    /// `media_profiles.tsv` path (per-media playback profile store).
    pub fn media_profiles_path(&self) -> PathBuf {
        self.state.join("media_profiles.tsv")
    }

    /// `queue.m3u` path (playlist autosave).
    pub fn queue_path(&self) -> PathBuf {
        self.state.join("queue.m3u")
    }
}

// ─────────────────────────── atomic write ───────────────────────────

static TMP_NONCE: AtomicU64 = AtomicU64::new(0);

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

fn unique_sidecar_path(path: &Path, ext: &str) -> PathBuf {
    let pid = std::process::id();
    let nonce = TMP_NONCE.fetch_add(1, Ordering::Relaxed);
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".{pid}.{nonce}.{ext}"));
    path.with_file_name(name)
}

fn write_and_sync_file(dst: &Path, target: &Path, bytes: &[u8]) -> Result<(), UserDataError> {
    if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(io_err("create_dir", parent))?;
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(target)
        .map_err(io_err("create", target))?;
    f.write_all(bytes).map_err(io_err("write", target))?;
    f.sync_all().map_err(io_err("fsync", target))?;
    Ok(())
}

/// Replaces `dst` with `src` using a pure-Rust backup-swap sequence with rollback:
/// `rename(dst, bak)` → `rename(src, dst)` → `remove(bak)`.
///
/// On Windows, `std::fs::rename(src, dst)` can fail with `AlreadyExists` or
/// `PermissionDenied` when `dst` already exists. Moving `dst` aside into a unique
/// `.bak` file first guarantees that either the new file lands intact or the original
/// `dst` is restored on error, with zero `unsafe` code.
#[cfg(any(windows, test))]
fn swap_with_backup(src: &Path, dst: &Path) -> Result<(), UserDataError> {
    // Ensure `src` exists before touching `dst` so a missing staged file leaves `dst` intact.
    fs::metadata(src).map_err(io_err("rename", src))?;

    if !dst.exists() {
        return fs::rename(src, dst).map_err(io_err("rename", src));
    }

    let bak = unique_sidecar_path(dst, "bak");
    let _ = fs::remove_file(&bak);
    fs::rename(dst, &bak).map_err(io_err("rename", dst))?;

    match fs::rename(src, dst) {
        Ok(()) => {
            let _ = fs::remove_file(&bak);
            Ok(())
        }
        Err(err) => {
            // Roll back the original file so the destination is never left missing.
            let _ = fs::rename(&bak, dst);
            Err(io_err("rename", src)(err))
        }
    }
}

fn commit_staged_file(src: &Path, dst: &Path) -> Result<(), UserDataError> {
    #[cfg(windows)]
    {
        // Retry briefly only on transient Windows sharing/AV locks (`PermissionDenied`).
        let mut backoff_ms = 5u64;
        for attempt in 0..4 {
            match swap_with_backup(src, dst) {
                Ok(()) => return Ok(()),
                Err(UserDataError::Io { ref source, .. })
                    if source.kind() == std::io::ErrorKind::PermissionDenied && attempt < 3 =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(backoff_ms));
                    backoff_ms *= 2;
                }
                Err(err) => return Err(err),
            }
        }
        unreachable!("loop returns on final attempt");
    }

    #[cfg(not(windows))]
    {
        fs::rename(src, dst).map_err(io_err("rename", src))?;
        #[cfg(unix)]
        if let Some(parent) = dst.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(dir) = File::open(parent) {
                // Best effort: some filesystems refuse directory fsync.
                let _ = dir.sync_all();
            }
        }
        Ok(())
    }
}

/// First half of [`atomic_write`]: writes and `fsync`s `<path>.tmp` without touching `path`.
///
/// Exposed so tests can simulate a crash between staging and commit.
pub fn stage_tmp(path: &Path, bytes: &[u8]) -> Result<PathBuf, UserDataError> {
    let tmp = tmp_path(path);
    write_and_sync_file(path, &tmp, bytes)?;
    Ok(tmp)
}

/// Second half of [`atomic_write`]: replaces `path` with the staged `<path>.tmp`, then syncs the directory on Unix.
pub fn commit_tmp(path: &Path) -> Result<(), UserDataError> {
    let tmp = tmp_path(path);
    commit_staged_file(&tmp, path)
}

/// Atomically replaces `path` with `bytes` using a unique PID+nonce temporary file,
/// `fsync`, and platform-native crash-safe replacement.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), UserDataError> {
    let staged = unique_sidecar_path(path, "tmp");
    if let Err(err) = write_and_sync_file(path, &staged, bytes) {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }
    if let Err(err) = commit_staged_file(&staged, path) {
        let _ = fs::remove_file(&staged);
        return Err(err);
    }
    // Clean up any leftover legacy `<path>.tmp` from an interrupted earlier run.
    let _ = fs::remove_file(tmp_path(path));
    Ok(())
}

/// Maximum byte size allowed when reading small persistent text stores (4 MiB).
pub const MAX_TEXT_STORE_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum byte size allowed when reading playlist or queue files (16 MiB).
pub const MAX_PLAYLIST_BYTES: u64 = 16 * 1024 * 1024;

/// Reads at most `max_bytes` from `path` into a byte vector.
///
/// Uses `File::open(path)?.take(max_bytes.saturating_add(1))` so oversized regular files
/// or FIFOs cannot exhaust memory before failing. Returns [`std::io::ErrorKind::InvalidData`]
/// if the stream exceeds `max_bytes`.
pub fn read_bytes_capped(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let limit = max_bytes.saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes}-byte safety cap"),
        ));
    }
    Ok(bytes)
}

/// Reads at most `max_bytes` from `path` into a UTF-8 [`String`].
///
/// Uses [`read_bytes_capped`] so oversized files or FIFOs are rejected with
/// [`std::io::ErrorKind::InvalidData`] without unbounded allocation. Invalid UTF-8
/// also returns [`std::io::ErrorKind::InvalidData`].
pub fn read_to_string_capped(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let bytes = read_bytes_capped(path, max_bytes)?;
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Reads a text file (capped at [`MAX_TEXT_STORE_BYTES`]), returning `None` if absent/unreadable;
/// strips a UTF-8 BOM, lossy-decodes.
fn read_text(path: &Path) -> Option<String> {
    let bytes = read_bytes_capped(path, MAX_TEXT_STORE_BYTES).ok()?;
    let s = String::from_utf8_lossy(&bytes).into_owned();
    Some(s.strip_prefix('\u{feff}').map(str::to_owned).unwrap_or(s))
}

// ───────────────────────────── settings ─────────────────────────────

/// Well-known settings keys (all other keys are preserved untouched).
pub mod keys {
    /// Playback volume, `0.0..=1.0`.
    pub const VOLUME: &str = "volume";
    /// Muted flag (`true`/`false`).
    pub const MUTED: &str = "muted";
    /// Username in watch-parties.
    pub const USERNAME: &str = "username";
    /// Last host port.
    pub const LAST_HOST_PORT: &str = "last_host_port";
    /// Sidebar visible flag.
    pub const SIDEBAR_OPEN: &str = "sidebar_open";
    /// Hardware decode mode name.
    pub const HWDEC_MODE: &str = "hwdec_mode";
    /// Resume policy: `ask`, `always`, `never`.
    pub const RESUME_POLICY: &str = "resume_policy";
    /// Remember audio/subtitle choices etc. per file (`true`/`false`).
    pub const REMEMBER_PER_FILE: &str = "remember_per_file";
    /// Remember global settings (`true`/`false`).
    pub const REMEMBER_SETTINGS: &str = "remember_settings";
    /// Subtitle style blob (opaque string).
    pub const SUBTITLE_STYLE: &str = "subtitle_style";
    /// Equalizer blob (opaque string).
    pub const EQ: &str = "eq";
    /// ReplayGain loudness normalization mode (`"off"`, `"track"`, or `"album"`).
    pub const REPLAY_GAIN_MODE: &str = "replay_gain_mode";
    /// Comma-separated preferred audio ISO 639-1/639-2 language codes (e.g. `"jpn,ja,eng,en"`).
    pub const PREFERRED_AUDIO_LANGS: &str = "preferred_audio_langs";
    /// Comma-separated preferred subtitle ISO 639-1/639-2 language codes (e.g. `"eng,en"`).
    pub const PREFERRED_SUB_LANGS: &str = "preferred_sub_langs";
    /// Active keyboard shortcut preset identifier (`"syncverse"`, `"mpv"`, `"vlc"`, `"youtube"`, or `"custom"`).
    pub const KEYBIND_PRESET: &str = "keybind.preset";
    /// Key prefix for per-action keyboard shortcut overrides (`keybind.<action_key>=<combo|none>`).
    pub const KEYBIND_PREFIX: &str = "keybind.";
    /// Smart chapter skip policy (`"manual"`, `"auto"`, or `"off"`).
    pub const CHAPTER_SKIP_POLICY: &str = "chapter_skip_policy";
    /// Video scaling filter (`"bilinear"` or `"bicubic"`).
    pub const SCALING_FILTER: &str = "scaling_filter";
    /// Video deinterlace mode (`"off"` or `"bob"`).
    pub const DEINTERLACE_MODE: &str = "deinterlace_mode";
    /// Built-in 3D `.cube` LUT preset (`"none"`, `"warm_cinema"`, `"teal_orange"`, `"anime_vivid"`, or `"noir"`).
    pub const CUBE_LUT_PRESET: &str = "cube_lut_preset";
    /// Blend intensity for the active `.cube` LUT preset (`0.0..=1.0`).
    pub const CUBE_LUT_INTENSITY: &str = "cube_lut_intensity";
    /// Audio output downmix/spatialization mode (`"stereo"`, `"dialogue_boost"`, `"surround"`, or `"mono"`).
    pub const AUDIO_OUTPUT_MODE: &str = "audio_output_mode";
    /// Preserve the source media's native audio sample rate when supported by hardware (`true`/`false`).
    pub const PRESERVE_NATIVE_SAMPLE_RATE: &str = "preserve_native_sample_rate";
    /// Loudness normalization target (`"off"`, `"web"`, `"cinema"`, or `"broadcast"`).
    pub const LOUDNESS_TARGET: &str = "loudness_target";
    /// Stereo field width multiplier (`0.0..=2.0`, `1.0` = neutral).
    pub const STEREO_WIDTH: &str = "stereo_width";
    /// UI theme mode (`"dark"`, `"oled"`, or `"light"`).
    pub const THEME_MODE: &str = "theme_mode";
    /// UI accent color preset or hex string (empty = theme default).
    pub const ACCENT_COLOR: &str = "accent_color";
    /// UI zoom scaling factor (`0.75..=2.0`, `1.0` = 100%).
    pub const UI_ZOOM: &str = "ui_zoom";
    /// Automatically mute playback while the window is minimized (`true`/`false`).
    pub const MUTE_ON_MINIMIZE: &str = "mute_on_minimize";
    /// HDR tone-mapping operator (`"bt2390"`, `"aces"`, `"hable"`, `"reinhard"`, or `"none"`).
    pub const TONEMAP_OPERATOR: &str = "tonemap_operator";
    /// Target SDR white luminance in nits (`80.0..=400.0`, default `203.0`).
    pub const SDR_WHITE_NITS: &str = "sdr_white_nits";
}

/// Default ReplayGain normalization mode when [`keys::REPLAY_GAIN_MODE`] is unset or unrecognized.
pub const DEFAULT_REPLAY_GAIN_MODE: &str = "track";
/// Default HDR tone-mapping operator when [`keys::TONEMAP_OPERATOR`] is unset or unrecognized.
pub const DEFAULT_TONEMAP_OPERATOR: &str = "bt2390";
/// Default target SDR white luminance in nits when [`keys::SDR_WHITE_NITS`] is unset or invalid.
pub const DEFAULT_SDR_WHITE_NITS: f32 = 203.0;
/// Default preferred audio languages when [`keys::PREFERRED_AUDIO_LANGS`] is unset (empty = container default).
pub const DEFAULT_PREFERRED_AUDIO_LANGS: &str = "";
/// Default preferred subtitle languages when [`keys::PREFERRED_SUB_LANGS`] is unset.
pub const DEFAULT_PREFERRED_SUB_LANGS: &str = "eng,en";

/// Parses a comma-separated ISO 639-1/639-2 language preference list into normalized lowercase codes.
fn parse_lang_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|tok| tok.trim().to_ascii_lowercase())
        .filter(|tok| !tok.is_empty())
        .collect()
}

/// Versioned `key=value` settings with unknown-key preservation.
///
/// Keys keep their first-seen order; later duplicates overwrite earlier ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    version: u32,
    entries: Vec<(String, String)>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            entries: Vec::new(),
        }
    }
}

impl Settings {
    /// Parses settings text. Never fails: blank lines, `#` comments, lines without `=`
    /// or with an empty/garbage key are skipped; CRLF and a leading BOM are accepted.
    pub fn parse(text: &str) -> Self {
        let mut s = Self::default();
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        for line in text.lines() {
            let line = line.trim_end_matches('\r').trim_start();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let k = k.trim();
            if k.is_empty() || k.contains('\u{fffd}') || k.chars().any(char::is_control) {
                continue;
            }
            if k == "settings_version" {
                if let Ok(v) = v.trim().parse() {
                    s.version = v;
                }
                continue;
            }
            s.set(k, v.trim());
        }
        s
    }

    /// Serialises to text: `settings_version=N` first, then entries in order.
    pub fn to_text(&self) -> String {
        let mut out = format!("settings_version={}\n", self.version.max(SETTINGS_VERSION));
        for (k, v) in &self.entries {
            out.push_str(k);
            out.push('=');
            // Values cannot contain line breaks in this format.
            out.push_str(&v.replace(['\n', '\r'], " "));
            out.push('\n');
        }
        out
    }

    /// Loads settings from `path`; a missing or garbage file yields defaults.
    pub fn load(path: &Path) -> Self {
        read_text(path).map(|t| Self::parse(&t)).unwrap_or_default()
    }

    /// Saves atomically to `path`.
    pub fn save(&self, path: &Path) -> Result<(), UserDataError> {
        atomic_write(path, self.to_text().as_bytes())
    }

    /// File format version found when parsing (may exceed [`SETTINGS_VERSION`]).
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Raw string value.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// Sets a value (insert or overwrite in place).
    pub fn set(&mut self, key: &str, value: impl Into<String>) {
        let value = value.into();
        match self.entries.iter_mut().find(|(k, _)| k == key) {
            Some(e) => e.1 = value,
            None => self.entries.push((key.to_owned(), value)),
        }
    }

    /// Removes a key, returning whether it existed.
    pub fn remove(&mut self, key: &str) -> bool {
        let n = self.entries.len();
        self.entries.retain(|(k, _)| k != key);
        n != self.entries.len()
    }

    /// Boolean value (`true/false/1/0/yes/no/on/off`), `None` if absent or malformed.
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        match self.get(key)?.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        }
    }

    /// Sets a boolean.
    pub fn set_bool(&mut self, key: &str, v: bool) {
        self.set(key, if v { "true" } else { "false" });
    }

    /// Unsigned integer value.
    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.get(key)?.parse().ok()
    }

    /// Finite float value.
    pub fn get_f32(&self, key: &str) -> Option<f32> {
        self.get(key)?.parse().ok().filter(|f: &f32| f.is_finite())
    }

    /// Iterates all `(key, value)` pairs in order (including unknown keys).
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Returns the normalized ReplayGain mode (`"off"`, `"track"`, or `"album"`),
    /// defaulting to `"track"` when unset or unrecognized.
    pub fn replay_gain_mode(&self) -> &'static str {
        match self
            .get(keys::REPLAY_GAIN_MODE)
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("off") => "off",
            Some("album") => "album",
            Some("track") => "track",
            _ => DEFAULT_REPLAY_GAIN_MODE,
        }
    }

    /// Sets the ReplayGain mode (`"off"`, `"track"`, or `"album"`), normalizing invalid values to `"track"`.
    pub fn set_replay_gain_mode(&mut self, mode: &str) {
        let normalized = match mode.trim().to_ascii_lowercase().as_str() {
            "off" => "off",
            "album" => "album",
            _ => DEFAULT_REPLAY_GAIN_MODE,
        };
        self.set(keys::REPLAY_GAIN_MODE, normalized);
    }

    /// Returns the ordered list of preferred audio ISO 639-1/639-2 language codes
    /// (default: empty when [`keys::PREFERRED_AUDIO_LANGS`] is unset).
    pub fn preferred_audio_langs(&self) -> Vec<String> {
        let raw = self
            .get(keys::PREFERRED_AUDIO_LANGS)
            .unwrap_or(DEFAULT_PREFERRED_AUDIO_LANGS);
        parse_lang_list(raw)
    }

    /// Sets [`keys::PREFERRED_AUDIO_LANGS`] from a comma-separated list of ISO 639-1/639-2 codes
    /// (e.g. `"jpn,ja,eng,en"`).
    pub fn set_preferred_audio_langs(&mut self, langs: &str) {
        let normalized = parse_lang_list(langs).join(",");
        self.set(keys::PREFERRED_AUDIO_LANGS, normalized);
    }

    /// Returns the ordered list of preferred subtitle ISO 639-1/639-2 language codes
    /// (default: `["eng", "en"]` when [`keys::PREFERRED_SUB_LANGS`] is unset).
    pub fn preferred_sub_langs(&self) -> Vec<String> {
        let raw = self
            .get(keys::PREFERRED_SUB_LANGS)
            .unwrap_or(DEFAULT_PREFERRED_SUB_LANGS);
        parse_lang_list(raw)
    }

    /// Sets [`keys::PREFERRED_SUB_LANGS`] from a comma-separated list of ISO 639-1/639-2 codes
    /// (e.g. `"eng,en"`).
    pub fn set_preferred_sub_langs(&mut self, langs: &str) {
        let normalized = parse_lang_list(langs).join(",");
        self.set(keys::PREFERRED_SUB_LANGS, normalized);
    }

    /// Loads [`KeyBindings`] from `keybind.preset` and `keybind.<action>` entries.
    ///
    /// Missing or malformed entries fall back safely to the selected preset (or
    /// [`KeybindPreset::SyncverseDefault`] when unset). A value of `"none"` unbinds
    /// that action.
    pub fn load_keybindings(&self) -> KeyBindings {
        let mut kb = self
            .get(keys::KEYBIND_PRESET)
            .and_then(KeybindPreset::from_id)
            .map(KeyBindings::from_preset)
            .unwrap_or_default();

        for &action in KeyAction::ALL {
            let key = format!("{}{}", keys::KEYBIND_PREFIX, action.config_key());
            if let Some(raw) = self.get(&key) {
                let val = raw.trim();
                if val.eq_ignore_ascii_case("none") {
                    kb.unbind(action);
                } else if let Some(combo) = KeyCombo::parse(val) {
                    let _ = kb.rebind(action, combo);
                }
            }
        }

        kb
    }

    /// Persists [`KeyBindings`] into `settings.conf` using `keybind.preset=<id>` and
    /// `keybind.<action_key>=<combo|none>` without disturbing any unrelated settings keys.
    pub fn save_keybindings(&mut self, bindings: &KeyBindings) {
        if let Some(preset) = bindings.preset() {
            self.set(keys::KEYBIND_PRESET, preset.id());
            for &action in KeyAction::ALL {
                let key = format!("{}{}", keys::KEYBIND_PREFIX, action.config_key());
                self.remove(&key);
            }
        } else {
            self.set(keys::KEYBIND_PRESET, "custom");
            for &action in KeyAction::ALL {
                let key = format!("{}{}", keys::KEYBIND_PREFIX, action.config_key());
                match bindings.binding_for(action) {
                    Some(combo) => self.set(&key, combo.to_string()),
                    None => self.set(&key, "none"),
                }
            }
        }
    }

    /// Returns the video scaling filter (`"bilinear"` or `"bicubic"`), defaulting to `"bilinear"`.
    pub fn scaling_filter(&self) -> &'static str {
        match self
            .get(keys::SCALING_FILTER)
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("bicubic") => "bicubic",
            _ => "bilinear",
        }
    }

    /// Sets the video scaling filter (`"bilinear"` or `"bicubic"`), normalizing invalid values to `"bilinear"`.
    pub fn set_scaling_filter(&mut self, filter: &str) {
        let normalized = match filter.trim().to_ascii_lowercase().as_str() {
            "bicubic" => "bicubic",
            _ => "bilinear",
        };
        self.set(keys::SCALING_FILTER, normalized);
    }

    /// Returns the video deinterlace mode (`"off"` or `"bob"`), defaulting to `"off"`.
    pub fn deinterlace_mode(&self) -> &'static str {
        match self
            .get(keys::DEINTERLACE_MODE)
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("bob") => "bob",
            _ => "off",
        }
    }

    /// Sets the video deinterlace mode (`"off"` or `"bob"`), normalizing invalid values to `"off"`.
    pub fn set_deinterlace_mode(&mut self, mode: &str) {
        let normalized = match mode.trim().to_ascii_lowercase().as_str() {
            "bob" => "bob",
            _ => "off",
        };
        self.set(keys::DEINTERLACE_MODE, normalized);
    }

    /// Returns the active 3D `.cube` LUT preset (`"none"`, `"warm_cinema"`, `"teal_orange"`,
    /// `"anime_vivid"`, or `"noir"`), defaulting to `"none"`.
    pub fn cube_lut_preset(&self) -> &'static str {
        match self
            .get(keys::CUBE_LUT_PRESET)
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("warm_cinema") => "warm_cinema",
            Some("teal_orange") => "teal_orange",
            Some("anime_vivid") => "anime_vivid",
            Some("noir") => "noir",
            _ => "none",
        }
    }

    /// Sets the active 3D `.cube` LUT preset, normalizing unrecognized values to `"none"`.
    pub fn set_cube_lut_preset(&mut self, preset: &str) {
        let normalized = match preset.trim().to_ascii_lowercase().as_str() {
            "warm_cinema" => "warm_cinema",
            "teal_orange" => "teal_orange",
            "anime_vivid" => "anime_vivid",
            "noir" => "noir",
            _ => "none",
        };
        self.set(keys::CUBE_LUT_PRESET, normalized);
    }

    /// Returns the `.cube` LUT blend intensity clamped to `0.0..=1.0`, defaulting to `1.0`.
    pub fn cube_lut_intensity(&self) -> f32 {
        self.get_f32(keys::CUBE_LUT_INTENSITY)
            .map(|v| v.clamp(0.0, 1.0))
            .unwrap_or(1.0)
    }

    /// Sets the `.cube` LUT blend intensity, clamping finite values to `0.0..=1.0` and
    /// falling back to `1.0` for non-finite inputs.
    pub fn set_cube_lut_intensity(&mut self, intensity: f32) {
        let v = if intensity.is_finite() {
            intensity.clamp(0.0, 1.0)
        } else {
            1.0
        };
        self.set(keys::CUBE_LUT_INTENSITY, format!("{v:.3}"));
    }

    /// Returns the audio output mode (`"stereo"`, `"dialogue_boost"`, `"surround"`, or `"mono"`),
    /// defaulting to `"stereo"`.
    pub fn audio_output_mode(&self) -> &'static str {
        match self
            .get(keys::AUDIO_OUTPUT_MODE)
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("dialogue_boost") => "dialogue_boost",
            Some("surround") => "surround",
            Some("mono") => "mono",
            _ => "stereo",
        }
    }

    /// Sets the audio output mode, normalizing unrecognized values to `"stereo"`.
    pub fn set_audio_output_mode(&mut self, mode: &str) {
        let normalized = match mode.trim().to_ascii_lowercase().as_str() {
            "dialogue_boost" => "dialogue_boost",
            "surround" => "surround",
            "mono" => "mono",
            _ => "stereo",
        };
        self.set(keys::AUDIO_OUTPUT_MODE, normalized);
    }

    /// Returns whether preserving the source media's native audio sample rate is enabled
    /// (default: `false`).
    pub fn preserve_native_sample_rate(&self) -> bool {
        self.get_bool(keys::PRESERVE_NATIVE_SAMPLE_RATE)
            .unwrap_or(false)
    }

    /// Sets whether to preserve the source media's native audio sample rate.
    pub fn set_preserve_native_sample_rate(&mut self, preserve: bool) {
        self.set_bool(keys::PRESERVE_NATIVE_SAMPLE_RATE, preserve);
    }

    /// Returns the loudness normalization target (`"off"`, `"web"`, `"cinema"`, or `"broadcast"`),
    /// defaulting to `"off"`.
    pub fn loudness_target(&self) -> &'static str {
        match self
            .get(keys::LOUDNESS_TARGET)
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("web") => "web",
            Some("cinema") => "cinema",
            Some("broadcast") => "broadcast",
            _ => "off",
        }
    }

    /// Sets the loudness normalization target, normalizing unrecognized values to `"off"`.
    pub fn set_loudness_target(&mut self, target: &str) {
        let normalized = match target.trim().to_ascii_lowercase().as_str() {
            "web" => "web",
            "cinema" => "cinema",
            "broadcast" => "broadcast",
            _ => "off",
        };
        self.set(keys::LOUDNESS_TARGET, normalized);
    }

    /// Returns the stereo width multiplier clamped to `0.0..=2.0`, defaulting to `1.0`.
    pub fn stereo_width(&self) -> f32 {
        self.get_f32(keys::STEREO_WIDTH)
            .map(|v| v.clamp(0.0, 2.0))
            .unwrap_or(1.0)
    }

    /// Sets the stereo width multiplier, clamping finite values to `0.0..=2.0` and falling back
    /// to `1.0` for non-finite inputs.
    pub fn set_stereo_width(&mut self, width: f32) {
        let v = if width.is_finite() {
            width.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.set(keys::STEREO_WIDTH, format!("{v:.3}"));
    }

    /// Returns the UI theme mode (`"dark"`, `"oled"`, or `"light"`), defaulting to `"dark"`.
    pub fn theme_mode(&self) -> &'static str {
        match self
            .get(keys::THEME_MODE)
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("oled") => "oled",
            Some("light") => "light",
            _ => "dark",
        }
    }

    /// Sets the UI theme mode, normalizing unrecognized values to `"dark"`.
    pub fn set_theme_mode(&mut self, mode: &str) {
        let normalized = match mode.trim().to_ascii_lowercase().as_str() {
            "oled" => "oled",
            "light" => "light",
            _ => "dark",
        };
        self.set(keys::THEME_MODE, normalized);
    }

    /// Returns the configured UI accent color string (empty string means theme default).
    pub fn accent_color(&self) -> &str {
        self.get(keys::ACCENT_COLOR).unwrap_or("")
    }

    /// Sets the UI accent color string, trimming surrounding whitespace and stripping control characters.
    pub fn set_accent_color(&mut self, color: &str) {
        let clean: String = color
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .to_string();
        self.set(keys::ACCENT_COLOR, clean);
    }

    /// Returns the UI zoom factor clamped to `0.75..=2.0`, defaulting to `1.0`.
    pub fn ui_zoom(&self) -> f32 {
        self.get_f32(keys::UI_ZOOM)
            .map(|v| v.clamp(0.75, 2.0))
            .unwrap_or(1.0)
    }

    /// Sets the UI zoom factor, clamping finite values to `0.75..=2.0` and falling back
    /// to `1.0` for non-finite inputs.
    pub fn set_ui_zoom(&mut self, zoom: f32) {
        let v = if zoom.is_finite() {
            zoom.clamp(0.75, 2.0)
        } else {
            1.0
        };
        self.set(keys::UI_ZOOM, format!("{v:.3}"));
    }

    /// Returns whether playback should automatically mute while the window is minimized
    /// (default: `false`).
    pub fn mute_on_minimize(&self) -> bool {
        self.get_bool(keys::MUTE_ON_MINIMIZE).unwrap_or(false)
    }

    /// Sets whether playback should automatically mute while the window is minimized.
    pub fn set_mute_on_minimize(&mut self, mute: bool) {
        self.set_bool(keys::MUTE_ON_MINIMIZE, mute);
    }

    /// Returns the HDR tone-mapping operator (`"bt2390"`, `"aces"`, `"hable"`, `"reinhard"`,
    /// or `"none"`), defaulting to `"bt2390"`.
    pub fn tonemap_operator(&self) -> &'static str {
        match self
            .get(keys::TONEMAP_OPERATOR)
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("aces") => "aces",
            Some("hable") => "hable",
            Some("reinhard") => "reinhard",
            Some("none") => "none",
            _ => DEFAULT_TONEMAP_OPERATOR,
        }
    }

    /// Sets the HDR tone-mapping operator, normalizing unrecognized values to `"bt2390"`.
    pub fn set_tonemap_operator(&mut self, operator: &str) {
        let normalized = match operator.trim().to_ascii_lowercase().as_str() {
            "aces" => "aces",
            "hable" => "hable",
            "reinhard" => "reinhard",
            "none" => "none",
            _ => DEFAULT_TONEMAP_OPERATOR,
        };
        self.set(keys::TONEMAP_OPERATOR, normalized);
    }

    /// Returns the target SDR white luminance in nits clamped to `80.0..=400.0`,
    /// defaulting to `203.0`.
    pub fn sdr_white_nits(&self) -> f32 {
        self.get_f32(keys::SDR_WHITE_NITS)
            .map(|v| v.clamp(80.0, 400.0))
            .unwrap_or(DEFAULT_SDR_WHITE_NITS)
    }

    /// Sets the target SDR white luminance in nits, clamping finite values to `80.0..=400.0`
    /// and falling back to `203.0` for non-finite inputs.
    pub fn set_sdr_white_nits(&mut self, nits: f32) {
        let v = if nits.is_finite() {
            nits.clamp(80.0, 400.0)
        } else {
            DEFAULT_SDR_WHITE_NITS
        };
        self.set(keys::SDR_WHITE_NITS, format!("{v:.1}"));
    }
}

// ───────────────────────────── file key ─────────────────────────────

/// Content-based file identity: size + CRC32 of first and last 64 KiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileKey {
    /// File length in bytes.
    pub size: u64,
    /// CRC32 of the first `min(size, 64 KiB)` bytes.
    pub head_crc: u32,
    /// CRC32 of the last `min(size, 64 KiB)` bytes.
    pub tail_crc: u32,
}

impl FileKey {
    /// Computes the key of a file, reading at most 128 KiB.
    pub fn from_path(path: &Path) -> Result<Self, UserDataError> {
        let mut f = File::open(path).map_err(io_err("open", path))?;
        let size = f.metadata().map_err(io_err("stat", path))?.len();
        let n = size.min(FILE_KEY_SAMPLE) as usize;
        let mut buf = vec![0u8; n];
        f.read_exact(&mut buf).map_err(io_err("read", path))?;
        let head_crc = Crc32::digest(&buf);
        f.seek(SeekFrom::Start(size - n as u64))
            .map_err(io_err("seek", path))?;
        f.read_exact(&mut buf).map_err(io_err("read", path))?;
        let tail_crc = Crc32::digest(&buf);
        Ok(Self {
            size,
            head_crc,
            tail_crc,
        })
    }

    /// Canonical text form `size-head-tail` (decimal size, 8 hex digits each).
    pub fn to_text(&self) -> String {
        format!("{}-{:08x}-{:08x}", self.size, self.head_crc, self.tail_crc)
    }

    /// Parses [`FileKey::to_text`] output.
    pub fn parse(s: &str) -> Option<Self> {
        let mut it = s.split('-');
        let size = it.next()?.parse().ok()?;
        let head_crc = u32::from_str_radix(it.next()?, 16).ok()?;
        let tail_crc = u32::from_str_radix(it.next()?, 16).ok()?;
        if it.next().is_some() {
            return None;
        }
        Some(Self {
            size,
            head_crc,
            tail_crc,
        })
    }
}

// ──────────────────────────── resume store ────────────────────────────

/// Per-file remembered state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeEntry {
    /// File identity.
    pub key: FileKey,
    /// Last playback position (ms); `0` when finished/cleared.
    pub pos_ms: u64,
    /// Media duration (ms), `0` if unknown.
    pub dur_ms: u64,
    /// Selected audio track index, `-1` = default/unset.
    pub audio: i32,
    /// Selected subtitle track index, `-1` = default/unset, `-2` = off.
    pub sub: i32,
    /// Audio delay (ms, signed).
    pub audio_delay_ms: i64,
    /// Subtitle delay (ms, signed).
    pub sub_delay_ms: i64,
    /// Aspect override label (`auto`, `16:9`, ...); whitespace is replaced by `_` on save.
    pub aspect: String,
    /// Unix seconds of last update.
    pub updated: u64,
    /// Optional last-known filesystem path (backward-compatible 10th TSV column for "Continue Watching").
    pub last_path: Option<String>,
}

impl ResumeEntry {
    /// New entry with defaults (no tracks chosen, `auto` aspect, position 0).
    pub fn new(key: FileKey) -> Self {
        Self {
            key,
            pos_ms: 0,
            dur_ms: 0,
            audio: -1,
            sub: -1,
            audio_delay_ms: 0,
            sub_delay_ms: 0,
            aspect: "auto".into(),
            updated: 0,
            last_path: None,
        }
    }

    fn to_line(&self) -> String {
        let aspect: String = self
            .aspect
            .chars()
            .map(|c| {
                if c.is_whitespace() || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        let aspect = if aspect.is_empty() {
            "auto".into()
        } else {
            aspect
        };
        let sanitized_path = self
            .last_path
            .as_deref()
            .map(|p| {
                p.chars()
                    .filter(|&c| c != '\t' && c != '\r' && c != '\n')
                    .collect::<String>()
            })
            .filter(|p| !p.is_empty());
        match sanitized_path {
            Some(path) => format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                self.key.to_text(),
                self.pos_ms,
                self.dur_ms,
                self.audio,
                self.sub,
                self.audio_delay_ms,
                self.sub_delay_ms,
                aspect,
                self.updated,
                path
            ),
            None => format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                self.key.to_text(),
                self.pos_ms,
                self.dur_ms,
                self.audio,
                self.sub,
                self.audio_delay_ms,
                self.sub_delay_ms,
                aspect,
                self.updated
            ),
        }
    }

    fn from_line(line: &str) -> Option<Self> {
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 9 {
            return None;
        }
        let last_path = f
            .get(9)
            .copied()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        Some(Self {
            key: FileKey::parse(f[0])?,
            pos_ms: f[1].parse().ok()?,
            dur_ms: f[2].parse().ok()?,
            audio: f[3].parse().ok()?,
            sub: f[4].parse().ok()?,
            audio_delay_ms: f[5].parse().ok()?,
            sub_delay_ms: f[6].parse().ok()?,
            aspect: f[7].to_owned(),
            updated: f[8].parse().ok()?,
            last_path,
        })
    }
}

/// LRU store of [`ResumeEntry`] (most recently used first, at most [`RESUME_CAPACITY`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResumeStore {
    entries: Vec<ResumeEntry>,
}

impl ResumeStore {
    /// Empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses store text (`resume.tsv`); malformed lines, BOM and CRLF are tolerated.
    /// Duplicate keys keep the first (most recent) occurrence.
    pub fn parse(text: &str) -> Self {
        let mut s = Self::new();
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(e) = ResumeEntry::from_line(line) {
                if !s.entries.iter().any(|x| x.key == e.key) && s.entries.len() < RESUME_CAPACITY {
                    s.entries.push(e);
                }
            }
        }
        s
    }

    /// Serialises, most recent first.
    pub fn to_text(&self) -> String {
        let mut out = String::from("# syncverse resume v1\n");
        for e in &self.entries {
            out.push_str(&e.to_line());
            out.push('\n');
        }
        out
    }

    /// Loads from disk; missing/garbage ⇒ empty.
    pub fn load(path: &Path) -> Self {
        read_text(path).map(|t| Self::parse(&t)).unwrap_or_default()
    }

    /// Saves atomically.
    pub fn save(&self, path: &Path) -> Result<(), UserDataError> {
        atomic_write(path, self.to_text().as_bytes())
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up an entry without changing recency.
    pub fn get(&self, key: &FileKey) -> Option<&ResumeEntry> {
        self.entries.iter().find(|e| &e.key == key)
    }

    /// Inserts/replaces an entry as most recent; evicts the least recent beyond capacity.
    pub fn put(&mut self, entry: ResumeEntry) {
        self.entries.retain(|e| e.key != entry.key);
        self.entries.insert(0, entry);
        self.entries.truncate(RESUME_CAPACITY);
    }

    /// Removes an entry, returning it.
    pub fn remove(&mut self, key: &FileKey) -> Option<ResumeEntry> {
        let i = self.entries.iter().position(|e| &e.key == key)?;
        Some(self.entries.remove(i))
    }

    /// Iterates entries, most recent first.
    pub fn iter(&self) -> impl Iterator<Item = &ResumeEntry> {
        self.entries.iter()
    }

    /// Returns up to `limit` unfinished entries eligible for "Continue Watching"
    /// (`pos_ms >= 30_000 && pos_ms + 60_000 <= dur_ms`), sorted by `updated` descending.
    pub fn continue_watching(&self, limit: usize) -> Vec<ResumeEntry> {
        if limit == 0 {
            return Vec::new();
        }
        let mut items: Vec<ResumeEntry> = self
            .entries
            .iter()
            .filter(|e| e.pos_ms >= 30_000 && e.pos_ms.saturating_add(60_000) <= e.dur_ms)
            .cloned()
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.updated));
        items.truncate(limit);
        items
    }
}

// ────────────────────────── media profile store ──────────────────────────

fn sanitize_tsv_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && *c != '\t')
        .collect::<String>()
        .trim()
        .to_string()
}

fn sanitize_aspect_mode(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_whitespace() || c.is_control() || c == '\t' {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() {
        "auto".to_string()
    } else {
        cleaned
    }
}

fn sanitize_profile_speed(speed: f32) -> f32 {
    if speed.is_finite() {
        speed.clamp(0.25, 4.0)
    } else {
        1.0
    }
}

/// Per-media remembered playback profile (tracks, delays, speed, aspect mode).
#[derive(Debug, Clone, PartialEq)]
pub struct MediaProfile {
    /// Selected audio stream index (`None` = container default).
    pub audio_track_index: Option<usize>,
    /// Selected subtitle stream index (`None` = default/off).
    pub subtitle_track_index: Option<usize>,
    /// Audio delay in milliseconds (signed).
    pub audio_delay_ms: i64,
    /// Subtitle delay in milliseconds (signed).
    pub subtitle_delay_ms: i64,
    /// Playback speed multiplier (`0.25..=4.0`, default `1.0`).
    pub speed: f32,
    /// Aspect ratio override label (e.g. `"auto"`, `"16:9"`, `"21:9"`).
    pub aspect_mode: String,
    /// Unix epoch timestamp in seconds when this profile was last updated.
    pub updated_epoch_secs: u64,
}

impl Default for MediaProfile {
    fn default() -> Self {
        Self {
            audio_track_index: None,
            subtitle_track_index: None,
            audio_delay_ms: 0,
            subtitle_delay_ms: 0,
            speed: 1.0,
            aspect_mode: "auto".to_string(),
            updated_epoch_secs: 0,
        }
    }
}

impl MediaProfile {
    fn to_tsv_line(&self, key: &str) -> Option<String> {
        let safe_key = sanitize_tsv_token(key);
        if safe_key.is_empty() {
            return None;
        }
        let audio = self
            .audio_track_index
            .map(|i| i.to_string())
            .unwrap_or_else(|| "-1".to_string());
        let sub = self
            .subtitle_track_index
            .map(|i| i.to_string())
            .unwrap_or_else(|| "-1".to_string());
        let speed = sanitize_profile_speed(self.speed);
        let aspect = sanitize_aspect_mode(&self.aspect_mode);
        Some(format!(
            "{safe_key}\t{audio}\t{sub}\t{}\t{}\t{speed:.3}\t{aspect}\t{}",
            self.audio_delay_ms, self.subtitle_delay_ms, self.updated_epoch_secs
        ))
    }

    fn from_tsv_line(line: &str) -> Option<(String, Self)> {
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 8 {
            return None;
        }
        let key = sanitize_tsv_token(fields[0]);
        if key.is_empty() {
            return None;
        }
        let parse_opt_idx = |s: &str| -> Option<Option<usize>> {
            let v: i64 = s.parse().ok()?;
            if v < 0 {
                Some(None)
            } else {
                Some(usize::try_from(v).ok())
            }
        };
        let audio_track_index = parse_opt_idx(fields[1])?;
        let subtitle_track_index = parse_opt_idx(fields[2])?;
        let audio_delay_ms: i64 = fields[3].parse().ok()?;
        let subtitle_delay_ms: i64 = fields[4].parse().ok()?;
        let speed = sanitize_profile_speed(fields[5].parse().ok()?);
        let aspect_mode = sanitize_aspect_mode(fields[6]);
        let updated_epoch_secs: u64 = fields[7].parse().ok()?;
        Some((
            key,
            Self {
                audio_track_index,
                subtitle_track_index,
                audio_delay_ms,
                subtitle_delay_ms,
                speed,
                aspect_mode,
                updated_epoch_secs,
            },
        ))
    }
}

/// Bounded LRU store (max [`MEDIA_PROFILE_CAPACITY`] entries) of per-media [`MediaProfile`]
/// records persisted atomically as TSV (`media_profiles.tsv`) with a 4 MiB read cap.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaProfileStore {
    entries: Vec<(String, MediaProfile)>,
}

impl MediaProfileStore {
    /// Creates an empty [`MediaProfileStore`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of stored media profiles.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no media profiles are stored.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up a profile by key without altering LRU recency.
    pub fn get(&self, key: &str) -> Option<&MediaProfile> {
        let safe_key = sanitize_tsv_token(key);
        self.entries
            .iter()
            .find(|(k, _)| k == &safe_key)
            .map(|(_, p)| p)
    }

    /// Inserts or replaces a profile as most recently used, evicting the oldest entry
    /// beyond [`MEDIA_PROFILE_CAPACITY`]. Empty keys are ignored.
    pub fn put(&mut self, key: impl Into<String>, mut profile: MediaProfile) {
        let raw_key = key.into();
        let safe_key = sanitize_tsv_token(&raw_key);
        if safe_key.is_empty() {
            return;
        }
        profile.speed = sanitize_profile_speed(profile.speed);
        profile.aspect_mode = sanitize_aspect_mode(&profile.aspect_mode);
        self.entries.retain(|(k, _)| k != &safe_key);
        self.entries.insert(0, (safe_key, profile));
        self.entries.truncate(MEDIA_PROFILE_CAPACITY);
    }

    /// Removes a profile by key, returning it if present.
    pub fn remove(&mut self, key: &str) -> Option<MediaProfile> {
        let safe_key = sanitize_tsv_token(key);
        let idx = self.entries.iter().position(|(k, _)| k == &safe_key)?;
        Some(self.entries.remove(idx).1)
    }

    /// Iterates `(key, profile)` entries in most-recently-used order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &MediaProfile)> {
        self.entries.iter().map(|(k, p)| (k.as_str(), p))
    }

    /// Parses TSV text into a [`MediaProfileStore`]. Tolerates UTF-8 BOM, CRLF, blank lines,
    /// comments, and malformed rows. Duplicate keys keep the first (most recent) entry.
    pub fn parse(text: &str) -> Self {
        let mut store = Self::new();
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((key, profile)) = MediaProfile::from_tsv_line(line) {
                if store.entries.len() < MEDIA_PROFILE_CAPACITY
                    && !store.entries.iter().any(|(k, _)| k == &key)
                {
                    store.entries.push((key, profile));
                }
            }
        }
        store
    }

    /// Serializes stored profiles to TSV text (most recent first).
    pub fn to_text(&self) -> String {
        let mut out = String::from("# syncverse media_profiles v1\n");
        for (key, profile) in &self.entries {
            if let Some(line) = profile.to_tsv_line(key) {
                out.push_str(&line);
                out.push('\n');
            }
        }
        out
    }

    /// Loads profiles from `path` (capped at [`MAX_TEXT_STORE_BYTES`] = 4 MiB).
    /// Returns an empty store if the file is absent, oversized, or unreadable.
    pub fn load(path: &Path) -> Self {
        read_text(path).map(|t| Self::parse(&t)).unwrap_or_default()
    }

    /// Persists profiles atomically to `path` via [`atomic_write`].
    pub fn save(&self, path: &Path) -> Result<(), UserDataError> {
        atomic_write(path, self.to_text().as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirs_prefer_xdg() {
        let d = UserDirs::from_lookup(|k| match k {
            "XDG_CONFIG_HOME" => Some("/c".into()),
            "XDG_STATE_HOME" => Some("/s".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            d.settings_path(),
            PathBuf::from("/c/syncverse/settings.conf")
        );
        assert_eq!(d.resume_path(), PathBuf::from("/s/syncverse/resume.tsv"));
    }

    #[test]
    fn dirs_fallback_home() {
        let d = UserDirs::from_lookup(|k| (k == "HOME").then(|| "/h".into())).unwrap();
        assert_eq!(d.config, PathBuf::from("/h/.config/syncverse"));
        assert_eq!(d.state, PathBuf::from("/h/.local/state/syncverse"));
        assert!(UserDirs::from_lookup(|_| None).is_err());
    }

    #[test]
    fn replay_gain_mode_default_and_roundtrip() {
        let mut s = Settings::default();
        assert_eq!(s.replay_gain_mode(), "track");

        s.set_replay_gain_mode("off");
        assert_eq!(s.get(keys::REPLAY_GAIN_MODE), Some("off"));
        assert_eq!(s.replay_gain_mode(), "off");

        s.set_replay_gain_mode("album");
        let parsed = Settings::parse(&s.to_text());
        assert_eq!(parsed.replay_gain_mode(), "album");

        s.set(keys::REPLAY_GAIN_MODE, "invalid_value");
        assert_eq!(s.replay_gain_mode(), "track");
    }

    #[test]
    fn dirs_windows_env_resolution_and_empty_var_fallbacks() {
        // Normal Windows environment: %APPDATA% for config, %LOCALAPPDATA% for state.
        let win = UserDirs::from_lookup(|k| match k {
            "APPDATA" => Some("C:\\Users\\Alice\\AppData\\Roaming".into()),
            "LOCALAPPDATA" => Some("C:\\Users\\Alice\\AppData\\Local".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            win.config,
            PathBuf::from("C:\\Users\\Alice\\AppData\\Roaming").join("syncverse")
        );
        assert_eq!(
            win.state,
            PathBuf::from("C:\\Users\\Alice\\AppData\\Local").join("syncverse")
        );

        // Empty / whitespace APPDATA & LOCALAPPDATA must fall back cleanly to USERPROFILE.
        let fallback = UserDirs::from_lookup(|k| match k {
            "APPDATA" => Some("".into()),
            "LOCALAPPDATA" => Some("   ".into()),
            "USERPROFILE" => Some("C:\\Users\\Bob".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            fallback.config,
            PathBuf::from("C:\\Users\\Bob")
                .join("AppData")
                .join("Roaming")
                .join("syncverse")
        );
        assert_eq!(
            fallback.state,
            PathBuf::from("C:\\Users\\Bob")
                .join("AppData")
                .join("Local")
                .join("syncverse")
        );

        // Missing APPDATA/LOCALAPPDATA/USERPROFILE falls back to HOMEDRIVE + HOMEPATH.
        let drive_fallback = UserDirs::from_lookup(|k| match k {
            "HOMEDRIVE" => Some("D:".into()),
            "HOMEPATH" => Some("\\Users\\Carol".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(
            drive_fallback.config,
            PathBuf::from("D:\\Users\\Carol")
                .join("AppData")
                .join("Roaming")
                .join("syncverse")
        );
        assert_eq!(
            drive_fallback.state,
            PathBuf::from("D:\\Users\\Carol")
                .join("AppData")
                .join("Local")
                .join("syncverse")
        );

        // All whitespace/empty env vars -> NoDirectory.
        assert!(matches!(
            UserDirs::from_lookup(|k| match k {
                "APPDATA" | "LOCALAPPDATA" | "USERPROFILE" | "HOME" => Some("  ".into()),
                _ => None,
            }),
            Err(UserDataError::NoDirectory)
        ));
    }

    #[test]
    fn swap_with_backup_replaces_existing_and_preserves_on_missing_src() {
        let dir = std::env::temp_dir().join(format!(
            "sv_ud_swap_{}_{}",
            std::process::id(),
            TMP_NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let dst = dir.join("settings.conf");
        let src1 = dir.join("stage1.tmp");
        fs::write(&src1, b"v1").unwrap();

        // Fresh destination (does not exist yet).
        swap_with_backup(&src1, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"v1");
        assert!(!src1.exists());

        // Overwrite existing destination via backup-swap; no .bak files left behind.
        let src2 = dir.join("stage2.tmp");
        fs::write(&src2, b"v2-updated").unwrap();
        swap_with_backup(&src2, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"v2-updated");
        assert!(!src2.exists());
        let leftover_bak = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|e| e.file_name().to_string_lossy().ends_with(".bak"));
        assert!(!leftover_bak, "backup file must be removed after swap");

        // Missing source must return error and leave existing destination untouched.
        let missing = dir.join("does_not_exist.tmp");
        assert!(matches!(
            swap_with_backup(&missing, &dst),
            Err(UserDataError::Io { .. })
        ));
        assert_eq!(fs::read(&dst).unwrap(), b"v2-updated");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_overwrites_repeatedly_with_unique_tmp_names() {
        let dir = std::env::temp_dir().join(format!(
            "sv_ud_repeat_{}_{}",
            std::process::id(),
            TMP_NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let p = dir.join("state.tsv");
        for i in 0..8u32 {
            let body = format!("revision={i}\n");
            atomic_write(&p, body.as_bytes()).unwrap();
            assert_eq!(fs::read_to_string(&p).unwrap(), body);
        }

        // Verify no orphan .tmp or .bak files remain.
        let orphans: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.ends_with(".tmp") || n.ends_with(".bak")
            })
            .collect();
        assert!(orphans.is_empty(), "unexpected orphan files: {orphans:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preferred_language_settings_defaults_and_roundtrip() {
        let mut s = Settings::default();
        assert!(s.preferred_audio_langs().is_empty());
        assert_eq!(s.preferred_sub_langs(), vec!["eng", "en"]);

        s.set_preferred_audio_langs(" JPN , ja, , ENG ");
        s.set_preferred_sub_langs("en, eng, fr");
        assert_eq!(s.preferred_audio_langs(), vec!["jpn", "ja", "eng"]);
        assert_eq!(s.preferred_sub_langs(), vec!["en", "eng", "fr"]);

        let reparsed = Settings::parse(&s.to_text());
        assert_eq!(reparsed.preferred_audio_langs(), vec!["jpn", "ja", "eng"]);
        assert_eq!(reparsed.preferred_sub_langs(), vec!["en", "eng", "fr"]);
    }

    #[test]
    fn resume_tsv_9col_backward_compat_and_10col_continue_watching() {
        // Legacy 9-column resume.tsv parses cleanly with last_path = None.
        let legacy = "# syncverse resume v1\n\
            100-00000001-00000002\t45000\t300000\t-1\t-1\t0\t0\tauto\t1700000010\n";
        let legacy_store = ResumeStore::parse(legacy);
        let k_legacy = FileKey {
            size: 100,
            head_crc: 1,
            tail_crc: 2,
        };
        let e_legacy = legacy_store.get(&k_legacy).expect("legacy entry parsed");
        assert_eq!(e_legacy.last_path, None);
        assert_eq!(e_legacy.pos_ms, 45_000);

        // 10-column TSV roundtrips last_path and continue_watching filters/sorts properly.
        let mut st = ResumeStore::new();
        let mut e1 = ResumeEntry::new(FileKey {
            size: 1,
            head_crc: 1,
            tail_crc: 1,
        });
        e1.pos_ms = 60_000;
        e1.dur_ms = 600_000;
        e1.updated = 100;
        e1.last_path = Some("/videos/older_show.mkv".into());

        let mut e2 = ResumeEntry::new(FileKey {
            size: 2,
            head_crc: 2,
            tail_crc: 2,
        });
        e2.pos_ms = 120_000;
        e2.dur_ms = 600_000;
        e2.updated = 500;
        e2.last_path = Some("/videos/newest_movie.mkv".into());

        // Excluded: too close to start (<30s)
        let mut e_early = ResumeEntry::new(FileKey {
            size: 3,
            head_crc: 3,
            tail_crc: 3,
        });
        e_early.pos_ms = 29_999;
        e_early.dur_ms = 600_000;
        e_early.updated = 900;

        // Excluded: within 60s of end
        let mut e_finished = ResumeEntry::new(FileKey {
            size: 4,
            head_crc: 4,
            tail_crc: 4,
        });
        e_finished.pos_ms = 540_001;
        e_finished.dur_ms = 600_000;
        e_finished.updated = 950;

        st.put(e1);
        st.put(e2);
        st.put(e_early);
        st.put(e_finished);

        let roundtripped = ResumeStore::parse(&st.to_text());
        let cw = roundtripped.continue_watching(10);
        assert_eq!(cw.len(), 2);
        assert_eq!(cw[0].last_path.as_deref(), Some("/videos/newest_movie.mkv"));
        assert_eq!(cw[1].last_path.as_deref(), Some("/videos/older_show.mkv"));
        assert_eq!(roundtripped.continue_watching(1).len(), 1);
    }

    #[test]
    fn settings_tonemap_and_sdr_white_roundtrip_and_clamp() {
        let mut s = Settings::default();
        assert_eq!(s.tonemap_operator(), "bt2390");
        assert!((s.sdr_white_nits() - 203.0).abs() < 1e-4);

        for op in ["bt2390", "aces", "hable", "reinhard", "none"] {
            s.set_tonemap_operator(op);
            let parsed = Settings::parse(&s.to_text());
            assert_eq!(parsed.tonemap_operator(), op);
        }

        s.set_tonemap_operator("  ACES ");
        assert_eq!(s.tonemap_operator(), "aces");
        s.set_tonemap_operator("invalid_op");
        assert_eq!(s.tonemap_operator(), "bt2390");

        s.set_sdr_white_nits(315.4);
        let parsed = Settings::parse(&s.to_text());
        assert!((parsed.sdr_white_nits() - 315.4).abs() < 0.15);

        s.set_sdr_white_nits(10.0);
        assert!((s.sdr_white_nits() - 80.0).abs() < 1e-4);
        s.set_sdr_white_nits(999.0);
        assert!((s.sdr_white_nits() - 400.0).abs() < 1e-4);
        s.set_sdr_white_nits(f32::NAN);
        assert!((s.sdr_white_nits() - 203.0).abs() < 1e-4);
    }

    #[test]
    fn media_profile_store_atomic_tsv_roundtrip_and_lru_cap() {
        let dir = std::env::temp_dir().join(format!(
            "sv_ud_profiles_{}_{}",
            std::process::id(),
            TMP_NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("media_profiles.tsv");

        let mut store = MediaProfileStore::new();
        store.put(
            "100-aaaa-bbbb\tdirty\nkey",
            MediaProfile {
                audio_track_index: Some(2),
                subtitle_track_index: Some(0),
                audio_delay_ms: -150,
                subtitle_delay_ms: 250,
                speed: 1.5,
                aspect_mode: "21:9 wide".to_string(),
                updated_epoch_secs: 1_700_000_123,
            },
        );
        store.put("200-cccc-dddd", MediaProfile::default());
        store.save(&path).unwrap();

        let loaded = MediaProfileStore::load(&path);
        assert_eq!(loaded.len(), 2);
        let p = loaded.get("100-aaaa-bbbbdirtykey").unwrap();
        assert_eq!(p.audio_track_index, Some(2));
        assert_eq!(p.subtitle_track_index, Some(0));
        assert_eq!(p.audio_delay_ms, -150);
        assert_eq!(p.subtitle_delay_ms, 250);
        assert!((p.speed - 1.5).abs() < 1e-3);
        assert_eq!(p.aspect_mode, "21:9_wide");
        assert_eq!(p.updated_epoch_secs, 1_700_000_123);

        // Enforce bounded LRU capacity (MEDIA_PROFILE_CAPACITY = 512).
        let mut lru = MediaProfileStore::new();
        for i in 0..(MEDIA_PROFILE_CAPACITY + 25) {
            lru.put(
                format!("key-{i}"),
                MediaProfile {
                    updated_epoch_secs: i as u64,
                    ..MediaProfile::default()
                },
            );
        }
        assert_eq!(lru.len(), MEDIA_PROFILE_CAPACITY);
        assert!(lru.get("key-0").is_none());
        assert!(lru.get(&format!("key-{}", MEDIA_PROFILE_CAPACITY + 24)).is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dirs_syncverse_config_override_and_portable_detection() {
        let d = UserDirs::from_lookup(|k| match k {
            "SYNCVERSE_CONFIG_DIR" => Some("/custom/isolated".into()),
            "XDG_CONFIG_HOME" => Some("/xdg/c".into()),
            "XDG_STATE_HOME" => Some("/xdg/s".into()),
            "HOME" => Some("/h".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(d.config, PathBuf::from("/custom/isolated/config"));
        assert_eq!(d.state, PathBuf::from("/custom/isolated/state"));
        assert_eq!(
            d.media_profiles_path(),
            PathBuf::from("/custom/isolated/state/media_profiles.tsv")
        );

        let portable = UserDirs::portable_at(PathBuf::from("/usb/portable"));
        assert_eq!(portable.config, PathBuf::from("/usb/portable/config"));
        assert_eq!(portable.state, PathBuf::from("/usb/portable/state"));

        // Portable detection rules.
        let dir = std::env::temp_dir().join(format!(
            "sv_ud_portable_{}_{}",
            std::process::id(),
            TMP_NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert_eq!(UserDirs::detect_portable_dir(None, false), None);
        assert_eq!(UserDirs::detect_portable_dir(None, true), None);
        assert_eq!(UserDirs::detect_portable_dir(Some(&dir), false), None);
        assert_eq!(
            UserDirs::detect_portable_dir(Some(&dir), true),
            Some(dir.join("portable"))
        );

        fs::write(dir.join(".syncverse-portable"), b"").unwrap();
        assert_eq!(
            UserDirs::detect_portable_dir(Some(&dir), false),
            Some(dir.join("portable"))
        );
        fs::remove_file(dir.join(".syncverse-portable")).unwrap();
        assert_eq!(UserDirs::detect_portable_dir(Some(&dir), false), None);

        fs::create_dir_all(dir.join("portable")).unwrap();
        assert_eq!(
            UserDirs::detect_portable_dir(Some(&dir), false),
            Some(dir.join("portable"))
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
