//! Comprehensive deterministic unit and headless `egui` rendering tests for
//! the v1.7.0 VS Code / mpv-Style Fuzzy Command Palette (`Ctrl+K`).

#![deny(warnings)]

use egui::{Context, Event, Key, Modifiers, Pos2, RawInput, Rect, Vec2};
use std::collections::HashSet;
use syncverse_ui::command_palette::PALETTE_ENTRIES;
use syncverse_ui::{fuzzy_score, CommandPalette, PaletteAction};

fn assert_no_nan_shapes(shapes: &[egui::epaint::ClippedShape], label: &str) {
    for clipped in shapes {
        let r = clipped.clip_rect;
        assert!(
            r.min.x.is_finite()
                && r.min.y.is_finite()
                && r.max.x.is_finite()
                && r.max.y.is_finite(),
            "NaN/infinite clip_rect {:?} in {}",
            r,
            label
        );
        check_shape_finite(&clipped.shape, label);
    }
}

fn check_shape_finite(shape: &egui::epaint::Shape, label: &str) {
    match shape {
        egui::epaint::Shape::Mesh(mesh) => {
            for v in &mesh.vertices {
                assert!(
                    v.pos.x.is_finite() && v.pos.y.is_finite(),
                    "NaN/infinite mesh vertex {:?} in {}",
                    v.pos,
                    label
                );
            }
        }
        egui::epaint::Shape::Path(path) => {
            for p in &path.points {
                assert!(
                    p.x.is_finite() && p.y.is_finite(),
                    "NaN/infinite path point {:?} in {}",
                    p,
                    label
                );
            }
        }
        egui::epaint::Shape::LineSegment { points, .. } => {
            for p in points {
                assert!(
                    p.x.is_finite() && p.y.is_finite(),
                    "NaN/infinite line segment point {:?} in {}",
                    p,
                    label
                );
            }
        }
        egui::epaint::Shape::Vec(v) => {
            for s in v {
                check_shape_finite(s, label);
            }
        }
        _ => {}
    }
}

fn collect_rendered_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    let mut texts = Vec::new();
    fn visit(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(t) => out.push(t.galley.job.text.clone()),
            egui::epaint::Shape::Vec(v) => {
                for s in v {
                    visit(s, out);
                }
            }
            _ => {}
        }
    }
    for clipped in shapes {
        visit(&clipped.shape, &mut texts);
    }
    texts
}

fn key_press_event(key: Key) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

fn run_palette_frame(
    ctx: &Context,
    palette: &mut CommandPalette,
    size: Vec2,
    events: Vec<Event>,
) -> (Option<PaletteAction>, Vec<egui::epaint::ClippedShape>) {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
        events,
        ..Default::default()
    };
    let mut triggered = None;
    let mut output = ctx.run_ui(input, |ui| {
        triggered = palette.show(ui.ctx());
    });
    output.textures_delta.clear();
    (triggered, output.shapes)
}

#[test]
fn fuzzy_score_empty_case_insensitive_and_non_match() {
    assert_eq!(fuzzy_score("", "Play / Pause"), Some(0));
    assert_eq!(fuzzy_score("   \t\n ", "Play / Pause"), Some(0));
    assert_eq!(fuzzy_score("xyz", "Play / Pause"), None);
    assert_eq!(fuzzy_score("longquery", "short"), None);
    assert_eq!(fuzzy_score("a", ""), None);

    let lower = fuzzy_score("lut", "Cycle 3D Cube LUT Preset");
    let upper = fuzzy_score("LUT", "Cycle 3D Cube LUT Preset");
    let mixed = fuzzy_score("LuT", "Cycle 3D Cube LUT Preset");
    assert!(lower.is_some());
    assert_eq!(lower, upper);
    assert_eq!(lower, mixed);
}

