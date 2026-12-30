//! Deterministic tests for v2.0.0 Wave 1 OS integration, thread race, bounded file I/O,
//! and full settings persistence schema hardening.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use syncverse_common::bookmarks::MediaBookmarkStore;
use syncverse_common::userdata::{
    read_bytes_capped, read_to_string_capped, Settings, MAX_PLAYLIST_BYTES, MAX_TEXT_STORE_BYTES,
};
use syncverse_ui::gui::inhibit::IdleInhibitor;
use syncverse_ui::gui::mpris::SUPPORTED_MIME_TYPES;
use syncverse_ui::gui::playlist::{PlaylistManager, QueueError};
use syncverse_ui::gui::recent_rooms::RecentRoomStore;
use syncverse_ui::gui::stream_bookmarks::StreamBookmarkStore;
use syncverse_ui::gui::win_media::WindowsMediaController;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "syncverse_v20_os_io_{prefix}_{}_{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn create_sparse_or_sized_file(path: &PathBuf, len: u64) {
    let f = File::create(path).expect("create sized file");
    f.set_len(len).expect("set_len on temp file");
}

#[test]
fn capped_readers_accept_exact_limit_and_reject_oversized_files() {
    let dir = TempDir::new("capped");
    let exact = dir.path("exact.txt");
    fs::write(&exact, b"abcdef").expect("write exact");

    assert_eq!(read_bytes_capped(&exact, 6).unwrap(), b"abcdef");
    assert_eq!(read_to_string_capped(&exact, 6).unwrap(), "abcdef");

    let err_bytes = read_bytes_capped(&exact, 5).expect_err("must reject 6 > 5");
    assert_eq!(err_bytes.kind(), ErrorKind::InvalidData);

    let err_str = read_to_string_capped(&exact, 5).expect_err("must reject 6 > 5");
    assert_eq!(err_str.kind(), ErrorKind::InvalidData);

    let invalid_utf8 = dir.path("bad_utf8.bin");
    fs::write(&invalid_utf8, [0xFF, 0xFE, 0xFD]).expect("write invalid utf8");
    let err_utf8 = read_to_string_capped(&invalid_utf8, 16).expect_err("must reject invalid utf8");
    assert_eq!(err_utf8.kind(), ErrorKind::InvalidData);
}

#[test]
fn playlist_loaders_reject_oversized_files() {
    let dir = TempDir::new("playlist_cap");
    let oversized_len = MAX_PLAYLIST_BYTES + 1;

    for ext in ["m3u", "pls", "xspf"] {
        let path = dir.path(&format!("huge.{ext}"));
        create_sparse_or_sized_file(&path, oversized_len);

        let mut mgr = PlaylistManager::new();
        let err = mgr
            .load_playlist_auto(&path)
            .expect_err("oversized playlist must fail");
        assert_eq!(
            err.kind(),
            ErrorKind::InvalidData,
            "expected InvalidData for .{ext}"
        );
        assert!(mgr.items.is_empty());
    }

    let queue_path = dir.path("huge_queue.m3u");
    create_sparse_or_sized_file(&queue_path, oversized_len);
    let mut mgr = PlaylistManager::new();
    match mgr.restore_queue(&queue_path) {
        Err(QueueError::Io(e)) => assert_eq!(e.kind(), ErrorKind::InvalidData),
        other => panic!("expected QueueError::Io(InvalidData), got {other:?}"),
    }
}

#[test]
fn persistent_stores_gracefully_reject_oversized_files() {
    let dir = TempDir::new("store_cap");
    let oversized_len = MAX_TEXT_STORE_BYTES + 1;

    let rooms_path = dir.path("recent_rooms.tsv");
    create_sparse_or_sized_file(&rooms_path, oversized_len);
    let rooms = RecentRoomStore::load(&rooms_path);
    assert!(rooms.entries().is_empty());

    let streams_path = dir.path("stream_bookmarks.tsv");
    create_sparse_or_sized_file(&streams_path, oversized_len);
    let streams = StreamBookmarkStore::load(&streams_path);
    assert!(streams.entries().is_empty());

    let bookmarks_path = dir.path("media_bookmarks.tsv");
    create_sparse_or_sized_file(&bookmarks_path, oversized_len);
    let bookmarks = MediaBookmarkStore::load(&bookmarks_path);
    assert!(bookmarks.bookmarks_for("any").is_empty());
}

