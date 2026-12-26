//! Deterministic tests for `RecentRoomStore` (v1.9.0).

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use syncverse_ui::gui::{RecentRoom, RecentRoomStore, MAX_RECENT_ROOMS};

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v19_recent_rooms_{label}_{}_{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[test]
fn record_joined_validates_host_addresses_and_preserves_ipv6() {
    let mut store = RecentRoomStore::new();

    let rejected = [
        "",
        "   ",
        "\t\r\n",
        "bad host:18242",
        "bad\thost:18242",
        "bad\nhost:18242",
        "bad\x07host:18242",
    ];
    for addr in rejected {
        assert!(
            !store.record_joined(addr, Some("Bad"), None, "alice", 100),
            "must reject {addr:?}"
        );
    }
    assert!(store.entries().is_empty());

    assert!(store.record_joined(
        "  [2001:db8::1]:18242  ",
        None,
        Some(" [2001:db8::2]:19000 "),
        "alice",
        200,
    ));
    assert_eq!(store.entries().len(), 1);
    let entry = &store.entries()[0];
    assert_eq!(entry.host_addr, "[2001:db8::1]:18242");
    assert_eq!(entry.name, "[2001:db8::1]:18242");
    assert_eq!(entry.relay_addr.as_deref(), Some("[2001:db8::2]:19000"));
    assert_eq!(entry.username, "alice");
    assert!(!entry.pinned);
    assert_eq!(entry.last_joined_epoch_secs, 200);
}

#[test]
fn record_joined_upsert_preserves_pin_and_custom_name_and_updates_relay() {
    let mut store = RecentRoomStore::new();
    assert!(store.record_joined(
        "Party.Example.COM:18242",
        Some("Friday Movie Night"),
        Some("relay1.example.com:19000"),
        "gautham",
        100,
    ));
    assert_eq!(store.toggle_pin("party.example.com:18242"), Some(true));

    // Re-join with different host casing, omitted name, updated relay, new timestamp.
    assert!(store.record_joined(
        "party.example.com:18242",
        None,
        Some("relay2.example.com:19000"),
        "gautham_hd",
        250,
    ));
    assert_eq!(store.entries().len(), 1);
    let entry = &store.entries()[0];
    assert!(entry.pinned);
    assert_eq!(entry.name, "Friday Movie Night");
    assert_eq!(entry.relay_addr.as_deref(), Some("relay2.example.com:19000"));
    assert_eq!(entry.username, "gautham_hd");
    assert_eq!(entry.last_joined_epoch_secs, 250);

    // Re-join directly (relay = None) and supply a new custom name.
    assert!(store.record_joined(
        "PARTY.EXAMPLE.COM:18242",
        Some("Saturday Anime"),
        None,
        "   ",
        300,
    ));
    let entry = &store.entries()[0];
    assert!(entry.pinned);
    assert_eq!(entry.name, "Saturday Anime");
    assert_eq!(entry.relay_addr, None);
    // Empty username preserves previous non-empty username.
    assert_eq!(entry.username, "gautham_hd");
    assert_eq!(entry.last_joined_epoch_secs, 300);
}

#[test]
fn ordering_is_pinned_first_then_most_recently_joined() {
    let mut store = RecentRoomStore::new();
    store.record_joined("a.example:18242", Some("A"), None, "u", 10);
    store.record_joined("b.example:18242", Some("B"), None, "u", 30);
    store.record_joined("c.example:18242", Some("C"), None, "u", 20);
    store.record_joined("d.example:18242", Some("D"), None, "u", 5);

    assert_eq!(store.toggle_pin("d.example:18242"), Some(true));
    assert_eq!(store.toggle_pin("a.example:18242"), Some(true));

    let names: Vec<&str> = store.entries().iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["A", "D", "B", "C"]);
}

#[test]
fn max_capacity_evicts_oldest_unpinned_and_preserves_pinned() {
    let mut store = RecentRoomStore::new();
    let pinned_addr = "pinned.example:18242";
    assert!(store.record_joined(pinned_addr, Some("Old Pinned"), None, "host", 1));
    assert_eq!(store.toggle_pin(pinned_addr), Some(true));

    for i in 0..MAX_RECENT_ROOMS + 10 {
        let addr = format!("room{i}.example:18242");
        assert!(store.record_joined(
            &addr,
            Some(&format!("Room {i}")),
            None,
            "guest",
            100 + i as u64,
        ));
    }

    assert_eq!(store.entries().len(), MAX_RECENT_ROOMS);
    assert!(
        store
            .entries()
            .iter()
            .any(|e| e.host_addr == pinned_addr && e.pinned),
        "pinned room must survive eviction even when oldest"
    );
    assert!(
        store
            .entries()
            .iter()
            .all(|e| e.host_addr != "room0.example:18242"),
        "oldest unpinned room must be evicted"
    );
}

