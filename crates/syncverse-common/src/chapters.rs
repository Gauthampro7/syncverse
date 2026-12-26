//! Smart chapter skip classification, anti-loop tracking, and sleep timer with gentle fade-out.
//!
//! This module provides two pure, deterministic building blocks for Syncverse `v1.6.0`:
//!
//! 1. **Smart Chapter Skip**:
//!    - [`classify_chapter_title`]: A zero-dependency, case-insensitive, word-boundary-aware
//!      heuristic classifier categorizing chapter titles into [`ChapterCategory::Intro`],
//!      [`ChapterCategory::Recap`], [`ChapterCategory::Outro`], [`ChapterCategory::Preview`],
//!      or [`ChapterCategory::Regular`] across English, anime (`OP`/`ED`), and Japanese titles.
//!    - [`find_skippable_chapter`]: Resolves the active skippable chapter at a playback timestamp
//!      while enforcing a maximum chapter duration sanity cap (default 4 minutes) to guard against
//!      mislabeled main feature chapters.
//!    - [`ChapterSkipTracker`]: Tracks user-dismissed and already-auto-skipped chapter indices per
//!      loaded media so manual rewinds never trigger infinite skip loops, and automatically
//!      downgrades [`ChapterSkipPolicy::AutoSkipSolo`] to a manual prompt during Watch Parties.
//!
//! 2. **Sleep Timer with Gentle Fade-Out**:
//!    - [`SleepTimer`]: Supports countdown timers (presets `15m`, `30m`, `45m`, `60m`, `90m`, or
//!      custom durations) and [`SleepTimerMode::EndOfFile`].
//!    - Smoothly attenuates audio gain from `1.0` to `0.0` over the final [`SLEEP_TIMER_FADE_MS`]
//!      (5 seconds) using a cubic smoothstep curve before firing [`SleepTimerEvent::PauseNow`]
//!      once and resetting to [`SleepTimerMode::Off`].

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

/// Default maximum duration (in milliseconds) for a chapter to be considered skippable (4 minutes).
///
/// Chapters longer than this threshold are ignored by [`find_skippable_chapter`] to protect
/// against mislabeled main episode/movie chapters (e.g., a 22-minute chapter accidentally titled
/// `"Opening"`).
pub const DEFAULT_MAX_SKIPPABLE_CHAPTER_MS: u64 = 240_000;

/// Duration (in milliseconds) of the gentle audio volume fade-out before a countdown sleep timer
/// pauses playback (5 seconds).
pub const SLEEP_TIMER_FADE_MS: u64 = 5_000;

/// Standard countdown preset durations (in minutes) exposed for UI quick-selection menus.
pub const SLEEP_TIMER_PRESET_MINUTES: [u64; 5] = [15, 30, 45, 60, 90];

/// Semantic category assigned to a media chapter title.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChapterCategory {
    /// Normal story/content chapter that should not be skipped.
    Regular,
    /// Opening theme, title sequence, or intro segment.
    Intro,
    /// Recap or "previously on" summary segment.
    Recap,
    /// Ending theme, outro, or closing credits segment.
    Outro,
    /// Next-episode preview or post-credits teaser segment.
    Preview,
}

impl ChapterCategory {
    /// Returns the floating UI skip button label for skippable categories, or `None` for
    /// [`ChapterCategory::Regular`].
    #[must_use]
    pub fn skip_button_label(&self) -> Option<&'static str> {
        match self {
            Self::Regular => None,
            Self::Intro => Some("⏭ Skip Intro"),
            Self::Recap => Some("⏭ Skip Recap"),
            Self::Outro => Some("⏭ Skip Outro"),
            Self::Preview => Some("⏭ Skip Preview"),
        }
    }
}

/// Policy controlling how Syncverse reacts when playback enters a skippable chapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChapterSkipPolicy {
    /// Show a non-intrusive floating skip button (e.g., `"⏭ Skip Intro"`).
    #[default]
    ManualPrompt,
    /// Automatically seek past `Intro`, `Recap`, and `Outro` chapters during solo playback.
    ///
    /// During an active Watch Party, this policy automatically falls back to
    /// [`ChapterSkipDecision::Prompt`] so group synchronization is never disrupted.
    AutoSkipSolo,
    /// Disable all chapter skip prompts and automatic skipping.
    Disabled,
}

