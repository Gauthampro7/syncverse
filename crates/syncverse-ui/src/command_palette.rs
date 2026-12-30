//! VS Code / mpv-style Fuzzy Command Palette (`Ctrl+K`) for Syncverse.
//!
//! Provides a pure-Rust case-insensitive fuzzy subsequence matcher ([`fuzzy_score`]),
//! a static command registry ([`PALETTE_ENTRIES`]) covering playback, video, audio,
//! subtitles, watch-party, tools, and view actions, and a zero-cost-when-closed
//! centered dark-glass `egui` modal ([`CommandPalette`]).

#![deny(unsafe_code)]

use egui::{
    Align, Color32, Context, CornerRadius, FontId, Frame, Id, Key, Layout, Margin, Order, Pos2,
    RichText, ScrollArea, Sense, Stroke, TextEdit, Vec2,
};

/// Maximum `query_len * candidate_len` product handled by the full DP matcher
/// before falling back to the linear-time greedy scorer.
const MAX_DP_CELLS: usize = 16_384;

/// Computes a deterministic, case-insensitive fuzzy subsequence match score for
/// `query` against `candidate`.
///
/// Returns `Some(score)` if every non-whitespace character of `query` appears in
/// order inside `candidate`, or `None` otherwise.
///
/// - An empty or whitespace-only `query` returns `Some(0)` so opening the
///   command palette displays all commands cleanly.
/// - Rewards exact full matches, exact prefix matches, word-boundary starts
///   (start of string or immediately following whitespace, `/`, `-`, `_`, or `:`),
///   consecutive character runs, and shorter candidates.
/// - Operates exclusively on Unicode scalar values (`char`), ensuring full
///   UTF-8 and non-ASCII safety.
#[must_use]
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let query_chars: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();

    if query_chars.is_empty() {
        return Some(0);
    }

    let mut cand_chars: Vec<char> = Vec::with_capacity(candidate.len());
    let mut is_boundary: Vec<bool> = Vec::with_capacity(candidate.len());
    let mut next_is_boundary = true;

    for ch in candidate.chars() {
        let is_sep = ch.is_whitespace() || matches!(ch, '/' | '-' | '_' | ':');
        let mut first_lower = true;
        for lc in ch.to_lowercase() {
            cand_chars.push(lc);
            is_boundary.push(first_lower && next_is_boundary && !is_sep);
            first_lower = false;
        }
        next_is_boundary = is_sep;
    }

    let m = query_chars.len();
    let n = cand_chars.len();
    if n == 0 || m > n {
        return None;
    }

    // Fast O(n) subsequence existence check to reject non-matches immediately.
    let mut qi = 0;
    for &c in &cand_chars {
        if c == query_chars[qi] {
            qi += 1;
            if qi == m {
                break;
            }
        }
    }
    if qi < m {
        return None;
    }

    let base_score = if m.saturating_mul(n) <= MAX_DP_CELLS {
        fuzzy_score_dp(&query_chars, &cand_chars, &is_boundary)
    } else {
        fuzzy_score_greedy(&query_chars, &cand_chars, &is_boundary)
    };

    let mut total = base_score;
    if cand_chars.starts_with(&query_chars) {
        total += 80;
    }
    if cand_chars == query_chars {
        total += 100;
    }
    total -= ((n - m) as i32).min(120);

    Some(total)
}

/// Optimal subsequence alignment scorer using two-row dynamic programming.
fn fuzzy_score_dp(query_chars: &[char], cand_chars: &[char], is_boundary: &[bool]) -> i32 {
    let n = cand_chars.len();

    // Each entry stores Some((best_score, consecutive_streak)) for matching
    // query_chars[qi] at cand_chars[ci].
    let mut prev_row: Vec<Option<(i32, usize)>> = vec![None; n];
    let mut curr_row: Vec<Option<(i32, usize)>> = vec![None; n];

    // Row 0: match query_chars[0]
    let q0 = query_chars[0];
    for ci in 0..n {
        if cand_chars[ci] == q0 {
            let mut s = 16_i32;
            if ci == 0 {
                s += 40;
            }
            if is_boundary[ci] {
                s += 24;
            }
            s -= (ci as i32).min(30);
            prev_row[ci] = Some((s, 1));
        }
    }

    // Rows 1..m
    for (qi, &qch) in query_chars.iter().enumerate().skip(1) {
        curr_row.fill(None);

        // Track best score from prev_row[0..ci] along with its column index.
        let mut best_prev: Option<(i32, usize)> = None;

        for ci in 0..n {
            if ci >= qi && cand_chars[ci] == qch {
                let mut best_for_cell: Option<(i32, usize)> = None;

                // Option A: consecutive match directly following ci - 1.
                if let Some((ps, prev_streak)) = prev_row[ci - 1] {
                    let streak = prev_streak + 1;
                    let mut bonus = 16 + 20 + (streak.min(6) as i32) * 4;
                    if is_boundary[ci] {
                        bonus += 8;
                    }
                    best_for_cell = Some((ps + bonus, streak));
                }

                // Option B: non-consecutive match jumping from best earlier column.
                if let Some((ps, prev_ci)) = best_prev {
                    let gap = (ci - prev_ci - 1) as i32;
                    let mut bonus = 16 - gap.min(20);
                    if is_boundary[ci] {
                        bonus += 24;
                    }
                    let candidate_score = ps + bonus;
                    if best_for_cell.is_none_or(|(s, _)| candidate_score > s) {
                        best_for_cell = Some((candidate_score, 1));
                    }
                }

                curr_row[ci] = best_for_cell;
            }

            // Update prefix maximum from prev_row for subsequent columns.
            if let Some((ps, _)) = prev_row[ci] {
                if best_prev.is_none_or(|(bs, _)| ps >= bs) {
                    best_prev = Some((ps, ci));
                }
            }
        }

        std::mem::swap(&mut prev_row, &mut curr_row);
    }

    prev_row
        .iter()
        .flatten()
        .map(|&(score, _)| score)
        .max()
        .unwrap_or(0)
}

