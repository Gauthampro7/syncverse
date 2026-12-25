//! Path, URI normalization, and episode sequence detection utilities for Syncverse.
//!
//! Provides pure-Rust zero-dependency URI stripping (`file://localhost`, `file://`, `file:`),
//! percent-decoding (`%20` -> space, `%2F` -> `/`, etc.), and smart sibling next-episode
//! detection (`S01E01 -> S01E02`, `1x02`, `- 02`, `Ep 02`, natural numeric increment).

use std::path::{Path, PathBuf};

/// Decodes a hexadecimal ASCII byte into its 4-bit numeric value.
#[inline]
fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decodes a percent-encoded string slice into a decoded UTF-8 `String`.
///
/// Converts escape sequences of the form `%XX` (where `XX` are hexadecimal digits)
/// into their decoded byte values. If a `%` is not followed by two valid hex digits,
/// it is preserved verbatim. Invalid UTF-8 byte sequences are replaced losslessly.
pub fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h1), Some(h2)) = (from_hex_digit(bytes[i + 1]), from_hex_digit(bytes[i + 2])) {
                decoded.push((h1 << 4) | h2);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }

    String::from_utf8(decoded)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Normalizes a target string into a canonical filesystem path.
///
/// If `target` is a `file:` URI:
/// - Strips `file://localhost`, `file://`, or `file:` scheme prefixes.
/// - Percent-decodes escape sequences (e.g., `%20` -> space, `%2F` -> `/`).
/// - Strips leading slash before Windows drive letters (e.g., `/C:/...` -> `C:/...`).
///
/// If `target` is not a `file:` URI (e.g. standard file paths, or synthetic test vectors like
/// `"synthetic-mkv"`), it is returned unchanged.
pub fn normalize_target_path(target: &str) -> String {
    let raw_path = if let Some(stripped) = target.strip_prefix("file://") {
        if let Some(local) = stripped.strip_prefix("localhost") {
            local
        } else {
            stripped
        }
    } else if let Some(stripped) = target.strip_prefix("file:") {
        stripped
    } else {
        return target.to_string();
    };

    let decoded = percent_decode(raw_path);
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/' || bytes[3] == b'\\')
    {
        return decoded[1..].to_string();
    }
    decoded
}

/// Returns `true` if `path` has a recognized video/media file extension (case-insensitive).
fn is_episode_media_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mkv"
            | "mp4"
            | "m4v"
            | "mov"
            | "webm"
            | "avi"
            | "ts"
            | "m2ts"
            | "flv"
            | "ogg"
            | "ogv"
            | "wmv"
            | "mpg"
            | "mpeg"
            | "3gp"
    )
}

/// Normalizes a series title prefix for loose matching across episodes by lowercasing and
/// collapsing non-alphanumeric separator runs into single spaces.
fn normalize_series_prefix(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

/// Structured episode identifier parsed from a filename stem.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EpisodeTag {
    /// `S01E02`, `s1e2`, `S01.E02`, `S01_E02`, `S01-E02`.
    SeasonEpisode {
        prefix: String,
        season: u32,
        episode: u32,
    },
    /// `1x02`, `01x02`.
    NxM {
        prefix: String,
        season: u32,
        episode: u32,
    },
    /// `Ep 02`, `Ep.02`, `Ep02`, `Episode 02`, `E02`.
    EpMarker { prefix: String, episode: u32 },
    /// `- 02`, `- 02v2`, `- 02 [1080p]`.
    DashEpisode { prefix: String, episode: u32 },
}

fn is_word_boundary_before(bytes: &[u8], idx: usize) -> bool {
    idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric()
}

fn is_word_boundary_after(bytes: &[u8], idx: usize) -> bool {
    idx >= bytes.len() || !bytes[idx].is_ascii_alphanumeric()
}

fn parse_digits(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == start {
        return None;
    }
    let s = std::str::from_utf8(&bytes[start..end]).ok()?;
    let val = s.parse::<u32>().ok()?;
    Some((val, end))
}

