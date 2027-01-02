//! Integration tests for Syncverse v2.1.0 UI/UX polish, virtualization, HDR tone-mapping UI,
//! per-media playback profiles, and portable mode directory resolution.

#![deny(warnings)]

use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use egui::{vec2, Context, Event, PointerButton, Pos2, RawInput, Rect, Shape};
use syncverse_chat::ChatRecord;
use syncverse_clock::PlaybackState;
use syncverse_common::{
    MediaProfile, MediaProfileStore, Settings, UserDirs, MEDIA_PROFILE_CAPACITY,
};
use syncverse_ui::gui::controls::{ControlsBarState, PlaybackControlsBar};
use syncverse_ui::gui::effects_dialog::{
    normalize_tonemap_operator, tonemap_operator_label, EffectsDialog, EffectsTab,
    TONEMAP_OPERATORS,
};
use syncverse_ui::gui::playlist::{PlaylistAction, PlaylistDialog, PlaylistItem, PlaylistManager};
use syncverse_ui::gui::sidebar::SidebarState;
use syncverse_ui::PlayerUiSnapshot;

fn make_raw_input(width: f32, height: f32, events: Vec<Event>) -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, height))),
        events,
        ..Default::default()
    }
}

fn find_button_rect(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<Rect> {
    for clipped in shapes {
        if let Shape::Text(text_shape) = &clipped.shape {
            if text_shape.galley.text().contains(needle) {
                return Some(text_shape.visual_bounding_rect());
            }
        }
    }
    None
}

fn collect_all_text(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    let mut out = Vec::new();
    for clipped in shapes {
        if let Shape::Text(t) = &clipped.shape {
            out.push(t.galley.text().to_string());
        }
    }
    out
}

#[test]
fn seekbar_buffering_pulse_bounds_repaint_delay() {
    let ctx = Context::default();
    let mut state = ControlsBarState::new();
    let now = Instant::now();

    let snap = PlayerUiSnapshot {
        media_duration_pts: 60_000_000_000,
        media_position_pts: 10_000_000_000,
        playback_state: PlaybackState::Buffering as u64,
        ..Default::default()
    };

    // Test render_seekbar directly so egui::Spinner inside ControlButtonState::Pending (theme.rs)
    // does not mask the seekbar pulse's bounded 33ms request_repaint_after().
    let mut out = ctx.run_ui(make_raw_input(1280.0, 120.0, vec![]), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let _ = PlaybackControlsBar::render_seekbar(ui, &snap, &mut state, 10_000, now);
        });
    });
    for _ in 0..2 {
        out.textures_delta.clear();
        out = ctx.run_ui(make_raw_input(1280.0, 120.0, vec![]), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let _ = PlaybackControlsBar::render_seekbar(ui, &snap, &mut state, 10_000, now);
            });
        });
    }
    out.textures_delta.clear();

    let repaint_delay = out
        .viewport_output
        .values()
        .next()
        .expect("viewport output must exist")
        .repaint_delay;
    assert!(
        repaint_delay >= Duration::from_millis(30),
        "expected bounded buffering pulse repaint delay >= 30ms, got {repaint_delay:?}"
    );
}

#[test]
fn sidebar_barrier_countdown_pulse_bounds_repaint_delay() {
    let ctx = Context::default();
    let mut sidebar = SidebarState::new();
    sidebar.is_expanded = true;
    sidebar.barrier_countdown = Some((1_500, 2, 3));

    let snap = PlayerUiSnapshot::default();
    let (tx, _rx) = channel();

    // Warm up initial egui layout frames so repaint_delay reflects our pulse request.
    let mut out = ctx.run_ui(make_raw_input(1280.0, 720.0, vec![]), |ctx| {
        sidebar.show(ctx, &snap, &[], &tx);
    });
    for _ in 0..2 {
        out.textures_delta.clear();
        out = ctx.run_ui(make_raw_input(1280.0, 720.0, vec![]), |ctx| {
            sidebar.show(ctx, &snap, &[], &tx);
        });
    }
    out.textures_delta.clear();

    let repaint_delay = out
        .viewport_output
        .values()
        .next()
        .expect("viewport output must exist")
        .repaint_delay;
    assert!(
        repaint_delay >= Duration::from_millis(30),
        "expected bounded barrier countdown repaint delay >= 30ms, got {repaint_delay:?}"
    );
}

