//! Slash-command lexer, grammar parser, and media control triggers.

use std::collections::HashMap;

use crate::error::ChatError;
use crate::export::{ChatExportFormat, TranscriptFormat};

/// Export format for the `/export [md|json]` slash command (alias for [`TranscriptFormat`]).
pub type ExportFormat = TranscriptFormat;

/// Parsed slash-command representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedSlashCommand {
    /// `/seek <time>`: Requests seek synchronization to target presentation timestamp in milliseconds.
    Seek {
        /// Absolute target timestamp in milliseconds.
        target_pts_ms: u64,
    },
    /// `/bookmark [label]`: Marks a timeline bookmark at current presentation timestamp.
    Bookmark {
        /// Bookmark label.
        label: Option<String>,
        /// Presentation timestamp in milliseconds.
        pts_ms: u64,
    },
    /// `/clip <start> <end> [label]`: Specifies a media interval for clipping.
    Clip {
        /// Start presentation timestamp in milliseconds.
        start_pts_ms: u64,
        /// End presentation timestamp in milliseconds.
        end_pts_ms: u64,
        /// Clip label.
        label: Option<String>,
    },
    /// `/poll "Question" "Option 1" "Option 2" ...`: Initiates a room voting poll.
    Poll {
        /// Question text.
        question: String,
        /// List of poll choice options.
        options: Vec<String>,
    },
    /// `/sync-status`: Requests a local synchronization diagnostics report.
    SyncStatus,
    /// `/help [command]`: Displays command summary or detailed manual for a specific command.
    Help {
        /// Optional command name to query help for.
        command: Option<String>,
    },
    /// `/clear`: Clears local chat history view and search index.
    Clear,
    /// `/loop [on|off|toggle]`: Toggles or explicitly sets repeat/loop playback mode.
    Loop {
        /// Optional explicit state (`Some(true)` for on, `Some(false)` for off, `None` for toggle).
        enabled: Option<bool>,
    },
    /// `/who`: Lists watch-party participants with host flag, ping, and readiness status.
    Who,
    /// `/mute [on|off|toggle]`: Toggles or explicitly sets audio mute state.
    Mute {
        /// Optional explicit state (`Some(true)` for on, `Some(false)` for off, `None` for toggle).
        enabled: Option<bool>,
    },
    /// `/speed <multiplier>`: Adjusts playback speed ratio (e.g. 1.25, 1.5, 1.0).
    Speed {
        /// Speed ratio scaled by 1000 (e.g. 1250 for 1.25x).
        speed_permille: u32,
    },
    /// `/audio-delay <offset_ms>`: Sets or adjusts audio presentation delay in milliseconds.
    AudioDelay {
        /// Delay in milliseconds.
        delay_ms: i64,
    },
    /// `/sub-delay <offset_ms>`: Sets or adjusts subtitle presentation delay in milliseconds.
    SubtitleDelay {
        /// Delay in milliseconds.
        delay_ms: i64,
    },
}

impl ParsedSlashCommand {
    /// Returns the speed ratio multiplier as an `f64` if this command is `Speed`.
    pub fn speed_ratio(&self) -> Option<f64> {
        match self {
            Self::Speed { speed_permille } => Some(*speed_permille as f64 / 1000.0),
            _ => None,
        }
    }
}

/// Type alias for `ParsedSlashCommand` conforming to the architectural contract.
pub type ParsedCommand = ParsedSlashCommand;

/// Parses a time string (HH:MM:SS.mmm, MM:SS, seconds, or relative offset +15s, -10s).
pub fn parse_time_to_ms(time_str: &str, current_pts_ms: Option<u64>) -> Result<u64, ChatError> {
    let s = time_str.trim();

    // Check relative offset: e.g. +15s, -10s
    if s.starts_with('+') || s.starts_with('-') {
        let is_neg = s.starts_with('-');
        let rest = &s[1..];
        if rest.starts_with('+') || rest.starts_with('-') {
            return Err(ChatError::InvalidCommand(format!("invalid relative time offset: {}", s)));
        }
        let num_str = rest.trim_end_matches(['s', 'S']);
        let secs: f64 = num_str.parse().map_err(|_| {
            ChatError::InvalidCommand(format!("invalid relative time offset: {}", s))
        })?;
        if !secs.is_finite() || secs < 0.0 || secs > 315_360_000.0 {
            return Err(ChatError::InvalidCommand(format!("relative time offset out of bounds: {}", s)));
        }
        let delta_ms = (secs * 1000.0) as u64;
        let base = current_pts_ms.unwrap_or(0);
        if is_neg {
            return Ok(base.saturating_sub(delta_ms));
        } else {
            return Ok(base.saturating_add(delta_ms));
        }
    }

    // Check HH:MM:SS or MM:SS
    if s.contains(':') {
        let parts: Vec<&str> = s.split(':').collect();
        match parts.len() {
            2 => {
                // MM:SS or MM:SS.mmm
                let mins: u64 = parts[0].parse().map_err(|_| {
                    ChatError::InvalidCommand(format!("invalid minutes in time: {}", s))
                })?;
                if mins > 5_256_000 {
                    return Err(ChatError::InvalidCommand(format!("minutes value out of reasonable range: {}", s)));
                }
                let secs: f64 = parts[1].parse().map_err(|_| {
                    ChatError::InvalidCommand(format!("invalid seconds in time: {}", s))
                })?;
                if !secs.is_finite() || secs < 0.0 || secs >= 60.0 {
                    return Err(ChatError::InvalidCommand(format!("invalid seconds in time: {}", s)));
                }
                let total_ms = mins * 60 * 1000 + (secs * 1000.0) as u64;
                return Ok(total_ms);
            }
            3 => {
                // HH:MM:SS or HH:MM:SS.mmm
                let hours: u64 = parts[0].parse().map_err(|_| {
                    ChatError::InvalidCommand(format!("invalid hours in time: {}", s))
                })?;
                if hours > 87_600 {
                    return Err(ChatError::InvalidCommand(format!("hours value out of reasonable range: {}", s)));
                }
                let mins: u64 = parts[1].parse().map_err(|_| {
                    ChatError::InvalidCommand(format!("invalid minutes in time: {}", s))
                })?;
                if mins >= 60 {
                    return Err(ChatError::InvalidCommand(format!("minutes must be < 60 in time: {}", s)));
                }
                let secs: f64 = parts[2].parse().map_err(|_| {
                    ChatError::InvalidCommand(format!("invalid seconds in time: {}", s))
                })?;
                if !secs.is_finite() || secs < 0.0 || secs >= 60.0 {
                    return Err(ChatError::InvalidCommand(format!("invalid seconds in time: {}", s)));
                }
                let total_ms = hours * 3600 * 1000 + mins * 60 * 1000 + (secs * 1000.0) as u64;
                return Ok(total_ms);
            }
            _ => return Err(ChatError::InvalidCommand(format!("malformed time string: {}", s))),
        }
    }

    // Raw seconds (e.g. "123.4")
    let raw_secs: f64 = s.trim_end_matches(['s', 'S']).parse().map_err(|_| {
        ChatError::InvalidCommand(format!("invalid numeric time string: {}", s))
    })?;
    if !raw_secs.is_finite() || raw_secs < 0.0 || raw_secs > 315_360_000.0 {
        return Err(ChatError::InvalidCommand(format!("time value out of reasonable range or non-finite: {}", s)));
    }
    Ok((raw_secs * 1000.0) as u64)
}

/// Slash command parser.
pub struct SlashCommandParser;