/// Linear-time greedy fallback for pathologically large strings.
fn fuzzy_score_greedy(query_chars: &[char], cand_chars: &[char], is_boundary: &[bool]) -> i32 {
    let mut qi = 0;
    let mut score = 0_i32;
    let mut prev_match: Option<usize> = None;
    let mut streak = 0_usize;

    for (ci, &c) in cand_chars.iter().enumerate() {
        if qi < query_chars.len() && c == query_chars[qi] {
            score += 16;
            if qi == 0 && ci == 0 {
                score += 40;
            }
            if is_boundary[ci] {
                score += 24;
            }
            if let Some(pm) = prev_match {
                if ci == pm + 1 {
                    streak += 1;
                    score += 20 + (streak.min(6) as i32) * 4;
                } else {
                    streak = 1;
                    score -= ((ci - pm - 1) as i32).min(20);
                }
            } else {
                streak = 1;
                score -= (ci as i32).min(30);
            }
            prev_match = Some(ci);
            qi += 1;
        }
    }

    score
}

/// Discrete executable action dispatched by the [`CommandPalette`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaletteAction {
    /// Open a local media file via the native file dialog.
    OpenFile,
    /// Open a remote network media URL dialog.
    OpenNetworkUrl,
    /// Toggle between play and pause states.
    TogglePlayPause,
    /// Stop active media playback.
    Stop,
    /// Mute or unmute audio output.
    ToggleMute,
    /// Enter or exit fullscreen playback mode.
    ToggleFullscreen,
    /// Show or hide the watch-party sidebar panel.
    ToggleSidebar,
    /// Show or hide the Stats for Nerds telemetry HUD (`Shift+I`).
    ToggleStatsHud,
    /// Show or hide the real-time Luma/RGB video histogram HUD (`Shift+W`).
    ToggleVideoHistogram,
    /// Cycle the real-time video histogram display mode between Luma and RGB Parade.
    CycleHistogramMode,
    /// Open the unified Chapters & Persistent Media Bookmarks drawer (`Ctrl+Shift+B`).
    OpenBookmarksChapters,
    /// Add a persistent media bookmark at the current playback position.
    AddMediaBookmark,
    /// Toggle the real-time audio spectrum visualizer.
    ToggleAudioVisualizer,
    /// Open the video and audio effects adjustment dialog.
    OpenEffectsDialog,
    /// Open the keyboard shortcuts reference dialog.
    OpenShortcutsDialog,
    /// Open the playlist queue manager dialog.
    OpenPlaylistDialog,
    /// Open the media stream and codec information dialog.
    OpenMediaInfo,
    /// Open the jump-to-specific-time dialog.
    OpenJumpToTime,
    /// Host a new synchronized watch-party room.
    HostWatchParty,
    /// Join an existing synchronized watch-party room.
    JoinWatchParty,
    /// Disconnect from the active watch-party session.
    DisconnectWatchParty,
    /// Export watch-party chat history to a Markdown file.
    ExportChatMarkdown,
    /// Export a thumbnail grid contact sheet PNG of the current video.
    ExportContactSheet,
    /// Export the active A-B loop segment as a standalone media clip.
    ExportAbClip,
    /// Cycle through aspect ratio overrides (Auto, 16:9, 4:3, 21:9, etc.).
    CycleAspectRatio,
    /// Cycle through viewport zoom and crop modes.
    CycleZoomMode,
    /// Rotate video presentation clockwise by 90 degrees.
    RotateVideo90,
    /// Flip video presentation horizontally (mirror).
    FlipHorizontal,
    /// Flip video presentation vertically.
    FlipVertical,
    /// Toggle interlaced video deinterlacing filter.
    ToggleDeinterlace,
    /// Toggle GPU bicubic / Lanczos high-quality upscaling shader.
    ToggleBicubicUpscaling,
    /// Cycle through 3D `.cube` LUT color grading presets.
    CycleCubeLutPreset,
    /// Toggle audio dynamic range compression (Night Mode).
    ToggleNightMode,
    /// Cycle ITU-R BS.1770 dynamic loudness leveler (AGC) target preset (Off, Web, Cinema, Broadcast).
    CycleLoudnessTarget,
    /// Cycle audio channel downmix / output mode (Stereo, 5.1, Mono).
    CycleAudioOutputMode,
    /// Toggle hi-res exclusive / passthrough audio processing mode.
    ToggleHiResAudio,
    /// Load an external audio track file for the current video.
    LoadExternalAudio,
    /// Cycle through available embedded and external subtitle tracks.
    CycleSubtitleTrack,
    /// Open the subtitle dialogue search and `.srt`/`.vtt`/`.txt` export dialog (`Ctrl+Shift+F`).
    OpenSubtitleSearch,
    /// Toggle automatic intro/outro chapter skip policy.
    ToggleChapterSkipPolicy,
    /// Arm the sleep timer for 15 minutes.
    SetSleepTimer15m,
    /// Arm the sleep timer for 30 minutes.
    SetSleepTimer30m,
    /// Arm the sleep timer to trigger at end of the current file.
    SetSleepTimerEof,
    /// Cancel any active sleep timer.
    CancelSleepTimer,
    /// Capture a lossless screenshot of the current video frame.
    TakeScreenshot,
}

