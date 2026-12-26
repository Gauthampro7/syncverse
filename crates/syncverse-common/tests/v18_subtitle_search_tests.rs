//! Deterministic integration tests for v1.8.0 Subtitle Dialogue Search and
//! Pure-Rust Subtitle Exporters (`.srt`, `.vtt`, `.txt`).

use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

use syncverse_common::{
    export_subtitles, export_subtitles_to_path, format_hms_timestamp, format_srt_timestamp,
    format_vtt_timestamp, search_subtitle_cues, MediaTime, SubtitleCue, SubtitleExportFormat,
};

fn cue(start_ms: u64, end_ms: u64, text: &str) -> SubtitleCue {
    SubtitleCue::new(
        MediaTime::from_millis(start_ms),
        MediaTime::from_millis(end_ms),
        text,
    )
}

#[test]
fn search_ranks_exact_phrase_above_multi_token_and_breaks_ties_chronologically() {
    let cues = vec![
        cue(10_000, 12_000, "Hello, cruel world!"),
        cue(20_000, 22_000, "world says hello"),
        cue(30_000, 32_000, "Say hello world to everyone"),
        cue(5_000, 7_000, "Hello world"),
        cue(15_000, 17_000, "Say hello world again"),
        cue(25_000, 27_000, "Completely unrelated dialogue"),
    ];

    let hits = search_subtitle_cues(&cues, "hello world", 10);
    assert_eq!(hits.len(), 5);

    // 1. Exact full cue match ("Hello world") ranks highest.
    assert_eq!(hits[0].cue_index, 3);
    assert_eq!(hits[0].text, "Hello world");
    assert_eq!(hits[0].start_ms, 5_000);
    assert_eq!(hits[0].timecode, "00:00:05");

    // 2-3. Exact phrase matches ("Say hello world ..."), tied score -> chronological by start_ms.
    assert_eq!(hits[1].cue_index, 4);
    assert_eq!(hits[2].cue_index, 2);
    assert_eq!(hits[1].score, hits[2].score);
    assert!(hits[0].score > hits[1].score);

    // 4. Multi-word AND in order ("Hello, cruel world!").
    assert_eq!(hits[3].cue_index, 0);
    assert!(hits[2].score > hits[3].score);

    // 5. Multi-word AND out of order ("world says hello").
    assert_eq!(hits[4].cue_index, 1);
    assert!(hits[3].score > hits[4].score);
}

#[test]
fn search_handles_unicode_case_folding_and_cjk_substrings() {
    let cues = vec![
        cue(1_000, 3_000, "Überraschung im Café"),
        cue(4_000, 6_000, "東京駅で待ち合わせしましょう"),
        cue(7_000, 9_000, "서울역에서 만나요"),
        cue(10_000, 12_000, "Line one\nLine two"),
    ];

    let german = search_subtitle_cues(&cues, "ÜBERRASCHUNG café", 5);
    assert_eq!(german.len(), 1);
    assert_eq!(german[0].cue_index, 0);

    let japanese = search_subtitle_cues(&cues, "東京駅", 5);
    assert_eq!(japanese.len(), 1);
    assert_eq!(japanese[0].cue_index, 1);
    assert_eq!(japanese[0].text, "東京駅で待ち合わせしましょう");

    let korean = search_subtitle_cues(&cues, "서울역", 5);
    assert_eq!(korean.len(), 1);
    assert_eq!(korean[0].cue_index, 2);

    // Multiline cue normalizes `\n` to `" / "` in preview while matching across line breaks.
    let multiline = search_subtitle_cues(&cues, "one line", 5);
    assert_eq!(multiline.len(), 1);
    assert_eq!(multiline[0].cue_index, 3);
    assert_eq!(multiline[0].text, "Line one / Line two");
}

#[test]
fn search_empty_query_browses_chronologically_and_respects_max_results() {
    let cues = vec![
        cue(30_000, 32_000, "Third line"),
        cue(10_000, 12_000, "   \n  "), // blank cue skipped
        cue(5_000, 7_000, "First line"),
        cue(15_000, 17_000, "Second\r\nline"),
    ];

    let hits = search_subtitle_cues(&cues, "   ", 2);
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].cue_index, 2);
    assert_eq!(hits[0].text, "First line");
    assert_eq!(hits[0].score, 0);
    assert_eq!(hits[1].cue_index, 3);
    assert_eq!(hits[1].text, "Second / line");
    assert_eq!(hits[1].score, 0);

    // Edge cases: empty cues or max_results == 0 never panic.
    assert!(search_subtitle_cues(&[], "hello", 10).is_empty());
    assert!(search_subtitle_cues(&[], "", 10).is_empty());
    assert!(search_subtitle_cues(&cues, "", 0).is_empty());
    assert!(search_subtitle_cues(&cues, "line", 0).is_empty());
}