#[test]
fn fuzzy_score_ranking_exact_prefix_over_boundary_over_scattered() {
    // Exact prefix beats word-boundary match, which beats scattered subsequence.
    let exact_prefix = fuzzy_score("stop", "Stop Playback").expect("exact prefix must match");
    let word_boundary = fuzzy_score("stop", "Auto Stop Timer").expect("word boundary must match");
    let scattered =
        fuzzy_score("stop", "Set Thermal Output Profile").expect("scattered must match");

    assert!(
        exact_prefix > word_boundary,
        "exact prefix ({}) must outrank word boundary ({})",
        exact_prefix,
        word_boundary
    );
    assert!(
        word_boundary > scattered,
        "word boundary ({}) must outrank scattered ({})",
        word_boundary,
        scattered
    );

    // Shorter candidate beats longer candidate given equal prefix match.
    let short_cand = fuzzy_score("stop", "Stop").expect("short must match");
    let long_cand = fuzzy_score("stop", "Stop Playback").expect("long must match");
    assert!(
        short_cand > long_cand,
        "shorter candidate ({}) must outrank longer ({})",
        short_cand,
        long_cand
    );

    // Word boundary after '/', '-', '_', ':' is rewarded over mid-word scattered match.
    let slash_boundary = fuzzy_score("pause", "Play/Pause").expect("slash boundary must match");
    let mid_word = fuzzy_score("pause", "xpxaxuxsxe").expect("mid-word must match");
    assert!(slash_boundary > mid_word);
}

#[test]
fn fuzzy_score_unicode_safety() {
    assert!(fuzzy_score("日本語", "日本語 字幕トラック").is_some());
    assert!(fuzzy_score("über", "Über Audio Mode").is_some());
    assert!(fuzzy_score("🎬", "🎬 Watch Party").is_some());
    assert_eq!(fuzzy_score("🚀", "Play / Pause"), None);
}

#[test]
fn palette_registry_completeness_and_uniqueness() {
    assert!(
        PALETTE_ENTRIES.len() >= 39,
        "Expected at least 39 registered commands, found {}",
        PALETTE_ENTRIES.len()
    );

    let mut seen_actions = HashSet::new();
    let mut categories = HashSet::new();
    for entry in PALETTE_ENTRIES {
        assert!(
            seen_actions.insert(entry.action),
            "Duplicate PaletteAction in PALETTE_ENTRIES: {:?}",
            entry.action
        );
        assert!(!entry.category.is_empty());
        assert!(!entry.title.is_empty());
        categories.insert(entry.category);
    }

    for expected_cat in [
        "Playback",
        "Video",
        "Audio",
        "Subtitles",
        "Watch Party",
        "Tools",
        "View",
    ] {
        assert!(
            categories.contains(expected_cat),
            "Missing expected category: {}",
            expected_cat
        );
    }
}