#[test]
fn win_media_controller_set_active_transitions_cleanly() {
    let mut ctrl = WindowsMediaController::noop();
    assert!(!ctrl.is_active());

    ctrl.set_active(false);
    assert!(!ctrl.is_active());

    ctrl.set_active(true);
    assert!(ctrl.is_active());

    // Idempotent active transition
    ctrl.set_active(true);
    assert!(ctrl.is_active());

    ctrl.set_active(false);
    assert!(!ctrl.is_active());
}

#[test]
fn settings_v20_schema_defaults_clamping_and_roundtrip() {
    let defaults = Settings::default();
    assert_eq!(defaults.scaling_filter(), "bilinear");
    assert_eq!(defaults.deinterlace_mode(), "off");
    assert_eq!(defaults.cube_lut_preset(), "none");
    assert!((defaults.cube_lut_intensity() - 1.0).abs() < 1e-4);
    assert_eq!(defaults.audio_output_mode(), "stereo");
    assert!(!defaults.preserve_native_sample_rate());
    assert_eq!(defaults.loudness_target(), "off");
    assert!((defaults.stereo_width() - 1.0).abs() < 1e-4);
    assert_eq!(defaults.theme_mode(), "dark");
    assert_eq!(defaults.accent_color(), "");
    assert!((defaults.ui_zoom() - 1.0).abs() < 1e-4);
    assert!(!defaults.mute_on_minimize());

    let mut s = Settings::default();
    s.set_scaling_filter("bicubic");
    s.set_deinterlace_mode("bob");
    s.set_cube_lut_preset("teal_orange");
    s.set_cube_lut_intensity(0.65);
    s.set_audio_output_mode("dialogue_boost");
    s.set_preserve_native_sample_rate(true);
    s.set_loudness_target("cinema");
    s.set_stereo_width(1.35);
    s.set_theme_mode("oled");
    s.set_accent_color("#38bdf8");
    s.set_ui_zoom(1.25);
    s.set_mute_on_minimize(true);

    let reparsed = Settings::parse(&s.to_text());
    assert_eq!(reparsed.scaling_filter(), "bicubic");
    assert_eq!(reparsed.deinterlace_mode(), "bob");
    assert_eq!(reparsed.cube_lut_preset(), "teal_orange");
    assert!((reparsed.cube_lut_intensity() - 0.65).abs() < 1e-3);
    assert_eq!(reparsed.audio_output_mode(), "dialogue_boost");
    assert!(reparsed.preserve_native_sample_rate());
    assert_eq!(reparsed.loudness_target(), "cinema");
    assert!((reparsed.stereo_width() - 1.35).abs() < 1e-3);
    assert_eq!(reparsed.theme_mode(), "oled");
    assert_eq!(reparsed.accent_color(), "#38bdf8");
    assert!((reparsed.ui_zoom() - 1.25).abs() < 1e-3);
    assert!(reparsed.mute_on_minimize());

    // Clamping and non-finite fallback checks
    s.set_cube_lut_intensity(f32::NAN);
    assert!((s.cube_lut_intensity() - 1.0).abs() < 1e-4);
    s.set_cube_lut_intensity(9.0);
    assert!((s.cube_lut_intensity() - 1.0).abs() < 1e-4);
    s.set_stereo_width(-3.0);
    assert!((s.stereo_width() - 0.0).abs() < 1e-4);
    s.set_stereo_width(5.0);
    assert!((s.stereo_width() - 2.0).abs() < 1e-4);
    s.set_ui_zoom(0.1);
    assert!((s.ui_zoom() - 0.75).abs() < 1e-4);
    s.set_ui_zoom(f32::INFINITY);
    assert!((s.ui_zoom() - 1.0).abs() < 1e-4);
}

#[test]
fn idle_inhibitor_rapid_toggle_never_stays_active() {
    let inhibitor = IdleInhibitor::new();
    for _ in 0..16 {
        inhibitor.inhibit();
        assert!(inhibitor.is_inhibited());
        inhibitor.uninhibit();
        assert!(!inhibitor.is_inhibited());
    }
}

#[test]
fn mpris_supported_mime_types_includes_pls_and_xspf() {
    assert!(SUPPORTED_MIME_TYPES.contains(&"audio/x-scpls"));
    assert!(SUPPORTED_MIME_TYPES.contains(&"application/xspf+xml"));
}