/// Attempts to parse `SxxEyy` (with optional `.`/`_`/`-` between season and `E`).
fn parse_sxxeyy(stem: &str) -> Option<EpisodeTag> {
    let bytes = stem.as_bytes();
    for i in 0..bytes.len() {
        if !matches!(bytes[i], b's' | b'S') || !is_word_boundary_before(bytes, i) {
            continue;
        }
        let Some((season, after_s)) = parse_digits(bytes, i + 1) else {
            continue;
        };
        if after_s - (i + 1) > 3 {
            continue;
        }
        let mut e_pos = after_s;
        if e_pos < bytes.len() && matches!(bytes[e_pos], b'.' | b'_' | b'-' | b' ') {
            e_pos += 1;
        }
        if e_pos >= bytes.len() || !matches!(bytes[e_pos], b'e' | b'E') {
            continue;
        }
        let Some((episode, after_e)) = parse_digits(bytes, e_pos + 1) else {
            continue;
        };
        if after_e - (e_pos + 1) > 4 {
            continue;
        }
        // Allow optional version suffix like `v2`, otherwise require non-alphanumeric boundary.
        let valid_end = is_word_boundary_after(bytes, after_e)
            || (matches!(bytes[after_e], b'v' | b'V')
                && parse_digits(bytes, after_e + 1)
                    .is_some_and(|(_, end_v)| is_word_boundary_after(bytes, end_v)));
        if valid_end {
            return Some(EpisodeTag::SeasonEpisode {
                prefix: normalize_series_prefix(&stem[..i]),
                season,
                episode,
            });
        }
    }
    None
}

/// Attempts to parse `1x02` / `01x02` (excluding video resolutions like `1920x1080`).
fn parse_nxm(stem: &str) -> Option<EpisodeTag> {
    let bytes = stem.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() || !is_word_boundary_before(bytes, i) {
            i += 1;
            continue;
        }
        let Some((season, after_s)) = parse_digits(bytes, i) else {
            i += 1;
            continue;
        };
        if after_s - i > 2 || season >= 100 {
            i = after_s;
            continue;
        }
        if after_s < bytes.len() && matches!(bytes[after_s], b'x' | b'X') {
            if let Some((episode, after_e)) = parse_digits(bytes, after_s + 1) {
                let ep_digits = after_e - (after_s + 1);
                if (1..=3).contains(&ep_digits)
                    && episode < 1000
                    && is_word_boundary_after(bytes, after_e)
                {
                    return Some(EpisodeTag::NxM {
                        prefix: normalize_series_prefix(&stem[..i]),
                        season,
                        episode,
                    });
                }
            }
        }
        i = after_s;
    }
    None
}

/// Attempts to parse `Episode 02`, `Ep 02`, `Ep.02`, `Ep02`, or standalone `E02`.
fn parse_ep_marker(stem: &str) -> Option<EpisodeTag> {
    let bytes = stem.as_bytes();
    let lower = stem.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();

    for i in 0..lower_bytes.len() {
        if !is_word_boundary_before(bytes, i) {
            continue;
        }
        let rest = &lower[i..];
        let marker_len = if rest.starts_with("episode") {
            7
        } else if rest.starts_with("ep") {
            2
        } else if rest.starts_with('e') {
            1
        } else {
            continue;
        };

        let mut num_start = i + marker_len;
        if marker_len == 1 {
            // Standalone `E02`: must be immediately followed by digits (no space) so English words
            // don't accidentally match.
            if num_start >= bytes.len() || !bytes[num_start].is_ascii_digit() {
                continue;
            }
        } else {
            while num_start < bytes.len()
                && matches!(bytes[num_start], b' ' | b'.' | b'_' | b'-' | b'#')
            {
                num_start += 1;
            }
        }

        let Some((episode, after_e)) = parse_digits(bytes, num_start) else {
            continue;
        };
        if after_e - num_start > 4 {
            continue;
        }
        let valid_end = is_word_boundary_after(bytes, after_e)
            || (matches!(bytes[after_e], b'v' | b'V')
                && parse_digits(bytes, after_e + 1)
                    .is_some_and(|(_, end_v)| is_word_boundary_after(bytes, end_v)));
        if valid_end {
            return Some(EpisodeTag::EpMarker {
                prefix: normalize_series_prefix(&stem[..i]),
                episode,
            });
        }
    }
    None
}