/// Static metadata describing a single command registered in [`PALETTE_ENTRIES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaletteEntry {
    /// Action emitted when this entry is invoked.
    pub action: PaletteAction,
    /// High-level category badge (e.g., `"Playback"`, `"Video"`, `"Watch Party"`).
    pub category: &'static str,
    /// Primary human-readable command title.
    pub title: &'static str,
    /// Additional search keywords and synonyms for fuzzy matching.
    pub keywords: &'static str,
    /// Optional keyboard shortcut hint displayed on the right chip.
    pub shortcut: &'static str,
}

/// Canonical registry of all built-in Syncverse command palette entries.
pub const PALETTE_ENTRIES: &[PaletteEntry] = &[
    // --- Playback ---
    PaletteEntry {
        action: PaletteAction::OpenFile,
        category: "Playback",
        title: "Open Media File...",
        keywords: "file load browse video audio movie mkv mp4",
        shortcut: "Ctrl+O",
    },
    PaletteEntry {
        action: PaletteAction::OpenNetworkUrl,
        category: "Playback",
        title: "Open Network Stream URL...",
        keywords: "url network stream http hls link web",
        shortcut: "Ctrl+U",
    },
    PaletteEntry {
        action: PaletteAction::TogglePlayPause,
        category: "Playback",
        title: "Play / Pause",
        keywords: "playback resume toggle start halt",
        shortcut: "Space",
    },
    PaletteEntry {
        action: PaletteAction::Stop,
        category: "Playback",
        title: "Stop Playback",
        keywords: "stop end reset halt media",
        shortcut: "S",
    },
    PaletteEntry {
        action: PaletteAction::OpenJumpToTime,
        category: "Playback",
        title: "Jump to Specific Time...",
        keywords: "seek goto timestamp timecode position",
        shortcut: "Ctrl+T",
    },
    PaletteEntry {
        action: PaletteAction::OpenPlaylistDialog,
        category: "Playback",
        title: "Open Playlist Queue",
        keywords: "playlist queue list m3u next previous tracks",
        shortcut: "Ctrl+L",
    },
    PaletteEntry {
        action: PaletteAction::ToggleChapterSkipPolicy,
        category: "Playback",
        title: "Toggle Smart Chapter Skip (Intro / Outro)",
        keywords: "chapter skip intro outro recap credits auto",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::OpenBookmarksChapters,
        category: "Playback",
        title: "Chapters & Media Bookmarks Drawer",
        keywords: "bookmarks chapters timeline jump list intro outro markers markdown",
        shortcut: "Ctrl+Shift+B",
    },
    PaletteEntry {
        action: PaletteAction::AddMediaBookmark,
        category: "Playback",
        title: "Add Media Bookmark at Current Time",
        keywords: "bookmark mark save timestamp scene favorite marker",
        shortcut: "",
    },
    // --- Video ---
    PaletteEntry {
        action: PaletteAction::CycleAspectRatio,
        category: "Video",
        title: "Cycle Aspect Ratio",
        keywords: "aspect ratio 16:9 4:3 21:9 letterbox stretch",
        shortcut: "A",
    },
    PaletteEntry {
        action: PaletteAction::CycleZoomMode,
        category: "Video",
        title: "Cycle Zoom / Crop Mode",
        keywords: "zoom crop fill fit pan scale viewport",
        shortcut: "Z",
    },
    PaletteEntry {
        action: PaletteAction::RotateVideo90,
        category: "Video",
        title: "Rotate Video 90° Clockwise",
        keywords: "rotate orientation portrait landscape transform 90",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::FlipHorizontal,
        category: "Video",
        title: "Flip Video Horizontally",
        keywords: "flip horizontal mirror invert transform",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::FlipVertical,
        category: "Video",
        title: "Flip Video Vertically",
        keywords: "flip vertical upside down invert transform",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::ToggleDeinterlace,
        category: "Video",
        title: "Toggle Deinterlace Filter",
        keywords: "deinterlace yadif bob combed interlaced tv",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::ToggleBicubicUpscaling,
        category: "Video",
        title: "Toggle Bicubic / Lanczos GPU Upscaling",
        keywords: "bicubic lanczos scaling upscale shader filter sharp gpu",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::CycleCubeLutPreset,
        category: "Video",
        title: "Cycle 3D Cube LUT Color Preset",
        keywords: "lut cube 3d color grade cinema film preset look",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::TakeScreenshot,
        category: "Video",
        title: "Take Screenshot",
        keywords: "screenshot snapshot capture frame png image",
        shortcut: "F8",
    },
    // --- Audio ---
    PaletteEntry {
        action: PaletteAction::ToggleMute,
        category: "Audio",
        title: "Toggle Mute",
        keywords: "mute silence volume sound unmute",
        shortcut: "M",
    },
    PaletteEntry {
        action: PaletteAction::ToggleNightMode,
        category: "Audio",
        title: "Toggle Night Mode (Dynamic Range Compressor)",
        keywords: "night mode drc compressor loudness quiet late normalize",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::CycleLoudnessTarget,
        category: "Audio",
        title: "Cycle Auto-Leveler (AGC Loudness Target)",
        keywords: "agc loudness leveler lufs normalize web cinema broadcast auto gain",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::CycleAudioOutputMode,
        category: "Audio",
        title: "Cycle Audio Output Mode",
        keywords: "audio output stereo surround 5.1 mono downmix channels",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::ToggleHiResAudio,
        category: "Audio",
        title: "Toggle Hi-Res Audio Mode",
        keywords: "hires high resolution lossless 96khz 192khz dac audiophile",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::LoadExternalAudio,
        category: "Audio",
        title: "Load External Audio Track...",
        keywords: "external audio track dub commentary flac mp3 wav",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::ToggleAudioVisualizer,
        category: "Audio",
        title: "Toggle Audio Spectrum Visualizer",
        keywords: "visualizer spectrum fft bars waveform music",
        shortcut: "",
    },
    // --- Subtitles ---
    PaletteEntry {
        action: PaletteAction::CycleSubtitleTrack,
        category: "Subtitles",
        title: "Cycle Subtitle Track",
        keywords: "subtitle captions srt ass pgs track language cc",
        shortcut: "V",
    },
    PaletteEntry {
        action: PaletteAction::OpenSubtitleSearch,
        category: "Subtitles",
        title: "Search Subtitle Dialogue & Export...",
        keywords: "subtitle search find dialogue transcript export srt vtt txt cues",
        shortcut: "Ctrl+Shift+F",
    },
    // --- Watch Party ---
    PaletteEntry {
        action: PaletteAction::HostWatchParty,
        category: "Watch Party",
        title: "Host Watch Party Room",
        keywords: "party watch room host server create relay p2p sync invite",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::JoinWatchParty,
        category: "Watch Party",
        title: "Join Watch Party Room",
        keywords: "party watch room join connect relay p2p sync peer",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::DisconnectWatchParty,
        category: "Watch Party",
        title: "Disconnect from Watch Party",
        keywords: "party watch room disconnect leave relay solo",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::ExportChatMarkdown,
        category: "Watch Party",
        title: "Export Chat Transcript (Markdown)",
        keywords: "export chat markdown log history transcript save",
        shortcut: "",
    },
    // --- Tools ---
    PaletteEntry {
        action: PaletteAction::ExportContactSheet,
        category: "Tools",
        title: "Export Video Contact Sheet",
        keywords: "export contact sheet thumbnail grid preview png mosaic",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::ExportAbClip,
        category: "Tools",
        title: "Export A-B Loop Clip",
        keywords: "export clip ab loop trim cut segment extract",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::OpenEffectsDialog,
        category: "Tools",
        title: "Open Effects & Adjustments",
        keywords: "effects equalizer eq brightness contrast saturation gamma hue",
        shortcut: "Ctrl+E",
    },
    PaletteEntry {
        action: PaletteAction::OpenMediaInfo,
        category: "Tools",
        title: "Open Media & Codec Information",
        keywords: "media info codec metadata bitrate streams resolution container",
        shortcut: "Ctrl+J",
    },
    PaletteEntry {
        action: PaletteAction::SetSleepTimer15m,
        category: "Tools",
        title: "Sleep Timer: 15 Minutes",
        keywords: "sleep timer 15m minutes auto pause countdown",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::SetSleepTimer30m,
        category: "Tools",
        title: "Sleep Timer: 30 Minutes",
        keywords: "sleep timer 30m minutes auto pause countdown",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::SetSleepTimerEof,
        category: "Tools",
        title: "Sleep Timer: End of File",
        keywords: "sleep timer eof end of file media auto pause",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::CancelSleepTimer,
        category: "Tools",
        title: "Cancel Sleep Timer",
        keywords: "sleep timer cancel stop off disable clear",
        shortcut: "",
    },
    // --- View ---
    PaletteEntry {
        action: PaletteAction::ToggleFullscreen,
        category: "View",
        title: "Toggle Fullscreen",
        keywords: "fullscreen window maximize borderless theater",
        shortcut: "F11",
    },
    PaletteEntry {
        action: PaletteAction::ToggleSidebar,
        category: "View",
        title: "Toggle Watch-Party Sidebar",
        keywords: "sidebar panel chat members room drawer",
        shortcut: "Ctrl+B",
    },
    PaletteEntry {
        action: PaletteAction::ToggleStatsHud,
        category: "View",
        title: "Toggle Stats for Nerds HUD",
        keywords: "stats hud telemetry fps jitter nerds debug overlay",
        shortcut: "Shift+I",
    },
    PaletteEntry {
        action: PaletteAction::ToggleVideoHistogram,
        category: "View",
        title: "Toggle Video Histogram (Luma / RGB)",
        keywords: "histogram luma rgb parade scope exposure waveform clipping overlay",
        shortcut: "Shift+W",
    },
    PaletteEntry {
        action: PaletteAction::CycleHistogramMode,
        category: "View",
        title: "Cycle Video Histogram Mode (Luma / RGB)",
        keywords: "histogram mode luma rgb parade switch channel scope",
        shortcut: "",
    },
    PaletteEntry {
        action: PaletteAction::OpenShortcutsDialog,
        category: "View",
        title: "Open Keyboard Shortcuts Reference",
        keywords: "shortcuts hotkeys keybindings help keys",
        shortcut: "F1",
    },
];

