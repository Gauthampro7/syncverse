//! Integration tests for v0.7.0 smart chat enhancements:
//! 1. Bounded `ChatDeduplicator` (512-entry FIFO ring/set) dropping duplicate UDP retransmits.
//! 2. Persistent `/bookmark` records (`record_type = 3`) surviving restarts in `syncplay_chat.bin`.
//! 3. `/clear` command mode parsing and `ChatStore::compact()` log rotation on disk.

#![deny(warnings)]

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use syncverse_chat::{
    parse_clear_mode, ChatDeduplicator, ChatRecord, ChatStore, ClearMode, DispatchAction,
    ParsedSlashCommand, SlashCommandDispatcher, SlashCommandParser, DEFAULT_DEDUP_CAPACITY,
    FLAG_TOMBSTONE, RECORD_TYPE_BOOKMARK, UNANCHORED_MEDIA_PTS,
};

fn unique_temp_chat_path(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "syncverse_v07_{}_{}_{}.bin",
        tag,
        std::process::id(),
        nanos
    ))
}

#[test]
fn test_chat_deduplicator_with_store_and_512_capacity_eviction() {
    let mut store = ChatStore::new_in_memory();
    let mut dedup = ChatDeduplicator::default();
    assert_eq!(dedup.capacity(), DEFAULT_DEDUP_CAPACITY);
    assert_eq!(DEFAULT_DEDUP_CAPACITY, 512);

    let alice = [0x11; 16];
    let rec = ChatRecord::new_text(1_700_000_000_000, 12_000, alice, "Alice".into(), "Ping!");

    // First delivery appends cleanly
    assert!(store.append_deduplicated(&rec, &mut dedup).unwrap().is_some());
    // Retransmitted UDP duplicates are dropped cleanly
    assert!(store.append_deduplicated(&rec, &mut dedup).unwrap().is_none());
    assert!(store.append_deduplicated(&rec, &mut dedup).unwrap().is_none());
    assert_eq!(store.record_count(), 1);

    // Fill past 512 entries to verify strict memory bound & FIFO eviction
    let mut dedup_stress = ChatDeduplicator::default();
    for i in 0..600u64 {
        let msg = ChatRecord::new_text(2_000 + i, i * 100, alice, "Alice".into(), &format!("msg-{}", i));
        assert!(dedup_stress.accept(&msg));
    }
    assert_eq!(dedup_stress.len(), 512);

    // Entries 88..600 are still present (rejected as duplicates)
    let recent = ChatRecord::new_text(2_000 + 88, 88 * 100, alice, "Alice".into(), "msg-88");
    assert!(!dedup_stress.accept(&recent));
    let newest = ChatRecord::new_text(2_000 + 599, 599 * 100, alice, "Alice".into(), "msg-599");
    assert!(!dedup_stress.accept(&newest));

    // Entry 0 was evicted and is accepted again
    let evicted = ChatRecord::new_text(2_000, 0, alice, "Alice".into(), "msg-0");
    assert!(dedup_stress.accept(&evicted));
    assert_eq!(dedup_stress.len(), 512);
}

#[test]
fn test_persistent_bookmarks_survive_restart_and_sort_chronologically() {
    let path = unique_temp_chat_path("bookmarks");
    let _ = std::fs::remove_file(&path);

    let alice = [0xAA; 16];
    let bob = [0xBB; 16];

    {
        let mut store = ChatStore::open(&path).expect("open chat log");

        // Regular chat message (record_type = 1) must NOT appear in bookmarks()
        store
            .append(&ChatRecord::new_text(
                1000,
                10_000,
                alice,
                "Alice".into(),
                "Great opening!",
            ))
            .unwrap();

        // Bookmarks appended out of media-PTS order
        let bm_late = ChatRecord::new_bookmark(
            1005,
            180_000,
            bob,
            "Bob".into(),
            Some("Docking Scene"),
        );
        assert_eq!(bm_late.record_type, RECORD_TYPE_BOOKMARK);
        assert!(bm_late.is_bookmark());

        let bm_early = ChatRecord::new_bookmark(
            1010,
            45_000,
            alice,
            "Alice".into(),
            Some("序章 Opening"),
        );
        let bm_unlabeled = ChatRecord::new_bookmark(1015, 90_000, alice, "Alice".into(), None);

        // Unanchored bookmark should be ignored for seekbar timeline pins
        let bm_unanchored = ChatRecord::new_bookmark(
            1020,
            UNANCHORED_MEDIA_PTS,
            alice,
            "Alice".into(),
            Some("Lobby note"),
        );

        // Tombstoned bookmark must NOT appear in bookmarks()
        let mut bm_deleted =
            ChatRecord::new_bookmark(1025, 60_000, bob, "Bob".into(), Some("Deleted pin"));
        bm_deleted.flags |= FLAG_TOMBSTONE;

        store.append(&bm_late).unwrap();
        store.append(&bm_early).unwrap();
        store.append(&bm_unlabeled).unwrap();
        store.append(&bm_unanchored).unwrap();
        store.append(&bm_deleted).unwrap();

        let pins = store.bookmarks();
        assert_eq!(pins.len(), 3);
        assert_eq!(pins[0].media_timestamp_ms, 45_000);
        assert_eq!(pins[0].label.as_deref(), Some("序章 Opening"));
        assert_eq!(pins[1].media_timestamp_ms, 90_000);
        assert_eq!(pins[1].label, None);
        assert_eq!(pins[2].media_timestamp_ms, 180_000);
        assert_eq!(pins[2].label.as_deref(), Some("Docking Scene"));
    }

    // Reopen syncplay_chat.bin from disk (simulated app restart)
    {
        let reopened = ChatStore::open(&path).expect("reopen chat log after restart");
        let pins = reopened.bookmarks();
        assert_eq!(pins.len(), 3);
        assert_eq!(pins[0].media_timestamp_ms, 45_000);
        assert_eq!(pins[0].sender_name, "Alice");
        assert_eq!(pins[0].label.as_deref(), Some("序章 Opening"));
        assert_eq!(pins[1].media_timestamp_ms, 90_000);
        assert_eq!(pins[1].label, None);
        assert_eq!(pins[2].media_timestamp_ms, 180_000);
        assert_eq!(pins[2].sender_name, "Bob");
        assert_eq!(pins[2].label.as_deref(), Some("Docking Scene"));

        // Bookmark labels remain full-text searchable (including CJK!)
        assert_eq!(reopened.search("docking").len(), 1);
        assert_eq!(reopened.search("序章").len(), 1);
    }

    let _ = std::fs::remove_file(&path);
}

