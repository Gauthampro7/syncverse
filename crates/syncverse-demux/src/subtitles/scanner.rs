//! Filesystem scanner and language detector for external subtitles (.srt, .vtt, .ass, .ssa, .sub).

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use syncverse_common::subtitles::{SubtitleCue, SubtitleSource, SubtitleTrack};

use crate::subtitles::ass::parse_ass;
use crate::subtitles::microdvd::parse_microdvd;
use crate::subtitles::srt::parse_srt;
use crate::subtitles::vtt::parse_vtt;
use crate::subtitles::SubtitleParseError;

/// Supported external subtitle file extensions.
pub const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "vtt", "ass", "ssa", "sub"];

/// Maps ISO 639-1 / ISO 639-2 codes and common language names to normalized (code, title).
pub fn lookup_language(token: &str) -> Option<(&'static str, &'static str)> {
    let lower = token.to_ascii_lowercase();
    match lower.as_str() {
        "en" | "eng" | "english" => Some(("en", "English")),
        "es" | "spa" | "spanish" | "espanol" => Some(("es", "Spanish")),
        "fr" | "fra" | "fre" | "french" | "francais" => Some(("fr", "French")),
        "de" | "deu" | "ger" | "german" | "deutsch" => Some(("de", "German")),
        "it" | "ita" | "italian" | "italiano" => Some(("it", "Italian")),
        "pt" | "por" | "portuguese" => Some(("pt", "Portuguese")),
        "ja" | "jpn" | "japanese" => Some(("ja", "Japanese")),
        "ko" | "kor" | "korean" => Some(("ko", "Korean")),
        "zh" | "zho" | "chi" | "chinese" => Some(("zh", "Chinese")),
        "ru" | "rus" | "russian" => Some(("ru", "Russian")),
        "ar" | "ara" | "arabic" => Some(("ar", "Arabic")),
        "hi" | "hin" | "hindi" => Some(("hi", "Hindi")),
        "nl" | "nld" | "dut" | "dutch" => Some(("nl", "Dutch")),
        "pl" | "pol" | "polish" => Some(("pl", "Polish")),
        "sv" | "swe" | "swedish" => Some(("sv", "Swedish")),
        "da" | "dan" | "danish" => Some(("da", "Danish")),
        "fi" | "fin" | "finnish" => Some(("fi", "Finnish")),
        "no" | "nor" | "norwegian" => Some(("no", "Norwegian")),
        "tr" | "tur" | "turkish" => Some(("tr", "Turkish")),
        "el" | "ell" | "gre" | "greek" => Some(("el", "Greek")),
        "cs" | "ces" | "cze" | "czech" => Some(("cs", "Czech")),
        "hu" | "hun" | "hungarian" => Some(("hu", "Hungarian")),
        "uk" | "ukr" | "ukrainian" => Some(("uk", "Ukrainian")),
        "vi" | "vie" | "vietnamese" => Some(("vi", "Vietnamese")),
        "id" | "ind" | "indonesian" => Some(("id", "Indonesian")),
        "th" | "tha" | "thai" => Some(("th", "Thai")),
        "he" | "heb" | "hebrew" => Some(("he", "Hebrew")),
        "ro" | "ron" | "rum" | "romanian" => Some(("ro", "Romanian")),
        "fa" | "fas" | "per" | "persian" => Some(("fa", "Persian")),
        _ => None,
    }
}

