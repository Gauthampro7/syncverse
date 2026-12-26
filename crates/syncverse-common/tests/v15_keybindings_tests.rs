//! Integration tests for Syncverse v1.5.0 customizable keyboard shortcuts (`KeyBindings`)
//! and `Settings` persistence.

#![deny(warnings)]
#![deny(unsafe_code)]

use std::collections::HashSet;
use syncverse_common::{
    userdata::keys, KeyAction, KeyBindings, KeyCombo, KeybindPreset, LogicalKey, Settings,
};

#[test]
fn all_four_presets_have_zero_conflicts_and_complete_metadata() {
    // Verify KeyAction metadata uniqueness and completeness.
    assert_eq!(KeyAction::ALL.len(), KeyAction::COUNT);
    let mut seen_keys = HashSet::new();
    for (idx, &action) in KeyAction::ALL.iter().enumerate() {
        assert_eq!(action.index(), idx);
        assert!(!action.config_key().is_empty());
        assert!(!action.label().is_empty());
        assert!(!action.category().is_empty());
        assert!(
            seen_keys.insert(action.config_key()),
            "duplicate config_key: {}",
            action.config_key()
        );
        assert_eq!(KeyAction::from_config_key(action.config_key()), Some(action));
    }

    // Verify all 4 built-in presets have zero internal conflicts and exact bidirectional lookup.
    assert_eq!(KeybindPreset::ALL.len(), 4);
    for &preset in KeybindPreset::ALL {
        assert!(!preset.id().is_empty());
        assert!(!preset.label().is_empty());
        assert_eq!(KeybindPreset::from_id(preset.id()), Some(preset));

        let kb = KeyBindings::from_preset(preset);
        assert!(
            kb.detect_conflicts().is_empty(),
            "preset {:?} has duplicate keybinding conflicts: {:?}",
            preset,
            kb.detect_conflicts()
        );
        assert_eq!(kb.preset(), Some(preset));

        for &action in KeyAction::ALL {
            let combo = kb
                .binding_for(action)
                .unwrap_or_else(|| panic!("preset {:?} missing binding for {:?}", preset, action));
            assert_eq!(
                kb.lookup(combo),
                Some(action),
                "lookup mismatch in preset {:?} for {:?} ({})",
                preset,
                action,
                combo
            );
        }
    }
}