/// Zero-cost-when-closed fuzzy command palette modal (`Ctrl+K`).
#[derive(Debug, Clone)]
pub struct CommandPalette {
    open: bool,
    query: String,
    selected_index: usize,
    focus_requested: bool,
}

impl Default for CommandPalette {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandPalette {
    /// Creates a new closed [`CommandPalette`] with an empty search query.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            open: false,
            query: String::new(),
            selected_index: 0,
            focus_requested: false,
        }
    }

    /// Returns `true` if the command palette modal is currently open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// Opens the command palette, clears the query, resets selection to the top
    /// item, and requests focus for the search input on the next frame.
    pub fn open(&mut self) {
        self.open = true;
        self.query.clear();
        self.selected_index = 0;
        self.focus_requested = true;
    }

    /// Closes the command palette and resets transient search state.
    pub fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.selected_index = 0;
        self.focus_requested = false;
    }

    /// Toggles the command palette between open and closed states.
    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open();
        }
    }

    /// Returns the current search query string.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Replaces the current search query and resets the selection cursor to `0`.
    pub fn set_query(&mut self, q: impl Into<String>) {
        self.query = q.into();
        self.selected_index = 0;
    }

    /// Returns the zero-based index of the currently highlighted command row.
    #[must_use]
    pub const fn selected_index(&self) -> usize {
        self.selected_index
    }

    /// Filters and deterministically ranks [`PALETTE_ENTRIES`] against the current query.
    ///
    /// Matches across `title`, `category`, `keywords`, `shortcut`, and combined
    /// category/title/keyword phrases. Ties are broken deterministically by
    /// original registry order.
    #[must_use]
    pub fn filtered_entries(&self) -> Vec<(PaletteEntry, i32)> {
        let trimmed = self.query.trim();
        if trimmed.is_empty() {
            return PALETTE_ENTRIES.iter().map(|&e| (e, 0)).collect();
        }

        let mut scored: Vec<(usize, PaletteEntry, i32)> = Vec::new();

        for (idx, &entry) in PALETTE_ENTRIES.iter().enumerate() {
            let mut best: Option<i32> = None;

            if let Some(s) = fuzzy_score(trimmed, entry.title) {
                best = Some(best.map_or(s + 60, |b| b.max(s + 60)));
            }
            if let Some(s) = fuzzy_score(trimmed, entry.category) {
                best = Some(best.map_or(s + 20, |b| b.max(s + 20)));
            }
            if let Some(s) = fuzzy_score(trimmed, entry.keywords) {
                best = Some(best.map_or(s + 10, |b| b.max(s + 10)));
            }
            if !entry.shortcut.is_empty() {
                if let Some(s) = fuzzy_score(trimmed, entry.shortcut) {
                    best = Some(best.map_or(s, |b| b.max(s)));
                }
            }

            // Support multi-term queries spanning category + title or title + keywords.
            let cat_title = format!("{} {}", entry.category, entry.title);
            if let Some(s) = fuzzy_score(trimmed, &cat_title) {
                let weighted = s + 25;
                best = Some(best.map_or(weighted, |b| b.max(weighted)));
            }

            let title_kw = format!("{} {}", entry.title, entry.keywords);
            if let Some(s) = fuzzy_score(trimmed, &title_kw) {
                best = Some(best.map_or(s, |b| b.max(s)));
            }

            if let Some(score) = best {
                scored.push((idx, entry, score));
            }
        }

        scored.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        scored.into_iter().map(|(_, entry, score)| (entry, score)).collect()
    }

    /// Resolves the display shortcut string for a [`PaletteEntry`], dynamically reflecting
    /// the user's active [`syncverse_common::KeyBindings`] when provided and applicable, or
    /// falling back to the entry's static default shortcut.
    #[must_use]
    pub fn shortcut_for_entry(
        entry: &PaletteEntry,
        bindings: Option<&syncverse_common::KeyBindings>,
    ) -> String {
        if let Some(kb) = bindings {
            let mapped = match entry.action {
                PaletteAction::OpenFile => Some(syncverse_common::KeyAction::OpenFile),
                PaletteAction::OpenNetworkUrl => Some(syncverse_common::KeyAction::OpenUrl),
                PaletteAction::TogglePlayPause => {
                    Some(syncverse_common::KeyAction::TogglePlayPause)
                }
                PaletteAction::Stop => Some(syncverse_common::KeyAction::Stop),
                PaletteAction::ToggleMute => Some(syncverse_common::KeyAction::ToggleMute),
                PaletteAction::ToggleFullscreen => {
                    Some(syncverse_common::KeyAction::ToggleFullscreen)
                }
                PaletteAction::ToggleSidebar => Some(syncverse_common::KeyAction::ToggleSidebar),
                PaletteAction::ToggleStatsHud => Some(syncverse_common::KeyAction::ToggleStatsHud),
                PaletteAction::RotateVideo90 => Some(syncverse_common::KeyAction::RotateVideo),
                PaletteAction::FlipHorizontal => Some(syncverse_common::KeyAction::FlipHorizontal),
                PaletteAction::CycleSubtitleTrack => {
                    Some(syncverse_common::KeyAction::CycleSubtitle)
                }
                PaletteAction::TakeScreenshot => Some(syncverse_common::KeyAction::Screenshot),
                _ => None,
            };
            if let Some(key_action) = mapped {
                return kb
                    .binding_for(key_action)
                    .map(|combo| combo.to_string())
                    .unwrap_or_default();
            }
        }
        entry.shortcut.to_string()
    }

    /// Renders the centered top-third dark-glass command palette modal using static default
    /// shortcut chips.
    ///
    /// Returns immediately with `None` when closed (zero rendering cost).
    /// Supports `ArrowDown` / `ArrowUp` wrapping navigation, `Enter` to invoke
    /// the highlighted [`PaletteAction`] and close, `Escape` to dismiss, and
    /// mouse click on any command row. Clamps cleanly to any viewport including
    /// compact `480×360` windows.
    pub fn show(&mut self, ctx: &Context) -> Option<PaletteAction> {
        self.show_internal(ctx, None)
    }

    /// Renders the centered top-third dark-glass command palette modal with shortcut chips
    /// dynamically reflecting the user's active [`syncverse_common::KeyBindings`].
    pub fn show_with_keybindings(
        &mut self,
        ctx: &Context,
        bindings: &syncverse_common::KeyBindings,
    ) -> Option<PaletteAction> {
        self.show_internal(ctx, Some(bindings))
    }

    /// Internal shared renderer for [`Self::show`] and [`Self::show_with_keybindings`].
    fn show_internal(
        &mut self,
        ctx: &Context,
        bindings: Option<&syncverse_common::KeyBindings>,
    ) -> Option<PaletteAction> {
        if !self.open {
            return None;
        }

        let screen_rect = ctx.content_rect();
        if !screen_rect.width().is_finite()
            || !screen_rect.height().is_finite()
            || screen_rect.width() < 64.0
            || screen_rect.height() < 64.0
        {
            return None;
        }

        // Handle modal keyboard controls before rendering widgets so Escape,
        // ArrowUp/ArrowDown, and Enter behave deterministically even while the
        // search TextEdit has focus.
        let escape_pressed = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
        if escape_pressed {
            self.close();
            return None;
        }

        let arrow_down = ctx.input(|i| i.key_pressed(Key::ArrowDown));
        let arrow_up = ctx.input(|i| i.key_pressed(Key::ArrowUp));
        let enter_pressed = ctx.input(|i| i.key_pressed(Key::Enter));

        let mut filtered = self.filtered_entries();
        let mut navigated_by_key = false;

        if filtered.is_empty() {
            self.selected_index = 0;
        } else {
            if self.selected_index >= filtered.len() {
                self.selected_index = filtered.len() - 1;
            }
            if arrow_down {
                self.selected_index = (self.selected_index + 1) % filtered.len();
                navigated_by_key = true;
            } else if arrow_up {
                self.selected_index = if self.selected_index == 0 {
                    filtered.len() - 1
                } else {
                    self.selected_index - 1
                };
                navigated_by_key = true;
            }

            if enter_pressed {
                let action = filtered[self.selected_index].0.action;
                self.close();
                return Some(action);
            }
        }

        let compact = screen_rect.width() < 560.0 || screen_rect.height() < 420.0;
        let margin = if compact { 12.0 } else { 24.0 };
        let avail_w = (screen_rect.width() - margin * 2.0).max(200.0);
        let modal_w = avail_w.min(560.0);

        let preferred_top = if compact {
            screen_rect.top() + 14.0
        } else {
            screen_rect.top() + (screen_rect.height() * 0.14).clamp(24.0, 120.0)
        };
        let top_y = preferred_top
            .min((screen_rect.bottom() - 150.0).max(screen_rect.top() + 8.0))
            .max(screen_rect.top() + 8.0);

        let max_modal_h = (screen_rect.bottom() - top_y - margin).max(120.0);
        let header_footer_h = if compact { 82.0 } else { 96.0 };
        let list_max_h = (max_modal_h - header_footer_h).clamp(60.0, 360.0);

        let modal_x = (screen_rect.center().x - modal_w * 0.5).clamp(
            screen_rect.left() + 4.0,
            (screen_rect.right() - modal_w - 4.0).max(screen_rect.left() + 4.0),
        );
        let modal_pos = Pos2::new(modal_x, top_y);

        // Subtle dark glass backdrop scrim behind the modal.
        let scrim_id = Id::unique("syncverse_command_palette_scrim");
        let mut clicked_outside = false;
        egui::Area::new(scrim_id)
            .order(Order::Foreground)
            .fixed_pos(screen_rect.min)
            .fade_in(false)
            .interactable(true)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(screen_rect.size(), Sense::click());
                ui.painter().rect_filled(
                    rect,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(6, 8, 14, 130),
                );
                if resp.clicked() {
                    clicked_outside = true;
                }
            });

        let bg_fill = Color32::from_rgba_unmultiplied(15, 18, 26, 246);
        let border_color = Color32::from_rgba_unmultiplied(56, 189, 248, 125);
        let input_bg = Color32::from_rgba_unmultiplied(24, 29, 42, 255);
        let row_selected_bg = Color32::from_rgba_unmultiplied(56, 189, 248, 42);
        let row_selected_stroke = Color32::from_rgba_unmultiplied(56, 189, 248, 135);
        let row_hover_bg = Color32::from_rgba_unmultiplied(255, 255, 255, 14);
        let text_primary = Color32::from_rgb(244, 244, 245);
        let text_muted = Color32::from_rgb(161, 161, 170);
        let chip_bg = Color32::from_rgba_unmultiplied(34, 41, 58, 240);
        let chip_border = Color32::from_rgba_unmultiplied(148, 163, 184, 70);

        let pad_x: i8 = if compact { 8 } else { 12 };
        let pad_y: i8 = if compact { 8 } else { 10 };
        let inner_w = (modal_w - f32::from(pad_x) * 2.0).max(160.0);

        let modal_frame = Frame::new()
            .fill(bg_fill)
            .stroke(Stroke::new(1.0, border_color))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(pad_x, pad_y));

        let mut triggered_action: Option<PaletteAction> = None;

        egui::Area::new(Id::unique("syncverse_command_palette_modal"))
            .order(Order::Tooltip)
            .fixed_pos(modal_pos)
            .fade_in(false)
            .constrain_to(screen_rect)
            .show(ctx, |ui| {
                ui.set_clip_rect(screen_rect);
                modal_frame.show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, if compact { 4.0 } else { 6.0 });

                    // Search bar header
                    let search_frame = Frame::new()
                        .fill(input_bg)
                        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(56, 189, 248, 80)))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(8, if compact { 5 } else { 7 }));

                    search_frame.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("⌘")
                                    .font(FontId::proportional(if compact { 13.0 } else { 15.0 }))
                                    .color(Color32::from_rgb(56, 189, 248)),
                            );
                            let edit = TextEdit::singleline(&mut self.query)
                                .hint_text("Type a command or shortcut...")
                                .frame(Frame::NONE)
                                .desired_width(f32::INFINITY)
                                .font(FontId::proportional(if compact { 13.0 } else { 14.5 }));
                            let resp = ui.add(edit);
                            if self.focus_requested {
                                resp.request_focus();
                                self.focus_requested = false;
                            }
                            if resp.changed() {
                                self.selected_index = 0;
                                filtered = self.filtered_entries();
                            }
                        });
                    });

                    // Results list
                    ScrollArea::vertical()
                        .id_salt("syncverse_command_palette_scroll")
                        .max_height(list_max_h)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            if filtered.is_empty() {
                                ui.add_space(10.0);
                                ui.centered_and_justified(|ui| {
                                    ui.label(
                                        RichText::new("No matching commands")
                                            .font(FontId::proportional(if compact { 12.0 } else { 13.0 }))
                                            .color(text_muted),
                                    );
                                });
                                ui.add_space(10.0);
                                return;
                            }

                            let row_h = if compact { 28.0 } else { 32.0 };
                            let font_size = if compact { 12.0 } else { 13.0 };
                            let badge_size = if compact { 10.0 } else { 10.5 };

                            for (idx, &(entry, _score)) in filtered.iter().enumerate() {
                                let is_selected = idx == self.selected_index;
                                let (row_rect, row_resp) = ui.allocate_exact_size(
                                    Vec2::new(ui.available_width(), row_h),
                                    Sense::click(),
                                );

                                if is_selected {
                                    ui.painter().rect_filled(
                                        row_rect,
                                        CornerRadius::same(6),
                                        row_selected_bg,
                                    );
                                    ui.painter().rect_stroke(
                                        row_rect,
                                        CornerRadius::same(6),
                                        Stroke::new(1.0, row_selected_stroke),
                                        egui::StrokeKind::Inside,
                                    );
                                } else if row_resp.hovered() {
                                    ui.painter().rect_filled(
                                        row_rect,
                                        CornerRadius::same(6),
                                        row_hover_bg,
                                    );
                                }

                                if is_selected && navigated_by_key {
                                    row_resp.scroll_to_me(Some(Align::Center));
                                }

                                let inner_rect = row_rect.shrink2(Vec2::new(8.0, 3.0));
                                let mut row_ui = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(inner_rect)
                                        .layout(Layout::left_to_right(Align::Center)),
                                );

                                // Category badge
                                let badge_color = category_accent(entry.category);
                                Frame::new()
                                    .fill(Color32::from_rgba_unmultiplied(
                                        badge_color.r(),
                                        badge_color.g(),
                                        badge_color.b(),
                                        34,
                                    ))
                                    .stroke(Stroke::new(
                                        1.0,
                                        Color32::from_rgba_unmultiplied(
                                            badge_color.r(),
                                            badge_color.g(),
                                            badge_color.b(),
                                            110,
                                        ),
                                    ))
                                    .corner_radius(CornerRadius::same(4))
                                    .inner_margin(Margin::symmetric(5, 1))
                                    .show(&mut row_ui, |ui| {
                                        ui.label(
                                            RichText::new(entry.category)
                                                .font(FontId::proportional(badge_size))
                                                .strong()
                                                .color(badge_color),
                                        );
                                    });

                                row_ui.add_space(4.0);

                                // Command title
                                row_ui.label(
                                    RichText::new(entry.title)
                                        .font(FontId::proportional(font_size))
                                        .color(text_primary),
                                );

                                // Right-aligned shortcut chip
                                let shortcut_text = Self::shortcut_for_entry(&entry, bindings);
                                if !shortcut_text.is_empty() {
                                    row_ui.with_layout(
                                        Layout::right_to_left(Align::Center),
                                        |ui| {
                                            Frame::new()
                                                .fill(chip_bg)
                                                .stroke(Stroke::new(1.0, chip_border))
                                                .corner_radius(CornerRadius::same(4))
                                                .inner_margin(Margin::symmetric(5, 1))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        RichText::new(&shortcut_text)
                                                            .font(FontId::monospace(badge_size))
                                                            .color(text_muted),
                                                    );
                                                });
                                        },
                                    );
                                }

                                if row_resp.clicked() {
                                    triggered_action = Some(entry.action);
                                } else if row_resp.hovered() && !navigated_by_key {
                                    self.selected_index = idx;
                                }
                            }
                        });

                    // Footer hint bar
                    ui.separator();
                    ui.horizontal(|ui| {
                        let hint = if compact {
                            "↑↓ Nav · ↵ Run · Esc Close"
                        } else {
                            "↑↓ Navigate  ·  ↵ Run  ·  Esc Close"
                        };
                        ui.label(
                            RichText::new(hint)
                                .font(FontId::proportional(if compact { 10.0 } else { 11.0 }))
                                .color(text_muted),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let count_label = format!("{} / {}", filtered.len(), PALETTE_ENTRIES.len());
                            ui.label(
                                RichText::new(count_label)
                                    .font(FontId::monospace(if compact { 10.0 } else { 11.0 }))
                                    .color(text_muted),
                            );
                        });
                    });
                });
            });

        if let Some(action) = triggered_action {
            self.close();
            return Some(action);
        }

        if clicked_outside {
            self.close();
        }

        None
    }
}

/// Maps a command category name to its badge accent color.
fn category_accent(category: &str) -> Color32 {
    match category {
        "Playback" => Color32::from_rgb(74, 222, 128),
        "Video" => Color32::from_rgb(56, 189, 248),
        "Audio" => Color32::from_rgb(167, 139, 250),
        "Subtitles" => Color32::from_rgb(251, 191, 36),
        "Watch Party" => Color32::from_rgb(244, 114, 182),
        "Tools" => Color32::from_rgb(45, 212, 191),
        "View" => Color32::from_rgb(129, 140, 248),
        _ => Color32::from_rgb(148, 163, 184),
    }
}