impl SlashCommandParser {
    /// Parses a chat slash command string into a `ParsedSlashCommand`.
    pub fn parse(input: &str, current_pts_ms: Option<u64>) -> Result<ParsedSlashCommand, ChatError> {
        let trimmed = input.trim();
        if !trimmed.starts_with('/') {
            return Err(ChatError::InvalidCommand("command must begin with /".into()));
        }

        let mut parts = trimmed[1..].split_whitespace();
        let cmd = parts
            .next()
            .ok_or_else(|| ChatError::InvalidCommand("empty slash command".into()))?;

        match cmd.to_lowercase().as_str() {
            "seek" => {
                let time_arg = parts
                    .next()
                    .ok_or_else(|| ChatError::InvalidCommand("/seek requires a time parameter".into()))?;
                let target_pts_ms = parse_time_to_ms(time_arg, current_pts_ms)?;
                Ok(ParsedSlashCommand::Seek { target_pts_ms })
            }
            "bookmark" => {
                let rest: Vec<&str> = parts.collect();
                let label = if rest.is_empty() {
                    None
                } else {
                    Some(rest.join(" ").trim_matches('"').to_string())
                };
                let pts_ms = current_pts_ms.unwrap_or(0);
                Ok(ParsedSlashCommand::Bookmark { label, pts_ms })
            }
            "clip" => {
                let raw_tokens: Vec<&str> = parts
                    .filter(|tok| !tok.eq_ignore_ascii_case("--accurate"))
                    .collect();
                let mut filtered = raw_tokens.into_iter();
                let start_arg = filtered
                    .next()
                    .ok_or_else(|| ChatError::InvalidCommand("/clip requires start and end times".into()))?;
                let end_arg = filtered
                    .next()
                    .ok_or_else(|| ChatError::InvalidCommand("/clip requires an end time".into()))?;
                let rest: Vec<&str> = filtered.collect();
                let label = if rest.is_empty() {
                    None
                } else {
                    Some(rest.join(" ").trim_matches('"').to_string())
                };
                let start_pts_ms = parse_time_to_ms(start_arg, current_pts_ms)?;
                let end_pts_ms = parse_time_to_ms(end_arg, current_pts_ms)?;
                if start_pts_ms > end_pts_ms {
                    return Err(ChatError::InvalidCommand(format!(
                        "/clip start time ({} ms) cannot be greater than end time ({} ms)",
                        start_pts_ms, end_pts_ms
                    )));
                }
                Ok(ParsedSlashCommand::Clip {
                    start_pts_ms,
                    end_pts_ms,
                    label,
                })
            }
            "poll" => {
                let after_slash_trimmed = trimmed[1..].trim_start();
                let remaining = if after_slash_trimmed.len() >= cmd.len() {
                    after_slash_trimmed[cmd.len()..].trim()
                } else {
                    ""
                };
                if remaining.contains('|') {
                    // Pipe-delimited: /poll <question> | <opt1> | <opt2> ...
                    let pipe_parts: Vec<&str> = remaining
                        .split('|')
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if pipe_parts.len() < 2 {
                        return Err(ChatError::InvalidCommand(
                            "/poll with pipes requires a question and at least one option: /poll <question> | <opt1> | <opt2>".into(),
                        ));
                    }
                    let question = pipe_parts[0].trim_matches('"').to_string();
                    let options: Vec<String> = pipe_parts[1..]
                        .iter()
                        .map(|s| s.trim_matches('"').to_string())
                        .collect();
                    Ok(ParsedSlashCommand::Poll { question, options })
                } else {
                    // Quote-delimited: /poll "Question" "Opt1" "Opt2" ...
                    let mut quoted = Vec::new();
                    let mut in_quotes = false;
                    let mut current = String::new();

                    for c in remaining.chars() {
                        if c == '"' {
                            if in_quotes {
                                quoted.push(current.clone());
                                current.clear();
                                in_quotes = false;
                            } else {
                                in_quotes = true;
                            }
                        } else if in_quotes {
                            current.push(c);
                        }
                    }

                    if quoted.len() < 2 {
                        return Err(ChatError::InvalidCommand(
                            "/poll requires a question and at least one option (use quotes: /poll \"Question\" \"Opt1\" or pipes: /poll Question | Opt1 | Opt2)".into(),
                        ));
                    }

                    let question = quoted.remove(0);
                    Ok(ParsedSlashCommand::Poll {
                        question,
                        options: quoted,
                    })
                }
            }
            "sync-status" => Ok(ParsedSlashCommand::SyncStatus),
            "help" | "?" => {
                let command = parts.next().map(|s| s.trim_start_matches('/').to_string());
                Ok(ParsedSlashCommand::Help { command })
            }
            "clear" | "cls" => {
                if let Some(arg) = parts.next() {
                    parse_clear_mode_arg(arg)?;
                }
                Ok(ParsedSlashCommand::Clear)
            }
            "loop" | "repeat" => {
                let arg = parts.next().map(|s| s.to_lowercase());
                let enabled = match arg.as_deref() {
                    Some("on") | Some("true") | Some("1") => Some(true),
                    Some("off") | Some("false") | Some("0") => Some(false),
                    Some("toggle") | None => None,
                    Some(other) => {
                        return Err(ChatError::InvalidCommand(format!(
                            "invalid /loop argument: {} (expected on, off, or toggle)",
                            other
                        )))
                    }
                };
                Ok(ParsedSlashCommand::Loop { enabled })
            }
            "who" | "users" | "members" => Ok(ParsedSlashCommand::Who),
            "mute" => {
                let arg = parts.next().map(|s| s.to_lowercase());
                let enabled = match arg.as_deref() {
                    Some("on") | Some("true") | Some("1") => Some(true),
                    Some("off") | Some("false") | Some("0") => Some(false),
                    Some("toggle") | None => None,
                    Some(other) => {
                        return Err(ChatError::InvalidCommand(format!(
                            "invalid /mute argument: {} (expected on, off, or toggle)",
                            other
                        )))
                    }
                };
                Ok(ParsedSlashCommand::Mute { enabled })
            }
            "unmute" => Ok(ParsedSlashCommand::Mute {
                enabled: Some(false),
            }),
            "speed" | "rate" => {
                let ratio_str = parts.next().ok_or_else(|| {
                    ChatError::InvalidCommand("/speed requires a multiplier (e.g. 1.25)".into())
                })?;
                let num_str = ratio_str.trim_end_matches(['x', 'X']);
                let ratio: f64 = num_str.parse().map_err(|_| {
                    ChatError::InvalidCommand(format!("invalid speed multiplier: {}", ratio_str))
                })?;
                if !ratio.is_finite() || ratio < 0.25 || ratio > 4.0 {
                    return Err(ChatError::InvalidCommand(format!(
                        "speed multiplier out of bounds [0.25, 4.0]: {}",
                        ratio
                    )));
                }
                let speed_permille = (ratio * 1000.0).round() as u32;
                Ok(ParsedSlashCommand::Speed { speed_permille })
            }
            "audio-delay" | "adelay" => {
                let arg = parts.next().ok_or_else(|| {
                    ChatError::InvalidCommand(
                        "/audio-delay requires an offset in ms (e.g. +100 or -50)".into(),
                    )
                })?;
                let delay_ms = parse_delay_ms(arg)?;
                Ok(ParsedSlashCommand::AudioDelay { delay_ms })
            }
            "sub-delay" | "sdelay" | "subtitle-delay" => {
                let arg = parts.next().ok_or_else(|| {
                    ChatError::InvalidCommand(
                        "/sub-delay requires an offset in ms (e.g. +200 or -100)".into(),
                    )
                })?;
                let delay_ms = parse_delay_ms(arg)?;
                Ok(ParsedSlashCommand::SubtitleDelay { delay_ms })
            }
            "delay" => {
                let target = parts.next().ok_or_else(|| {
                    ChatError::InvalidCommand(
                        "/delay requires target ('audio' or 'sub') and offset in ms".into(),
                    )
                })?;
                let arg = parts.next().ok_or_else(|| {
                    ChatError::InvalidCommand(
                        "/delay requires an offset in ms (e.g. /delay audio +50)".into(),
                    )
                })?;
                let delay_ms = parse_delay_ms(arg)?;
                match target.to_lowercase().as_str() {
                    "audio" | "a" => Ok(ParsedSlashCommand::AudioDelay { delay_ms }),
                    "sub" | "subtitle" | "s" => Ok(ParsedSlashCommand::SubtitleDelay { delay_ms }),
                    other => Err(ChatError::InvalidCommand(format!(
                        "unknown delay target: {} (expected 'audio' or 'sub')",
                        other
                    ))),
                }
            }
            other => Err(ChatError::InvalidCommand(format!(
                "unrecognized slash command: /{}",
                other
            ))),
        }
    }
}

/// Returns `true` if `input` is a `/clip` slash command specifying the `--accurate`
/// frame-accurate re-encode flag.
pub fn parse_clip_frame_accurate(input: &str) -> bool {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return false;
    }
    let mut parts = trimmed[1..].split_whitespace();
    let Some(cmd) = parts.next() else {
        return false;
    };
    if !cmd.eq_ignore_ascii_case("clip") {
        return false;
    }
    parts.any(|tok| tok.eq_ignore_ascii_case("--accurate"))
}

/// Scope of a `/clear` command log rotation / compaction operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClearMode {
    /// Clears chat messages while preserving persistent `/bookmark` timeline pins,
    /// then compacts/rotates `syncplay_chat.bin` via [`crate::ChatStore::compact`].
    #[default]
    PreserveBookmarks,
    /// Clears all records including persistent bookmarks and compacts `syncplay_chat.bin`.
    All,
}

fn parse_clear_mode_arg(arg: &str) -> Result<ClearMode, ChatError> {
    match arg.to_lowercase().as_str() {
        "all" | "--all" | "--hard" | "hard" => Ok(ClearMode::All),
        "compact" | "log" | "rotate" | "--keep-bookmarks" | "keep-bookmarks" => {
            Ok(ClearMode::PreserveBookmarks)
        }
        other => Err(ChatError::InvalidCommand(format!(
            "invalid /clear argument: {} (expected 'all', '--all', 'compact', or '--keep-bookmarks')",
            other
        ))),
    }
}