/// Active skippable chapter match at a given playback timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippableChapterHit {
    /// Zero-based index of the matched chapter in the chapter list.
    pub chapter_index: usize,
    /// Classified semantic category of the chapter.
    pub category: ChapterCategory,
    /// Inclusive start timestamp of the chapter in milliseconds.
    pub start_ms: u64,
    /// Exclusive end timestamp (skip target) of the chapter in milliseconds.
    pub end_ms: u64,
    /// Human-readable skip button label (e.g., `"⏭ Skip Intro"`).
    pub label: &'static str,
}

/// Action recommended by [`ChapterSkipTracker::evaluate`] for the current playback position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChapterSkipDecision {
    /// No skip UI or seek action should be taken.
    None,
    /// Display a non-intrusive skip prompt button for the matched chapter.
    Prompt(SkippableChapterHit),
    /// Automatically seek playback to the target timestamp (milliseconds) to bypass the chapter.
    AutoSeek(u64, SkippableChapterHit),
}

/// Classifies a chapter title into a [`ChapterCategory`] using case-insensitive,
/// word-boundary-aware heuristics with zero external dependencies.
///
/// Recognizes English, anime shorthand (`OP`/`ED`, `OP1`/`ED2`), and Japanese chapter titles
/// while guarding against common false positives such as `"Shopkeeper"`, `"Stop the Train"`,
/// `"Opening the Vault"`, `"Opening Scene"`, `"Open Door"`, `"Red Sky"`, `"Edited"`, and
/// `"Credit Card"`.
#[must_use]
pub fn classify_chapter_title(title: &str) -> ChapterCategory {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return ChapterCategory::Regular;
    }

    // 1. Japanese / CJK substring checks (no ASCII word boundaries in Japanese).
    if trimmed.contains("次回予告") {
        return ChapterCategory::Preview;
    }
    if trimmed.contains("前回までのあらすじ") || trimmed.contains("あらすじ") {
        return ChapterCategory::Recap;
    }
    if trimmed.contains("オープニング") || trimmed.contains("主題歌") {
        return ChapterCategory::Intro;
    }
    if trimmed.contains("エンディング") {
        return ChapterCategory::Outro;
    }

    // 2. Tokenize ASCII words for word-boundary-safe matching, and split structural segments
    //    (e.g., "01 - Opening: Song Title" -> ["01", "Opening", "Song Title"]).
    let tokens = tokenize_ascii_words(trimmed);
    if tokens.is_empty() {
        return ChapterCategory::Regular;
    }
    let segments = split_structural_segments(trimmed);

    // Priority order: Preview > Recap > Intro > Outro.
    // Checking Intro before Outro ensures "Opening Credits" classifies as Intro rather than Outro.
    if is_preview_tokens(&tokens) {
        return ChapterCategory::Preview;
    }
    if is_recap_tokens(&tokens) {
        return ChapterCategory::Recap;
    }
    if is_intro_match(&tokens, &segments) {
        return ChapterCategory::Intro;
    }
    if is_outro_match(&tokens, &segments) {
        return ChapterCategory::Outro;
    }

    ChapterCategory::Regular
}