/// Detects language code and human-readable title from a subtitle filename relative to the media stem.
///
/// Examples:
/// - `video.en.srt` (media_stem = `video`) -> `(Some("en"), "English")`
/// - `video.eng.sdh.srt` -> `(Some("eng"), "English (SDH)")`
/// - `video.es.vtt` -> `(Some("es"), "Spanish")`
/// - `video.srt` -> `(None, "External Subtitle")`
pub fn detect_subtitle_language(filename: &str, media_stem: &str) -> (Option<String>, String) {
    let mut name = filename;

    // Strip subtitle extension
    if let Some(pos) = name.rfind('.') {
        let ext = &name[pos + 1..];
        if SUBTITLE_EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
            name = &name[..pos];
        }
    }

    // Strip media_stem prefix if present
    let remainder = if name.to_ascii_lowercase().starts_with(&media_stem.to_ascii_lowercase()) {
        let rem = &name[media_stem.len()..];
        rem.trim_matches(['.', '_', '-'])
    } else {
        name
    };

    if remainder.is_empty() {
        return (None, "External Subtitle".to_string());
    }

    let tokens: Vec<&str> = remainder
        .split(['.', '_'])
        .filter(|t| !t.is_empty())
        .collect();

    let mut detected_lang_code: Option<String> = None;
    let mut detected_lang_name: Option<String> = None;
    let mut is_sdh = false;
    let mut is_forced = false;
    let mut is_cc = false;

    for token in &tokens {
        let parts: Vec<&str> = token.split('-').collect();
        for (p_idx, part) in parts.iter().enumerate() {
            let lower = part.to_ascii_lowercase();
            if lower == "sdh" {
                is_sdh = true;
            } else if lower == "forced" {
                is_forced = true;
            } else if lower == "cc" {
                is_cc = true;
            } else if detected_lang_code.is_none() {
                if let Some((_code, title)) = lookup_language(&lower) {
                    if parts.len() > p_idx + 1 && (parts[p_idx + 1].len() == 2 || parts[p_idx + 1].len() == 3) {
                        let country = parts[p_idx + 1];
                        let country_lower = country.to_ascii_lowercase();
                        if country_lower != "sdh" && country_lower != "cc" {
                            detected_lang_code = Some(format!("{part}-{country}"));
                            detected_lang_name = Some(title.to_string());
                            continue;
                        }
                    }
                    detected_lang_code = Some(part.to_string());
                    detected_lang_name = Some(title.to_string());
                }
            }
        }
    }

    let mut title = if let Some(name) = detected_lang_name {
        name
    } else if let Some(first) = tokens.first() {
        first.to_string()
    } else {
        "External Subtitle".to_string()
    };

    if is_sdh {
        title.push_str(" (SDH)");
    } else if is_forced {
        title.push_str(" (Forced)");
    } else if is_cc {
        title.push_str(" (CC)");
    }

    (detected_lang_code, title)
}

/// Decodes raw subtitle file bytes into a UTF-8 `String`, with automatic fallback for:
/// - UTF-8 with BOM (`0xEF, 0xBB, 0xBF`)
/// - UTF-16 Little-Endian with BOM (`0xFF, 0xFE`)
/// - UTF-16 Big-Endian with BOM (`0xFE, 0xFF`)
/// - Standard UTF-8
/// - Windows-1252 / ISO-8859-1 (Latin-1) legacy encodings
pub fn decode_subtitle_bytes(bytes: &[u8]) -> String {
    // 1. Check for UTF-8 BOM
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        if let Ok(s) = std::str::from_utf8(&bytes[3..]) {
            return s.to_string();
        } else {
            return String::from_utf8_lossy(&bytes[3..]).into_owned();
        }
    }

    // 2. Check for UTF-16 LE BOM
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (chunks, _) = bytes[2..].as_chunks::<2>();
        let u16_iter = chunks.iter().map(|&[b0, b1]| u16::from_le_bytes([b0, b1]));
        let decoded: String = char::decode_utf16(u16_iter)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        return decoded;
    }

    // 3. Check for UTF-16 BE BOM
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (chunks, _) = bytes[2..].as_chunks::<2>();
        let u16_iter = chunks.iter().map(|&[b0, b1]| u16::from_be_bytes([b0, b1]));
        let decoded: String = char::decode_utf16(u16_iter)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        return decoded;
    }

    // 4. Check for UTF-16 LE without BOM (common ASCII text pattern: alternate zero bytes)
    if bytes.len() >= 4 && bytes[0] != 0 && bytes[1] == 0 && bytes[2] != 0 && bytes[3] == 0 {
        let (chunks, _) = bytes.as_chunks::<2>();
        let u16_iter = chunks.iter().map(|&[b0, b1]| u16::from_le_bytes([b0, b1]));
        let decoded: String = char::decode_utf16(u16_iter)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        return decoded;
    }

    // 5. Check for UTF-16 BE without BOM (common ASCII text pattern: alternate zero bytes)
    if bytes.len() >= 4 && bytes[0] == 0 && bytes[1] != 0 && bytes[2] == 0 && bytes[3] != 0 {
        let (chunks, _) = bytes.as_chunks::<2>();
        let u16_iter = chunks.iter().map(|&[b0, b1]| u16::from_be_bytes([b0, b1]));
        let decoded: String = char::decode_utf16(u16_iter)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        return decoded;
    }

    // 6. Try standard UTF-8
    if let Ok(s) = std::str::from_utf8(bytes) {
        let s = s.strip_prefix('\u{feff}').unwrap_or(s);
        return s.to_string();
    }

    // 7. Fallback: Windows-1252 / ISO-8859-1 decoding
    bytes.iter().map(|&b| decode_windows_1252_byte(b)).collect()
}