/// Parses a `/clear` (or `/cls`) command into its [`ClearMode`] for [`crate::ChatStore`] log rotation.
///
/// Returns:
/// - `None` if `input` is not a `/clear` or `/cls` command.
/// - `Some(Ok(ClearMode::PreserveBookmarks))` for `/clear`, `/cls`, `/clear compact`, or `/clear --keep-bookmarks`.
/// - `Some(Ok(ClearMode::All))` for `/clear all` or `/clear --all`.
/// - `Some(Err(ChatError::InvalidCommand(_)))` for unrecognized `/clear` flags.
pub fn parse_clear_mode(input: &str) -> Option<Result<ClearMode, ChatError>> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed[1..].split_whitespace();
    let cmd = parts.next()?;
    if !cmd.eq_ignore_ascii_case("clear") && !cmd.eq_ignore_ascii_case("cls") {
        return None;
    }
    match parts.next() {
        None => Some(Ok(ClearMode::PreserveBookmarks)),
        Some(arg) => Some(parse_clear_mode_arg(arg)),
    }
}

/// Parses a `/vote <1-based-option>` command if `input` starts with `/vote`.
///
/// Returns `None` if `input` is not a `/vote` command, `Some(Ok(option_index))` for a valid
/// 0-based poll option index, or `Some(Err(ChatError))` if the `/vote` arguments are invalid.
pub fn parse_vote_command(input: &str) -> Option<Result<usize, ChatError>> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed[1..].split_whitespace();
    let cmd = parts.next()?;
    if !cmd.eq_ignore_ascii_case("vote") {
        return None;
    }
    let Some(raw) = parts.next() else {
        return Some(Err(ChatError::InvalidCommand(
            "/vote requires a 1-based option number (e.g. /vote 1)".into(),
        )));
    };
    let Ok(one_based) = raw.parse::<usize>() else {
        return Some(Err(ChatError::InvalidCommand(format!(
            "invalid /vote option number: {}",
            raw
        ))));
    };
    if one_based == 0 {
        return Some(Err(ChatError::InvalidCommand(
            "/vote option numbers are 1-based (use /vote 1 for the first option)".into(),
        )));
    }
    Some(Ok(one_based - 1))
}

/// Parses a `/poll close` command (case-insensitive).
///
/// Returns `true` when `input` requests closing the active watch-party poll.
pub fn parse_poll_close_command(input: &str) -> bool {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return false;
    }
    let mut parts = trimmed[1..].split_whitespace();
    let Some(cmd) = parts.next() else {
        return false;
    };
    let Some(sub) = parts.next() else {
        return false;
    };
    cmd.eq_ignore_ascii_case("poll") && sub.eq_ignore_ascii_case("close") && parts.next().is_none()
}

/// Parses a `/transfer-host <user>` command for voluntary watch-party host handoff.
///
/// Returns:
/// - `None` if `input` is not a `/transfer-host` command.
/// - `Some(Ok(username))` when a non-empty target username is provided.
/// - `Some(Err(ChatError::InvalidCommand(_)))` when the target username is missing.
pub fn parse_transfer_host_command(input: &str) -> Option<Result<String, ChatError>> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let after_slash = trimmed[1..].trim_start();
    let mut parts = after_slash.split_whitespace();
    let cmd = parts.next()?;
    if !cmd.eq_ignore_ascii_case("transfer-host") {
        return None;
    }
    let rest = after_slash[cmd.len()..].trim().trim_matches('"').trim();
    if rest.is_empty() {
        return Some(Err(ChatError::InvalidCommand(
            "/transfer-host requires a target username (e.g. /transfer-host Alice)".into(),
        )));
    }
    Some(Ok(rest.to_string()))
}

/// Action parsed from a `/dj` host playback-control lock command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DjCommand {
    /// Query current DJ lock status (`/dj`).
    Status,
    /// Enable host-only / DJ playback control lock (`/dj on`).
    Enable,
    /// Disable host-only / DJ playback control lock (`/dj off`).
    Disable,
    /// Grant playback control permission to a username (`/dj allow <user>`).
    Allow(String),
    /// Revoke playback control permission from a username (`/dj deny <user>`).
    Deny(String),
}

/// Parses a `/dj [on|off|allow <user>|deny <user>]` command.
///
/// Returns `None` if `input` is not a `/dj` command, `Some(Ok(DjCommand))` for valid usage,
/// or `Some(Err(ChatError::InvalidCommand(_)))` for invalid arguments.
pub fn parse_dj_command(input: &str) -> Option<Result<DjCommand, ChatError>> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let after_slash = trimmed[1..].trim_start();
    let mut parts = after_slash.split_whitespace();
    let cmd = parts.next()?;
    if !cmd.eq_ignore_ascii_case("dj") {
        return None;
    }
    let Some(sub) = parts.next() else {
        return Some(Ok(DjCommand::Status));
    };
    let sub_lower = sub.to_lowercase();
    match sub_lower.as_str() {
        "on" | "lock" | "enable" => Some(Ok(DjCommand::Enable)),
        "off" | "unlock" | "disable" => Some(Ok(DjCommand::Disable)),
        "allow" | "add" => {
            let user_rest: Vec<&str> = parts.collect();
            let user = user_rest.join(" ").trim_matches('"').trim().to_string();
            if user.is_empty() {
                Some(Err(ChatError::InvalidCommand(
                    "/dj allow requires a username (e.g. /dj allow Alice)".into(),
                )))
            } else {
                Some(Ok(DjCommand::Allow(user)))
            }
        }
        "deny" | "remove" | "revoke" => {
            let user_rest: Vec<&str> = parts.collect();
            let user = user_rest.join(" ").trim_matches('"').trim().to_string();
            if user.is_empty() {
                Some(Err(ChatError::InvalidCommand(
                    "/dj deny requires a username (e.g. /dj deny Alice)".into(),
                )))
            } else {
                Some(Ok(DjCommand::Deny(user)))
            }
        }
        "status" => Some(Ok(DjCommand::Status)),
        other => Some(Err(ChatError::InvalidCommand(format!(
            "invalid /dj argument: {} (expected on, off, allow <user>, or deny <user>)",
            other
        )))),
    }
}

/// Parses an `/export [md|json]` slash command into its [`ExportFormat`].
///
/// Returns:
/// - `None` if `input` is not an `/export` command.
/// - `Some(Ok(ExportFormat::Markdown))` for `/export`, `/export md`, or `/export markdown`.
/// - `Some(Ok(ExportFormat::Json))` for `/export json`.
/// - `Some(Err(ChatError::InvalidCommand(_)))` for unrecognized format arguments.
pub fn parse_export_command(input: &str) -> Option<Result<ExportFormat, ChatError>> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed[1..].split_whitespace();
    let cmd = parts.next()?;
    if !cmd.eq_ignore_ascii_case("export") {
        return None;
    }
    match parts.next() {
        None => Some(Ok(ExportFormat::Markdown)),
        Some(arg) => match arg.to_lowercase().as_str() {
            "md" | "markdown" => Some(Ok(ExportFormat::Markdown)),
            "json" => Some(Ok(ExportFormat::Json)),
            other => Some(Err(ChatError::InvalidCommand(format!(
                "invalid /export format: {} (expected 'md' or 'json')",
                other
            )))),
        },
    }
}

/// Moderation and chat-export slash commands parsed without breaking exhaustive matches on
/// [`ParsedSlashCommand`] across sibling crates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModerationOrExportCommand {
    /// `/kick <user> [reason]`: Removes a participant from the room.
    Kick {
        /// Target participant username.
        target: String,
        /// Optional moderation reason.
        reason: Option<String>,
    },
    /// `/ban <user> [reason]`: Bans a participant from rejoining the room.
    Ban {
        /// Target participant username.
        target: String,
        /// Optional moderation reason.
        reason: Option<String>,
    },
    /// `/unban <user>`: Revokes an active ban for a participant username.
    Unban {
        /// Target participant username.
        target: String,
    },
    /// `/lock` or `/unlock`: Locks or unlocks the room against new joins.
    RoomLock {
        /// `true` to lock the room, `false` to unlock it.
        locked: bool,
    },
    /// `/export-chat [md|txt|jsonl|bookmarks]`: Exports chat transcript or bookmark cue sheet.
    ExportChat {
        /// Selected export format (defaults to [`ChatExportFormat::Markdown`]).
        format: ChatExportFormat,
    },
}