/// Splits a string into lowercase ASCII-alphanumeric word tokens.
fn tokenize_ascii_words(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            current.push(ch.to_ascii_lowercase());
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Splits a title on structural delimiters (`:`, `-`, `—`, `–`, `|`, `/`, parentheses, brackets)
/// and tokenizes each resulting segment into lowercase ASCII words.
fn split_structural_segments(input: &str) -> Vec<Vec<String>> {
    let mut segments = Vec::new();
    let mut start = 0usize;

    for (idx, ch) in input.char_indices() {
        if matches!(
            ch,
            ':' | '|' | '/' | '(' | ')' | '[' | ']' | '—' | '–' | '-'
        ) {
            let slice = &input[start..idx];
            let seg_tokens = tokenize_ascii_words(slice);
            if !seg_tokens.is_empty() {
                segments.push(seg_tokens);
            }
            start = idx + ch.len_utf8();
        }
    }
    if start < input.len() {
        let seg_tokens = tokenize_ascii_words(&input[start..]);
        if !seg_tokens.is_empty() {
            segments.push(seg_tokens);
        }
    }
    segments
}

/// Returns `true` if `tokens` contains the exact consecutive phrase `phrase`.
fn contains_phrase(tokens: &[String], phrase: &[&str]) -> bool {
    if phrase.is_empty() || tokens.len() < phrase.len() {
        return false;
    }
    tokens
        .windows(phrase.len())
        .any(|window| window.iter().zip(phrase.iter()).all(|(a, b)| a == b))
}

/// Returns `true` if `token` is exactly `prefix` or `prefix` followed exclusively by ASCII digits
/// (e.g., `"op"`, `"op1"`, `"op02"`, `"ed2"`).
fn is_indexed_tag(token: &str, prefix: &str) -> bool {
    if token == prefix {
        return true;
    }
    if let Some(rest) = token.strip_prefix(prefix) {
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// Strips optional leading/trailing chapter numbering tokens (e.g., `"01"`, `"chapter"`, `"ch"`,
/// `"part"`, `"1"`) from a segment so `"01 Opening"` or `"Chapter 1 Opening"` reduces to
/// `["opening"]`.
fn strip_chapter_number_affixes(seg: &[String]) -> &[String] {
    let mut start = 0usize;
    let mut end = seg.len();

    while start < end {
        let tok = seg[start].as_str();
        if tok.bytes().all(|b| b.is_ascii_digit())
            || matches!(tok, "chapter" | "ch" | "part" | "pt" | "ep" | "episode")
        {
            start += 1;
        } else {
            break;
        }
    }

    while end > start {
        let tok = seg[end - 1].as_str();
        if tok.bytes().all(|b| b.is_ascii_digit()) {
            end -= 1;
        } else {
            break;
        }
    }

    &seg[start..end]
}

fn is_preview_tokens(tokens: &[String]) -> bool {
    tokens.iter().any(|t| t == "preview")
        || contains_phrase(tokens, &["next", "episode"])
        || contains_phrase(tokens, &["next", "time"])
        || contains_phrase(tokens, &["epilogue", "preview"])
}

fn is_recap_tokens(tokens: &[String]) -> bool {
    tokens.iter().any(|t| t == "recap" || t == "summary")
        || contains_phrase(tokens, &["previously", "on"])
        || contains_phrase(tokens, &["last", "time"])
}

fn is_intro_match(tokens: &[String], segments: &[Vec<String>]) -> bool {
    // Direct unambiguous word/phrase matches.
    if tokens.iter().any(|t| t == "intro")
        || contains_phrase(tokens, &["intro", "sequence"])
        || contains_phrase(tokens, &["title", "sequence"])
        || contains_phrase(tokens, &["theme", "song"])
    {
        return true;
    }

    // Anime OP / OP1 / OP2 / NCOP tags (guarding against "co-op" / "co op").
    for (idx, tok) in tokens.iter().enumerate() {
        if is_indexed_tag(tok, "op") || is_indexed_tag(tok, "ncop") {
            let preceded_by_co = idx > 0 && tokens[idx - 1] == "co";
            if !preceded_by_co {
                return true;
            }
        }
    }

    // Context-aware "opening" matching: accept standalone "Opening" (with optional numbering or
    // structural delimiter) or media qualifiers like "Opening Theme" / "Opening Credits" /
    // "Opening Sequence", while rejecting narrative titles like "Opening Scene" or
    // "Opening the Vault".
    const OPENING_QUALIFIERS: &[&str] = &[
        "theme",
        "song",
        "credit",
        "credits",
        "sequence",
        "title",
        "titles",
        "movie",
        "animation",
        "video",
        "op",
        "intro",
        "ver",
        "version",
        "creditless",
        "textless",
    ];

    for seg in segments {
        let core = strip_chapter_number_affixes(seg);
        if core.len() == 1 && core[0] == "opening" {
            return true;
        }
        if core.iter().any(|t| t == "opening")
            && core
                .iter()
                .any(|t| OPENING_QUALIFIERS.contains(&t.as_str()))
        {
            return true;
        }
    }

    false
}

fn is_outro_match(tokens: &[String], segments: &[Vec<String>]) -> bool {
    // Direct unambiguous word/phrase matches ("credits" plural rejects "credit card").
    if tokens.iter().any(|t| t == "outro" || t == "credits")
        || contains_phrase(tokens, &["end", "credits"])
        || contains_phrase(tokens, &["staff", "roll"])
    {
        return true;
    }

    // Anime ED / ED1 / ED2 / NCED tags (word-boundary tokenization rejects "bed", "red", "edited").
    if tokens
        .iter()
        .any(|t| is_indexed_tag(t, "ed") || is_indexed_tag(t, "nced"))
    {
        return true;
    }

    // Context-aware "ending" / "closing" matching: accept standalone "Ending" / "Closing" (with
    // optional numbering or structural delimiter) or media qualifiers, while rejecting narrative
    // titles like "Closing the Portal" or "Ending the War".
    const OUTRO_QUALIFIERS: &[&str] = &[
        "theme",
        "song",
        "credit",
        "credits",
        "sequence",
        "title",
        "titles",
        "roll",
        "movie",
        "animation",
        "video",
        "ed",
        "outro",
        "ver",
        "version",
        "creditless",
        "textless",
    ];

    for seg in segments {
        let core = strip_chapter_number_affixes(seg);
        if core.len() == 1 && (core[0] == "ending" || core[0] == "closing") {
            return true;
        }
        if core.iter().any(|t| t == "ending" || t == "closing")
            && core.iter().any(|t| OUTRO_QUALIFIERS.contains(&t.as_str()))
        {
            return true;
        }
    }

    false
}

/// Searches `chapters` for a skippable chapter covering `current_ms` whose duration does not
/// exceed `max_chapter_duration_ms`.
///
/// Each chapter tuple is `(start_ms, end_ms, title)`. A chapter matches when:
/// - `end_ms > start_ms`
/// - `start_ms <= current_ms < end_ms`
/// - `end_ms - start_ms <= max_chapter_duration_ms`
/// - [`classify_chapter_title`] returns a non-[`ChapterCategory::Regular`] category.
#[must_use]
pub fn find_skippable_chapter(
    chapters: &[(u64, u64, &str)],
    current_ms: u64,
    max_chapter_duration_ms: u64,
) -> Option<SkippableChapterHit> {
    for (chapter_index, &(start_ms, end_ms, title)) in chapters.iter().enumerate() {
        if end_ms <= start_ms {
            continue;
        }
        if current_ms < start_ms || current_ms >= end_ms {
            continue;
        }
        let duration_ms = end_ms - start_ms;
        if duration_ms > max_chapter_duration_ms {
            continue;
        }
        let category = classify_chapter_title(title);
        if let Some(label) = category.skip_button_label() {
            return Some(SkippableChapterHit {
                chapter_index,
                category,
                start_ms,
                end_ms,
                label,
            });
        }
    }
    None
}

/// Per-media tracker that coordinates chapter skip prompts and one-shot solo auto-skips.
///
/// Tracking both dismissed and already-auto-skipped chapter indices guarantees that manually
/// seeking back into a previously skipped chapter never creates an infinite skip loop.
#[derive(Debug, Clone)]
pub struct ChapterSkipTracker {
    dismissed: BTreeSet<usize>,
    auto_skipped: BTreeSet<usize>,
    max_chapter_duration_ms: u64,
}

impl Default for ChapterSkipTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ChapterSkipTracker {
    /// Creates a new tracker using [`DEFAULT_MAX_SKIPPABLE_CHAPTER_MS`] (4 minutes).
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_chapter_duration_ms(DEFAULT_MAX_SKIPPABLE_CHAPTER_MS)
    }

    /// Creates a new tracker with a custom maximum skippable chapter duration in milliseconds.
    #[must_use]
    pub fn with_max_chapter_duration_ms(max_chapter_duration_ms: u64) -> Self {
        Self {
            dismissed: BTreeSet::new(),
            auto_skipped: BTreeSet::new(),
            max_chapter_duration_ms,
        }
    }

    /// Returns the configured maximum duration (in milliseconds) allowed for skippable chapters.
    #[must_use]
    pub fn max_chapter_duration_ms(&self) -> u64 {
        self.max_chapter_duration_ms
    }

    /// Clears all dismissed and auto-skipped chapter records. Call this whenever a new media file
    /// is loaded.
    pub fn reset(&mut self) {
        self.dismissed.clear();
        self.auto_skipped.clear();
    }

    /// Marks `chapter_index` as dismissed by the user so prompts and auto-skips are suppressed
    /// for that chapter until [`Self::reset`] is called.
    pub fn dismiss(&mut self, chapter_index: usize) {
        self.dismissed.insert(chapter_index);
    }

    /// Marks `chapter_index` as already auto-skipped so re-entering it via manual seek will not
    /// trigger another automatic seek.
    pub fn mark_auto_skipped(&mut self, chapter_index: usize) {
        self.auto_skipped.insert(chapter_index);
    }

    /// Returns `true` if `chapter_index` has been dismissed by the user.
    #[must_use]
    pub fn is_dismissed(&self, chapter_index: usize) -> bool {
        self.dismissed.contains(&chapter_index)
    }

    /// Returns `true` if `chapter_index` has already been auto-skipped for the current media.
    #[must_use]
    pub fn is_auto_skipped(&self, chapter_index: usize) -> bool {
        self.auto_skipped.contains(&chapter_index)
    }

    /// Evaluates the current playback position against `chapters`, `policy`, and Watch Party state.
    ///
    /// - Under [`ChapterSkipPolicy::Disabled`], always returns [`ChapterSkipDecision::None`].
    /// - Under [`ChapterSkipPolicy::ManualPrompt`], returns [`ChapterSkipDecision::Prompt`] for
    ///   non-dismissed skippable chapters.
    /// - Under [`ChapterSkipPolicy::AutoSkipSolo`]:
    ///   - When `in_watch_party` is `true`, falls back to [`ChapterSkipDecision::Prompt`] so
    ///     synchronized group playback is never disrupted.
    ///   - When solo and the chapter is [`ChapterCategory::Intro`], [`ChapterCategory::Recap`],
    ///     or [`ChapterCategory::Outro`] and has not yet been auto-skipped, records the index via
    ///     [`Self::mark_auto_skipped`] and returns [`ChapterSkipDecision::AutoSeek`] targeting
    ///     `hit.end_ms`.
    ///   - If the chapter was already auto-skipped (e.g., the user rewound into it) or is a
    ///     [`ChapterCategory::Preview`], falls back to [`ChapterSkipDecision::Prompt`].
    pub fn evaluate(
        &mut self,
        chapters: &[(u64, u64, &str)],
        current_ms: u64,
        policy: ChapterSkipPolicy,
        in_watch_party: bool,
    ) -> ChapterSkipDecision {
        if policy == ChapterSkipPolicy::Disabled {
            return ChapterSkipDecision::None;
        }

        let Some(hit) = find_skippable_chapter(chapters, current_ms, self.max_chapter_duration_ms)
        else {
            return ChapterSkipDecision::None;
        };

        if self.dismissed.contains(&hit.chapter_index) {
            return ChapterSkipDecision::None;
        }

        match policy {
            ChapterSkipPolicy::Disabled => ChapterSkipDecision::None,
            ChapterSkipPolicy::ManualPrompt => ChapterSkipDecision::Prompt(hit),
            ChapterSkipPolicy::AutoSkipSolo => {
                let auto_skippable_category = matches!(
                    hit.category,
                    ChapterCategory::Intro | ChapterCategory::Recap | ChapterCategory::Outro
                );
                if !in_watch_party
                    && auto_skippable_category
                    && !self.auto_skipped.contains(&hit.chapter_index)
                {
                    let target_ms = hit.end_ms;
                    self.mark_auto_skipped(hit.chapter_index);
                    ChapterSkipDecision::AutoSeek(target_ms, hit)
                } else {
                    ChapterSkipDecision::Prompt(hit)
                }
            }
        }
    }
}

/// Operating mode of the [`SleepTimer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SleepTimerMode {
    /// Sleep timer is inactive.
    #[default]
    Off,
    /// Countdown timer set to pause playback after `duration_secs` seconds.
    Countdown {
        /// Configured countdown duration in whole seconds.
        duration_secs: u64,
    },
    /// Pause playback automatically when the current media file reaches end-of-file.
    EndOfFile,
}

/// Event emitted by [`SleepTimer::tick`] or [`SleepTimer::on_eof`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepTimerEvent {
    /// No sleep action required.
    None,
    /// The sleep timer has expired; caller should pause playback immediately.
    PauseNow,
}

