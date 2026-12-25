//! Integration tests for Syncverse v1.1.0 UI/UX improvements.

#![deny(warnings)]

use std::path::Path;
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Instant;

use egui::{pos2, vec2, Context, Event, Key, Modifiers, Pos2, RawInput, Rect};
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_ui::gui::ab_loop::AbRepeatState;
use syncverse_ui::gui::controls::{
    compute_ab_handle_rect, ControlsBarState, PlaybackControlsBar,
};
use syncverse_ui::gui::dialogs::{PreferencesDialog, ShortcutsDialog, SubtitleConfigDialog};
use syncverse_ui::gui::effects_dialog::{EffectsAction, EffectsDialog, ViewingPreset};
use syncverse_ui::gui::file_dialog::FileDialogManager;
use syncverse_ui::gui::subtitle_overlay::{SubtitleOverlayConfig, SubtitlePreset};
use syncverse_ui::gui::theme::{apply_syncverse_theme_with, AccentColor, ThemeMode};
use syncverse_ui::gui::SyncverseApp;
use syncverse_ui::{PlayerCommand, PlayerUiSnapshot, TripleBufferSnapshotExchange, UiEvent};

fn make_raw_input(width: f32, height: f32, events: Vec<Event>) -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, height))),
        events,
        ..Default::default()
    }
}

fn key_event(key: Key, modifiers: Modifiers) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

#[test]
fn test_file_dialog_remembers_last_dir() {
    let mut mgr = FileDialogManager::new();
    assert!(mgr.last_dir().is_none());

    mgr.record_path_dir(Path::new("/tmp/syncverse_media/movie.mkv"));
    assert_eq!(mgr.last_dir(), Some(Path::new("/tmp/syncverse_media")));

    mgr.set_last_dir("/tmp/other_folder");
    assert_eq!(mgr.last_dir(), Some(Path::new("/tmp/other_folder")));
}

#[test]
fn test_ui_zoom_clamping_and_defaults() {
    let mut prefs = PreferencesDialog::default();
    assert_eq!(prefs.ui_zoom, 1.0);
    assert!(!prefs.mute_on_minimize);
    assert_eq!(prefs.theme_mode, ThemeMode::Dark);
    assert_eq!(prefs.accent_color, AccentColor::Sky);

    assert_eq!(prefs.set_ui_zoom(0.2), 0.75);
    assert_eq!(prefs.set_ui_zoom(5.0), 2.0);
    assert_eq!(prefs.set_ui_zoom(1.35), 1.35);
    assert_eq!(prefs.set_ui_zoom(f32::NAN), 1.0);
}

#[test]
fn test_theme_modes_and_accents_apply_cleanly() {
    let ctx = Context::default();

    apply_syncverse_theme_with(&ctx, ThemeMode::OledBlack, AccentColor::Emerald);
    let oled = ctx.global_style().visuals.clone();
    assert_eq!(oled.panel_fill, egui::Color32::BLACK);
    assert_eq!(oled.selection.stroke.color, AccentColor::Emerald.primary());

    apply_syncverse_theme_with(&ctx, ThemeMode::Light, AccentColor::Rose);
    let light = ctx.global_style().visuals.clone();
    assert!(!light.dark_mode);
    assert_eq!(light.selection.stroke.color, AccentColor::Rose.primary());

    apply_syncverse_theme_with(&ctx, ThemeMode::Dark, AccentColor::Violet);
    let dark = ctx.global_style().visuals.clone();
    assert!(dark.dark_mode);
    assert_eq!(dark.selection.stroke.color, AccentColor::Violet.primary());
}

#[test]
fn test_subtitle_presets_and_dialog_render() {
    assert_eq!(SubtitlePreset::ALL.len(), 5);
    let default_cfg = SubtitleOverlayConfig::from_preset(SubtitlePreset::Default);
    let yellow_cfg = SubtitleOverlayConfig::from_preset(SubtitlePreset::ClassicYellow);
    let box_cfg = SubtitleOverlayConfig::from_preset(SubtitlePreset::HighContrastBox);
    assert_ne!(default_cfg.text_color, yellow_cfg.text_color);
    assert!(box_cfg.pill_background_color.a() > 200);

    let ctx = Context::default();
    let mut dlg = SubtitleConfigDialog::new();
    dlg.open();
    let mut out = ctx.run_ui(make_raw_input(1024.0, 768.0, vec![]), |ctx| {
        let _ = dlg.show(ctx);
    });
    out.textures_delta.clear();
}

#[test]
fn test_tap_to_sync_subtitle_delay_math() {
    let mut dlg = SubtitleConfigDialog::new();

    // Positive delay: heard at 1000ms, seen at 1450ms -> +450ms
    assert_eq!(dlg.tap_sync_mark(1000), None);
    assert_eq!(dlg.tap_sync_heard_pts_ms, Some(1000));
    assert_eq!(dlg.tap_sync_mark(1450), Some(450));
    assert_eq!(dlg.delay_ms, 450);
    assert_eq!(dlg.tap_sync_heard_pts_ms, None);

    // Negative delay: heard at 5000ms, seen at 4200ms -> -800ms
    assert_eq!(dlg.tap_sync_mark(5000), None);
    assert_eq!(dlg.tap_sync_mark(4200), Some(-800));
    assert_eq!(dlg.delay_ms, -800);

    // Clamping to [-5000, 5000]
    assert_eq!(dlg.tap_sync_mark(0), None);
    assert_eq!(dlg.tap_sync_mark(9000), Some(5000));
    assert_eq!(dlg.delay_ms, 5000);

    // Cancel clears pending heard mark
    assert_eq!(dlg.tap_sync_mark(2000), None);
    dlg.cancel_tap_sync();
    assert_eq!(dlg.tap_sync_heard_pts_ms, None);
}