/// Splits a command argument tail into `(target_username, optional_reason)`, supporting double-quoted
/// usernames containing spaces.
fn parse_target_and_reason(rest: &str, usage: &str) -> Result<(String, Option<String>), ChatError> {
    let s = rest.trim();
    if s.is_empty() {
        return Err(ChatError::InvalidCommand(usage.to_string()));
    }

    if let Some(after_open) = s.strip_prefix('"') {
        let Some(close_idx) = after_open.find('"') else {
            return Err(ChatError::InvalidCommand(format!(
                "unterminated quote in target username ({})",
                usage
            )));
        };
        let target = after_open[..close_idx].trim();
        if target.is_empty() {
            return Err(ChatError::InvalidCommand(usage.to_string()));
        }
        let reason_str = after_open[close_idx + 1..].trim();
        let reason = if reason_str.is_empty() {
            None
        } else {
            Some(reason_str.to_string())
        };
        Ok((target.to_string(), reason))
    } else {
        let mut iter = s.splitn(2, char::is_whitespace);
        let target = iter.next().unwrap_or("").trim();
        if target.is_empty() {
            return Err(ChatError::InvalidCommand(usage.to_string()));
        }
        let reason_str = iter.next().map(str::trim).unwrap_or("");
        let reason = if reason_str.is_empty() {
            None
        } else {
            Some(reason_str.to_string())
        };
        Ok((target.to_string(), reason))
    }
}

/// Parses moderation and chat-export slash commands:
/// - `/kick <user> [reason]`
/// - `/ban <user> [reason]`
/// - `/unban <user>`
/// - `/lock`
/// - `/unlock`
/// - `/export-chat [md|txt|jsonl|bookmarks]`
///
/// Returns `None` if `input` does not match one of these commands.
pub fn parse_moderation_or_export_command(
    input: &str,
) -> Option<Result<ModerationOrExportCommand, ChatError>> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let after_slash = trimmed[1..].trim_start();
    let mut parts = after_slash.split_whitespace();
    let cmd = parts.next()?;
    let rest = after_slash[cmd.len()..].trim();

    match cmd.to_ascii_lowercase().as_str() {
        "kick" => {
            let res = parse_target_and_reason(rest, "/kick requires a target username (e.g. /kick Alice [reason])")
                .map(|(target, reason)| ModerationOrExportCommand::Kick { target, reason });
            Some(res)
        }
        "ban" => {
            let res = parse_target_and_reason(rest, "/ban requires a target username (e.g. /ban Bob [reason])")
                .map(|(target, reason)| ModerationOrExportCommand::Ban { target, reason });
            Some(res)
        }
        "unban" => {
            let target = rest.trim_matches('"').trim();
            if target.is_empty() {
                Some(Err(ChatError::InvalidCommand(
                    "/unban requires a target username (e.g. /unban Bob)".into(),
                )))
            } else {
                Some(Ok(ModerationOrExportCommand::Unban {
                    target: target.to_string(),
                }))
            }
        }
        "lock" => Some(Ok(ModerationOrExportCommand::RoomLock { locked: true })),
        "unlock" => Some(Ok(ModerationOrExportCommand::RoomLock { locked: false })),
        "export-chat" => match parts.next() {
            None => Some(Ok(ModerationOrExportCommand::ExportChat {
                format: ChatExportFormat::Markdown,
            })),
            Some(arg) => match ChatExportFormat::parse(arg) {
                Some(format) => Some(Ok(ModerationOrExportCommand::ExportChat { format })),
                None => Some(Err(ChatError::InvalidCommand(format!(
                    "invalid /export-chat format: {} (expected 'md', 'txt', 'jsonl', or 'bookmarks')",
                    arg
                )))),
            },
        },
        _ => None,
    }
}

/// Helper parsing signed millisecond delay strings (e.g. `"+100"`, `"-50"`, `"150ms"`, `"+1.5s"`).
pub fn parse_delay_ms(s: &str) -> Result<i64, ChatError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err(ChatError::InvalidCommand("empty delay value".into()));
    }

    let val = if trimmed.ends_with("ms") || trimmed.ends_with("MS") {
        let stripped = trimmed[..trimmed.len() - 2].trim();
        stripped.parse::<i64>().map_err(|_| {
            ChatError::InvalidCommand(format!(
                "invalid delay value: {} (expected integer milliseconds)",
                s
            ))
        })?
    } else if (trimmed.ends_with('s') || trimmed.ends_with('S')) && !trimmed.ends_with("ms") && !trimmed.ends_with("MS") {
        let stripped = trimmed[..trimmed.len() - 1].trim();
        let secs = stripped.parse::<f64>().map_err(|_| {
            ChatError::InvalidCommand(format!(
                "invalid delay value: {} (expected numeric seconds)",
                s
            ))
        })?;
        if !secs.is_finite() {
            return Err(ChatError::InvalidCommand(format!("non-finite delay value: {}", s)));
        }
        (secs * 1000.0).round() as i64
    } else {
        trimmed.parse::<i64>().map_err(|_| {
            ChatError::InvalidCommand(format!(
                "invalid delay value: {} (expected integer milliseconds)",
                s
            ))
        })?
    };

    if !(-5000..=5000).contains(&val) {
        return Err(ChatError::InvalidCommand(format!(
            "delay value {} ms out of bounds [-5000, 5000]",
            val
        )));
    }
    Ok(val)
}

/// Media timestamp bookmark created via `/bookmark`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bookmark {
    /// Optional descriptive label for the bookmark.
    pub label: Option<String>,
    /// Presentation timestamp in milliseconds.
    pub pts_ms: u64,
    /// Wall-clock creation timestamp in milliseconds.
    pub created_at_ms: u64,
}

/// Media clip definition created via `/clip`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipDefinition {
    /// Start presentation timestamp in milliseconds.
    pub start_pts_ms: u64,
    /// End presentation timestamp in milliseconds.
    pub end_pts_ms: u64,
    /// Optional clip title or description.
    pub title: Option<String>,
}

/// Active voting poll created via `/poll`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivePoll {
    /// Unique identifier for this poll.
    pub poll_id: u32,
    /// Poll question.
    pub question: String,
    /// List of choice options.
    pub options: Vec<String>,
    /// Vote counts per option.
    pub votes: Vec<u32>,
    /// Wall-clock creation timestamp in milliseconds.
    pub created_at_ms: u64,
}

/// Synchronization diagnostics used for formatting `/sync-status` reports.
#[derive(Debug, Clone, PartialEq)]
pub struct SyncDiagnostics {
    /// Round-trip time in milliseconds.
    pub rtt_ms: f64,
    /// Clock offset in milliseconds.
    pub clock_offset_ms: f64,
    /// PLL playback speed multiplier (e.g. 1.000).
    pub speed_multiplier: f64,
    /// Number of connected peers.
    pub peer_count: usize,
    /// Current media presentation timestamp in milliseconds.
    pub current_pts_ms: u64,
    /// Whether playback is currently paused.
    pub is_paused: bool,
    /// Current PLL zone name (e.g. "Deadband", "MicroSpeed", "HardSeek").
    pub pll_zone: String,
}

impl Default for SyncDiagnostics {
    fn default() -> Self {
        Self {
            rtt_ms: 0.0,
            clock_offset_ms: 0.0,
            speed_multiplier: 1.0,
            peer_count: 0,
            current_pts_ms: 0,
            is_paused: false,
            pll_zone: "Deadband".to_string(),
        }
    }
}

/// Formats a diagnostics snapshot into a human-readable synchronization status report.
pub fn format_sync_status_report(diag: &SyncDiagnostics) -> String {
    format!(
        "=== Syncverse Sync Status ===\n\
         • Playback PTS:   {:.3}s ({} ms)\n\
         • State:          {}\n\
         • Clock Offset θ: {:+.2} ms\n\
         • Round-Trip RTT: {:.2} ms\n\
         • Speed Steering: {:.4}x\n\
         • PLL Zone:       {}\n\
         • Connected Peers: {}\n\
         ================================",
        diag.current_pts_ms as f64 / 1000.0,
        diag.current_pts_ms,
        if diag.is_paused { "PAUSED" } else { "PLAYING" },
        diag.clock_offset_ms,
        diag.rtt_ms,
        diag.speed_multiplier,
        diag.pll_zone,
        diag.peer_count,
    )
}

/// Summary information for a room participant for `/who` command status reporting.
#[derive(Debug, Clone, PartialEq)]
pub struct RoomMemberSummary {
    /// Member display username.
    pub username: String,
    /// Whether this user is the local user.
    pub is_local: bool,
    /// Whether this user is the room host.
    pub is_host: bool,
    /// Round-trip time in milliseconds.
    pub rtt_ms: f64,
    /// Readiness state ("Ready to Watch" vs "Not Ready").
    pub is_ready: bool,
    /// Loaded media filename if any.
    pub file_name: Option<String>,
}