/// Helper mapping Windows-1252 bytes (0x80..=0x9F) to Unicode characters, matching Latin-1 elsewhere.
fn decode_windows_1252_byte(b: u8) -> char {
    match b {
        0x80 => '€',
        0x82 => '‚',
        0x83 => 'ƒ',
        0x84 => '„',
        0x85 => '…',
        0x86 => '†',
        0x87 => '‡',
        0x88 => 'ˆ',
        0x89 => '‰',
        0x8A => 'Š',
        0x8B => '‹',
        0x8C => 'Œ',
        0x8E => 'Ž',
        0x91 => '‘',
        0x92 => '’',
        0x93 => '“',
        0x94 => '”',
        0x95 => '•',
        0x96 => '–',
        0x97 => '—',
        0x98 => '˜',
        0x99 => '™',
        0x9A => 'š',
        0x9B => '›',
        0x9C => 'œ',
        0x9E => 'ž',
        0x9F => 'Ÿ',
        _ => b as char,
    }
}

/// Reads a subtitle file from disk into UTF-8 text, stripping any BOM and falling back to
/// UTF-16 or Windows-1252 / ISO-8859-1 (Latin-1) so legacy `.srt`/`.sub` files never fail.
pub fn read_subtitle_text_lossy(path: &Path) -> std::io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(decode_subtitle_bytes(&bytes))
}

/// Reads a subtitle file from filesystem with robust character encoding detection and fallback.
pub fn read_subtitle_to_string<P: AsRef<Path>>(path: P) -> Result<String, SubtitleParseError> {
    let path = path.as_ref();
    read_subtitle_text_lossy(path)
        .map_err(|e| SubtitleParseError::Io(format!("{}: {}", path.display(), e)))
}

/// Parses subtitle text content according to file extension (`.srt`, `.vtt`, `.ass`, `.ssa`, `.sub`).
///
/// For frame-based MicroDVD (`.sub`) subtitles, `fps` supplies the fallback framerate when no
/// embedded `{1}{1}FPS` header is present (defaults to `25.0` if `fps <= 0.0` or non-finite).
pub fn parse_subtitle_by_extension(
    ext: &str,
    content: &str,
    fps: f64,
) -> Result<Vec<SubtitleCue>, SubtitleParseError> {
    let norm = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    match norm.as_str() {
        "srt" => parse_srt(content),
        "vtt" => parse_vtt(content),
        "ass" | "ssa" => parse_ass(content),
        "sub" => {
            let opt_fps = if fps > 0.0 && fps.is_finite() {
                Some(fps)
            } else {
                None
            };
            parse_microdvd(content, opt_fps)
        }
        other => Err(SubtitleParseError::InvalidFormat(format!(
            "Unsupported subtitle extension: .{other}"
        ))),
    }
}