#[test]
fn preset_spot_checks_match_expected_conventions() {
    // Syncverse Default
    let def = KeyBindings::from_preset(KeybindPreset::SyncverseDefault);
    assert_eq!(def.lookup(KeyCombo::plain(LogicalKey::Space)), Some(KeyAction::TogglePlayPause));
    assert_eq!(def.lookup(KeyCombo::plain(LogicalKey::S)), Some(KeyAction::Stop));
    assert_eq!(def.lookup(KeyCombo::plain(LogicalKey::F)), Some(KeyAction::ToggleFullscreen));
    assert_eq!(def.lookup(KeyCombo::ctrl(LogicalKey::B)), Some(KeyAction::ToggleSidebar));
    assert_eq!(def.lookup(KeyCombo::shift(LogicalKey::I)), Some(KeyAction::ToggleStatsHud));
    assert_eq!(def.lookup(KeyCombo::ctrl(LogicalKey::O)), Some(KeyAction::OpenFile));
    assert_eq!(def.lookup(KeyCombo::ctrl(LogicalKey::U)), Some(KeyAction::OpenUrl));
    assert_eq!(def.lookup(KeyCombo::plain(LogicalKey::V)), Some(KeyAction::CycleSubtitle));
    assert_eq!(def.lookup(KeyCombo::plain(LogicalKey::B)), Some(KeyAction::CycleAudio));
    assert_eq!(def.lookup(KeyCombo::plain(LogicalKey::R)), Some(KeyAction::AbLoopToggle));
    assert_eq!(def.lookup(KeyCombo::plain(LogicalKey::F8)), Some(KeyAction::Screenshot));

    // mpv
    let mpv = KeyBindings::from_preset(KeybindPreset::Mpv);
    assert_eq!(mpv.lookup(KeyCombo::plain(LogicalKey::Space)), Some(KeyAction::TogglePlayPause));
    assert_eq!(mpv.lookup(KeyCombo::plain(LogicalKey::J)), Some(KeyAction::CycleSubtitle));
    assert_eq!(mpv.lookup(KeyCombo::shift(LogicalKey::I)), Some(KeyAction::ToggleStatsHud));
    assert_eq!(mpv.lookup(KeyCombo::plain(LogicalKey::BracketLeft)), Some(KeyAction::SpeedDown));
    assert_eq!(mpv.lookup(KeyCombo::plain(LogicalKey::BracketRight)), Some(KeyAction::SpeedUp));
    assert_eq!(mpv.lookup(KeyCombo::plain(LogicalKey::Digit9)), Some(KeyAction::VolumeDown));
    assert_eq!(mpv.lookup(KeyCombo::plain(LogicalKey::Digit0)), Some(KeyAction::VolumeUp));
    assert_eq!(mpv.lookup(KeyCombo::plain(LogicalKey::Comma)), Some(KeyAction::FrameStepBackward));
    assert_eq!(mpv.lookup(KeyCombo::plain(LogicalKey::Period)), Some(KeyAction::FrameStepForward));

    // VLC
    let vlc = KeyBindings::from_preset(KeybindPreset::Vlc);
    assert_eq!(vlc.lookup(KeyCombo::plain(LogicalKey::Space)), Some(KeyAction::TogglePlayPause));
    assert_eq!(vlc.lookup(KeyCombo::plain(LogicalKey::V)), Some(KeyAction::CycleSubtitle));
    assert_eq!(vlc.lookup(KeyCombo::plain(LogicalKey::B)), Some(KeyAction::CycleAudio));
    assert_eq!(vlc.lookup(KeyCombo::ctrl(LogicalKey::O)), Some(KeyAction::OpenFile));
    assert_eq!(vlc.lookup(KeyCombo::ctrl(LogicalKey::N)), Some(KeyAction::OpenUrl));

    // YouTube
    let yt = KeyBindings::from_preset(KeybindPreset::YouTube);
    assert_eq!(yt.lookup(KeyCombo::plain(LogicalKey::K)), Some(KeyAction::TogglePlayPause));
    assert_eq!(yt.lookup(KeyCombo::plain(LogicalKey::J)), Some(KeyAction::SeekBackLarge));
    assert_eq!(yt.lookup(KeyCombo::plain(LogicalKey::L)), Some(KeyAction::SeekForwardLarge));
    assert_eq!(yt.lookup(KeyCombo::plain(LogicalKey::M)), Some(KeyAction::ToggleMute));
    assert_eq!(yt.lookup(KeyCombo::plain(LogicalKey::F)), Some(KeyAction::ToggleFullscreen));
    assert_eq!(yt.lookup(KeyCombo::plain(LogicalKey::C)), Some(KeyAction::CycleSubtitle));
}

