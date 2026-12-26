//! Integration tests for Syncverse v1.5.0 PLS & XSPF playlist format support and drag-and-drop classification.

use std::path::{Path, PathBuf};

use syncverse_ui::gui::drag_drop::{
    classify_dropped_file, is_supported_playlist, DroppedFileAction, PLAYLIST_EXTENSIONS,
};
use syncverse_ui::gui::playlist::{PlaylistItem, PlaylistManager};

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v15_playlist_{}_{}",
        tag,
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[test]
fn test_pls_save_and_load_roundtrip() {
    let dir = temp_test_dir("pls_roundtrip");
    let pls_path = dir.join("radio.pls");

    let mut mgr = PlaylistManager::new();
    mgr.items.push(PlaylistItem::with_title(
        dir.join("track_one.flac"),
        "Track One (FLAC)".to_string(),
    ));
    mgr.items.push(PlaylistItem::with_title(
        PathBuf::from("https://stream.example.org/live.opus"),
        "Live Opus Stream".to_string(),
    ));

    mgr.save_to_pls(&pls_path).expect("save_to_pls must succeed");
    let saved = std::fs::read_to_string(&pls_path).expect("read saved pls");
    assert!(saved.contains("[playlist]"));
    assert!(saved.contains("NumberOfEntries=2"));
    assert!(saved.contains("Version=2"));

    let mut loaded = PlaylistManager::new();
    let count = loaded
        .load_from_pls(&pls_path)
        .expect("load_from_pls must succeed");
    assert_eq!(count, 2);
    assert_eq!(loaded.items.len(), 2);
    assert_eq!(loaded.items[0].path, dir.join("track_one.flac"));
    assert_eq!(loaded.items[0].filename, "Track One (FLAC)");
    assert_eq!(
        loaded.items[1].path,
        PathBuf::from("https://stream.example.org/live.opus")
    );
    assert_eq!(loaded.items[1].filename, "Live Opus Stream");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_pls_numeric_ordering_uris_streams_and_malformed_resilience() {
    let dir = temp_test_dir("pls_numeric_malformed");
    let pls_path = dir.join("shoutcast.pls");

    // Deliberately out-of-order entries with File10 before File2, mixed case, file:// URI,
    // relative path, RTSP/HTTP streams, and malformed lines.
    let content = "\
[OTHER_SECTION]
File1=/should/be/ignored.mp3

[PlayList]
; comment line
garbage_without_equals
File0=/zero/ignored.mp3
File99999999999999999999=/overflow/ignored.mp3
File10=http://radio.example.com:8000/mount
Title10=Tenth Stream
File2=file:///media/My%20Music/Track%202.mp3
Title2=Second Track
File1=relative/first.mkv
Title1=First Track
File3=rtsp://cam.local/live
NumberOfEntries=4
Version=2
";
    std::fs::write(&pls_path, content).expect("write test pls");

    let mut mgr = PlaylistManager::new();
    let added = mgr.load_from_pls(&pls_path).expect("load_from_pls");
    assert_eq!(added, 4);
    assert_eq!(mgr.items.len(), 4);

    // Numerical order: 1, 2, 3, 10 (NOT 1, 10, 2, 3)
    assert_eq!(mgr.items[0].path, dir.join("relative/first.mkv"));
    assert_eq!(mgr.items[0].filename, "First Track");

    assert_eq!(
        mgr.items[1].path,
        PathBuf::from("/media/My Music/Track 2.mp3")
    );
    assert_eq!(mgr.items[1].filename, "Second Track");

    assert_eq!(mgr.items[2].path, PathBuf::from("rtsp://cam.local/live"));
    assert_eq!(mgr.items[3].path, PathBuf::from("http://radio.example.com:8000/mount"));
    assert_eq!(mgr.items[3].filename, "Tenth Stream");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_xspf_save_and_load_roundtrip_with_entities_and_cjk() {
    let dir = temp_test_dir("xspf_roundtrip");
    let xspf_path = dir.join("library.xspf");

    let mut mgr = PlaylistManager::new();
    mgr.items.push(PlaylistItem::with_title(
        dir.join("Rock & Roll <Live>.mkv"),
        "Rock & Roll \"Live\" <2026> 'Remaster' — 東京サウンド".to_string(),
    ));
    mgr.items.push(PlaylistItem::with_title(
        PathBuf::from("https://cdn.example.com/watch?a=1&b=2"),
        "Stream A & B".to_string(),
    ));

    mgr.save_to_xspf(&xspf_path)
        .expect("save_to_xspf must succeed");
    let xml = std::fs::read_to_string(&xspf_path).expect("read saved xspf");
    assert!(xml.contains("http://xspf.org/ns/0/"));
    assert!(xml.contains("&amp;"));
    assert!(xml.contains("&quot;"));
    assert!(xml.contains("&lt;"));

    let mut loaded = PlaylistManager::new();
    let added = loaded
        .load_from_xspf(&xspf_path)
        .expect("load_from_xspf must succeed");
    assert_eq!(added, 2);
    assert_eq!(loaded.items[0].path, dir.join("Rock & Roll <Live>.mkv"));
    assert_eq!(
        loaded.items[0].filename,
        "Rock & Roll \"Live\" <2026> 'Remaster' — 東京サウンド"
    );
    assert_eq!(
        loaded.items[1].path,
        PathBuf::from("https://cdn.example.com/watch?a=1&b=2")
    );
    assert_eq!(loaded.items[1].filename, "Stream A & B");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_xspf_numeric_entities_file_uri_and_malformed_zero_panic() {
    let dir = temp_test_dir("xspf_malformed");
    let xspf_path = dir.join("broken.xspf");

    let xml = "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<playlist version=\"1\" xmlns=\"http://xspf.org/ns/0/\">
  <trackList>
    <track>
      <location>file:///tmp/My%20Video.mp4</location>
      <title>Caf&#233; &#x266B; &unknown; &amp; &</title>
    </track>
    <track><location>relative/clip.webm</location></track>
    <track><title>Missing location</title></track>
    <track><location>unclosed_location
    <track><location>never_closed_track</location>
";
    std::fs::write(&xspf_path, xml).expect("write malformed xspf");

    let mut mgr = PlaylistManager::new();
    let added = mgr
        .load_from_xspf(&xspf_path)
        .expect("malformed xspf must not panic or error");
    assert_eq!(added, 2);
    assert_eq!(mgr.items[0].path, PathBuf::from("/tmp/My Video.mp4"));
    assert_eq!(mgr.items[0].filename, "Café ♫ &unknown; & &");
    assert_eq!(mgr.items[1].path, dir.join("relative/clip.webm"));
    assert_eq!(mgr.items[1].filename, "clip.webm");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_load_playlist_auto_across_formats() {
    let dir = temp_test_dir("auto_dispatch");
    let m3u8_path = dir.join("list.m3u8");
    let pls_path = dir.join("list.PLS");
    let xspf_path = dir.join("list.xspf");

    std::fs::write(&m3u8_path, "#EXTM3U\n#EXTINF:-1,From M3U8\na.mkv\n").unwrap();
    std::fs::write(&pls_path, "[playlist]\nFile1=b.mp4\nTitle1=From PLS\n").unwrap();
    std::fs::write(
        &xspf_path,
        "<playlist><trackList><track><location>c.webm</location><title>From XSPF</title></track></trackList></playlist>",
    )
    .unwrap();

    let mut mgr = PlaylistManager::new();
    assert_eq!(mgr.load_playlist_auto(&m3u8_path).unwrap(), 1);
    assert_eq!(mgr.load_playlist_auto(&pls_path).unwrap(), 1);
    assert_eq!(mgr.load_playlist_auto(&xspf_path).unwrap(), 1);

    assert_eq!(mgr.items.len(), 3);
    assert_eq!(mgr.items[0].filename, "From M3U8");
    assert_eq!(mgr.items[1].filename, "From PLS");
    assert_eq!(mgr.items[2].filename, "From XSPF");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_drag_drop_classify_pls_and_xspf() {
    assert!(PLAYLIST_EXTENSIONS.contains(&"pls"));
    assert!(PLAYLIST_EXTENSIONS.contains(&"xspf"));
    assert!(is_supported_playlist(Path::new("radio.pls")));
    assert!(is_supported_playlist(Path::new("queue.XSPF")));

    assert_eq!(
        classify_dropped_file(Path::new("/tmp/radio.pls")),
        Some(DroppedFileAction::LoadPlaylist(PathBuf::from("/tmp/radio.pls")))
    );
    assert_eq!(
        classify_dropped_file(Path::new("/tmp/queue.xspf")),
        Some(DroppedFileAction::LoadPlaylist(PathBuf::from("/tmp/queue.xspf")))
    );
    assert_eq!(
        classify_dropped_file(Path::new("/tmp/movie.mkv")),
        Some(DroppedFileAction::OpenMedia(PathBuf::from("/tmp/movie.mkv")))
    );
    assert_eq!(
        classify_dropped_file(Path::new("/tmp/subs.srt")),
        Some(DroppedFileAction::LoadSubtitle(PathBuf::from("/tmp/subs.srt")))
    );
    assert_eq!(classify_dropped_file(Path::new("/tmp/readme.txt")), None);
}