/// Formats detailed documentation for slash commands.
pub fn format_help(command: Option<&str>) -> String {
    match command.map(|s| s.trim_start_matches('/').to_lowercase()).as_deref() {
        Some("seek") => "📖 /seek <time>\nSeek presentation to target timestamp.\nExamples: /seek 01:23:45, /seek 14:30, /seek +15s, /seek -10s".to_string(),
        Some("bookmark") => "📖 /bookmark [label]\nCreates a timestamped bookmark on the timeline.\nExample: /bookmark Opening Theme".to_string(),
        Some("clip") => "📖 /clip <start> <end> [label]\nDefines a clipped highlight interval.\nExample: /clip 01:00 02:30 Epic Battle".to_string(),
        Some("poll") => "📖 /poll <question> | <opt1> | <opt2> ...\nStarts an interactive watch-party room poll, or /poll close to lock voting and show final results.\nExample: /poll Favorite Character? | Alice | Bob".to_string(),
        Some("vote") => "📖 /vote <number>\nCasts or updates your vote on the active room poll (1-based option number).\nExample: /vote 1".to_string(),
        Some("dj") => "📖 /dj [on|off|allow <user>|deny <user>]\nControls DJ / host-only playback control lock for the room.\nExample: /dj on, /dj allow Alice, /dj off".to_string(),
        Some("transfer-host") => "📖 /transfer-host <user>\nVoluntarily hands off watch-party host authority to another connected peer.\nExample: /transfer-host Alice".to_string(),
        Some("sync-status") => "📖 /sync-status\nDisplays real-time synchronization metrics (phase error, RTT, PLL zone).".to_string(),
        Some("clear") | Some("cls") => "📖 /clear [all|compact]\nClears the local watch-party chat view, rotates/compacts syncplay_chat.bin (preserving bookmarks by default; pass 'all' to clear bookmarks too).".to_string(),
        Some("export") => "📖 /export [md|json]\nExports the room chat transcript to a Markdown (.md) or JSON (.json) file.\nExample: /export, /export md, /export json".to_string(),
        Some("export-chat") => "📖 /export-chat [md|txt|jsonl|bookmarks]\nExports the room chat transcript or bookmarks cue sheet.\nExample: /export-chat, /export-chat jsonl, /export-chat bookmarks".to_string(),
        Some("kick") => "📖 /kick <user> [reason]\nKicks a participant from the watch-party room (host/moderator only).\nExample: /kick Alice spamming".to_string(),
        Some("ban") => "📖 /ban <user> [reason]\nBans a participant from rejoining the watch-party room (host/moderator only).\nExample: /ban Bob spoilers".to_string(),
        Some("unban") => "📖 /unban <user>\nRemoves a ban for a participant username (host/moderator only).\nExample: /unban Bob".to_string(),
        Some("lock") => "📖 /lock\nLocks the watch-party room against new joins.".to_string(),
        Some("unlock") => "📖 /unlock\nUnlocks the watch-party room to allow new joins.".to_string(),
        Some("loop") | Some("repeat") => "📖 /loop [on|off|toggle]\nToggles or sets video repeat / loop playback mode.\nExample: /loop on, /loop off, /loop".to_string(),
        Some("who") | Some("users") | Some("members") => "📖 /who\nLists all connected watch-party participants, latency (RTT), and readiness.".to_string(),
        Some("mute") | Some("unmute") => "📖 /mute [on|off|toggle]\nMutes or unmutes local audio output.".to_string(),
        Some("speed") | Some("rate") => "📖 /speed <multiplier>\nSets playback speed ratio between 0.25x and 4.0x.\nExample: /speed 1.25, /speed 1.5, /speed 1.0".to_string(),
        Some("audio-delay") | Some("adelay") => "📖 /audio-delay <offset_ms>\nAdjusts audio presentation delay (-5000ms to +5000ms).\nExample: /audio-delay +100, /audio-delay -50".to_string(),
        Some("sub-delay") | Some("sdelay") | Some("subtitle-delay") => "📖 /sub-delay <offset_ms>\nAdjusts subtitle presentation delay (-5000ms to +5000ms).\nExample: /sub-delay +200, /sub-delay -150".to_string(),
        _ => "📖 Supported Slash Commands:\n\
             • /seek <time> — Seek to position (e.g. /seek 01:23:45 or +15s)\n\
             • /bookmark [label] — Bookmark current timestamp\n\
             • /clip <start> <end> [label] — Highlight interval\n\
             • /poll <question> | <opt1> | <opt2> — Create a poll\n\
             • /sync-status — Diagnostics & PLL health\n\
             • /who — Active participants list & pings\n\
             • /loop [on|off] — Repeat playback mode\n\
             • /mute [on|off] — Toggle audio mute\n\
             • /speed <multiplier> — Set playback rate (e.g. 1.25)\n\
             • /audio-delay <ms> — Adjust audio sync offset\n\
             • /sub-delay <ms> — Adjust subtitle sync offset\n\
             • /clear — Clear local chat history\n\
             • /help [cmd] — Detailed command manual".to_string(),
    }
}

/// Formats a list of room participants into a `/who` report table.
pub fn format_who_report(members: &[RoomMemberSummary]) -> String {
    if members.is_empty() {
        return "👥 Watch Party: No peers connected (solo playback)".to_string();
    }
    let mut out = format!(
        "👥 Watch Party ({} participant{}):\n",
        members.len(),
        if members.len() == 1 { "" } else { "s" }
    );
    for m in members {
        let host_tag = if m.is_host { " [HOST]" } else { "" };
        let local_tag = if m.is_local { " (You)" } else { "" };
        let ready_icon = if m.is_ready { "✓" } else { "⏳" };
        let file_info = match &m.file_name {
            Some(f) => format!(" | file: {}", f),
            None => " | no file loaded".to_string(),
        };
        out.push_str(&format!(
            "  {} {}{}{} — ping: {:.1}ms{}\n",
            ready_icon, m.username, local_tag, host_tag, m.rtt_ms, file_info
        ));
    }
    out.trim_end().to_string()
}

/// Resulting action produced by the `SlashCommandDispatcher`.
#[derive(Debug, Clone, PartialEq)]
pub enum DispatchAction {
    /// Seek event to target PTS in milliseconds.
    Seek {
        /// Target presentation timestamp in milliseconds.
        target_pts_ms: u64,
    },
    /// Created media timestamp bookmark.
    Bookmark(Bookmark),
    /// Created clip definition with start/end media timestamps.
    Clip(ClipDefinition),
    /// Created active poll.
    Poll(ActivePoll),
    /// Formatted synchronization diagnostic report string.
    SyncStatus {
        /// Formatted diagnostic report text.
        report: String,
        /// Underlying diagnostics snapshot.
        diagnostics: SyncDiagnostics,
    },
    /// Formatted help documentation text.
    Help {
        /// Help text.
        text: String,
    },
    /// Clears the local chat view.
    ClearChat,
    /// Loop mode change.
    ToggleLoop {
        /// Explicit state: `Some(true)` for on, `Some(false)` for off, `None` for toggle.
        enabled: Option<bool>,
    },
    /// Formatted active room participants list.
    Who {
        /// Formatted participants report text.
        report: String,
    },
    /// Audio mute toggle or set.
    ToggleMute {
        /// Explicit state: `Some(true)` for on, `Some(false)` for off, `None` for toggle.
        enabled: Option<bool>,
    },
    /// Sets playback speed multiplier.
    SetSpeed {
        /// Speed ratio (e.g. 1.0, 1.25, 1.5).
        ratio: f64,
    },
    /// Sets audio presentation delay.
    SetAudioDelay {
        /// Audio delay in milliseconds.
        delay_ms: i64,
    },
    /// Sets subtitle presentation delay.
    SetSubtitleDelay {
        /// Subtitle delay in milliseconds.
        delay_ms: i64,
    },
}

/// Dispatcher that parses slash-command strings and transforms them into executable room/sync actions.
#[derive(Debug, Default)]
pub struct SlashCommandDispatcher {
    bookmarks: Vec<Bookmark>,
    clips: Vec<ClipDefinition>,
    active_poll: Option<ActivePoll>,
    active_poll_closed: bool,
    /// Per-sender vote deduplication table mapping `sender_id -> chosen option_index` for `active_poll`.
    poll_voters: HashMap<[u8; 16], usize>,
    next_poll_id: u32,
    sync_diagnostics: Option<SyncDiagnostics>,
    room_members: Vec<RoomMemberSummary>,
}

impl SlashCommandDispatcher {
    /// Creates a new dispatcher.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets or updates the current sync diagnostics provider.
    pub fn set_sync_diagnostics(&mut self, diag: SyncDiagnostics) {
        self.sync_diagnostics = Some(diag);
    }

    /// Sets or updates the current room members summary for `/who` reporting.
    pub fn set_room_members(&mut self, members: Vec<RoomMemberSummary>) {
        self.room_members = members;
    }