/// Playback sleep timer with a 5-second smooth audio fade-out before pausing.
///
/// All time-dependent methods accept an explicit monotonic [`Instant`] so callers and unit tests
/// remain completely deterministic without relying on wall-clock sleeps.
#[derive(Debug, Clone, Default)]
pub struct SleepTimer {
    mode: SleepTimerMode,
    deadline: Option<Instant>,
}

impl SleepTimer {
    /// Creates an inactive [`SleepTimer`] in [`SleepTimerMode::Off`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Arms a countdown sleep timer expiring at `now + duration`.
    pub fn set_countdown(&mut self, duration: Duration, now: Instant) {
        self.mode = SleepTimerMode::Countdown {
            duration_secs: duration.as_secs(),
        };
        self.deadline = Some(now.checked_add(duration).unwrap_or(now));
    }

    /// Arms the sleep timer to pause playback when the current file reaches end-of-file.
    pub fn set_end_of_file(&mut self) {
        self.mode = SleepTimerMode::EndOfFile;
        self.deadline = None;
    }

    /// Cancels any active sleep timer and returns to [`SleepTimerMode::Off`].
    pub fn cancel(&mut self) {
        self.mode = SleepTimerMode::Off;
        self.deadline = None;
    }

    /// Returns the current [`SleepTimerMode`].
    #[must_use]
    pub fn mode(&self) -> SleepTimerMode {
        self.mode
    }

