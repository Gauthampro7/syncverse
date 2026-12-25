//! Integration tests for Syncverse v1.1.0 runtime intelligence features:
//! 1. Preferred audio & subtitle language rules
//! 2. Smart auto-next-episode detection (`find_next_episode`)
//! 3. Resume 9-column backward compatibility + 10th TSV column (`last_path`) + `continue_watching`
//! 4. Asynchronous `AsyncChatStore` background disk writer flush-on-drop
//! 5. `syncverse --diagnose` / `syncverse diagnose` CLI Markdown diagnostic report

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use syncverse_chat::{ChatRecord, ChatRecoveryScanner};
use syncverse_common::path::find_next_episode;
use syncverse_common::subtitles::{select_initial_subtitle_track_by_langs, SubtitleTrackCandidate};
use syncverse_common::userdata::{keys, FileKey, ResumeEntry, ResumeStore, Settings};
use syncverse_core::playback_runtime::{select_preferred_audio_track, AsyncChatStore};
use syncverse_core::resume::{FileMemory, ResumePolicy, ResumeTracker};
use syncverse_demux::{TrackInfo, TrackType};

static TEST_NONCE: AtomicU64 = AtomicU64::new(0);

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v11_{}_{}_{}",
        prefix,
        std::process::id(),
        TEST_NONCE.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn audio_track(id: u64, lang: Option<&str>, is_default: bool) -> TrackInfo {
    TrackInfo {
        track_id: id,
        track_type: TrackType::Audio,
        codec_id: "aac".to_string(),
        language: lang.map(str::to_string),
        is_default,
        sample_rate: Some(48_000.0),
        channels: Some(2),
        ..TrackInfo::default()
    }
}

#[test]
fn test_preferred_audio_and_subtitle_language_rules() {
    let mut settings = Settings::default();
    assert!(settings.preferred_audio_langs().is_empty());
    assert_eq!(settings.preferred_sub_langs(), vec!["eng", "en"]);

    settings.set_preferred_audio_langs("jpn, ja, eng, en");
    settings.set_preferred_sub_langs("fr, eng");
    assert_eq!(settings.get(keys::PREFERRED_AUDIO_LANGS), Some("jpn,ja,eng,en"));
    assert_eq!(settings.get(keys::PREFERRED_SUB_LANGS), Some("fr,eng"));

    // Audio priority: Japanese preferred over default English track.
    let audio_tracks = vec![
        audio_track(1, Some("eng"), true),
        audio_track(2, Some("ja"), false),
        audio_track(3, Some("spa"), false),
    ];
    let audio_prefs = settings.preferred_audio_langs();
    assert_eq!(select_preferred_audio_track(&audio_tracks, &audio_prefs), Some(1));

    // When preferred languages don't match, fall back cleanly to default track (or first).
    let no_match_prefs = vec!["deu".to_string()];
    assert_eq!(select_preferred_audio_track(&audio_tracks, &no_match_prefs), Some(0));

    let no_default_tracks = vec![
        audio_track(1, Some("spa"), false),
        audio_track(2, Some("fra"), false),
    ];
    assert_eq!(select_preferred_audio_track(&no_default_tracks, &[]), Some(0));
    assert_eq!(select_preferred_audio_track(&[], &audio_prefs), None);

    // Subtitle priority: matches ISO 639-1 / 639-2 aliases (`fr` matches `fra`).
    let sub_candidates = vec![
        SubtitleTrackCandidate {
            index: 0,
            is_external: false,
            is_forced: false,
            is_default: true,
            language: Some("eng".to_string()),
            exact_stem_match: false,
        },
        SubtitleTrackCandidate {
            index: 1,
            is_external: false,
            is_forced: false,
            is_default: false,
            language: Some("fra".to_string()),
            exact_stem_match: false,
        },
    ];
    let sub_prefs = settings.preferred_sub_langs();
    assert_eq!(select_initial_subtitle_track_by_langs(&sub_candidates, &sub_prefs), Some(1));

    // Fallback to default English when preferred language is absent.
    assert_eq!(
        select_initial_subtitle_track_by_langs(&sub_candidates, &["deu".to_string()]),
        Some(0)
    );
}