    /// Dispatches a raw command input string at the current presentation time.
    pub fn dispatch(
        &mut self,
        input: &str,
        current_pts_ms: Option<u64>,
    ) -> Result<DispatchAction, ChatError> {
        if parse_poll_close_command(input) {
            let closed = self.close_poll()?;
            return Ok(DispatchAction::Poll(closed));
        }
        if let Some(vote_res) = parse_vote_command(input) {
            let option_index = vote_res?;
            self.vote_poll(option_index)?;
            let updated = self
                .active_poll
                .clone()
                .ok_or_else(|| ChatError::InvalidCommand("no active poll to vote on".into()))?;
            return Ok(DispatchAction::Poll(updated));
        }
        let parsed = SlashCommandParser::parse(input, current_pts_ms)?;
        self.dispatch_parsed(&parsed, current_pts_ms)
    }

    /// Dispatches a raw command input string at the current presentation time on behalf of `sender_id`.
    ///
    /// For `/vote`, enforces per-`sender_id` vote deduplication (re-voting for the same option is a
    /// no-op; voting for a different option transfers the sender's vote).
    pub fn dispatch_for_sender(
        &mut self,
        input: &str,
        current_pts_ms: Option<u64>,
        sender_id: [u8; 16],
    ) -> Result<DispatchAction, ChatError> {
        if parse_poll_close_command(input) {
            let closed = self.close_poll()?;
            return Ok(DispatchAction::Poll(closed));
        }
        if let Some(vote_res) = parse_vote_command(input) {
            let option_index = vote_res?;
            self.vote_poll_as(sender_id, option_index)?;
            let updated = self
                .active_poll
                .clone()
                .ok_or_else(|| ChatError::InvalidCommand("no active poll to vote on".into()))?;
            return Ok(DispatchAction::Poll(updated));
        }
        let parsed = SlashCommandParser::parse(input, current_pts_ms)?;
        self.dispatch_parsed(&parsed, current_pts_ms)
    }

    /// Dispatches an already parsed command.
    pub fn dispatch_parsed(
        &mut self,
        command: &ParsedSlashCommand,
        current_pts_ms: Option<u64>,
    ) -> Result<DispatchAction, ChatError> {
        match command {
            ParsedSlashCommand::Seek { target_pts_ms } => {
                Ok(DispatchAction::Seek { target_pts_ms: *target_pts_ms })
            }
            ParsedSlashCommand::Bookmark { label, pts_ms } => {
                let bm = Bookmark {
                    label: label.clone(),
                    pts_ms: *pts_ms,
                    created_at_ms: current_pts_ms.unwrap_or(0),
                };
                self.bookmarks.push(bm.clone());
                Ok(DispatchAction::Bookmark(bm))
            }
            ParsedSlashCommand::Clip { start_pts_ms, end_pts_ms, label } => {
                let clip = ClipDefinition {
                    start_pts_ms: *start_pts_ms,
                    end_pts_ms: *end_pts_ms,
                    title: label.clone(),
                };
                self.clips.push(clip.clone());
                Ok(DispatchAction::Clip(clip))
            }
            ParsedSlashCommand::Poll { question, options } => {
                self.next_poll_id += 1;
                let num_opts = options.len();
                let poll = ActivePoll {
                    poll_id: self.next_poll_id,
                    question: question.clone(),
                    options: options.clone(),
                    votes: vec![0; num_opts],
                    created_at_ms: current_pts_ms.unwrap_or(0),
                };
                self.poll_voters.clear();
                self.active_poll_closed = false;
                self.active_poll = Some(poll.clone());
                Ok(DispatchAction::Poll(poll))
            }
            ParsedSlashCommand::SyncStatus => {
                let diag = self.sync_diagnostics.clone().unwrap_or_else(|| {
                    let mut d = SyncDiagnostics::default();
                    if let Some(pts) = current_pts_ms {
                        d.current_pts_ms = pts;
                    }
                    d
                });
                let report = format_sync_status_report(&diag);
                Ok(DispatchAction::SyncStatus {
                    report,
                    diagnostics: diag,
                })
            }
            ParsedSlashCommand::Help { command } => {
                let text = format_help(command.as_deref());
                Ok(DispatchAction::Help { text })
            }
            ParsedSlashCommand::Clear => Ok(DispatchAction::ClearChat),
            ParsedSlashCommand::Loop { enabled } => {
                Ok(DispatchAction::ToggleLoop { enabled: *enabled })
            }
            ParsedSlashCommand::Who => {
                let report = format_who_report(&self.room_members);
                Ok(DispatchAction::Who { report })
            }
            ParsedSlashCommand::Mute { enabled } => {
                Ok(DispatchAction::ToggleMute { enabled: *enabled })
            }
            ParsedSlashCommand::Speed { speed_permille } => {
                let ratio = (*speed_permille as f64) / 1000.0;
                Ok(DispatchAction::SetSpeed { ratio })
            }
            ParsedSlashCommand::AudioDelay { delay_ms } => {
                Ok(DispatchAction::SetAudioDelay { delay_ms: *delay_ms })
            }
            ParsedSlashCommand::SubtitleDelay { delay_ms } => {
                Ok(DispatchAction::SetSubtitleDelay { delay_ms: *delay_ms })
            }
        }
    }

    /// Returns all saved bookmarks.
    pub fn bookmarks(&self) -> &[Bookmark] {
        &self.bookmarks
    }

    /// Returns all defined clips.
    pub fn clips(&self) -> &[ClipDefinition] {
        &self.clips
    }

    /// Returns the currently active poll, if any.
    pub fn active_poll(&self) -> Option<&ActivePoll> {
        self.active_poll.as_ref()
    }

    /// Returns `true` if the active poll has been closed via `/poll close`.
    pub fn is_active_poll_closed(&self) -> bool {
        self.active_poll.is_some() && self.active_poll_closed
    }

    /// Closes the active poll, locking voting and returning the final poll snapshot.
    pub fn close_poll(&mut self) -> Result<ActivePoll, ChatError> {
        let poll = self
            .active_poll
            .clone()
            .ok_or_else(|| ChatError::InvalidCommand("no active poll to close".into()))?;
        self.active_poll_closed = true;
        Ok(poll)
    }

    /// Casts a vote in the active poll for the given 0-based option index.
    pub fn vote_poll(&mut self, option_index: usize) -> Result<(), ChatError> {
        if self.active_poll_closed {
            return Err(ChatError::InvalidCommand("active poll is closed".into()));
        }
        let poll = self.active_poll.as_mut().ok_or_else(|| {
            ChatError::InvalidCommand("no active poll to vote on".into())
        })?;
        if option_index >= poll.votes.len() {
            return Err(ChatError::InvalidCommand(format!(
                "invalid option index {}; poll only has {} options",
                option_index, poll.votes.len()
            )));
        }
        poll.votes[option_index] += 1;
        Ok(())
    }

