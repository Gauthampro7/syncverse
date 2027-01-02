//! Deterministic tests for Syncverse v2.1.0 (`syncverse-chat`) hardening & auto-compaction:
//! - `ChatRecord::try_serialize_record` enforces `MAX_RECORD_LEN = 65_536`
//! - `ChatStore::open_with_policy` auto-compacts on corruption, torn writes, dead ratio (`> 2x live`),
//!   and `max_records`, **always preserving `RECORD_TYPE_BOOKMARK`**
//! - `ChatLogStorage` coalesces `sync_data()` to `<= 4 Hz` for normal text while flushing immediately
//!   for bookmarks and `/clear`

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use syncverse_chat::{
    ChatError, ChatLogStorage, ChatRecord, ChatStore, CompactionPolicy, FLAG_TOMBSTONE,
    MAX_RECORD_LEN, RECORD_TYPE_BOOKMARK, SYNC_COALESCE_INTERVAL,
};

static COUNTER: AtomicUsize = AtomicUsize::new(1);

fn temp_log_path(tag: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("syncverse_v21_chat_{tag}_{}_{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("syncplay_chat.bin")
}

#[test]
fn try_serialize_record_rejects_oversized_above_64kib() {
    let sender = [0x11u8; 16];
    let name = "Alice".to_string();
    let overhead = 49 + name.len(); // 2+4+35+name_len+4+4

    // Exactly MAX_RECORD_LEN succeeds and round-trips.
    let exact = ChatRecord::new_text(1000, 2000, sender, name.clone(), &"A".repeat(MAX_RECORD_LEN - overhead));
    let bytes = exact.try_serialize_record().expect("exact MAX_RECORD_LEN must succeed");
    assert_eq!(bytes.len(), MAX_RECORD_LEN);
    let decoded = ChatRecord::from_bytes(&bytes).expect("exact record must decode");
    assert_eq!(decoded, exact);

    // MAX_RECORD_LEN + 1 is rejected cleanly with ChatError::MalformedRecord.
    let oversized = ChatRecord::new_text(
        1000,
        2000,
        sender,
        name,
        &"B".repeat(MAX_RECORD_LEN - overhead + 1),
    );
    assert!(matches!(
        oversized.try_serialize_record(),
        Err(ChatError::MalformedRecord(_))
    ));

    // ChatLogStorage::append must reject oversized records without corrupting an existing log.
    let path = temp_log_path("oversized");
    let mut storage = ChatLogStorage::open(&path).unwrap();
    let ok_rec = ChatRecord::new_text(1000, 0, sender, "Alice".into(), "small ok");
    storage.append(&ok_rec).unwrap();
    assert!(matches!(
        storage.append(&oversized),
        Err(ChatError::MalformedRecord(_))
    ));
    let (recs, stats) = storage.recover().unwrap();
    assert_eq!(recs, vec![ok_rec]);
    assert_eq!(stats.corrupted_chunks, 0);
    assert_eq!(stats.torn_writes, 0);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn auto_compact_on_open_preserves_bookmarks_across_corruption_dead_ratio_and_max_records() {
    let sender = [0x22u8; 16];

    // 1. Torn tail write triggers auto-compaction on open and preserves bookmarks.
    let path_torn = temp_log_path("torn");
    {
        let mut store = ChatStore::open(&path_torn).unwrap();
        store
            .append(&ChatRecord::new_text(100, 1_000, sender, "Alice".into(), "hello"))
            .unwrap();
        store
            .append(&ChatRecord::new_bookmark(
                101,
                5_000,
                sender,
                "Alice".into(),
                Some("Key Scene"),
            ))
            .unwrap();
    }
    {
        let mut f = OpenOptions::new().append(true).open(&path_torn).unwrap();
        f.write_all(&[0xAA, 0x55, 0xFF, 0x00, 0x00, 0x00, 0xDE, 0xAD])
            .unwrap();
    }
    let reopened = ChatStore::open(&path_torn).unwrap();
    assert!(reopened.auto_compacted_on_open());
    assert_eq!(reopened.bookmarks().len(), 1);
    assert_eq!(reopened.bookmarks()[0].label.as_deref(), Some("Key Scene"));
    assert_eq!(reopened.record_count(), 2);
    // Reopening again must NOT re-compact (log is now clean).
    let reopened2 = ChatStore::open(&path_torn).unwrap();
    assert!(!reopened2.auto_compacted_on_open());
    let _ = std::fs::remove_dir_all(path_torn.parent().unwrap());

    // 2. Dead ratio > 0.5 (file_size > 2 * live_bytes) triggers auto-compaction on open.
    let path_ratio = temp_log_path("ratio");
    let before_size;
    {
        let mut store = ChatStore::open(&path_ratio).unwrap();
        store
            .append(&ChatRecord::new_bookmark(
                200,
                42_000,
                sender,
                "Bob".into(),
                Some("Climax"),
            ))
            .unwrap();
        for i in 0..20u64 {
            let mut dead = ChatRecord::new_text(
                201 + i,
                i * 1000,
                sender,
                "Bob".into(),
                &format!("tombstoned message #{i} {}", "x".repeat(40)),
            );
            dead.flags |= FLAG_TOMBSTONE;
            store.append(&dead).unwrap();
        }
        before_size = std::fs::metadata(&path_ratio).unwrap().len();
    }
    let compacted = ChatStore::open(&path_ratio).unwrap();
    let after_size = std::fs::metadata(&path_ratio).unwrap().len();
    assert!(compacted.auto_compacted_on_open());
    assert!(after_size < before_size / 2);
    assert_eq!(compacted.record_count(), 1);
    assert_eq!(compacted.records()[0].record_type, RECORD_TYPE_BOOKMARK);
    assert_eq!(compacted.bookmarks()[0].label.as_deref(), Some("Climax"));
    let _ = std::fs::remove_dir_all(path_ratio.parent().unwrap());

    // 3. max_records trimming drops oldest text records while ALWAYS preserving all bookmarks.
    let path_max = temp_log_path("max_records");
    {
        let mut store = ChatStore::open(&path_max).unwrap();
        for b in 0..3u64 {
            store
                .append(&ChatRecord::new_bookmark(
                    300 + b,
                    b * 10_000,
                    sender,
                    "Carol".into(),
                    Some(&format!("BM-{b}")),
                ))
                .unwrap();
        }
        for i in 0..10u64 {
            store
                .append(&ChatRecord::new_text(
                    400 + i,
                    i * 1_000,
                    sender,
                    "Carol".into(),
                    &format!("msg-{i}"),
                ))
                .unwrap();
        }
    }
    let policy = CompactionPolicy {
        max_records: 5,
        max_file_bytes: 0,
        dead_ratio: 0.5,
    };
    let trimmed = ChatStore::open_with_policy(&path_max, policy).unwrap();
    assert!(trimmed.auto_compacted_on_open());
    assert_eq!(trimmed.record_count(), 5);
    assert_eq!(trimmed.bookmarks().len(), 3, "all 3 bookmarks MUST survive trimming");
    let text_msgs: Vec<String> = trimmed
        .records()
        .iter()
        .filter(|r| r.record_type != RECORD_TYPE_BOOKMARK)
        .map(|r| String::from_utf8_lossy(&r.payload).into_owned())
        .collect();
    assert_eq!(text_msgs, vec!["msg-8", "msg-9"]);
    let _ = std::fs::remove_dir_all(path_max.parent().unwrap());
}

#[test]
fn sync_data_coalescing_4hz_and_immediate_bookmark_and_clear() {
    let path = temp_log_path("coalesce");
    let sender = [0x33u8; 16];
    let mut storage = ChatLogStorage::open(&path).unwrap();
    let base_syncs = storage.sync_count(); // 1 for initial header creation
    let t0 = Instant::now();

    // 10 normal text appends within 180ms (< 250ms coalesce window) issue ZERO extra sync_data().
    for i in 0..10u64 {
        let rec = ChatRecord::new_text(1000 + i, i * 500, sender, "Alice".into(), "burst");
        storage
            .append_at(&rec, false, t0 + Duration::from_millis(i * 18))
            .unwrap();
    }
    assert_eq!(
        storage.sync_count(),
        base_syncs,
        "burst text writes inside 250ms window must coalesce sync_data()"
    );

    // At +250ms (>= SYNC_COALESCE_INTERVAL), next normal write syncs once.
    let rec_later = ChatRecord::new_text(2000, 5_000, sender, "Alice".into(), "after interval");
    storage
        .append_at(&rec_later, false, t0 + SYNC_COALESCE_INTERVAL)
        .unwrap();
    assert_eq!(storage.sync_count(), base_syncs + 1);

    // Bookmark forces IMMEDIATE sync_data() even 1ms after prior sync.
    let bm = ChatRecord::new_bookmark(2001, 6_000, sender, "Alice".into(), Some("Pin"));
    storage.append(&bm).unwrap();
    assert_eq!(storage.sync_count(), base_syncs + 2);
    drop(storage);

    // /clear flushes immediately via atomic rewrite while preserving the bookmark.
    let mut store = ChatStore::open(&path).unwrap();
    let syncs_before_clear = store.storage_sync_count();
    let report = store.apply_clear_command("/clear").unwrap();
    assert_eq!(report.removed_records, 11);
    assert_eq!(report.retained_records, 1);
    assert_eq!(store.bookmarks().len(), 1);
    assert!(store.storage_sync_count() > syncs_before_clear);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
