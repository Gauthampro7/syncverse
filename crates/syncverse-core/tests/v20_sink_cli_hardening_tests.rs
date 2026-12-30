//! Wave 1 hardening regression tests for Syncverse v2.0.0:
//! - AudioSink ITU-R 3.0 / 4.0 / 5.0 -> stereo downmix energy preservation
//! - CLI `clip` same-file data-loss guard (exact path, relative alias, Unix symlink/hardlink)
//! - CLI `probe` `--timeout <secs>` parsing, clamping, and default
//! - CommandPalette dynamic shortcut chips across keybinding presets

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use syncverse_common::{KeyBindings, KeybindPreset};
use syncverse_core::audio_sink::adapt_audio_channels;
use syncverse_core::cli_tools::{
    parse_probe_cli_args, run_clip_cli, CliToolError, ClipCliOptions, DEFAULT_PROBE_TIMEOUT_SECS,
};
use syncverse_ui::command_palette::{CommandPalette, PaletteAction, PALETTE_ENTRIES};

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v20_{label}_{}_{}",
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

#[test]
fn adapt_channels_3_4_5_preserve_center_and_surround_energy() {
    let mut out = Vec::new();

    // 3.0 (L=0, R=0, C=0.8) -> stereo must fold Center into both L and R
    adapt_audio_channels(&[0.0, 0.0, 0.8], 3, 2, &mut out);
    assert_eq!(out.len(), 2);
    assert!(out[0] > 0.3, "3.0 Center must fold into Left, got {}", out[0]);
    assert!(out[1] > 0.3, "3.0 Center must fold into Right, got {}", out[1]);
    assert!((out[0] - out[1]).abs() < 1e-5);

    // 4.0 Quad (L=0, R=0, SL=0.8, SR=0.4) -> stereo must fold SL into L and SR into R
    adapt_audio_channels(&[0.0, 0.0, 0.8, 0.4], 4, 2, &mut out);
    assert_eq!(out.len(), 2);
    assert!(out[0] > 0.3, "4.0 SL must fold into Left, got {}", out[0]);
    assert!(out[1] > 0.15, "4.0 SR must fold into Right, got {}", out[1]);
    assert!(out[0] > out[1], "Left should be louder than Right for SL > SR");

    // 5.0 (L=0, R=0, C=0.5, SL=0.6, SR=0.2) -> stereo must fold C + surrounds
    adapt_audio_channels(&[0.0, 0.0, 0.5, 0.6, 0.2], 5, 2, &mut out);
    assert_eq!(out.len(), 2);
    assert!(out[0] > 0.4, "5.0 C+SL must fold into Left, got {}", out[0]);
    assert!(out[1] > 0.2, "5.0 C+SR must fold into Right, got {}", out[1]);
    assert!(out[0] > out[1]);
}