    /// Casts or updates a vote in the active poll with per-`sender_id` deduplication.
    ///
    /// - First vote by `sender_id`: increments `votes[option_index]`.
    /// - Repeat vote by `sender_id` for the same option: no-op (prevents double voting).
    /// - Vote by `sender_id` for a different option: moves the sender's vote to the new option.
    pub fn vote_poll_as(&mut self, sender_id: [u8; 16], option_index: usize) -> Result<(), ChatError> {
        if self.active_poll_closed {
            return Err(ChatError::InvalidCommand("active poll is closed".into()));
        }
        let poll = self.active_poll.as_mut().ok_or_else(|| {
            ChatError::InvalidCommand("no active poll to vote on".into())
        })?;
        if option_index >= poll.votes.len() {
            return Err(ChatError::InvalidCommand(format!(
                "invalid option index {}; poll only has {} options",
                option_index, poll.votes.len()
            )));
        }
        if let Some(&prev_index) = self.poll_voters.get(&sender_id) {
            if prev_index == option_index {
                return Ok(());
            }
            if prev_index < poll.votes.len() {
                poll.votes[prev_index] = poll.votes[prev_index].saturating_sub(1);
            }
        }
        poll.votes[option_index] += 1;
        self.poll_voters.insert(sender_id, option_index);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_seek_commands() {
        // /seek 01:23:45.500 -> 5025500 ms
        let cmd1 = SlashCommandParser::parse("/seek 01:23:45.500", None).unwrap();
        assert_eq!(cmd1, ParsedSlashCommand::Seek { target_pts_ms: 5025500 });

        // /seek 14:30 -> 870000 ms
        let cmd2 = SlashCommandParser::parse("/seek 14:30", None).unwrap();
        assert_eq!(cmd2, ParsedSlashCommand::Seek { target_pts_ms: 870000 });

        // /seek +15s at current position 100,000 ms -> 115000 ms
        let cmd3 = SlashCommandParser::parse("/seek +15s", Some(100000)).unwrap();
        assert_eq!(cmd3, ParsedSlashCommand::Seek { target_pts_ms: 115000 });

        // /seek -10s at current position 100,000 ms -> 90000 ms
        let cmd4 = SlashCommandParser::parse("/seek -10s", Some(100000)).unwrap();
        assert_eq!(cmd4, ParsedSlashCommand::Seek { target_pts_ms: 90000 });
    }

    #[test]
    fn test_parse_poll_and_bookmark() {
        let cmd_poll = SlashCommandParser::parse(r#"/poll "Best anime?" "Steins;Gate" "FMA""#, None).unwrap();
        match cmd_poll {
            ParsedSlashCommand::Poll { question, options } => {
                assert_eq!(question, "Best anime?");
                assert_eq!(options, vec!["Steins;Gate", "FMA"]);
            }
            _ => panic!("Expected Poll"),
        }

        let cmd_bm = SlashCommandParser::parse("/bookmark epic_moment", Some(45000)).unwrap();
        assert_eq!(
            cmd_bm,
            ParsedSlashCommand::Bookmark {
                label: Some("epic_moment".into()),
                pts_ms: 45000
            }
        );

        let cmd_sync = SlashCommandParser::parse("/sync-status", None).unwrap();
        assert_eq!(cmd_sync, ParsedSlashCommand::SyncStatus);
    }

    #[test]
    fn test_parse_poll_pipes() {
        let cmd = SlashCommandParser::parse("/poll Best Framework? | Actix | Axum | Rocket", None).unwrap();
        match cmd {
            ParsedSlashCommand::Poll { question, options } => {
                assert_eq!(question, "Best Framework?");
                assert_eq!(options, vec!["Actix", "Axum", "Rocket"]);
            }
            _ => panic!("Expected Poll"),
        }
    }

    #[test]
    fn test_parse_poll_case_insensitivity_and_empty() {
        let cmd_upper = SlashCommandParser::parse(r#"/POLL "Topic?" "Yes" "No""#, None).unwrap();
        match cmd_upper {
            ParsedSlashCommand::Poll { question, options } => {
                assert_eq!(question, "Topic?");
                assert_eq!(options, vec!["Yes", "No"]);
            }
            _ => panic!("Expected Poll"),
        }

        let cmd_mixed = SlashCommandParser::parse("/Poll Best Drink? | Tea | Coffee", None).unwrap();
        match cmd_mixed {
            ParsedSlashCommand::Poll { question, options } => {
                assert_eq!(question, "Best Drink?");
                assert_eq!(options, vec!["Tea", "Coffee"]);
            }
            _ => panic!("Expected Poll"),
        }

        let err_empty = SlashCommandParser::parse("/poll", None);
        assert!(err_empty.is_err());
    }

    #[test]
    fn test_parse_clip_and_validation() {
        let cmd = SlashCommandParser::parse("/clip 01:00 02:30 Solo Riff", None).unwrap();
        assert_eq!(
            cmd,
            ParsedSlashCommand::Clip {
                start_pts_ms: 60000,
                end_pts_ms: 150000,
                label: Some("Solo Riff".into()),
            }
        );

        // Validation: start > end must error
        let err = SlashCommandParser::parse("/clip 02:00 01:00 Inverted", None);
        assert!(err.is_err());
    }

    #[test]
    fn test_slash_command_dispatcher() {
        let mut dispatcher = SlashCommandDispatcher::new();

        // 1. Dispatch seek
        let action_seek = dispatcher.dispatch("/seek 10:00", None).unwrap();
        assert_eq!(action_seek, DispatchAction::Seek { target_pts_ms: 600000 });

        // 2. Dispatch bookmark
        let action_bm = dispatcher.dispatch("/bookmark Key Scene", Some(12500)).unwrap();
        match action_bm {
            DispatchAction::Bookmark(bm) => {
                assert_eq!(bm.label.as_deref(), Some("Key Scene"));
                assert_eq!(bm.pts_ms, 12500);
            }
            _ => panic!("Expected Bookmark"),
        }
        assert_eq!(dispatcher.bookmarks().len(), 1);

        // 3. Dispatch clip
        let action_clip = dispatcher.dispatch("/clip 10.5s 20s Guitar Solo", None).unwrap();
        match action_clip {
            DispatchAction::Clip(clip) => {
                assert_eq!(clip.start_pts_ms, 10500);
                assert_eq!(clip.end_pts_ms, 20000);
                assert_eq!(clip.title.as_deref(), Some("Guitar Solo"));
            }
            _ => panic!("Expected Clip"),
        }
        assert_eq!(dispatcher.clips().len(), 1);

        // 4. Dispatch poll with pipes & vote
        let action_poll = dispatcher.dispatch("/poll Coffee or Tea? | Coffee | Tea", None).unwrap();
        match action_poll {
            DispatchAction::Poll(poll) => {
                assert_eq!(poll.question, "Coffee or Tea?");
                assert_eq!(poll.options.len(), 2);
                assert_eq!(poll.votes, vec![0, 0]);
            }
            _ => panic!("Expected Poll"),
        }

        dispatcher.vote_poll(0).unwrap();
        dispatcher.vote_poll(0).unwrap();
        dispatcher.vote_poll(1).unwrap();
        assert_eq!(dispatcher.active_poll().unwrap().votes, vec![2, 1]);
        assert!(dispatcher.vote_poll(99).is_err());

        // 5. Dispatch sync-status
        let diag = SyncDiagnostics {
            rtt_ms: 320.5,
            clock_offset_ms: -4.2,
            speed_multiplier: 1.0025,
            peer_count: 3,
            current_pts_ms: 45000,
            is_paused: false,
            pll_zone: "MicroSpeed".to_string(),
        };
        dispatcher.set_sync_diagnostics(diag);
        let action_sync = dispatcher.dispatch("/sync-status", Some(45000)).unwrap();
        match action_sync {
            DispatchAction::SyncStatus { report, diagnostics } => {
                assert!(report.contains("320.50 ms"));
                assert!(report.contains("MicroSpeed"));
                assert_eq!(diagnostics.peer_count, 3);
            }
            _ => panic!("Expected SyncStatus"),
        }
    }

    #[test]
    fn test_expanded_slash_commands() {
        let mut dispatcher = SlashCommandDispatcher::new();

        // 1. /help
        let help_cmd = SlashCommandParser::parse("/help", None).unwrap();
        assert_eq!(help_cmd, ParsedSlashCommand::Help { command: None });
        let help_action = dispatcher.dispatch("/help seek", None).unwrap();
        match help_action {
            DispatchAction::Help { text } => assert!(text.contains("/seek <time>")),
            _ => panic!("Expected Help action"),
        }

        // 2. /clear
        let clear_cmd = SlashCommandParser::parse("/clear", None).unwrap();
        assert_eq!(clear_cmd, ParsedSlashCommand::Clear);
        let clear_action = dispatcher.dispatch("/cls", None).unwrap();
        assert_eq!(clear_action, DispatchAction::ClearChat);

        // 3. /loop
        let loop_toggle = SlashCommandParser::parse("/loop", None).unwrap();
        assert_eq!(loop_toggle, ParsedSlashCommand::Loop { enabled: None });
        let loop_on = SlashCommandParser::parse("/loop on", None).unwrap();
        assert_eq!(loop_on, ParsedSlashCommand::Loop { enabled: Some(true) });
        let loop_off = SlashCommandParser::parse("/repeat off", None).unwrap();
        assert_eq!(loop_off, ParsedSlashCommand::Loop { enabled: Some(false) });
        assert!(SlashCommandParser::parse("/loop invalid", None).is_err());

        let loop_action = dispatcher.dispatch("/loop on", None).unwrap();
        assert_eq!(loop_action, DispatchAction::ToggleLoop { enabled: Some(true) });

        // 4. /who
        let who_cmd = SlashCommandParser::parse("/who", None).unwrap();
        assert_eq!(who_cmd, ParsedSlashCommand::Who);
        dispatcher.set_room_members(vec![
            RoomMemberSummary {
                username: "Alice".to_string(),
                is_local: true,
                is_host: true,
                rtt_ms: 0.0,
                is_ready: true,
                file_name: Some("movie.mkv".to_string()),
            },
            RoomMemberSummary {
                username: "Bob".to_string(),
                is_local: false,
                is_host: false,
                rtt_ms: 45.2,
                is_ready: false,
                file_name: None,
            },
        ]);
        let who_action = dispatcher.dispatch("/who", None).unwrap();
        match who_action {
            DispatchAction::Who { report } => {
                assert!(report.contains("Alice (You) [HOST]"));
                assert!(report.contains("Bob"));
                assert!(report.contains("45.2ms"));
            }
            _ => panic!("Expected Who action"),
        }

        // 5. /mute
        let mute_toggle = SlashCommandParser::parse("/mute", None).unwrap();
        assert_eq!(mute_toggle, ParsedSlashCommand::Mute { enabled: None });
        let mute_on = SlashCommandParser::parse("/mute on", None).unwrap();
        assert_eq!(mute_on, ParsedSlashCommand::Mute { enabled: Some(true) });
        let unmute = SlashCommandParser::parse("/unmute", None).unwrap();
        assert_eq!(unmute, ParsedSlashCommand::Mute { enabled: Some(false) });

        // 6. /speed
        let speed_cmd = SlashCommandParser::parse("/speed 1.25", None).unwrap();
        assert_eq!(speed_cmd, ParsedSlashCommand::Speed { speed_permille: 1250 });
        assert_eq!(speed_cmd.speed_ratio(), Some(1.25));
        assert!(SlashCommandParser::parse("/speed 10.0", None).is_err()); // out of bounds

        let speed_action = dispatcher.dispatch("/speed 1.5x", None).unwrap();
        assert_eq!(speed_action, DispatchAction::SetSpeed { ratio: 1.5 });

        // 7. /audio-delay and /sub-delay
        let adelay_cmd = SlashCommandParser::parse("/audio-delay +150", None).unwrap();
        assert_eq!(adelay_cmd, ParsedSlashCommand::AudioDelay { delay_ms: 150 });
        let sdelay_cmd = SlashCommandParser::parse("/sub-delay -200ms", None).unwrap();
        assert_eq!(sdelay_cmd, ParsedSlashCommand::SubtitleDelay { delay_ms: -200 });

        let delay_audio = SlashCommandParser::parse("/delay audio -50", None).unwrap();
        assert_eq!(delay_audio, ParsedSlashCommand::AudioDelay { delay_ms: -50 });
        let delay_sub = SlashCommandParser::parse("/delay sub +100", None).unwrap();
        assert_eq!(delay_sub, ParsedSlashCommand::SubtitleDelay { delay_ms: 100 });

        let adelay_action = dispatcher.dispatch("/adelay +75ms", None).unwrap();
        assert_eq!(adelay_action, DispatchAction::SetAudioDelay { delay_ms: 75 });
        let sdelay_action = dispatcher.dispatch("/sdelay -120ms", None).unwrap();
        assert_eq!(sdelay_action, DispatchAction::SetSubtitleDelay { delay_ms: -120 });

        // Seconds and fractional seconds
        let delay_sec = parse_delay_ms("+1s").unwrap();
        assert_eq!(delay_sec, 1000);
        let delay_sec_neg = parse_delay_ms("-0.5s").unwrap();
        assert_eq!(delay_sec_neg, -500);
        assert!(parse_delay_ms("+6s").is_err()); // > 5000ms
        assert!(parse_delay_ms("").is_err());
        assert!(parse_delay_ms("invalid").is_err());
    }

    #[test]
    fn test_vote_command_and_per_sender_deduplication() {
        let mut dispatcher = SlashCommandDispatcher::new();
        let alice = [1u8; 16];
        let bob = [2u8; 16];

        // Voting before a poll exists fails cleanly
        assert!(dispatcher.dispatch_for_sender("/vote 1", None, alice).is_err());
        assert!(dispatcher.dispatch("/vote 0", None).is_err());

        dispatcher
            .dispatch("/poll Next movie? | Dune | Interstellar", Some(0))
            .unwrap();

        // Alice votes for option 1 ("Dune")
        dispatcher
            .dispatch_for_sender("/vote 1", None, alice)
            .unwrap();
        assert_eq!(dispatcher.active_poll().unwrap().votes, vec![1, 0]);

        // Alice votes for option 1 again -> deduplicated (still [1, 0])
        dispatcher
            .dispatch_for_sender("/vote 1", None, alice)
            .unwrap();
        assert_eq!(dispatcher.active_poll().unwrap().votes, vec![1, 0]);

        // Alice switches her vote to option 2 ("Interstellar") -> [0, 1]
        dispatcher
            .dispatch_for_sender("/vote 2", None, alice)
            .unwrap();
        assert_eq!(dispatcher.active_poll().unwrap().votes, vec![0, 1]);

        // Bob votes for option 2 -> [0, 2]
        dispatcher
            .dispatch_for_sender("/vote 2", None, bob)
            .unwrap();
        assert_eq!(dispatcher.active_poll().unwrap().votes, vec![0, 2]);
    }

    #[test]
    fn test_parse_export_command() {
        assert_eq!(parse_export_command("/seek 10:00"), None);
        assert_eq!(parse_export_command("hello"), None);
        assert_eq!(parse_export_command("/export"), Some(Ok(ExportFormat::Markdown)));
        assert_eq!(parse_export_command("/export md"), Some(Ok(ExportFormat::Markdown)));
        assert_eq!(parse_export_command("/export MARKDOWN"), Some(Ok(ExportFormat::Markdown)));
        assert_eq!(parse_export_command("/export json"), Some(Ok(ExportFormat::Json)));
        assert!(matches!(parse_export_command("/export xml"), Some(Err(_))));
        assert!(format_help(Some("export")).contains("/export"));
    }

    #[test]
    fn test_poll_close_command_and_vote_lock() {
        assert!(parse_poll_close_command("/poll close"));
        assert!(parse_poll_close_command("  /POLL   CLOSE  "));
        assert!(!parse_poll_close_command("/poll close extra"));
        assert!(!parse_poll_close_command("/poll Topic? | A | B"));
        assert!(!parse_poll_close_command("hello"));

        let mut dispatcher = SlashCommandDispatcher::new();
        assert!(!dispatcher.is_active_poll_closed());
        assert!(dispatcher.close_poll().is_err());

        dispatcher
            .dispatch("/poll Next? | Alien | Blade Runner", Some(0))
            .unwrap();
        assert!(!dispatcher.is_active_poll_closed());
        let alice = [10u8; 16];
        let bob = [11u8; 16];
        dispatcher.dispatch_for_sender("/vote 1", None, alice).unwrap();
        assert_eq!(dispatcher.active_poll().unwrap().votes, vec![1, 0]);

        let closed = dispatcher.dispatch("/poll close", None).unwrap();
        assert!(dispatcher.is_active_poll_closed());
        match closed {
            DispatchAction::Poll(p) => assert_eq!(p.votes, vec![1, 0]),
            other => panic!("expected Poll action, got {other:?}"),
        }

        // Further votes are rejected once closed.
        assert!(dispatcher.vote_poll(1).is_err());
        assert!(dispatcher.dispatch_for_sender("/vote 2", None, bob).is_err());

        // Starting a new poll resets the closed flag.
        dispatcher
            .dispatch("/poll Encore? | Yes | No", Some(100))
            .unwrap();
        assert!(!dispatcher.is_active_poll_closed());
        dispatcher.dispatch_for_sender("/vote 2", None, bob).unwrap();
        assert_eq!(dispatcher.active_poll().unwrap().votes, vec![0, 1]);
    }

    #[test]
    fn test_parse_dj_and_transfer_host_commands() {
        assert_eq!(parse_dj_command("/seek 1:00"), None);
        assert_eq!(parse_dj_command("/dj"), Some(Ok(DjCommand::Status)));
        assert_eq!(parse_dj_command("/DJ status"), Some(Ok(DjCommand::Status)));
        assert_eq!(parse_dj_command("/dj on"), Some(Ok(DjCommand::Enable)));
        assert_eq!(parse_dj_command("/dj lock"), Some(Ok(DjCommand::Enable)));
        assert_eq!(parse_dj_command("/dj off"), Some(Ok(DjCommand::Disable)));
        assert_eq!(parse_dj_command("/dj unlock"), Some(Ok(DjCommand::Disable)));
        assert_eq!(
            parse_dj_command("/dj allow Alice"),
            Some(Ok(DjCommand::Allow("Alice".into())))
        );
        assert_eq!(
            parse_dj_command("/dj deny \"Bob Smith\""),
            Some(Ok(DjCommand::Deny("Bob Smith".into())))
        );
        assert!(matches!(parse_dj_command("/dj allow"), Some(Err(_))));
        assert!(matches!(parse_dj_command("/dj deny"), Some(Err(_))));
        assert!(matches!(parse_dj_command("/dj bogus"), Some(Err(_))));

        assert_eq!(parse_transfer_host_command("/who"), None);
        assert_eq!(
            parse_transfer_host_command("/transfer-host Alice"),
            Some(Ok("Alice".into()))
        );
        assert_eq!(
            parse_transfer_host_command("  /TRANSFER-HOST  \"Bob Jr\"  "),
            Some(Ok("Bob Jr".into()))
        );
        assert!(matches!(
            parse_transfer_host_command("/transfer-host"),
            Some(Err(_))
        ));
        assert!(format_help(Some("dj")).contains("/dj"));
        assert!(format_help(Some("transfer-host")).contains("/transfer-host"));
    }
}