    /// Returns `true` if the sleep timer is currently armed (`Countdown` or `EndOfFile`).
    #[must_use]
    pub fn is_active(&self) -> bool {
        !matches!(self.mode, SleepTimerMode::Off)
    }

    /// Returns the remaining countdown duration at `now`, or `None` if not in countdown mode.
    ///
    /// Once `now >= deadline`, returns `Some(Duration::ZERO)` until [`Self::tick`] consumes the
    /// expiry event.
    #[must_use]
    pub fn remaining(&self, now: Instant) -> Option<Duration> {
        match self.mode {
            SleepTimerMode::Countdown { .. } => self
                .deadline
                .map(|deadline| deadline.saturating_duration_since(now)),
            SleepTimerMode::Off | SleepTimerMode::EndOfFile => None,
        }
    }

    /// Formats the remaining sleep timer state for HUD/menu display.
    ///
    /// - Returns `None` when [`SleepTimerMode::Off`].
    /// - Returns `Some("End of file".to_string())` when [`SleepTimerMode::EndOfFile`].
    /// - Returns `Some("MM:SS")` (e.g., `"14:52"`) for countdowns under 1 hour, or
    ///   `Some("H:MM:SS")` for countdowns of 1 hour or longer.
    #[must_use]
    pub fn format_remaining(&self, now: Instant) -> Option<String> {
        match self.mode {
            SleepTimerMode::Off => None,
            SleepTimerMode::EndOfFile => Some("End of file".to_string()),
            SleepTimerMode::Countdown { .. } => {
                let rem = self.remaining(now)?;
                let total_secs = rem.as_secs();
                let hours = total_secs / 3600;
                let mins = (total_secs % 3600) / 60;
                let secs = total_secs % 60;
                if hours > 0 {
                    Some(format!("{hours}:{mins:02}:{secs:02}"))
                } else {
                    Some(format!("{mins:02}:{secs:02}"))
                }
            }
        }
    }