#[test]
fn test_viewing_presets_emit_expected_actions() {
    let mut dlg = EffectsDialog::new();

    let late_night = dlg.apply_viewing_preset(ViewingPreset::LateNight);
    assert!(dlg.night_mode_enabled);
    assert!(dlg.compressor_enabled);
    assert!(late_night
        .iter()
        .any(|a| matches!(a, EffectsAction::NightModeChanged(true))));

    let podcast = dlg.apply_viewing_preset(ViewingPreset::Podcast);
    assert!(podcast
        .iter()
        .any(|a| matches!(a, EffectsAction::SpeedPresetChanged(s) if (*s - 1.25).abs() < 1e-6)));

    let cinema = dlg.apply_viewing_preset(ViewingPreset::Cinema);
    assert!(!dlg.night_mode_enabled);
    assert!(dlg.video_adjustments.enabled);
    assert!(cinema
        .iter()
        .any(|a| matches!(a, EffectsAction::SpeedPresetChanged(s) if (*s - 1.0).abs() < 1e-6)));
}

#[test]
fn test_ab_handle_rect_and_seekbar_render_with_role_gate() {
    let track = Rect::from_min_size(pos2(100.0, 500.0), vec2(400.0, 16.0));
    let rect_a = compute_ab_handle_rect(track, 25_000, 100_000);
    assert!((rect_a.center().x - 200.0).abs() < 0.5);
    assert!(rect_a.width() >= 10.0);

    let ctx = Context::default();
    let snap = PlayerUiSnapshot {
        media_position_pts: 30_000_000_000,
        media_duration_pts: 100_000_000_000,
        ..Default::default()
    };

    for editable in [true, false] {
        let mut state = ControlsBarState::new();
        state.ab_repeat = AbRepeatState::Active {
            a_ms: 20_000,
            b_ms: 60_000,
        };
        state.ab_loop_editable = editable;
        let mut out = ctx.run_ui(make_raw_input(800.0, 200.0, vec![]), |ui| {
            let _ = PlaybackControlsBar::show(ui, &snap, &mut state, Instant::now());
        });
        out.textures_delta.clear();
    }
}

#[test]
fn test_shortcuts_dialog_and_ctrl_b_vs_tab_and_mute_on_minimize() {
    // 1. Shortcuts dialog renders cleanly
    let ctx = Context::default();
    let mut shortcuts = ShortcutsDialog::default();
    shortcuts.open();
    let mut out = ctx.run_ui(make_raw_input(1024.0, 768.0, vec![]), |ctx| {
        shortcuts.show(ctx);
    });
    out.textures_delta.clear();

    // 2. SyncverseApp: bare Tab must NOT toggle sidebar, Ctrl+B MUST toggle sidebar
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (_ev_tx, ev_rx) = channel::<UiEvent>();
    let mut app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        video_ring,
        clock,
        cmd_tx,
        ev_rx,
    );
    app.preferences_dialog_mut().mute_on_minimize = true;

    let app_ctx = Context::default();
    let now = Instant::now();
    // Initial frame so sidebar settles
    let mut out = app_ctx.run_ui(make_raw_input(1024.0, 768.0, vec![]), |ui| {
        app.render_ui_at(ui, now);
    });
    out.textures_delta.clear();
    let initial = app.sidebar_state().is_expanded;

    // Bare Tab leaves sidebar state unchanged
    let mut out = app_ctx.run_ui(
        make_raw_input(1024.0, 768.0, vec![key_event(Key::Tab, Modifiers::NONE)]),
        |ui| {
            app.render_ui_at(ui, now);
        },
    );
    out.textures_delta.clear();
    assert_eq!(
        app.sidebar_state().is_expanded,
        initial,
        "bare Tab must not toggle sidebar"
    );

    // Release focus before sending Ctrl+B global shortcut (since Tab moved focus onto a widget)
    app_ctx.memory_mut(|m| {
        if let Some(id) = m.focused() {
            m.surrender_focus(id);
        }
    });

    // Ctrl+B toggles sidebar (egui 0.37 updates InputState.modifiers via Event::ModifiersChanged)
    let ctrl_b_raw = make_raw_input(
        1024.0,
        768.0,
        vec![
            Event::ModifiersChanged(Modifiers::CTRL),
            key_event(Key::B, Modifiers::CTRL),
        ],
    );
    let mut out = app_ctx.run_ui(ctrl_b_raw, |ui| {
        app.render_ui_at(ui, now);
    });
    out.textures_delta.clear();
    assert_ne!(
        app.sidebar_state().is_expanded,
        initial,
        "Ctrl+B must toggle sidebar"
    );

    // Drain any prior commands
    while cmd_rx.try_recv().is_ok() {}

    // 3. Mute on minimize transition edge and restore on unminimize
    let mut min_raw = make_raw_input(0.0, 0.0, vec![]);
    min_raw
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .minimized = Some(true);
    let mut out = app_ctx.run_ui(min_raw, |ui| {
        app.render_ui_at(ui, now);
    });
    out.textures_delta.clear();
    assert!(
        matches!(cmd_rx.try_recv(), Ok(PlayerCommand::ToggleMute)),
        "minimizing with mute_on_minimize enabled must mute audio"
    );

    let mut restore_raw = make_raw_input(1024.0, 768.0, vec![]);
    restore_raw
        .viewports
        .entry(egui::ViewportId::ROOT)
        .or_default()
        .minimized = Some(false);
    let mut out = app_ctx.run_ui(restore_raw, |ui| {
        app.render_ui_at(ui, now);
    });
    out.textures_delta.clear();
    assert!(
        matches!(cmd_rx.try_recv(), Ok(PlayerCommand::ToggleMute)),
        "restoring from minimize must restore prior mute state"
    );
}