/// Attempts to parse anime/fansub dash pattern such as `Show - 02 (1080p) [CRC]`.
fn parse_dash_episode(stem: &str) -> Option<EpisodeTag> {
    let bytes = stem.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] != b'-' {
            continue;
        }
        // Require whitespace before `-` (e.g. ` - 02`) so hyphenated titles aren't misparsed.
        if i == 0 || !bytes[i - 1].is_ascii_whitespace() {
            continue;
        }
        let mut num_start = i + 1;
        while num_start < bytes.len() && bytes[num_start].is_ascii_whitespace() {
            num_start += 1;
        }
        let Some((episode, after_e)) = parse_digits(bytes, num_start) else {
            continue;
        };
        if after_e - num_start > 4 {
            continue;
        }
        // Reject technical tokens like `- 1080p` or `- 264`.
        if after_e < bytes.len() && matches!(bytes[after_e], b'p' | b'P' | b'k' | b'K') {
            continue;
        }
        let valid_end = is_word_boundary_after(bytes, after_e)
            || (matches!(bytes[after_e], b'v' | b'V')
                && parse_digits(bytes, after_e + 1)
                    .is_some_and(|(_, end_v)| is_word_boundary_after(bytes, end_v)));
        if valid_end {
            return Some(EpisodeTag::DashEpisode {
                prefix: normalize_series_prefix(&stem[..i]),
                episode,
            });
        }
    }
    None
}

fn parse_episode_tag(stem: &str) -> Option<EpisodeTag> {
    parse_sxxeyy(stem)
        .or_else(|| parse_nxm(stem))
        .or_else(|| parse_ep_marker(stem))
        .or_else(|| parse_dash_episode(stem))
}

/// Tokenizes a stem into alternating literal and unsigned integer segments for natural
/// numeric increment matching (e.g. `Lecture_01` -> `Lecture_02`, `part 9` -> `part 10`).
#[derive(Debug, PartialEq, Eq)]
enum NaturalPart {
    Text(String),
    Num(u64),
}

fn natural_parts(stem: &str) -> Vec<NaturalPart> {
    let mut parts = Vec::new();
    let mut chars = stem.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_ascii_digit() {
            let mut digits = String::new();
            while let Some(&d) = chars.peek() {
                if d.is_ascii_digit() {
                    digits.push(d);
                    chars.next();
                } else {
                    break;
                }
            }
            if let Ok(n) = digits.parse::<u64>() {
                parts.push(NaturalPart::Num(n));
            } else {
                parts.push(NaturalPart::Text(digits));
            }
        } else {
            let mut text = String::new();
            while let Some(&c) = chars.peek() {
                if !c.is_ascii_digit() {
                    for lc in c.to_lowercase() {
                        text.push(lc);
                    }
                    chars.next();
                } else {
                    break;
                }
            }
            parts.push(NaturalPart::Text(text));
        }
    }
    parts
}

/// Returns `true` if `candidate` is identical to `current` in every non-numeric segment
/// and has exactly one numeric segment incremented by `+1` (ignoring resolution suffixes like `p`).
fn is_natural_next(current_parts: &[NaturalPart], candidate_parts: &[NaturalPart]) -> bool {
    if current_parts.len() != candidate_parts.len() {
        return false;
    }
    let mut incremented_idx: Option<usize> = None;
    for (idx, (a, b)) in current_parts.iter().zip(candidate_parts.iter()).enumerate() {
        match (a, b) {
            (NaturalPart::Text(ta), NaturalPart::Text(tb)) => {
                if ta != tb {
                    return false;
                }
            }
            (NaturalPart::Num(na), NaturalPart::Num(nb)) => {
                if na == nb {
                    continue;
                }
                if *nb == na.saturating_add(1) && incremented_idx.is_none() {
                    // Skip obvious resolution tokens such as `1080p` / `720p`.
                    if let Some(NaturalPart::Text(next_txt)) = current_parts.get(idx + 1) {
                        if next_txt.starts_with('p') && (*na == 480 || *na == 720 || *na == 1080 || *na == 2160) {
                            return false;
                        }
                    }
                    incremented_idx = Some(idx);
                } else {
                    return false;
                }
            }
            _ => return false,
        }
    }
    incremented_idx.is_some()
}