/// Parses a subtitle file from the filesystem into a `SubtitleTrack`, using `video_fps` as the
/// fallback framerate for frame-based formats like MicroDVD (`.sub`).
pub fn parse_subtitle_file_with_fps<P: AsRef<Path>>(
    path: P,
    track_id: usize,
    media_stem: Option<&str>,
    video_fps: Option<f64>,
) -> Result<SubtitleTrack, SubtitleParseError> {
    let path = path.as_ref();
    let content = read_subtitle_to_string(path)?;

    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let cues = parse_subtitle_by_extension(&ext, &content, video_fps.unwrap_or(25.0))?;

    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("subtitle");

    let stem = media_stem.unwrap_or("");
    let (language, title) = detect_subtitle_language(filename, stem);

    Ok(SubtitleTrack::new(
        track_id,
        SubtitleSource::External,
        ext,
        language,
        title,
        cues,
    ))
}

/// Parses a subtitle file from the filesystem into a `SubtitleTrack`.
pub fn parse_subtitle_file<P: AsRef<Path>>(
    path: P,
    track_id: usize,
    media_stem: Option<&str>,
) -> Result<SubtitleTrack, SubtitleParseError> {
    parse_subtitle_file_with_fps(path, track_id, media_stem, None)
}

/// Returns `true` if `filename` starts with `media_stem` (ASCII case-insensitive) followed
/// immediately by a word/tag delimiter (`.`, `-`, `_`, `' '`, `(`, `[`), preventing false
/// prefix matches such as `movie.mkv` matching `movie2.srt` or `movies.srt`.
fn matches_media_stem(filename: &str, media_stem: &str) -> bool {
    let fname_lower = filename.to_ascii_lowercase();
    let stem_lower = media_stem.to_ascii_lowercase();
    let Some(rest) = fname_lower.strip_prefix(&stem_lower) else {
        return false;
    };
    matches!(rest.chars().next(), Some('.' | '-' | '_' | ' ' | '(' | '['))
}

/// Automatically scans the directory of `media_path` and standard subtitle subdirectories
/// (`subtitles/`, `Subtitles/`, `subs/`, `Subs/`) for matching external subtitles.
///
/// Matches any file where the filename starts with the media file stem and has a supported
/// extension (`.srt`, `.vtt`, `.ass`, `.ssa`, `.sub`).
pub fn scan_external_subtitles<P: AsRef<Path>>(media_path: P) -> Vec<SubtitleTrack> {
    scan_external_subtitles_with_fps(media_path, None)
}