#[test]
fn key_combo_parse_and_display_round_trip() {
    let samples = [
        ("Space", KeyCombo::plain(LogicalKey::Space)),
        ("Enter", KeyCombo::plain(LogicalKey::Enter)),
        ("Escape", KeyCombo::plain(LogicalKey::Escape)),
        ("Tab", KeyCombo::plain(LogicalKey::Tab)),
        ("Backspace", KeyCombo::plain(LogicalKey::Backspace)),
        ("ArrowLeft", KeyCombo::plain(LogicalKey::ArrowLeft)),
        ("ArrowRight", KeyCombo::plain(LogicalKey::ArrowRight)),
        ("ArrowUp", KeyCombo::plain(LogicalKey::ArrowUp)),
        ("ArrowDown", KeyCombo::plain(LogicalKey::ArrowDown)),
        ("Home", KeyCombo::plain(LogicalKey::Home)),
        ("End", KeyCombo::plain(LogicalKey::End)),
        ("PageUp", KeyCombo::plain(LogicalKey::PageUp)),
        ("PageDown", KeyCombo::plain(LogicalKey::PageDown)),
        ("Plus", KeyCombo::plain(LogicalKey::Plus)),
        ("Minus", KeyCombo::plain(LogicalKey::Minus)),
        ("BracketLeft", KeyCombo::plain(LogicalKey::BracketLeft)),
        ("BracketRight", KeyCombo::plain(LogicalKey::BracketRight)),
        ("Comma", KeyCombo::plain(LogicalKey::Comma)),
        ("Period", KeyCombo::plain(LogicalKey::Period)),
        ("Slash", KeyCombo::plain(LogicalKey::Slash)),
        ("Semicolon", KeyCombo::plain(LogicalKey::Semicolon)),
        ("Quote", KeyCombo::plain(LogicalKey::Quote)),
        ("Backslash", KeyCombo::plain(LogicalKey::Backslash)),
        ("F1", KeyCombo::plain(LogicalKey::F1)),
        ("F12", KeyCombo::plain(LogicalKey::F12)),
        ("0", KeyCombo::plain(LogicalKey::Digit0)),
        ("9", KeyCombo::plain(LogicalKey::Digit9)),
        ("Shift+R", KeyCombo::shift(LogicalKey::R)),
        ("Ctrl+Shift+I", KeyCombo::new(true, false, true, LogicalKey::I)),
        ("Ctrl+Alt+Shift+Z", KeyCombo::new(true, true, true, LogicalKey::Z)),
        ("Alt+Enter", KeyCombo::alt(LogicalKey::Enter)),
    ];

    for (expected_text, combo) in samples {
        assert_eq!(combo.to_string(), expected_text);
        assert_eq!(KeyCombo::parse(expected_text), Some(combo));
    }

    // Case-insensitive & modifier-order normalization + common aliases.
    assert_eq!(
        KeyCombo::parse("shift+ctrl+i"),
        Some(KeyCombo::new(true, false, true, LogicalKey::I))
    );
    assert_eq!(
        KeyCombo::parse("  control + alt + f12 "),
        Some(KeyCombo::new(true, true, false, LogicalKey::F12))
    );
    assert_eq!(KeyCombo::parse("esc"), Some(KeyCombo::plain(LogicalKey::Escape)));
    assert_eq!(KeyCombo::parse("return"), Some(KeyCombo::plain(LogicalKey::Enter)));
    assert_eq!(KeyCombo::parse("left"), Some(KeyCombo::plain(LogicalKey::ArrowLeft)));
    assert_eq!(KeyCombo::parse("["), Some(KeyCombo::plain(LogicalKey::BracketLeft)));
    assert_eq!(KeyCombo::parse("]"), Some(KeyCombo::plain(LogicalKey::BracketRight)));
    assert_eq!(KeyCombo::parse("+"), Some(KeyCombo::plain(LogicalKey::Plus)));
    assert_eq!(KeyCombo::parse("digit5"), Some(KeyCombo::plain(LogicalKey::Digit5)));
}

#[test]
fn key_combo_rejects_malformed_inputs() {
    let invalid = [
        "",
        "   ",
        "Ctrl",
        "Alt",
        "Shift",
        "Ctrl+Shift",
        "Ctrl+Ctrl+A",
        "Alt+Alt+B",
        "Shift+Shift+C",
        "Meta+A",
        "Super+O",
        "Ctrl+",
        "+A",
        "Ctrl++A",
        "UnknownKey",
        "F0",
        "F13",
        "Ctrl+Shift+",
        "A+B",
    ];
    for s in invalid {
        assert_eq!(
            KeyCombo::parse(s),
            None,
            "malformed combo `{s}` should be rejected"
        );
    }
}

#[test]
fn rebind_displaces_conflicts_and_unbind_clears() {
    let mut kb = KeyBindings::from_preset(KeybindPreset::SyncverseDefault);
    let space = KeyCombo::plain(LogicalKey::Space);
    let f12 = KeyCombo::plain(LogicalKey::F12);

    // Rebinding to an unused key displaces nothing and marks table custom.
    assert_eq!(kb.rebind(KeyAction::Screenshot, f12), None);
    assert_eq!(kb.binding_for(KeyAction::Screenshot), Some(f12));
    assert_eq!(kb.lookup(f12), Some(KeyAction::Screenshot));
    assert_eq!(kb.lookup(KeyCombo::plain(LogicalKey::F8)), None);
    assert_eq!(kb.preset(), None);

    // Rebinding Stop to Space displaces TogglePlayPause cleanly.
    let displaced = kb.rebind(KeyAction::Stop, space);
    assert_eq!(displaced, Some(KeyAction::TogglePlayPause));
    assert_eq!(kb.binding_for(KeyAction::Stop), Some(space));
    assert_eq!(kb.binding_for(KeyAction::TogglePlayPause), None);
    assert_eq!(kb.lookup(space), Some(KeyAction::Stop));
    assert!(kb.detect_conflicts().is_empty());

    // Rebinding Stop to Space again does not self-displace.
    assert_eq!(kb.rebind(KeyAction::Stop, space), None);
    assert_eq!(kb.binding_for(KeyAction::Stop), Some(space));

    // Unbinding clears both forward and reverse lookup.
    kb.unbind(KeyAction::Stop);
    assert_eq!(kb.binding_for(KeyAction::Stop), None);
    assert_eq!(kb.lookup(space), None);

    // Reverting a single edit back to preset restores preset() detection.
    let mut mpv = KeyBindings::from_preset(KeybindPreset::Mpv);
    let orig = mpv.binding_for(KeyAction::Screenshot).unwrap();
    let _ = mpv.rebind(KeyAction::Screenshot, KeyCombo::plain(LogicalKey::F11));
    assert_eq!(mpv.preset(), None);
    let _ = mpv.rebind(KeyAction::Screenshot, orig);
    assert_eq!(mpv.preset(), Some(KeybindPreset::Mpv));
}