    /// Computes the smooth audio volume multiplier in `[0.0, 1.0]` at timestamp `now`.
    ///
    /// Returns `1.0` when inactive, in [`SleepTimerMode::EndOfFile`], or when more than
    /// [`SLEEP_TIMER_FADE_MS`] (5 seconds) remain on a countdown. During the final 5 seconds,
    /// smoothly attenuates from `1.0` down to `0.0` using a cubic smoothstep curve
    /// (`3t² - 2t³`) so audio fades gently without abrupt cutoff.
    #[must_use]
    pub fn fade_volume_multiplier(&self, now: Instant) -> f32 {
        let Some(rem) = self.remaining(now) else {
            return 1.0;
        };
        let rem_ms = rem.as_secs_f64() * 1000.0;
        let fade_ms = SLEEP_TIMER_FADE_MS as f64;
        if rem_ms >= fade_ms {
            return 1.0;
        }
        if rem_ms <= 0.0 {
            return 0.0;
        }
        let t = (rem_ms / fade_ms).clamp(0.0, 1.0);
        let smooth = t * t * (3.0 - 2.0 * t);
        smooth as f32
    }

    /// Advances countdown timer state at `now`.
    ///
    /// Returns [`SleepTimerEvent::PauseNow`] exactly once when the countdown reaches or passes
    /// its deadline, and immediately resets the timer to [`SleepTimerMode::Off`].
    pub fn tick(&mut self, now: Instant) -> SleepTimerEvent {
        if let (SleepTimerMode::Countdown { .. }, Some(deadline)) = (self.mode, self.deadline) {
            if now >= deadline {
                self.cancel();
                return SleepTimerEvent::PauseNow;
            }
        }
        SleepTimerEvent::None
    }

    /// Notifies the timer that the current media file has reached end-of-file.
    ///
    /// Returns [`SleepTimerEvent::PauseNow`] and resets to [`SleepTimerMode::Off`] if armed in
    /// [`SleepTimerMode::EndOfFile`] mode; otherwise returns [`SleepTimerEvent::None`].
    pub fn on_eof(&mut self) -> SleepTimerEvent {
        if self.mode == SleepTimerMode::EndOfFile {
            self.cancel();
            return SleepTimerEvent::PauseNow;
        }
        SleepTimerEvent::None
    }
}
