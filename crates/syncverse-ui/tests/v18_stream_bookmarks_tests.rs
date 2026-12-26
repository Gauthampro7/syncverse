//! Deterministic tests for `StreamBookmarkStore` (v1.8.0).

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use syncverse_ui::gui::stream_bookmarks::{
    derive_stream_label, StreamBookmarkStore, MAX_STREAM_BOOKMARKS,
};

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v18_stream_bookmarks_{label}_{}_{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[test]
fn derive_stream_label_formats_host_and_tail_segment() {
    assert_eq!(
        derive_stream_label("https://example.com/hls/live.m3u8?token=abc#frag"),
        "example.com / live.m3u8"
    );
    assert_eq!(
        derive_stream_label("rtmp://user:secret@stream.example.org:1935/app/feed"),
        "stream.example.org:1935 / feed"
    );
    assert_eq!(
        derive_stream_label("http://radio.example.com"),
        "radio.example.com"
    );
}

#[test]
fn record_played_validates_urls_and_rejects_unsafe_schemes() {
    let mut store = StreamBookmarkStore::new();
    let rejected = [
        "",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "ftp://example.com/video.mp4",
        "data:text/html,hi",
        "https://example.com/bad url.m3u8",
        "https://example.com/bad\nurl.m3u8",
        "http://",
    ];
    for url in rejected {
        assert!(!store.record_played(url, Some("Bad"), 100), "must reject {url:?}");
    }
    assert!(store.entries().is_empty());

    let accepted = [
        "http://example.com/a.mp4",
        "https://example.com/live.m3u8",
        "rtsp://cam.local/stream1",
        "rtmp://ingest.local/live/key",
    ];
    for (idx, url) in accepted.iter().enumerate() {
        assert!(
            store.record_played(url, None, 100 + idx as u64),
            "must accept {url:?}"
        );
    }
    assert_eq!(store.entries().len(), accepted.len());
}

#[test]
fn dedup_preserves_pinned_state_and_existing_label_when_name_omitted() {
    let mut store = StreamBookmarkStore::new();
    let url = "https://example.com/live.m3u8";
    assert!(store.record_played(url, Some("Main Stage"), 10));
    assert_eq!(store.toggle_pin(url), Some(true));

    assert!(store.record_played(url, None, 50));
    assert_eq!(store.entries().len(), 1);
    let entry = &store.entries()[0];
    assert!(entry.pinned);
    assert_eq!(entry.name, "Main Stage");
    assert_eq!(entry.last_played_epoch_secs, 50);

    assert!(store.record_played(url, Some("Renamed Stage"), 60));
    assert_eq!(store.entries()[0].name, "Renamed Stage");
    assert!(store.entries()[0].pinned);
}

#[test]
fn ordering_is_pinned_first_then_most_recently_played() {
    let mut store = StreamBookmarkStore::new();
    store.record_played("https://a.example/1.m3u8", Some("A"), 10);
    store.record_played("https://b.example/2.m3u8", Some("B"), 30);
    store.record_played("https://c.example/3.m3u8", Some("C"), 20);
    store.record_played("https://d.example/4.m3u8", Some("D"), 5);
    assert_eq!(store.toggle_pin("https://d.example/4.m3u8"), Some(true));
    assert_eq!(store.toggle_pin("https://a.example/1.m3u8"), Some(true));

    let names: Vec<&str> = store.entries().iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["A", "D", "B", "C"]);
}

#[test]
fn max_capacity_evicts_oldest_unpinned_and_preserves_pinned() {
    let mut store = StreamBookmarkStore::new();
    let pinned_url = "https://pinned.example/old.m3u8";
    assert!(store.record_played(pinned_url, Some("Old Pinned"), 1));
    assert_eq!(store.toggle_pin(pinned_url), Some(true));

    for i in 0..MAX_STREAM_BOOKMARKS + 10 {
        let url = format!("https://stream.example/{i}.m3u8");
        assert!(store.record_played(&url, Some(&format!("Stream {i}")), 100 + i as u64));
    }

    assert_eq!(store.entries().len(), MAX_STREAM_BOOKMARKS);
    assert!(
        store.entries().iter().any(|e| e.url == pinned_url && e.pinned),
        "pinned entry must survive eviction even when oldest"
    );
    assert!(
        store.entries().iter().all(|e| e.url != "https://stream.example/0.m3u8"),
        "oldest unpinned entry must be evicted"
    );
}

#[test]
fn toggle_pin_rename_remove_and_filter() {
    let mut store = StreamBookmarkStore::new();
    let url = "https://news.example/live.m3u8";
    assert_eq!(store.toggle_pin(url), None);
    assert!(!store.rename(url, "Missing"));
    assert!(!store.remove(url));

    store.record_played(url, Some("World News"), 100);
    store.record_played("https://music.example/lofi.mp3", Some("Lo-Fi Beats"), 200);

    assert_eq!(store.toggle_pin(url), Some(true));
    assert!(store.rename(url, "  Breaking\tNews\n24/7  "));
    assert_eq!(store.entries()[0].name, "Breaking News 24/7");

    let by_name = store.filter("lofi");
    assert_eq!(by_name.len(), 1);
    assert_eq!(by_name[0].name, "Lo-Fi Beats");

    let by_url = store.filter("NEWS.EXAMPLE");
    assert_eq!(by_url.len(), 1);
    assert_eq!(by_url[0].url, url);

    assert_eq!(store.filter("   ").len(), 2);

    assert!(store.remove(url));
    assert_eq!(store.entries().len(), 1);
    assert!(!store.remove(url));
}

#[test]
fn tsv_sanitization_round_trip_and_corrupt_line_resilience() {
    let dir = unique_temp_dir("roundtrip");
    let file = dir.join("stream_bookmarks.tsv");

    // Missing file yields empty store.
    assert!(StreamBookmarkStore::load(&file).entries().is_empty());

    let mut store = StreamBookmarkStore::new();
    store.record_played(
        "https://example.com/a.m3u8",
        Some("Title\tWith\r\nBad\x07Chars"),
        1234,
    );
    store.record_played("https://example.com/b.m3u8", Some("Pinned B"), 500);
    store.toggle_pin("https://example.com/b.m3u8");

    let tsv = store.to_tsv();
    for line in tsv.lines() {
        assert_eq!(line.split('\t').count(), 4, "every TSV row must have 4 columns");
    }

    store.save(&file).expect("atomic save succeeds");
    let loaded = StreamBookmarkStore::load(&file);
    assert_eq!(loaded, store);

    // Corrupt lines mixed with valid and duplicate lines.
    let mixed = "\
# comment line

not_enough_columns
2\t100\tBad Pin\thttps://example.com/x.m3u8
0\tnot_a_number\tBad Epoch\thttps://example.com/x.m3u8
0\t100\tUnsafe\tjavascript:alert(1)
0\t100\tFile\tfile:///etc/passwd
0\t100\tExtra\thttps://example.com/x.m3u8\textra_col
0\t200\tValid Old\thttps://example.com/valid.m3u8
1\t300\tValid Pinned\thttps://example.com/valid.m3u8
";
    let parsed = StreamBookmarkStore::parse(mixed);
    assert_eq!(parsed.entries().len(), 1);
    assert_eq!(parsed.entries()[0].url, "https://example.com/valid.m3u8");
    assert!(parsed.entries()[0].pinned);
    assert_eq!(parsed.entries()[0].last_played_epoch_secs, 300);
    assert_eq!(parsed.entries()[0].name, "Valid Pinned");

    let _ = std::fs::remove_dir_all(&dir);
}