#[test]
fn toggle_pin_rename_remove_and_filter() {
    let mut store = RecentRoomStore::new();
    let addr = "cinema.example:18242";

    assert_eq!(store.toggle_pin(addr), None);
    assert!(!store.rename(addr, "Missing"));
    assert!(!store.remove(addr));

    store.record_joined(
        addr,
        Some("Cinema Club"),
        Some("cgnat-eu.example:19000"),
        "alice",
        100,
    );
    store.record_joined(
        "[2001:db8::9]:18242",
        Some("Late Night Lo-Fi"),
        None,
        "bob_dj",
        200,
    );

    assert_eq!(store.toggle_pin("CINEMA.EXAMPLE:18242"), Some(true));
    assert!(store.rename("CINEMA.EXAMPLE:18242", "  IMAX\tNight\n2026  "));
    assert_eq!(store.entries()[0].name, "IMAX Night 2026");

    // Filter across name, host_addr, relay_addr, and username (case-insensitive).
    assert_eq!(store.filter("imax").len(), 1);
    assert_eq!(store.filter("2001:DB8::9").len(), 1);
    assert_eq!(store.filter("CGNAT-EU").len(), 1);
    assert_eq!(store.filter("BOB_DJ").len(), 1);
    assert_eq!(store.filter("   ").len(), 2);
    assert!(store.filter("nonexistent").is_empty());

    // Blank rename falls back to host_addr.
    assert!(store.rename(addr, " \t\n "));
    assert_eq!(store.entries()[0].name, addr);

    assert!(store.remove("CINEMA.EXAMPLE:18242"));
    assert_eq!(store.entries().len(), 1);
    assert!(!store.remove(addr));
}

#[test]
fn tsv_sanitization_round_trip_and_corrupt_line_resilience() {
    let dir = unique_temp_dir("roundtrip");
    let file = dir.join("recent_rooms.tsv");

    // Missing file yields empty store.
    assert!(RecentRoomStore::load(&file).entries().is_empty());

    let mut store = RecentRoomStore::new();
    store.record_joined(
        "movie.example:18242",
        Some("Friday\tMovie\r\nNight\x07!"),
        Some("relay.example:19000"),
        "alice\t\n\x08smith",
        1234,
    );
    store.record_joined("[2001:db8::42]:18242", Some("IPv6 Room"), None, "bob", 500);
    store.toggle_pin("[2001:db8::42]:18242");

    let tsv = store.to_tsv();
    for line in tsv.lines() {
        assert_eq!(
            line.split('\t').count(),
            6,
            "every TSV row must have 6 columns"
        );
    }

    store.save(&file).expect("atomic save succeeds");
    let loaded = RecentRoomStore::load(&file);
    assert_eq!(loaded, store);
    assert_eq!(
        loaded.entries()[1],
        RecentRoom {
            host_addr: "movie.example:18242".to_string(),
            name: "Friday Movie Night !".to_string(),
            relay_addr: Some("relay.example:19000".to_string()),
            username: "alice smith".to_string(),
            pinned: false,
            last_joined_epoch_secs: 1234,
        }
    );

    // Corrupt, truncated, and duplicate (mixed-case) lines.
    let mixed = "\
# comment line

truncated\tline\tonly
2\t100\tbadpin.example:18242\tBad Pin\t\talice
0\tnot_a_number\tbadepoch.example:18242\tBad Epoch\t\talice
0\t100\t   \tEmpty Host\t\talice
0\t100\tbad host:18242\tSpace Host\t\talice
0\t100\tok.example:18242\tBad Relay\tbad relay:19000\talice
0\t100\textra.example:18242\tExtra\t\talice\textra_col
0\t200\tValid.Example:18242\tOld Name\t\talice
1\t300\tvalid.example:18242\tPinned Room\trelay.example:19000\tbob
";
    let parsed = RecentRoomStore::parse(mixed);
    assert_eq!(parsed.entries().len(), 1);
    let room = &parsed.entries()[0];
    assert_eq!(room.host_addr, "valid.example:18242");
    assert!(room.pinned);
    assert_eq!(room.last_joined_epoch_secs, 300);
    assert_eq!(room.name, "Pinned Room");
    assert_eq!(room.relay_addr.as_deref(), Some("relay.example:19000"));
    assert_eq!(room.username, "bob");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn default_path_uses_recent_rooms_tsv() {
    if let Some(path) = RecentRoomStore::default_path() {
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("recent_rooms.tsv")
        );
    }
}
