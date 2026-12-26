//! Deterministic tests for persistent per-media bookmarks and unified chapter+bookmark timelines.

use std::time::{SystemTime, UNIX_EPOCH};

use syncverse_common::{
    build_unified_timeline, ChapterCategory, MediaBookmark, MediaBookmarkStore, TimelineEntryKind,
    MAX_BOOKMARKS_PER_MEDIA, MAX_BOOKMARK_MEDIA_KEYS,
};

fn unique_temp_path(name: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "syncverse_v19_bookmarks_{name}_{}_{nanos}.tsv",
        std::process::id()
    ))
}

#[test]
fn add_sorts_chronologically_and_dedupes_within_500ms() {
    let mut store = MediaBookmarkStore::default();
    let key = "movie-key-1";

    assert!(store.add(key, 120_000, "Second", 100));
    assert!(store.add(key, 10_000, "First", 101));
    assert!(store.add(key, 10_450, "First Updated", 102));
    assert!(store.add(key, 10_951, "Just Outside Window", 103));

    let list = store.bookmarks_for(key);
    assert_eq!(list.len(), 3);
    assert_eq!(list[0].timestamp_ms, 10_450);
    assert_eq!(list[0].label, "First Updated");
    assert_eq!(list[0].created_epoch_secs, 102);

    assert_eq!(list[1].timestamp_ms, 10_951);
    assert_eq!(list[1].label, "Just Outside Window");

    assert_eq!(list[2].timestamp_ms, 120_000);
    assert_eq!(list[2].label, "Second");
}

#[test]
fn remove_and_rename_update_store_and_prune_empty_keys() {
    let mut store = MediaBookmarkStore::default();
    let key = "ep-01";

    assert!(store.add(key, 5_000, "Intro quote", 1));
    assert!(store.add(key, 30_000, "Plot twist", 2));

    assert!(store.rename(key, 30_000, "Major\tplot\ntwist"));
    assert!(!store.rename(key, 30_000, "   \t\n  "));
    assert!(!store.rename(key, 99_999, "Missing"));
    assert_eq!(store.bookmarks_for(key)[1].label, "Major plot twist");

    assert!(store.remove(key, 5_000));
    assert!(!store.remove(key, 5_000));
    assert_eq!(store.bookmarks_for(key).len(), 1);

    assert!(store.remove(key, 30_000));
    assert!(store.bookmarks_for(key).is_empty());
    // Ensure key was pruned so MAX_BOOKMARK_MEDIA_KEYS accounting stays accurate.
    assert_eq!(store.to_tsv(), "# syncverse_media_bookmarks_v1\n");
}

#[test]
fn caps_per_media_bookmarks_and_media_keys() {
    let mut store = MediaBookmarkStore::default();
    let key = "capped-media";

    for i in 0..MAX_BOOKMARKS_PER_MEDIA {
        assert!(store.add(key, (i as u64) * 1_000, &format!("BM {i}"), i as u64));
    }
    assert_eq!(store.bookmarks_for(key).len(), MAX_BOOKMARKS_PER_MEDIA);

    // Distinct timestamp beyond capacity must be rejected.
    assert!(!store.add(key, (MAX_BOOKMARKS_PER_MEDIA as u64) * 1_000, "Overflow", 999));
    // Updating an existing bookmark within 500ms still succeeds.
    assert!(store.add(key, 5_200, "Updated 5", 1000));
    assert_eq!(store.bookmarks_for(key).len(), MAX_BOOKMARKS_PER_MEDIA);

    // Fill media key capacity.
    let mut key_store = MediaBookmarkStore::default();
    for i in 0..MAX_BOOKMARK_MEDIA_KEYS {
        assert!(key_store.add(&format!("media-{i}"), 1_000, "Mark", 1));
    }
    assert!(!key_store.add("media-overflow", 1_000, "Mark", 1));
    assert!(key_store.add("media-0", 5_000, "Existing Key OK", 2));
}