#[test]
fn palette_filtering_for_high_value_queries() {
    let mut palette = CommandPalette::new();

    // Empty query returns all entries in canonical order.
    assert_eq!(palette.filtered_entries().len(), PALETTE_ENTRIES.len());

    // "lut" -> CycleCubeLutPreset at top
    palette.set_query("lut");
    let lut_hits = palette.filtered_entries();
    assert!(!lut_hits.is_empty());
    assert_eq!(lut_hits[0].0.action, PaletteAction::CycleCubeLutPreset);

    // "sleep" -> all 4 sleep timer actions present
    palette.set_query("sleep");
    let sleep_actions: HashSet<PaletteAction> = palette
        .filtered_entries()
        .into_iter()
        .map(|(e, _)| e.action)
        .collect();
    assert!(sleep_actions.contains(&PaletteAction::SetSleepTimer15m));
    assert!(sleep_actions.contains(&PaletteAction::SetSleepTimer30m));
    assert!(sleep_actions.contains(&PaletteAction::SetSleepTimerEof));
    assert!(sleep_actions.contains(&PaletteAction::CancelSleepTimer));

    // "bicubic" -> ToggleBicubicUpscaling at top
    palette.set_query("bicubic");
    let bicubic_hits = palette.filtered_entries();
    assert!(!bicubic_hits.is_empty());
    assert_eq!(
        bicubic_hits[0].0.action,
        PaletteAction::ToggleBicubicUpscaling
    );

    // "contact" -> ExportContactSheet at top
    palette.set_query("contact");
    let contact_hits = palette.filtered_entries();
    assert!(!contact_hits.is_empty());
    assert_eq!(contact_hits[0].0.action, PaletteAction::ExportContactSheet);

    // "export" -> includes ExportChatMarkdown, ExportContactSheet, ExportAbClip
    palette.set_query("export");
    let export_actions: HashSet<PaletteAction> = palette
        .filtered_entries()
        .into_iter()
        .map(|(e, _)| e.action)
        .collect();
    assert!(export_actions.contains(&PaletteAction::ExportChatMarkdown));
    assert!(export_actions.contains(&PaletteAction::ExportContactSheet));
    assert!(export_actions.contains(&PaletteAction::ExportAbClip));

    // "relay" and "party" -> surface Watch Party actions
    for q in ["relay", "party"] {
        palette.set_query(q);
        let actions: HashSet<PaletteAction> = palette
            .filtered_entries()
            .into_iter()
            .map(|(e, _)| e.action)
            .collect();
        assert!(
            actions.contains(&PaletteAction::HostWatchParty)
                && actions.contains(&PaletteAction::JoinWatchParty),
            "Query '{}' should surface HostWatchParty and JoinWatchParty",
            q
        );
    }

    // Nonsense query -> empty result list
    palette.set_query("zzzz_nonexistent_cmd_999");
    assert!(palette.filtered_entries().is_empty());
}

#[test]
fn palette_zero_cost_when_closed_and_state_transitions() {
    let ctx = Context::default();
    let mut palette = CommandPalette::new();
    assert!(!palette.is_open());

    let (action, shapes) = run_palette_frame(&ctx, &mut palette, Vec2::new(1280.0, 720.0), vec![]);
    assert!(action.is_none());
    assert!(
        shapes.is_empty(),
        "Closed CommandPalette must emit zero egui shapes"
    );

    palette.toggle();
    assert!(palette.is_open());
    palette.set_query("lut");
    assert_eq!(palette.query(), "lut");
    assert_eq!(palette.selected_index(), 0);

    palette.toggle();
    assert!(!palette.is_open());
    assert_eq!(palette.query(), "");
    assert_eq!(palette.selected_index(), 0);
}

#[test]
fn palette_keyboard_navigation_wrapping_enter_and_escape() {
    let ctx = Context::default();
    let mut palette = CommandPalette::new();
    palette.open();
    palette.set_query("sleep");
    let matches = palette.filtered_entries();
    assert!(matches.len() >= 4);

    // ArrowDown advances selection from 0 -> 1.
    let (act, shapes) = run_palette_frame(
        &ctx,
        &mut palette,
        Vec2::new(1280.0, 720.0),
        vec![key_press_event(Key::ArrowDown)],
    );
    assert!(act.is_none());
    assert_no_nan_shapes(&shapes, "arrow_down");
    assert_eq!(palette.selected_index(), 1);

    // ArrowUp goes 1 -> 0, then another ArrowUp wraps 0 -> len - 1.
    let _ = run_palette_frame(
        &ctx,
        &mut palette,
        Vec2::new(1280.0, 720.0),
        vec![key_press_event(Key::ArrowUp)],
    );
    assert_eq!(palette.selected_index(), 0);

    let _ = run_palette_frame(
        &ctx,
        &mut palette,
        Vec2::new(1280.0, 720.0),
        vec![key_press_event(Key::ArrowUp)],
    );
    assert_eq!(palette.selected_index(), matches.len() - 1);

    // ArrowDown wraps len - 1 -> 0.
    let _ = run_palette_frame(
        &ctx,
        &mut palette,
        Vec2::new(1280.0, 720.0),
        vec![key_press_event(Key::ArrowDown)],
    );
    assert_eq!(palette.selected_index(), 0);

    // Enter triggers selected action and closes the palette.
    let expected_action = matches[0].0.action;
    let (triggered, _) = run_palette_frame(
        &ctx,
        &mut palette,
        Vec2::new(1280.0, 720.0),
        vec![key_press_event(Key::Enter)],
    );
    assert_eq!(triggered, Some(expected_action));
    assert!(!palette.is_open());

    // Re-open and press Escape to dismiss without triggering an action.
    palette.open();
    assert!(palette.is_open());
    let (dismissed, _) = run_palette_frame(
        &ctx,
        &mut palette,
        Vec2::new(1280.0, 720.0),
        vec![key_press_event(Key::Escape)],
    );
    assert!(dismissed.is_none());
    assert!(!palette.is_open());
}