#[test]
fn playlist_dialog_virtualizes_5000_items() {
    let mut manager_small = PlaylistManager::new();
    for i in 0..30 {
        manager_small.items.push(PlaylistItem::new(PathBuf::from(format!(
            "/media/track_{i:04}.mkv"
        ))));
    }
    let mut manager_large = PlaylistManager::new();
    for i in 0..5_000 {
        manager_large.items.push(PlaylistItem::new(PathBuf::from(format!(
            "/media/track_{i:04}.mkv"
        ))));
    }

    let ctx_small = Context::default();
    let mut dlg_small = PlaylistDialog::new();
    dlg_small.open();
    let mut out_small = ctx_small.run_ui(make_raw_input(900.0, 600.0, vec![]), |ctx| {
        let _ = dlg_small.show(ctx, &mut manager_small);
    });
    out_small.textures_delta.clear();

    let ctx_large = Context::default();
    let mut dlg_large = PlaylistDialog::new();
    dlg_large.open();
    let mut out_large = ctx_large.run_ui(make_raw_input(900.0, 600.0, vec![]), |ctx| {
        let _ = dlg_large.show(ctx, &mut manager_large);
    });
    out_large.textures_delta.clear();

    let small_shapes = out_small.shapes.len();
    let large_shapes = out_large.shapes.len();
    assert!(
        large_shapes < small_shapes + 50,
        "virtualized 5,000-entry playlist must render O(viewport) shapes (small={small_shapes}, large={large_shapes})"
    );
    assert!(
        large_shapes < 1_000,
        "5,000-entry playlist emitted far too many shapes: {large_shapes}"
    );
}