#[test]
fn test_find_next_episode_patterns() {
    let dir = unique_temp_dir("next_ep");
    for name in [
        "My.Show.S01E01.mkv",
        "My.Show.S01E02.mkv",
        "Classic 2x04.mp4",
        "Classic 2x05.mp4",
        "[Group] Anime Title - 07 (1080p) [1234ABCD].mkv",
        "[Group] Anime Title - 08 (1080p) [5678EF01].mkv",
        "Course Ep 11.webm",
        "Course Ep 12.webm",
        "Clip01.mp4",
        "Clip02.mp4",
        "Clip02.srt",
    ] {
        fs::write(dir.join(name), b"").expect("write dummy episode");
    }

    assert_eq!(
        find_next_episode(&dir.join("My.Show.S01E01.mkv")),
        Some(dir.join("My.Show.S01E02.mkv"))
    );
    assert_eq!(
        find_next_episode(&dir.join("Classic 2x04.mp4")),
        Some(dir.join("Classic 2x05.mp4"))
    );
    assert_eq!(
        find_next_episode(&dir.join("[Group] Anime Title - 07 (1080p) [1234ABCD].mkv")),
        Some(dir.join("[Group] Anime Title - 08 (1080p) [5678EF01].mkv"))
    );
    assert_eq!(
        find_next_episode(&dir.join("Course Ep 11.webm")),
        Some(dir.join("Course Ep 12.webm"))
    );
    assert_eq!(
        find_next_episode(&dir.join("Clip01.mp4")),
        Some(dir.join("Clip02.mp4"))
    );
    assert_eq!(find_next_episode(&dir.join("Clip02.mp4")), None);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_resume_entry_9col_compat_10col_last_path_and_continue_watching() {
    let dir = unique_temp_dir("resume_10col");
    let resume_path = dir.join("resume.tsv");

    // 1. Seed a legacy 9-column resume.tsv and confirm it loads with last_path == None.
    let legacy_key = FileKey {
        size: 1234,
        head_crc: 0x11223344,
        tail_crc: 0x55667788,
    };
    let legacy_tsv = format!(
        "# syncverse resume v1\n{}\t90000\t600000\t1\t0\t0\t0\tauto\t1700000100\n",
        legacy_key.to_text()
    );
    fs::write(&resume_path, legacy_tsv).expect("write legacy resume.tsv");

    let loaded = ResumeStore::load(&resume_path);
    let legacy_entry = loaded.get(&legacy_key).expect("legacy entry present");
    assert_eq!(legacy_entry.last_path, None);
    assert_eq!(legacy_entry.pos_ms, 90_000);

    // 2. Use ResumeTracker::record_progress to persist a 10th-column last_path entry.
    let new_key = FileKey {
        size: 5678,
        head_crc: 0xAABBCCDD,
        tail_crc: 0xEEFF0011,
    };
    let media_path = dir.join("Episode 03.mkv");
    {
        let mut tracker = ResumeTracker::load(Some(&resume_path), ResumePolicy::Ask);
        tracker.on_open(new_key, 1_800_000, false, 0);
        let saved = tracker.record_progress(
            180_000,
            true,
            &FileMemory::default(),
            Some(&media_path),
            10_000,
        );
        assert!(saved, "record_progress past throttle interval must save");
        tracker.flush_pending_io();
    }

    let reloaded = ResumeStore::load(&resume_path);
    let new_entry = reloaded.get(&new_key).expect("new entry persisted");
    assert_eq!(
        new_entry.last_path.as_deref(),
        Some(media_path.to_string_lossy().as_ref())
    );

    // 3. continue_watching returns unfinished entries sorted by updated descending.
    let cw = reloaded.continue_watching(5);
    assert_eq!(cw.len(), 2);
    assert_eq!(cw[0].key, new_key, "most recently updated entry must come first");
    assert_eq!(cw[1].key, legacy_key);

    // Boundary check: entry with pos_ms + 60_000 > dur_ms is excluded.
    let mut store = ResumeStore::new();
    let mut almost_done = ResumeEntry::new(FileKey {
        size: 9,
        head_crc: 9,
        tail_crc: 9,
    });
    almost_done.pos_ms = 540_001;
    almost_done.dur_ms = 600_000;
    almost_done.updated = 9999;
    store.put(almost_done);
    assert!(store.continue_watching(10).is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_async_chat_store_indexes_synchronously_and_flushes_on_drop() {
    let dir = unique_temp_dir("async_chat");
    let chat_path = dir.join("syncplay_chat.bin");

    {
        let mut store = AsyncChatStore::open(&chat_path).expect("open AsyncChatStore");
        for i in 0..8u64 {
            let rec = ChatRecord::new_text(
                1_700_000_000_000 + i * 1_000,
                10_000 + i * 500,
                [i as u8; 16],
                format!("Peer{i}"),
                &format!("Async message number {i} #syncverse"),
            );
            store.append(&rec).expect("async append succeeds");
        }
        // In-memory InvertedIndexFts and record_count are immediately up to date synchronously.
        assert_eq!(store.record_count(), 8);
        assert_eq!(store.search("#syncverse").len(), 8);
        assert_eq!(store.search("number").len(), 8);
        // Drop triggers clean channel close + thread join, flushing all 8 records to disk.
    }

    let (recovered, _stats) =
        ChatRecoveryScanner::recover_from_file(&chat_path).expect("recover flushed chat log");
    assert_eq!(recovered.len(), 8, "all 8 records must be flushed to disk on Drop");
    assert_eq!(
        String::from_utf8_lossy(&recovered[7].payload),
        "Async message number 7 #syncverse"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_cli_diagnose_subcommand_and_flag() {
    let bin = env!("CARGO_BIN_EXE_syncverse");

    for arg in ["--diagnose", "diagnose"] {
        let output = Command::new(bin)
            .arg(arg)
            .output()
            .expect("failed to execute syncverse binary");
        assert!(
            output.status.success(),
            "syncverse {arg} failed with status {:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("# Syncverse System Diagnostics"),
            "missing Markdown title for {arg}:\n{stdout}"
        );
        assert!(
            stdout.contains("## Environment") && stdout.contains("Syncverse Version"),
            "missing Environment section for {arg}:\n{stdout}"
        );
        assert!(
            stdout.contains("## Hardware Decode Backends") && stdout.contains("software"),
            "missing Hardware Decode Backends section for {arg}:\n{stdout}"
        );
        assert!(
            stdout.contains("## Audio Output Devices"),
            "missing Audio Output Devices section for {arg}:\n{stdout}"
        );
        assert!(
            stdout.contains("## Display Server"),
            "missing Display Server section for {arg}:\n{stdout}"
        );
    }
}