#[test]
fn test_clear_command_parsing_and_log_rotation_compaction() {
    // 1. Parser & mode helpers
    assert_eq!(
        parse_clear_mode("/clear"),
        Some(Ok(ClearMode::PreserveBookmarks))
    );
    assert_eq!(
        parse_clear_mode("/cls"),
        Some(Ok(ClearMode::PreserveBookmarks))
    );
    assert_eq!(
        parse_clear_mode("/clear compact"),
        Some(Ok(ClearMode::PreserveBookmarks))
    );
    assert_eq!(
        parse_clear_mode("/clear --keep-bookmarks"),
        Some(Ok(ClearMode::PreserveBookmarks))
    );
    assert_eq!(parse_clear_mode("/clear all"), Some(Ok(ClearMode::All)));
    assert_eq!(parse_clear_mode("/clear --all"), Some(Ok(ClearMode::All)));
    assert!(matches!(parse_clear_mode("/clear --invalid"), Some(Err(_))));
    assert_eq!(parse_clear_mode("/seek 10s"), None);

    assert_eq!(
        SlashCommandParser::parse("/clear --all", None).unwrap(),
        ParsedSlashCommand::Clear
    );
    let mut disp = SlashCommandDispatcher::new();
    assert_eq!(
        disp.dispatch("/clear compact", None).unwrap(),
        DispatchAction::ClearChat
    );

    // 2. Disk log rotation preserving bookmarks vs clearing all
    let path = unique_temp_chat_path("clear_compact");
    let _ = std::fs::remove_file(&path);

    let sender = [0x42; 16];
    let mut store = ChatStore::open(&path).expect("open store");
    for i in 0..5u64 {
        store
            .append(&ChatRecord::new_text(
                1000 + i,
                i * 1000,
                sender,
                "Alice".into(),
                &format!("Chatter message {}", i),
            ))
            .unwrap();
    }
    store
        .append(&ChatRecord::new_bookmark(
            2000,
            30_000,
            sender,
            "Alice".into(),
            Some("Important Pin"),
        ))
        .unwrap();

    let size_before = std::fs::metadata(&path).unwrap().len();
    assert_eq!(store.record_count(), 6);

    // `/clear` rotates log via compact(), removing 5 text messages & keeping the 1 bookmark
    let report = store.apply_clear_command("/clear").expect("clear preserve bookmarks");
    assert_eq!(report.removed_records, 5);
    assert_eq!(report.retained_records, 1);
    assert_eq!(store.record_count(), 1);
    assert!(store.search("chatter").is_empty());
    assert_eq!(store.bookmarks().len(), 1);

    let size_after_preserve = std::fs::metadata(&path).unwrap().len();
    assert!(
        size_after_preserve < size_before,
        "compacted log ({}) should shrink relative to original ({})",
        size_after_preserve,
        size_before
    );

    // Reopen confirms rotation persisted cleanly on disk
    drop(store);
    let mut reopened = ChatStore::open(&path).expect("reopen after preserve clear");
    assert_eq!(reopened.record_count(), 1);
    assert_eq!(reopened.bookmarks().len(), 1);
    assert_eq!(reopened.bookmarks()[0].label.as_deref(), Some("Important Pin"));

    // `/clear --all` wipes everything and compacts file down to the 16-byte header
    let hard_report = reopened.apply_clear_command("/clear --all").expect("clear all");
    assert_eq!(hard_report.removed_records, 1);
    assert_eq!(hard_report.retained_records, 0);
    assert_eq!(reopened.record_count(), 0);
    assert!(reopened.bookmarks().is_empty());
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 16);

    drop(reopened);
    let reopened_empty = ChatStore::open(&path).expect("reopen empty compacted log");
    assert_eq!(reopened_empty.record_count(), 0);
    assert!(reopened_empty.bookmarks().is_empty());

    let _ = std::fs::remove_file(&path);
}