#[test]
fn playlist_clear_requires_two_clicks_within_two_seconds() {
    let ctx = Context::default();
    let mut dlg = PlaylistDialog::new();
    dlg.open();

    let mut manager = PlaylistManager::new();
    manager
        .items
        .push(PlaylistItem::new(PathBuf::from("/media/a.mkv")));
    manager
        .items
        .push(PlaylistItem::new(PathBuf::from("/media/b.mkv")));

    // Warm up initial Window layout so the Clear button rect is settled.
    let mut out1 = ctx.run_ui(make_raw_input(900.0, 600.0, vec![]), |ctx| {
        assert!(dlg.show(ctx, &mut manager).is_none());
    });
    for _ in 0..2 {
        out1.textures_delta.clear();
        out1 = ctx.run_ui(make_raw_input(900.0, 600.0, vec![]), |ctx| {
            assert!(dlg.show(ctx, &mut manager).is_none());
        });
    }
    out1.textures_delta.clear();
    let clear_pos = find_button_rect(&out1.shapes, "Clear")
        .expect("Clear button should be visible")
        .center();

    // Click 1: arms confirmation without clearing items.
    let click_events = vec![
        Event::PointerMoved(clear_pos),
        Event::PointerButton {
            pos: clear_pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        Event::PointerButton {
            pos: clear_pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ];
    let mut action1 = None;
    let mut out2 = ctx.run_ui(make_raw_input(900.0, 600.0, click_events), |ctx| {
        action1 = dlg.show(ctx, &mut manager);
    });
    out2.textures_delta.clear();
    assert_eq!(action1, None, "first click must NOT clear queue");
    assert_eq!(manager.items.len(), 2, "items must be preserved after first click");
    assert!(
        dlg.clear_armed_until.is_some_and(|u| u > Instant::now()),
        "clear must be armed after first click"
    );

    // Frame 3: locate armed "Confirm Clear?" button and click it.
    let mut out3 = ctx.run_ui(make_raw_input(900.0, 600.0, vec![]), |ctx| {
        let _ = dlg.show(ctx, &mut manager);
    });
    out3.textures_delta.clear();
    let confirm_pos = find_button_rect(&out3.shapes, "Confirm Clear?")
        .expect("armed Confirm Clear? button should be visible")
        .center();

    let confirm_events = vec![
        Event::PointerMoved(confirm_pos),
        Event::PointerButton {
            pos: confirm_pos,
            button: PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        Event::PointerButton {
            pos: confirm_pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ];
    let mut action2 = None;
    let mut out4 = ctx.run_ui(make_raw_input(900.0, 600.0, confirm_events), |ctx| {
        action2 = dlg.show(ctx, &mut manager);
    });
    out4.textures_delta.clear();

    assert_eq!(action2, Some(PlaylistAction::ClearQueue));
    assert!(manager.items.is_empty(), "second click must clear the queue");
    assert!(dlg.clear_armed_until.is_none());
    assert!(
        dlg.action_feedback
            .as_ref()
            .is_some_and(|(m, _)| m == "Queue cleared"),
        "expected 'Queue cleared' inline feedback"
    );
}

#[test]
fn sidebar_chat_windows_2000_messages_to_tail() {
    let ctx = Context::default();
    let mut sidebar = SidebarState::new();
    sidebar.is_expanded = true;

    let records: Vec<ChatRecord> = (0..2_000u64)
        .map(|i| {
            ChatRecord::new_text(
                1_700_000_000_000 + i * 1000,
                i * 1000,
                [i as u8; 16],
                "Alice".to_string(),
                &format!("msg-{i:04}"),
            )
        })
        .collect();

    let snap = PlayerUiSnapshot::default();
    let (tx, _rx) = channel();

    let mut out = ctx.run_ui(make_raw_input(1280.0, 720.0, vec![]), |ctx| {
        sidebar.show(ctx, &snap, &records, &tx);
    });
    out.textures_delta.clear();

    let texts = collect_all_text(&out.shapes);
    assert!(
        texts.iter().any(|t| t.contains("Showing latest 250 of 2000")),
        "expected tail-window indicator in chat sidebar"
    );
    assert!(
        !texts.iter().any(|t| t.contains("msg-0000")),
        "oldest message must not be rendered outside the 250-message tail window"
    );
}

#[test]
fn effects_dialog_hdr_tonemap_controls_and_state() {
    let mut dlg = EffectsDialog::new();
    assert_eq!(dlg.tonemap_operator, "bt2390");
    assert!((dlg.sdr_white_nits - 203.0).abs() < 1e-4);
    assert_eq!(dlg.take_hdr_tonemap_change(), None);

    assert_eq!(TONEMAP_OPERATORS.len(), 5);
    assert_eq!(normalize_tonemap_operator("ACES"), "aces");
    assert_eq!(tonemap_operator_label("hable"), "Hable (Uncharted 2)");

    dlg.set_tonemap_operator("aces");
    dlg.set_sdr_white_nits(999.0);
    assert_eq!(dlg.sdr_white_nits, 400.0);
    let change = dlg.take_hdr_tonemap_change();
    assert_eq!(change, Some(("aces".to_string(), 400.0)));
    assert_eq!(dlg.take_hdr_tonemap_change(), None);

    dlg.set_sdr_white_nits(10.0);
    assert_eq!(dlg.sdr_white_nits, 80.0);
    assert_eq!(
        dlg.take_hdr_tonemap_change(),
        Some(("aces".to_string(), 80.0))
    );

    dlg.open(EffectsTab::Video);
    let ctx = Context::default();
    let mut out = ctx.run_ui(make_raw_input(1024.0, 1400.0, vec![]), |ctx| {
        let _ = dlg.show(ctx);
    });
    for _ in 0..2 {
        out.textures_delta.clear();
        out = ctx.run_ui(make_raw_input(1024.0, 1400.0, vec![]), |ctx| {
            let _ = dlg.show(ctx);
        });
    }
    out.textures_delta.clear();
    let texts = collect_all_text(&out.shapes);
    assert!(
        texts.iter().any(|t| t.contains("HDR Tone Mapping")),
        "Video tab must render HDR Tone Mapping section"
    );
    assert!(
        texts.iter().any(|t| t.contains("ACES Filmic")),
        "Video tab must show selected HDR tone-mapping operator label"
    );
}

#[test]
fn settings_profiles_and_portable_dirs_integration() {
    // 1. Settings round-trip for tonemap_operator & sdr_white_nits.
    let mut settings = Settings::default();
    settings.set_tonemap_operator("reinhard");
    settings.set_sdr_white_nits(250.0);
    let reparsed = Settings::parse(&settings.to_text());
    assert_eq!(reparsed.tonemap_operator(), "reinhard");
    assert!((reparsed.sdr_white_nits() - 250.0).abs() < 0.2);

    // 2. MediaProfileStore atomic TSV round-trip + LRU cap.
    let tmp = std::env::temp_dir().join(format!(
        "sv_v21_ui_ux_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let profile_path = tmp.join("media_profiles.tsv");

    let mut store = MediaProfileStore::new();
    for i in 0..(MEDIA_PROFILE_CAPACITY + 5) {
        store.put(
            format!("media-{i}"),
            MediaProfile {
                audio_track_index: Some(1),
                subtitle_track_index: None,
                audio_delay_ms: 25,
                subtitle_delay_ms: -40,
                speed: 1.25,
                aspect_mode: "16:9".to_string(),
                updated_epoch_secs: i as u64,
            },
        );
    }
    assert_eq!(store.len(), MEDIA_PROFILE_CAPACITY);
    store.save(&profile_path).unwrap();
    let loaded = MediaProfileStore::load(&profile_path);
    assert_eq!(loaded.len(), MEDIA_PROFILE_CAPACITY);
    assert!(loaded.get("media-0").is_none());
    assert!(loaded.get(&format!("media-{}", MEDIA_PROFILE_CAPACITY + 4)).is_some());

    // 3. SYNCVERSE_CONFIG_DIR override and portable dir detection.
    let dirs = UserDirs::from_lookup(|k| match k {
        "SYNCVERSE_CONFIG_DIR" => Some(tmp.join("isolated").into_os_string()),
        "HOME" => Some("/ignored-home".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(dirs.config, tmp.join("isolated").join("config"));
    assert_eq!(dirs.state, tmp.join("isolated").join("state"));
    assert_eq!(
        UserDirs::detect_portable_dir(Some(&tmp), true),
        Some(tmp.join("portable"))
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