/// Automatically scans the directory of `media_path` and standard subtitle subdirectories
/// (`subtitles/`, `Subtitles/`, `subs/`, `Subs/`) for matching external subtitles, using
/// `video_fps` as the fallback framerate for MicroDVD (`.sub`) files.
pub fn scan_external_subtitles_with_fps<P: AsRef<Path>>(
    media_path: P,
    video_fps: Option<f64>,
) -> Vec<SubtitleTrack> {
    let media_path = media_path.as_ref();
    let parent_dir = match media_path.parent() {
        Some(dir) if dir.exists() => dir,
        _ => return Vec::new(),
    };

    let media_stem = match media_path.file_stem().and_then(|s| s.to_str()) {
        Some(stem) => stem,
        None => return Vec::new(),
    };

    let mut dirs_to_scan = vec![parent_dir.to_path_buf()];
    let mut visited_dirs = HashSet::new();
    if let Ok(canon) = parent_dir.canonicalize() {
        visited_dirs.insert(canon);
    }

    // Standard subtitle subdirectory names commonly used in media collections
    for sub in &["subtitles", "Subtitles", "subs", "Subs"] {
        let sub_path = parent_dir.join(sub);
        if sub_path.is_dir() {
            let canon = sub_path.canonicalize().unwrap_or_else(|_| sub_path.clone());
            if visited_dirs.insert(canon) {
                dirs_to_scan.push(sub_path);
            }
        }
    }

    let mut tracks = Vec::new();
    let mut track_id = 1000; // Start external tracks at 1000 to avoid ID collisions with embedded tracks

    for dir in dirs_to_scan {
        let read_dir = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => continue,
        };

        let mut entries: Vec<_> = read_dir.filter_map(|e| e.ok()).collect();
        // Sort entries alphabetically for deterministic track order
        entries.sort_by_key(|e| e.file_name());

        for entry in entries {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }

            let fname = match path.file_name().and_then(|s| s.to_str()) {
                Some(name) => name,
                None => continue,
            };

            let ext = match path.extension().and_then(|s| s.to_str()) {
                Some(ext) => ext.to_ascii_lowercase(),
                None => continue,
            };

            if !SUBTITLE_EXTENSIONS.contains(&ext.as_str()) {
                continue;
            }

            // Check if filename matches media stem with a proper delimiter boundary
            if !matches_media_stem(fname, media_stem) {
                continue;
            }

            if let Ok(track) =
                parse_subtitle_file_with_fps(&path, track_id, Some(media_stem), video_fps)
            {
                tracks.push(track);
                track_id += 1;
            }
        }
    }

    tracks
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_detect_subtitle_language() {
        let (lang, title) = detect_subtitle_language("my_video.en.srt", "my_video");
        assert_eq!(lang.as_deref(), Some("en"));
        assert_eq!(title, "English");

        let (lang, title) = detect_subtitle_language("my_video.eng.sdh.srt", "my_video");
        assert_eq!(lang.as_deref(), Some("eng"));
        assert_eq!(title, "English (SDH)");

        let (lang, title) = detect_subtitle_language("my_video.ja.ass", "my_video");
        assert_eq!(lang.as_deref(), Some("ja"));
        assert_eq!(title, "Japanese");

        let (lang, title) = detect_subtitle_language("my_video.srt", "my_video");
        assert_eq!(lang, None);
        assert_eq!(title, "External Subtitle");
    }

    #[test]
    fn test_scan_external_subtitles_directory() {
        let temp_dir = std::env::temp_dir().join(format!("syncverse_scan_test_{}", std::process::id()));
        fs::create_dir_all(&temp_dir).unwrap();

        let movie_path = temp_dir.join("avatar.mkv");
        let en_sub = temp_dir.join("avatar.en.srt");
        let fr_sub = temp_dir.join("avatar.fr.vtt");
        let unrelated = temp_dir.join("other_movie.en.srt");
        let prefix_trap = temp_dir.join("avatar2.en.srt");
        let plural_trap = temp_dir.join("avatars.srt");

        fs::write(&movie_path, b"fake video").unwrap();

        let srt_content = "1\n00:00:01,000 --> 00:00:03,000\nHello English\n";
        let vtt_content = "WEBVTT\n\n00:00:02.000 --> 00:00:04.000\nBonjour le monde\n";

        let mut f1 = fs::File::create(&en_sub).unwrap();
        f1.write_all(srt_content.as_bytes()).unwrap();

        let mut f2 = fs::File::create(&fr_sub).unwrap();
        f2.write_all(vtt_content.as_bytes()).unwrap();

        let mut f3 = fs::File::create(&unrelated).unwrap();
        f3.write_all(srt_content.as_bytes()).unwrap();

        let mut f4 = fs::File::create(&prefix_trap).unwrap();
        f4.write_all(srt_content.as_bytes()).unwrap();

        let mut f5 = fs::File::create(&plural_trap).unwrap();
        f5.write_all(srt_content.as_bytes()).unwrap();

        let discovered = scan_external_subtitles(&movie_path);
        assert_eq!(discovered.len(), 2);

        // Direct stem-boundary unit assertions
        assert!(matches_media_stem("movie.srt", "movie"));
        assert!(matches_media_stem("movie.en.srt", "movie"));
        assert!(matches_media_stem("movie_en.srt", "movie"));
        assert!(matches_media_stem("movie-fr.vtt", "movie"));
        assert!(matches_media_stem("movie (forced).ass", "movie"));
        assert!(!matches_media_stem("movie2.srt", "movie"));
        assert!(!matches_media_stem("movie2.en.srt", "movie"));
        assert!(!matches_media_stem("movies.srt", "movie"));

        assert_eq!(discovered[0].language.as_deref(), Some("en"));
        assert_eq!(discovered[0].title, "English");
        assert_eq!(discovered[0].cues.len(), 1);

        assert_eq!(discovered[1].language.as_deref(), Some("fr"));
        assert_eq!(discovered[1].title, "French");
        assert_eq!(discovered[1].cues.len(), 1);

        // Cleanup
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_scan_external_subtitles_subdirectories() {
        let temp_dir = std::env::temp_dir().join(format!("syncverse_scan_subdirs_test_{}", std::process::id()));
        fs::create_dir_all(&temp_dir).unwrap();

        let movie_path = temp_dir.join("matrix.mkv");
        fs::write(&movie_path, b"fake video").unwrap();

        let subtitles_dir = temp_dir.join("subtitles");
        let subs_dir = temp_dir.join("subs");
        fs::create_dir_all(&subtitles_dir).unwrap();
        fs::create_dir_all(&subs_dir).unwrap();

        let srt_content = "1\n00:00:01,000 --> 00:00:03,000\nHello\n";
        let vtt_content = "WEBVTT\n\n00:00:02.000 --> 00:00:04.000\nHallo Welt\n";

        // Direct parent file
        fs::write(temp_dir.join("matrix.en.srt"), srt_content).unwrap();
        // File in subtitles/
        fs::write(subtitles_dir.join("matrix.es.vtt"), vtt_content).unwrap();
        // File in subs/
        fs::write(subs_dir.join("matrix.de.srt"), srt_content).unwrap();
        // Unrelated file in subtitles/
        fs::write(subtitles_dir.join("unrelated.fr.srt"), srt_content).unwrap();

        let discovered = scan_external_subtitles(&movie_path);
        assert_eq!(discovered.len(), 3);

        let languages: Vec<Option<&str>> = discovered.iter().map(|t| t.language.as_deref()).collect();
        assert!(languages.contains(&Some("en")));
        assert!(languages.contains(&Some("es")));
        assert!(languages.contains(&Some("de")));
        assert!(!languages.contains(&Some("fr")));

        // Cleanup
        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_decode_subtitle_bytes_encodings() {
        // Standard UTF-8
        let utf8_bytes = b"Hello World";
        assert_eq!(decode_subtitle_bytes(utf8_bytes), "Hello World");

        // UTF-8 with BOM
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(b"BOM Test");
        assert_eq!(decode_subtitle_bytes(&utf8_bom), "BOM Test");

        // UTF-16 LE with BOM
        let mut utf16_le = vec![0xFF, 0xFE];
        for ch in "LE Test".encode_utf16() {
            utf16_le.extend_from_slice(&ch.to_le_bytes());
        }
        assert_eq!(decode_subtitle_bytes(&utf16_le), "LE Test");

        // UTF-16 BE with BOM
        let mut utf16_be = vec![0xFE, 0xFF];
        for ch in "BE Test".encode_utf16() {
            utf16_be.extend_from_slice(&ch.to_be_bytes());
        }
        assert_eq!(decode_subtitle_bytes(&utf16_be), "BE Test");

        // Windows-1252 / Latin-1: e.g. 0xE9 for 'é', 0x80 for '€', 0x93 for '“'
        let win1252 = vec![b'c', b'a', b'f', 0xE9, b' ', 0x80, b' ', 0x93, b'h', b'i'];
        let decoded = decode_subtitle_bytes(&win1252);
        assert_eq!(decoded, "café € “hi");

        // UTF-16 LE without BOM
        let mut utf16_le_nobom = Vec::new();
        for ch in "1\r\n00:00:01".encode_utf16() {
            utf16_le_nobom.extend_from_slice(&ch.to_le_bytes());
        }
        assert_eq!(decode_subtitle_bytes(&utf16_le_nobom), "1\r\n00:00:01");

        // UTF-16 BE without BOM
        let mut utf16_be_nobom = Vec::new();
        for ch in "1\r\n00:00:01".encode_utf16() {
            utf16_be_nobom.extend_from_slice(&ch.to_be_bytes());
        }
        assert_eq!(decode_subtitle_bytes(&utf16_be_nobom), "1\r\n00:00:01");

        // UTF-8 with BOM containing corrupted byte
        let mut utf8_bom_corrupt = vec![0xEF, 0xBB, 0xBF];
        utf8_bom_corrupt.extend_from_slice(b"Valid prefix ");
        utf8_bom_corrupt.push(0xFF); // Invalid UTF-8 byte
        utf8_bom_corrupt.extend_from_slice(b" suffix");
        let decoded_corrupt = decode_subtitle_bytes(&utf8_bom_corrupt);
        assert!(decoded_corrupt.starts_with("Valid prefix "));
        assert!(decoded_corrupt.ends_with(" suffix"));
        assert!(!decoded_corrupt.contains("ï»¿"));
    }

    #[test]
    fn test_read_lossy_latin1_srt_and_scan_with_fps_for_sub() {
        let temp_dir =
            std::env::temp_dir().join(format!("syncverse_latin1_sub_test_{}", std::process::id()));
        fs::create_dir_all(&temp_dir).unwrap();

        let movie_path = temp_dir.join("film.mkv");
        fs::write(&movie_path, b"video").unwrap();

        // Latin-1 / Windows-1252 SRT file (0xE9 = 'é')
        let latin1_srt = temp_dir.join("film.fr.srt");
        let mut srt_bytes = b"1\n00:00:01,000 --> 00:00:03,000\nCaf".to_vec();
        srt_bytes.push(0xE9);
        srt_bytes.extend_from_slice(b" cr");
        srt_bytes.push(0xE8);
        srt_bytes.extend_from_slice(b"me\n");
        fs::write(&latin1_srt, &srt_bytes).unwrap();

        let lossy_text = read_subtitle_text_lossy(&latin1_srt).unwrap();
        assert!(lossy_text.contains("Café crème"));

        // MicroDVD .sub file without FPS header, scanned with 24.0 fps
        let sub_path = temp_dir.join("film.en.sub");
        fs::write(&sub_path, "{24}{48}Twenty-four fps line\n").unwrap();

        let tracks = scan_external_subtitles_with_fps(&movie_path, Some(24.0));
        assert_eq!(tracks.len(), 2);

        let sub_track = tracks.iter().find(|t| t.format == "sub").unwrap();
        assert_eq!(sub_track.language.as_deref(), Some("en"));
        assert_eq!(sub_track.cues.len(), 1);
        assert_eq!(sub_track.cues[0].start.as_millis(), 1000);
        assert_eq!(sub_track.cues[0].end.as_millis(), 2000);
        assert_eq!(sub_track.cues[0].text, "Twenty-four fps line");

        let fr_track = tracks.iter().find(|t| t.format == "srt").unwrap();
        assert_eq!(fr_track.cues[0].text, "Café crème");

        // Direct parse_subtitle_by_extension checks
        let parsed_sub = parse_subtitle_by_extension("sub", "{30}{60}Thirty fps", 30.0).unwrap();
        assert_eq!(parsed_sub[0].start.as_millis(), 1000);
        assert_eq!(parsed_sub[0].end.as_millis(), 2000);

        let _ = fs::remove_dir_all(&temp_dir);
    }
}