#[test]
fn palette_headless_rendering_desktop_1280x720_and_compact_480x360() {
    let ctx = Context::default();
    let mut palette = CommandPalette::new();
    palette.open();

    // 1. Desktop 1280x720 (2 frames so egui completes initial Area sizing pass)
    let mut shapes_desktop = Vec::new();
    for _ in 0..2 {
        let (act_desktop, shapes) =
            run_palette_frame(&ctx, &mut palette, Vec2::new(1280.0, 720.0), vec![]);
        assert!(act_desktop.is_none());
        assert_no_nan_shapes(&shapes, "desktop_1280x720");
        shapes_desktop = shapes;
    }
    assert!(!shapes_desktop.is_empty());

    let texts_desktop = collect_rendered_texts(&shapes_desktop);
    assert!(
        texts_desktop.iter().any(|t| t.contains("Open Media File")),
        "Expected command title in desktop render, got: {:?}",
        texts_desktop
    );
    assert!(
        texts_desktop.iter().any(|t| t.contains("Ctrl+O")),
        "Expected shortcut chip in desktop render, got: {:?}",
        texts_desktop
    );

    // 2. Compact 480x360 with filtered query
    palette.set_query("lut");
    let mut shapes_compact = Vec::new();
    for _ in 0..2 {
        let (act_compact, shapes) =
            run_palette_frame(&ctx, &mut palette, Vec2::new(480.0, 360.0), vec![]);
        assert!(act_compact.is_none());
        assert_no_nan_shapes(&shapes, "compact_480x360");
        shapes_compact = shapes;
    }
    assert!(!shapes_compact.is_empty());

    let texts_compact = collect_rendered_texts(&shapes_compact);
    assert!(
        texts_compact
            .iter()
            .any(|t| t.contains("Cycle 3D Cube LUT Color Preset")),
        "Expected LUT command in compact render, got: {:?}",
        texts_compact
    );

    // Verify all clip rects remain within the compact 480x360 screen bounds.
    for clipped in &shapes_compact {
        assert!(
            clipped.clip_rect.min.x >= -1.0 && clipped.clip_rect.min.y >= -1.0,
            "Negative clip_rect origin in compact 480x360: {:?}",
            clipped.clip_rect
        );
        assert!(
            clipped.clip_rect.max.x <= 481.0 && clipped.clip_rect.max.y <= 361.0,
            "Clip rect overflowed compact 480x360 bounds: {:?}",
            clipped.clip_rect
        );
    }

    // 3. Empty match state renders cleanly without NaN or panic.
    palette.set_query("no_such_command_xyz");
    let mut shapes_empty = Vec::new();
    for _ in 0..2 {
        let (act_empty, shapes) =
            run_palette_frame(&ctx, &mut palette, Vec2::new(480.0, 360.0), vec![]);
        assert!(act_empty.is_none());
        assert_no_nan_shapes(&shapes, "empty_results_480x360");
        shapes_empty = shapes;
    }
    let texts_empty = collect_rendered_texts(&shapes_empty);
    assert!(
        texts_empty
            .iter()
            .any(|t| t.contains("No matching commands")),
        "Expected empty state message, got: {:?}",
        texts_empty
    );
}