#[test]
fn timestamp_formatters_handle_zero_subsecond_and_over_one_hour() {
    assert_eq!(format_srt_timestamp(0), "00:00:00,000");
    assert_eq!(format_vtt_timestamp(0), "00:00:00.000");
    assert_eq!(format_hms_timestamp(0), "00:00:00");

    // 1h 23m 45s 678ms = 5_025_678 ms
    let ms = (3600 + 23 * 60 + 45) * 1000 + 678;
    assert_eq!(format_srt_timestamp(ms), "01:23:45,678");
    assert_eq!(format_vtt_timestamp(ms), "01:23:45.678");
    assert_eq!(format_hms_timestamp(ms), "01:23:45");
}

#[test]
fn export_subtitles_formats_srt_vtt_and_plain_transcript_exact() {
    let cues = vec![
        cue(3_661_050, 3_664_500, "Second cue\r\nwith two lines"),
        cue(500, 1_000, "   "), // empty cue skipped
        cue(1_250, 3_000, "First cue"),
    ];

    // Formats metadata contract.
    assert_eq!(SubtitleExportFormat::default(), SubtitleExportFormat::Srt);
    assert_eq!(SubtitleExportFormat::ALL.len(), 3);
    assert_eq!(SubtitleExportFormat::Srt.extension(), "srt");
    assert_eq!(SubtitleExportFormat::WebVtt.extension(), "vtt");
    assert_eq!(SubtitleExportFormat::PlainTranscript.extension(), "txt");
    assert!(!SubtitleExportFormat::Srt.label().is_empty());
    assert!(!SubtitleExportFormat::WebVtt.label().is_empty());
    assert!(!SubtitleExportFormat::PlainTranscript.label().is_empty());

    // SRT: monotonic order, 1-based numbering, comma ms separator, multiline preserved.
    let srt = export_subtitles(&cues, SubtitleExportFormat::Srt);
    let expected_srt = "\
1
00:00:01,250 --> 00:00:03,000
First cue

2
01:01:01,050 --> 01:01:04,500
Second cue
with two lines
";
    assert_eq!(srt, expected_srt);

    // WebVTT: WEBVTT header, dot ms separator, multiline preserved.
    let vtt = export_subtitles(&cues, SubtitleExportFormat::WebVtt);
    let expected_vtt = "\
WEBVTT

00:00:01.250 --> 00:00:03.000
First cue

01:01:01.050 --> 01:01:04.500
Second cue
with two lines
";
    assert_eq!(vtt, expected_vtt);

    // PlainTranscript: [HH:MM:SS] single-line readable transcript.
    let txt = export_subtitles(&cues, SubtitleExportFormat::PlainTranscript);
    let expected_txt = "\
[00:00:01] First cue
[01:01:01] Second cue with two lines
";
    assert_eq!(txt, expected_txt);

    // Empty cues export cleanly without panicking.
    assert_eq!(export_subtitles(&[], SubtitleExportFormat::Srt), "");
    assert_eq!(export_subtitles(&[], SubtitleExportFormat::WebVtt), "WEBVTT\n");
    assert_eq!(
        export_subtitles(&[], SubtitleExportFormat::PlainTranscript),
        ""
    );
}

#[test]
fn export_subtitles_to_path_atomic_roundtrip() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v18_sub_export_{}_{}",
        std::process::id(),
        unique
    ));
    let srt_path = dir.join("nested").join("dialogue.srt");
    let vtt_path = dir.join("nested").join("dialogue.vtt");
    let txt_path = dir.join("nested").join("transcript.txt");

    let cues = vec![
        cue(1_000, 2_500, "Hello Syncverse"),
        cue(3_000, 4_000, ""), // skipped
        cue(5_000, 7_250, "日本語字幕\n2行目"),
    ];

    let srt_count = export_subtitles_to_path(&srt_path, &cues, SubtitleExportFormat::Srt)
        .expect("atomic srt export");
    let vtt_count = export_subtitles_to_path(&vtt_path, &cues, SubtitleExportFormat::WebVtt)
        .expect("atomic vtt export");
    let txt_count =
        export_subtitles_to_path(&txt_path, &cues, SubtitleExportFormat::PlainTranscript)
            .expect("atomic txt export");

    assert_eq!(srt_count, 2);
    assert_eq!(vtt_count, 2);
    assert_eq!(txt_count, 2);

    assert_eq!(
        fs::read_to_string(&srt_path).expect("read srt"),
        export_subtitles(&cues, SubtitleExportFormat::Srt)
    );
    assert_eq!(
        fs::read_to_string(&vtt_path).expect("read vtt"),
        export_subtitles(&cues, SubtitleExportFormat::WebVtt)
    );
    assert_eq!(
        fs::read_to_string(&txt_path).expect("read txt"),
        export_subtitles(&cues, SubtitleExportFormat::PlainTranscript)
    );

    let _ = fs::remove_dir_all(&dir);
}