#[test]
fn export_markdown_formats_jump_sheet() {
    let mut store = MediaBookmarkStore::default();
    let key = "doc-1";

    let empty_md = store.export_markdown(key, "My Documentary");
    assert!(empty_md.contains("# My Documentary"));
    assert!(empty_md.contains("No bookmarks saved"));

    assert!(store.add(key, 3_661_000, "Key reveal", 10));
    assert!(store.add(key, 83_000, "Cold open", 11));

    let md = store.export_markdown(key, "My Documentary");
    let expected = "# My Documentary\n\n- [00:01:23] - Cold open\n- [01:01:01] - Key reveal\n";
    assert_eq!(md, expected);
}

#[test]
fn save_load_roundtrip_and_corrupt_tsv_resilience() {
    let path = unique_temp_path("roundtrip");
    let mut store = MediaBookmarkStore::default();
    assert!(store.add("file\tkey\n1", 42_000, "Line1\tLine2\r\nLine3", 1_700_000_000));
    assert!(store.add("https://example.com/stream.m3u8", 90_000, "Bridge", 1_700_000_010));

    store.save(&path).expect("atomic save must succeed");
    let loaded = MediaBookmarkStore::load(&path);
    assert_eq!(loaded, store);
    let _ = std::fs::remove_file(&path);

    let corrupt = "\u{feff}# header comment\r\n\
                   \r\n\
                   bad_line_missing_tabs\r\n\
                   k1\tnot_a_number\t10\tlabel\r\n\
                   k1\t1000\tnot_epoch\tlabel\r\n\
                   \t1000\t10\tempty_key\r\n\
                   k1\t5000\t12\tValid Later\r\n\
                   k1\t2000\t11\tValid First\r\n";
    let parsed = MediaBookmarkStore::parse(corrupt);
    let list = parsed.bookmarks_for("k1");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].timestamp_ms, 2_000);
    assert_eq!(list[0].label, "Valid First");
    assert_eq!(list[1].timestamp_ms, 5_000);
    assert_eq!(list[1].label, "Valid Later");

    let missing_loaded = MediaBookmarkStore::load(&unique_temp_path("nonexistent"));
    assert_eq!(missing_loaded, MediaBookmarkStore::default());
}

#[test]
fn build_unified_timeline_interleaves_chapters_and_bookmarks_with_tie_order() {
    let chapters = [
        (0_u64, 90_000_u64, "Opening Theme"),
        (90_000, 1_200_000, "Act I: Arrival"),
        (1_200_000, 1_290_000, "Ending Credits"),
    ];
    let bookmarks = [
        MediaBookmark {
            timestamp_ms: 90_000,
            label: "Favorite shot".to_string(),
            created_epoch_secs: 1,
        },
        MediaBookmark {
            timestamp_ms: 45_000,
            label: "Guitar solo".to_string(),
            created_epoch_secs: 2,
        },
    ];

    let timeline = build_unified_timeline(&chapters, &bookmarks);
    assert_eq!(timeline.len(), 5);

    assert_eq!(timeline[0].kind, TimelineEntryKind::Chapter(ChapterCategory::Intro));
    assert_eq!(timeline[0].start_ms, 0);
    assert_eq!(timeline[0].end_ms, Some(90_000));
    assert_eq!(timeline[0].timecode, "00:00:00");

    assert_eq!(timeline[1].kind, TimelineEntryKind::Bookmark);
    assert_eq!(timeline[1].start_ms, 45_000);
    assert_eq!(timeline[1].end_ms, None);
    assert_eq!(timeline[1].title, "Guitar solo");
    assert_eq!(timeline[1].timecode, "00:00:45");

    // Exact tie at 90_000ms: chapter must precede bookmark.
    assert_eq!(timeline[2].kind, TimelineEntryKind::Chapter(ChapterCategory::Regular));
    assert_eq!(timeline[2].start_ms, 90_000);
    assert_eq!(timeline[2].timecode, "00:01:30");

    assert_eq!(timeline[3].kind, TimelineEntryKind::Bookmark);
    assert_eq!(timeline[3].start_ms, 90_000);
    assert_eq!(timeline[3].title, "Favorite shot");

    assert_eq!(timeline[4].kind, TimelineEntryKind::Chapter(ChapterCategory::Outro));
    assert_eq!(timeline[4].start_ms, 1_200_000);
    assert_eq!(timeline[4].timecode, "00:20:00");
}
