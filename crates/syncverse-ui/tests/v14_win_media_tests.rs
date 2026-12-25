//! Integration tests for zero-dependency Windows global media keys bridge (`v1.4.0`).

use std::sync::mpsc;
use syncverse_ui::command::PlayerCommand;
use syncverse_ui::gui::win_media::{
    map_appcommand_to_command, map_media_vk_to_command, APPCOMMAND_MEDIA_NEXTTRACK,
    APPCOMMAND_MEDIA_PAUSE, APPCOMMAND_MEDIA_PLAY, APPCOMMAND_MEDIA_PLAY_PAUSE,
    APPCOMMAND_MEDIA_PREVIOUSTRACK, APPCOMMAND_MEDIA_STOP, VK_MEDIA_NEXT_TRACK,
    VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP,
};
use syncverse_ui::gui::{WindowsMediaController, WindowsMediaMetadata};

#[test]
fn vk_constants_match_win32_spec() {
    assert_eq!(VK_MEDIA_NEXT_TRACK, 0xB0);
    assert_eq!(VK_MEDIA_PREV_TRACK, 0xB1);
    assert_eq!(VK_MEDIA_STOP, 0xB2);
    assert_eq!(VK_MEDIA_PLAY_PAUSE, 0xB3);
}

#[test]
fn appcommand_constants_match_win32_spec() {
    assert_eq!(APPCOMMAND_MEDIA_NEXTTRACK, 11);
    assert_eq!(APPCOMMAND_MEDIA_PREVIOUSTRACK, 12);
    assert_eq!(APPCOMMAND_MEDIA_STOP, 13);
    assert_eq!(APPCOMMAND_MEDIA_PLAY_PAUSE, 14);
    assert_eq!(APPCOMMAND_MEDIA_PLAY, 46);
    assert_eq!(APPCOMMAND_MEDIA_PAUSE, 47);
}

#[test]
fn map_media_vk_covers_all_keys_and_unknown() {
    assert_eq!(
        map_media_vk_to_command(VK_MEDIA_PLAY_PAUSE),
        Some(PlayerCommand::TogglePause)
    );
    assert_eq!(
        map_media_vk_to_command(VK_MEDIA_STOP),
        Some(PlayerCommand::Stop)
    );
    assert_eq!(
        map_media_vk_to_command(VK_MEDIA_NEXT_TRACK),
        Some(PlayerCommand::NextChapter)
    );
    assert_eq!(
        map_media_vk_to_command(VK_MEDIA_PREV_TRACK),
        Some(PlayerCommand::PreviousChapter)
    );
    assert_eq!(map_media_vk_to_command(0x00), None);
    assert_eq!(map_media_vk_to_command(0x20), None);
    assert_eq!(map_media_vk_to_command(0xAF), None);
    assert_eq!(map_media_vk_to_command(0xB4), None);
    assert_eq!(map_media_vk_to_command(u32::MAX), None);
}

#[test]
fn map_appcommand_covers_all_media_commands_and_unknown() {
    assert_eq!(
        map_appcommand_to_command(APPCOMMAND_MEDIA_NEXTTRACK),
        Some(PlayerCommand::NextChapter)
    );
    assert_eq!(
        map_appcommand_to_command(APPCOMMAND_MEDIA_PREVIOUSTRACK),
        Some(PlayerCommand::PreviousChapter)
    );
    assert_eq!(
        map_appcommand_to_command(APPCOMMAND_MEDIA_STOP),
        Some(PlayerCommand::Stop)
    );
    assert_eq!(
        map_appcommand_to_command(APPCOMMAND_MEDIA_PLAY_PAUSE),
        Some(PlayerCommand::TogglePause)
    );
    assert_eq!(
        map_appcommand_to_command(APPCOMMAND_MEDIA_PLAY),
        Some(PlayerCommand::TogglePause)
    );
    assert_eq!(
        map_appcommand_to_command(APPCOMMAND_MEDIA_PAUSE),
        Some(PlayerCommand::TogglePause)
    );
    assert_eq!(map_appcommand_to_command(0), None);
    assert_eq!(map_appcommand_to_command(10), None);
    assert_eq!(map_appcommand_to_command(15), None);
    assert_eq!(map_appcommand_to_command(45), None);
    assert_eq!(map_appcommand_to_command(48), None);
    assert_eq!(map_appcommand_to_command(u32::MAX), None);
}

#[test]
fn noop_controller_deduplicates_metadata_and_drops_cleanly() {
    let mut ctrl = WindowsMediaController::noop();
    assert_eq!(ctrl.last_metadata(), &WindowsMediaMetadata::default());

    let meta1 = WindowsMediaMetadata {
        title: "Big Buck Bunny".to_string(),
        artist: "Blender Foundation".to_string(),
        is_playing: true,
        duration_ms: 596_000,
        position_ms: 12_500,
    };
    ctrl.update_metadata(meta1.clone());
    assert_eq!(ctrl.last_metadata(), &meta1);

    // Identical update is a no-op and preserves exact state.
    ctrl.update_metadata(meta1.clone());
    assert_eq!(ctrl.last_metadata(), &meta1);

    // Changing any field updates the stored snapshot.
    let meta2 = WindowsMediaMetadata {
        position_ms: 13_000,
        is_playing: false,
        ..meta1
    };
    ctrl.update_metadata(meta2.clone());
    assert_eq!(ctrl.last_metadata(), &meta2);

    drop(ctrl);
}

#[test]
fn default_controller_matches_noop_defaults() {
    let ctrl = WindowsMediaController::default();
    assert_eq!(ctrl.last_metadata(), &WindowsMediaMetadata::default());
    drop(ctrl);
}

#[test]
fn start_and_drop_completes_without_hanging() {
    let (tx, _rx) = mpsc::channel();
    let mut ctrl = WindowsMediaController::start(tx);
    let meta = WindowsMediaMetadata {
        title: "Sintel".to_string(),
        artist: "Blender Institute".to_string(),
        is_playing: true,
        duration_ms: 888_000,
        position_ms: 42_000,
    };
    ctrl.update_metadata(meta.clone());
    assert_eq!(ctrl.last_metadata(), &meta);
    drop(ctrl);
}