#[test]
fn settings_keybindings_round_trip_presets_custom_and_unbound() {
    // 1. Pure preset round-trip preserves unrelated keys and omits redundant action overrides.
    for &preset in KeybindPreset::ALL {
        let mut settings = Settings::default();
        settings.set(keys::VOLUME, "0.75");
        settings.set("custom_future_flag", "enabled");

        let kb = KeyBindings::from_preset(preset);
        settings.save_keybindings(&kb);

        let text = settings.to_text();
        let reparsed = Settings::parse(&text);
        assert_eq!(reparsed.get(keys::VOLUME), Some("0.75"));
        assert_eq!(reparsed.get("custom_future_flag"), Some("enabled"));
        assert_eq!(reparsed.get(keys::KEYBIND_PRESET), Some(preset.id()));
        assert_eq!(reparsed.load_keybindings(), kb);
    }

    // 2. Customized bindings: swapped keys + unbound action + custom modifier combo.
    let mut custom = KeyBindings::from_preset(KeybindPreset::Mpv);
    let _ = custom.rebind(KeyAction::TogglePlayPause, KeyCombo::plain(LogicalKey::K));
    let _ = custom.rebind(KeyAction::Stop, KeyCombo::plain(LogicalKey::Space));
    let _ = custom.rebind(
        KeyAction::Screenshot,
        KeyCombo::new(true, true, true, LogicalKey::F10),
    );
    custom.unbind(KeyAction::FlipHorizontal);
    assert_eq!(custom.preset(), None);

    let mut settings = Settings::default();
    settings.set(keys::USERNAME, "Gautham");
    settings.save_keybindings(&custom);

    let serialized = settings.to_text();
    assert!(serialized.contains("keybind.preset=custom\n"));
    assert!(serialized.contains("keybind.flip_horizontal=none\n"));
    assert!(serialized.contains("keybind.screenshot=Ctrl+Alt+Shift+F10\n"));

    let reloaded = Settings::parse(&serialized);
    assert_eq!(reloaded.get(keys::USERNAME), Some("Gautham"));
    let loaded_kb = reloaded.load_keybindings();
    assert_eq!(loaded_kb, custom);
    assert_eq!(loaded_kb.binding_for(KeyAction::FlipHorizontal), None);
    assert_eq!(
        loaded_kb.lookup(KeyCombo::new(true, true, true, LogicalKey::F10)),
        Some(KeyAction::Screenshot)
    );
    assert!(loaded_kb.detect_conflicts().is_empty());

    // 3. Hand-edited preset + partial override + malformed entry tolerance.
    let hand_edited = "\
settings_version=1
keybind.preset=youtube
keybind.toggle_play_pause=Space
keybind.stop=none
keybind.screenshot=Not+A+Real+Key
";
    let parsed = Settings::parse(hand_edited);
    let kb = parsed.load_keybindings();
    assert_eq!(
        kb.binding_for(KeyAction::TogglePlayPause),
        Some(KeyCombo::plain(LogicalKey::Space))
    );
    assert_eq!(kb.binding_for(KeyAction::Stop), None);
    // Malformed screenshot entry falls back to YouTube preset default (F8).
    assert_eq!(
        kb.binding_for(KeyAction::Screenshot),
        Some(KeyCombo::plain(LogicalKey::F8))
    );
    // Other YouTube preset keys remain intact.
    assert_eq!(
        kb.binding_for(KeyAction::CycleSubtitle),
        Some(KeyCombo::plain(LogicalKey::C))
    );
}