/// Scans sibling media files in `current.parent()` and returns the next episode in sequence,
/// if one can be identified unambiguously.
///
/// Recognizes common TV, anime, and course naming conventions:
/// - `S01E01` → `S01E02` (including `s1e2`, `S01.E02`, `S01_E02`, `S01-E02`, and season rollover `S01E12` → `S02E01`)
/// - `1x01` → `1x02`
/// - `Ep 01` / `Ep.01` / `Ep01` / `Episode 01` / `E01` → `+1`
/// - Fansub dash numbering `[Group] Show - 01 (1080p).mkv` → `- 02`
/// - Natural numeric increment fallback (`Lecture_01.mp4` → `Lecture_02.mp4`, `09.mkv` → `10.mkv`)
///
/// Sibling candidates are sorted deterministically by filename before matching.
pub fn find_next_episode(current: &Path) -> Option<PathBuf> {
    let parent = current.parent()?;
    let current_name = current.file_name()?;
    let current_stem = current.file_stem()?.to_str()?;

    let mut siblings: Vec<PathBuf> = std::fs::read_dir(parent)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name() != Some(current_name)
                && is_episode_media_file(p)
        })
        .collect();
    siblings.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

    if siblings.is_empty() {
        return None;
    }

    if let Some(cur_tag) = parse_episode_tag(current_stem) {
        let mut season_rollover: Option<PathBuf> = None;
        for cand in &siblings {
            let Some(cand_stem) = cand.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some(cand_tag) = parse_episode_tag(cand_stem) else {
                continue;
            };
            match (&cur_tag, &cand_tag) {
                (
                    EpisodeTag::SeasonEpisode {
                        prefix: p1,
                        season: s1,
                        episode: e1,
                    },
                    EpisodeTag::SeasonEpisode {
                        prefix: p2,
                        season: s2,
                        episode: e2,
                    },
                )
                | (
                    EpisodeTag::NxM {
                        prefix: p1,
                        season: s1,
                        episode: e1,
                    },
                    EpisodeTag::NxM {
                        prefix: p2,
                        season: s2,
                        episode: e2,
                    },
                ) => {
                    if p1 == p2 && s1 == s2 && *e2 == e1.saturating_add(1) {
                        return Some(cand.clone());
                    }
                    if season_rollover.is_none()
                        && p1 == p2
                        && *s2 == s1.saturating_add(1)
                        && *e2 == 1
                    {
                        season_rollover = Some(cand.clone());
                    }
                }
                (
                    EpisodeTag::EpMarker {
                        prefix: p1,
                        episode: e1,
                    },
                    EpisodeTag::EpMarker {
                        prefix: p2,
                        episode: e2,
                    },
                )
                | (
                    EpisodeTag::DashEpisode {
                        prefix: p1,
                        episode: e1,
                    },
                    EpisodeTag::DashEpisode {
                        prefix: p2,
                        episode: e2,
                    },
                ) if p1 == p2 && *e2 == e1.saturating_add(1) => {
                    return Some(cand.clone());
                }
                _ => {}
            }
        }
        if season_rollover.is_some() {
            return season_rollover;
        }
    }

    // Fallback: natural numeric increment on identical surrounding stem text.
    let cur_parts = natural_parts(current_stem);
    for cand in &siblings {
        let Some(cand_stem) = cand.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let cand_parts = natural_parts(cand_stem);
        if is_natural_next(&cur_parts, &cand_parts) {
            return Some(cand.clone());
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_raw_path_untouched() {
        assert_eq!(normalize_target_path("/home/user/video.mkv"), "/home/user/video.mkv");
        assert_eq!(normalize_target_path("synthetic-mkv"), "synthetic-mkv");
        assert_eq!(normalize_target_path("synthetic-full-mp4"), "synthetic-full-mp4");
        assert_eq!(normalize_target_path("relative/path/movie.mp4"), "relative/path/movie.mp4");
    }

    #[test]
    fn test_normalize_file_uri_triple_slash() {
        assert_eq!(
            normalize_target_path("file:///home/user/video.mkv"),
            "/home/user/video.mkv"
        );
        assert_eq!(
            normalize_target_path("file:///tmp/test.webm"),
            "/tmp/test.webm"
        );
    }

    #[test]
    fn test_normalize_file_uri_localhost() {
        assert_eq!(
            normalize_target_path("file://localhost/home/user/video.mkv"),
            "/home/user/video.mkv"
        );
        assert_eq!(
            normalize_target_path("file://localhost/tmp/test.mp4"),
            "/tmp/test.mp4"
        );
    }

    #[test]
    fn test_normalize_file_uri_single_slash() {
        assert_eq!(
            normalize_target_path("file:/home/user/video.mkv"),
            "/home/user/video.mkv"
        );
    }

    #[test]
    fn test_percent_decoding_spaces_and_symbols() {
        assert_eq!(
            normalize_target_path("file:///home/user/My%20Summer%20Vacation.mkv"),
            "/home/user/My Summer Vacation.mkv"
        );
        assert_eq!(
            normalize_target_path("file:///tmp/path%2Fwith%2Fslashes.mkv"),
            "/tmp/path/with/slashes.mkv"
        );
        assert_eq!(
            normalize_target_path("file:///tmp/video%231%3F%26%2B.mp4"),
            "/tmp/video#1?&+.mp4"
        );
    }

    #[test]
    fn test_percent_decoding_multibyte_utf8() {
        // "éléphant" in UTF-8: %C3%A9, %C3%A9
        assert_eq!(
            normalize_target_path("file:///tmp/%C3%A9l%C3%A9phant.mkv"),
            "/tmp/éléphant.mkv"
        );
        // "東京" (Tokyo) in UTF-8: %E6%9D%B1, %E4%BA%AC
        assert_eq!(
            normalize_target_path("file:///tmp/%E6%9D%B1%E4%BA%AC.mkv"),
            "/tmp/東京.mkv"
        );
    }

    #[test]
    fn test_percent_decoding_malformed_and_boundary() {
        // Trailing % without digits
        assert_eq!(normalize_target_path("file:///tmp/movie%"), "/tmp/movie%");
        // % followed by only one digit
        assert_eq!(normalize_target_path("file:///tmp/movie%2"), "/tmp/movie%2");
        // % followed by non-hex digits
        assert_eq!(normalize_target_path("file:///tmp/movie%ZZ"), "/tmp/movie%ZZ");
        // Empty target
        assert_eq!(normalize_target_path(""), "");
        assert_eq!(normalize_target_path("file://"), "");
        assert_eq!(normalize_target_path("file://localhost"), "");
    }

    #[test]
    fn test_normalize_windows_drive_letter() {
        assert_eq!(
            normalize_target_path("file:///C:/Users/User/Videos/movie.mkv"),
            "C:/Users/User/Videos/movie.mkv"
        );
        assert_eq!(
            normalize_target_path("file://localhost/D:/Media/film.mp4"),
            "D:/Media/film.mp4"
        );
        assert_eq!(
            normalize_target_path("file:/e:/music/track.flac"),
            "e:/music/track.flac"
        );
        // Non-drive letter Unix paths must preserve leading slash
        assert_eq!(
            normalize_target_path("file:///home/user/video.mkv"),
            "/home/user/video.mkv"
        );
    }

    fn make_episode_dir(tag: &str, files: &[&str]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sv_next_ep_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for f in files {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        dir
    }

    #[test]
    fn test_find_next_episode_sxxeyy_and_season_rollover() {
        let dir = make_episode_dir(
            "sxxeyy",
            &[
                "Show.Name.S01E01.1080p.mkv",
                "Show.Name.S01E02.1080p.mkv",
                "Show.Name.S01E12.1080p.mkv",
                "Show.Name.S02E01.1080p.mkv",
                "Other.Show.S01E02.1080p.mkv",
                "Show.Name.S01E02.1080p.srt",
            ],
        );
        assert_eq!(
            find_next_episode(&dir.join("Show.Name.S01E01.1080p.mkv")),
            Some(dir.join("Show.Name.S01E02.1080p.mkv"))
        );
        assert_eq!(
            find_next_episode(&dir.join("Show.Name.S01E12.1080p.mkv")),
            Some(dir.join("Show.Name.S02E01.1080p.mkv"))
        );
        assert_eq!(
            find_next_episode(&dir.join("Show.Name.S02E01.1080p.mkv")),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_find_next_episode_nxm_ep_dash_and_natural() {
        let dir = make_episode_dir(
            "patterns",
            &[
                "Series 1x01 Pilot.mp4",
                "Series 1x02 Second.mp4",
                "Anime Ep 01.mkv",
                "Anime Ep 02.mkv",
                "[SubsPlease] Frieren - 01 (1080p) [AAAA1111].mkv",
                "[SubsPlease] Frieren - 02 (1080p) [BBBB2222].mkv",
                "Lecture_09.mp4",
                "Lecture_10.mp4",
            ],
        );
        assert_eq!(
            find_next_episode(&dir.join("Series 1x01 Pilot.mp4")),
            Some(dir.join("Series 1x02 Second.mp4"))
        );
        assert_eq!(
            find_next_episode(&dir.join("Anime Ep 01.mkv")),
            Some(dir.join("Anime Ep 02.mkv"))
        );
        assert_eq!(
            find_next_episode(&dir.join("[SubsPlease] Frieren - 01 (1080p) [AAAA1111].mkv")),
            Some(dir.join("[SubsPlease] Frieren - 02 (1080p) [BBBB2222].mkv"))
        );
        assert_eq!(
            find_next_episode(&dir.join("Lecture_09.mp4")),
            Some(dir.join("Lecture_10.mp4"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