#[test]
fn run_clip_cli_rejects_same_file_relative_and_links() {
    let dir = unique_temp_dir("clip_same_file");
    let src = dir.join("movie.mkv");
    fs::write(&src, b"dummy media payload").expect("write dummy source");

    // 1. Exact same path
    let exact_opts = ClipCliOptions {
        input: src.clone(),
        output: src.clone(),
        start_ms: 0,
        end_ms: 5_000,
        frame_accurate: false,
        show_help: false,
    };
    let err = run_clip_cli(&exact_opts).expect_err("exact same path must be rejected");
    assert!(
        matches!(err, CliToolError::InvalidArguments(ref msg) if msg.contains("differ from input")),
        "unexpected error: {err:?}"
    );

    // 2. Relative `./` alias resolving to the same file
    let alias = dir.join(".").join("movie.mkv");
    let alias_opts = ClipCliOptions {
        input: src.clone(),
        output: alias,
        start_ms: 0,
        end_ms: 5_000,
        frame_accurate: false,
        show_help: false,
    };
    let err = run_clip_cli(&alias_opts).expect_err("relative alias must be rejected");
    assert!(
        matches!(err, CliToolError::InvalidArguments(ref msg) if msg.contains("differ from input")),
        "unexpected error: {err:?}"
    );

    // 3. Unix symlink and hardlink pointing to the same input file
    #[cfg(unix)]
    {
        let symlink_path = dir.join("movie_sym.mkv");
        std::os::unix::fs::symlink(&src, &symlink_path).expect("create symlink");
        let sym_opts = ClipCliOptions {
            input: src.clone(),
            output: symlink_path,
            start_ms: 0,
            end_ms: 5_000,
            frame_accurate: false,
            show_help: false,
        };
        let err = run_clip_cli(&sym_opts).expect_err("symlink to input must be rejected");
        assert!(
            matches!(err, CliToolError::InvalidArguments(ref msg) if msg.contains("differ from input")),
            "unexpected error: {err:?}"
        );

        let hardlink_path = dir.join("movie_hard.mkv");
        fs::hard_link(&src, &hardlink_path).expect("create hardlink");
        let hard_opts = ClipCliOptions {
            input: src.clone(),
            output: hardlink_path,
            start_ms: 0,
            end_ms: 5_000,
            frame_accurate: false,
            show_help: false,
        };
        let err = run_clip_cli(&hard_opts).expect_err("hardlink to input must be rejected");
        assert!(
            matches!(err, CliToolError::InvalidArguments(ref msg) if msg.contains("differ from input")),
            "unexpected error: {err:?}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn parse_probe_cli_args_timeout_default_explicit_and_clamping() {
    let default_opts =
        parse_probe_cli_args(&["https://example.com/stream.m3u8".to_string()]).unwrap();
    assert_eq!(default_opts.timeout_secs, DEFAULT_PROBE_TIMEOUT_SECS);
    assert_eq!(default_opts.timeout_secs, 15);

    let explicit = parse_probe_cli_args(&[
        "https://example.com/stream.m3u8".to_string(),
        "--timeout".to_string(),
        "5".to_string(),
    ])
    .unwrap();
    assert_eq!(explicit.timeout_secs, 5);

    let equals = parse_probe_cli_args(&[
        "--timeout=42".to_string(),
        "https://example.com/stream.m3u8".to_string(),
    ])
    .unwrap();
    assert_eq!(equals.timeout_secs, 42);

    let clamped_low = parse_probe_cli_args(&[
        "--timeout=0".to_string(),
        "https://example.com/stream.m3u8".to_string(),
    ])
    .unwrap();
    assert_eq!(clamped_low.timeout_secs, 1);

    let clamped_high = parse_probe_cli_args(&[
        "--timeout=9999".to_string(),
        "https://example.com/stream.m3u8".to_string(),
    ])
    .unwrap();
    assert_eq!(clamped_high.timeout_secs, 300);
}

#[test]
fn command_palette_shortcut_for_entry_reflects_active_keybind_preset() {
    let screenshot_entry = PALETTE_ENTRIES
        .iter()
        .find(|e| e.action == PaletteAction::TakeScreenshot)
        .expect("TakeScreenshot entry");
    let sidebar_entry = PALETTE_ENTRIES
        .iter()
        .find(|e| e.action == PaletteAction::ToggleSidebar)
        .expect("ToggleSidebar entry");
    let url_entry = PALETTE_ENTRIES
        .iter()
        .find(|e| e.action == PaletteAction::OpenNetworkUrl)
        .expect("OpenNetworkUrl entry");
    let info_entry = PALETTE_ENTRIES
        .iter()
        .find(|e| e.action == PaletteAction::OpenMediaInfo)
        .expect("OpenMediaInfo entry");

    // Static defaults match corrected v2.0 bindings
    assert_eq!(CommandPalette::shortcut_for_entry(screenshot_entry, None), "F8");
    assert_eq!(CommandPalette::shortcut_for_entry(sidebar_entry, None), "Ctrl+B");
    assert_eq!(CommandPalette::shortcut_for_entry(url_entry, None), "Ctrl+U");
    assert_eq!(CommandPalette::shortcut_for_entry(info_entry, None), "Ctrl+J");

    // Dynamic KeyBindings presets
    let default_kb = KeyBindings::from_preset(KeybindPreset::SyncverseDefault);
    let mpv_kb = KeyBindings::from_preset(KeybindPreset::Mpv);
    let vlc_kb = KeyBindings::from_preset(KeybindPreset::Vlc);

    assert_eq!(
        CommandPalette::shortcut_for_entry(screenshot_entry, Some(&default_kb)),
        "F8"
    );
    assert_eq!(
        CommandPalette::shortcut_for_entry(screenshot_entry, Some(&mpv_kb)),
        "S"
    );
    assert_eq!(
        CommandPalette::shortcut_for_entry(sidebar_entry, Some(&vlc_kb)),
        "Ctrl+L"
    );
}
