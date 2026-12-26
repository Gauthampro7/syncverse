//! Headless egui integration tests for v0.9.0 UI features and fixes.

use std::path::PathBuf;
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

use egui::{pos2, vec2, Context, Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Vec2};
use syncverse_demux::MediaChapter;
use syncverse_ui::command::PlayerCommand;
use syncverse_ui::gui::controls::{ControlsBarAction, ControlsBarState, PlaybackControlsBar};
use syncverse_ui::gui::sidebar::SidebarState;
use syncverse_ui::gui::subtitle_overlay::{StyledSpan, SubtitleCue, SubtitleOverlay};
use syncverse_ui::gui::viewport::{AudioNowPlayingContext, VideoViewport, WelcomeHubContext};
use syncverse_ui::gui::SyncverseApp;
use syncverse_ui::snapshot::PlayerUiSnapshot;

fn find_text_center(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<Pos2> {
    for cs in shapes {
        if let egui::epaint::Shape::Text(t) = &cs.shape {
            if t.galley.job.text.contains(needle) {
                return Some(t.visual_bounding_rect().center());
            }
        }
    }
    None
}

fn collect_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
    let mut out = Vec::new();
    for cs in shapes {
        if let egui::epaint::Shape::Text(t) = &cs.shape {
            out.push(t.galley.job.text.clone());
        }
    }
    out
}

#[test]
fn test_fullscreen_autohide_ignores_non_text_widget_focus() {
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));

    // Frame 1: render a regular Play button and find its center
    let mut out1 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            let _ = ui.button("Play");
        },
    );
    out1.textures_delta.clear();
    let play_pos = find_text_center(&out1.shapes, "Play").expect("Play button must render");

    // Frame 2: click the Play button
    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::PointerMoved(play_pos),
                Event::PointerButton {
                    pos: play_pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: play_pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            let _ = ui.button("Play");
        },
    );
    out2.textures_delta.clear();

    assert!(
        !ctx.egui_wants_keyboard_input(),
        "Clicking a regular button must NOT report egui_wants_keyboard_input()"
    );

    // Controls bar in fullscreen should hide once autohide_delay_secs elapses.
    let mut controls = ControlsBarState::new();
    controls.is_fullscreen = true;
    controls.autohide_delay_secs = 2.0;
    let t0 = Instant::now();
    controls.on_user_activity(t0);
    assert!(controls.is_visible(t0 + Duration::from_secs_f64(1.0)));
    assert!(!controls.is_visible(t0 + Duration::from_secs_f64(2.5)));
}

#[test]
fn test_styled_subtitle_and_an8_top_center_positioning() {
    let ctx = Context::default();
    let video_rect = Rect::from_min_size(pos2(100.0, 50.0), vec2(1280.0, 720.0));
    let overlay = SubtitleOverlay::new();

    let cue_top = SubtitleCue::new(0, 5000, "Top styled cue")
        .with_alignment(Some(8))
        .with_style_spans(vec![
            StyledSpan {
                text: "Top ".to_string(),
                bold: true,
                italic: false,
                underline: false,
                color: Some([255, 220, 0, 255]),
            },
            StyledSpan {
                text: "styled".to_string(),
                bold: false,
                italic: true,
                underline: true,
                color: None,
            },
        ]);

    let cue_bot_left = SubtitleCue::new(0, 5000, "Corner note").with_alignment(Some(1));
    let cue_top_right = SubtitleCue::new(0, 5000, "Sign").with_alignment(Some(9));

    let mut rect_top = None;
    let mut rect_bl = None;
    let mut rect_tr = None;

    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1500.0, 900.0))),
            ..Default::default()
        },
        |ui| {
            rect_top = overlay.render_cue(ui, video_rect, &cue_top);
            rect_bl = overlay.render_cue(ui, video_rect, &cue_bot_left);
            rect_tr = overlay.render_cue(ui, video_rect, &cue_top_right);
        },
    );
    out.textures_delta.clear();

    let rt = rect_top.expect("top-center styled cue must render");
    let rbl = rect_bl.expect("bottom-left cue must render");
    let rtr = rect_tr.expect("top-right cue must render");

    // All cues strictly clamped inside video_rect
    assert!(video_rect.contains_rect(rt), "an8 rect must stay inside video_rect");
    assert!(video_rect.contains_rect(rbl), "an1 rect must stay inside video_rect");
    assert!(video_rect.contains_rect(rtr), "an9 rect must stay inside video_rect");

    // \an8 anchored near top & horizontally centered
    assert!(
        rt.center().y < video_rect.center().y,
        "an8 cue must render in upper half of video_rect"
    );
    assert!(
        (rt.center().x - video_rect.center().x).abs() < 4.0,
        "an8 cue must be horizontally centered"
    );

    // \an1 bottom-left, \an9 top-right
    assert!(rbl.center().x < video_rect.center().x && rbl.center().y > video_rect.center().y);
    assert!(rtr.center().x > video_rect.center().x && rtr.center().y < video_rect.center().y);
}

#[test]
fn test_chapter_selector_popup_emits_seek() {
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 120.0));
    let mut state = ControlsBarState::new();
    state.chapters = vec![
        MediaChapter {
            id: 1,
            title: "Opening".to_string(),
            start_ms: 0,
            end_ms: 60_000,
        },
        MediaChapter {
            id: 2,
            title: "Climax".to_string(),
            start_ms: 120_000,
            end_ms: 240_000,
        },
    ];
    let snapshot = PlayerUiSnapshot {
        media_position_pts: 10_000 * 1_000_000,
        media_duration_pts: 240_000 * 1_000_000,
        ..Default::default()
    };
    let now = Instant::now();

    // Frame 1: locate chapter popup button
    let mut out1 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            let _ = PlaybackControlsBar::show(ui, &snapshot, &mut state, now);
        },
    );
    out1.textures_delta.clear();
    let ch_btn = find_text_center(&out1.shapes, "📑").expect("Chapter selector button must render");

    // Frame 2: click chapter button to open popup
    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::PointerMoved(ch_btn),
                Event::PointerButton {
                    pos: ch_btn,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: ch_btn,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            let _ = PlaybackControlsBar::show(ui, &snapshot, &mut state, now);
        },
    );
    out2.textures_delta.clear();

    // Frame 2b: let the opened popup render its chapters list
    let mut out2b = ctx.run_ui(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 400.0))),
            ..Default::default()
        },
        |ui| {
            let _ = PlaybackControlsBar::show(ui, &snapshot, &mut state, now);
        },
    );
    out2b.textures_delta.clear();
    let climax_pos = find_text_center(&out2b.shapes, "Climax")
        .or_else(|| find_text_center(&out2.shapes, "Climax"))
        .expect("Chapter popup must display chapter title 'Climax'");

    // Frame 3: click "Climax" chapter -> emits Seek(120_000)
    let mut actions = Vec::new();
    let mut out3 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::PointerMoved(climax_pos),
                Event::PointerButton {
                    pos: climax_pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: climax_pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            actions = PlaybackControlsBar::show(ui, &snapshot, &mut state, now);
        },
    );
    out3.textures_delta.clear();
    assert!(
        actions.contains(&ControlsBarAction::Seek(120_000)),
        "Clicking chapter must emit ControlsBarAction::Seek(120_000), got {actions:?}"
    );
}

#[test]
fn test_welcome_hub_recent_resume_progress_bars() {
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(800.0, 500.0));
    let mut vp = VideoViewport::new();
    let recents = vec![PathBuf::from("/movies/dune.mkv"), PathBuf::from("/movies/new.mp4")];
    let progress = vec![Some((60_000u64, 120_000u64)), None];

    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            let hub = WelcomeHubContext {
                recent_files: &recents,
                recent_progress: &progress,
                ..Default::default()
            };
            let _ = vp.show_with_hub_and_context_menu(ui, hub, |_| {});
        },
    );
    out.textures_delta.clear();

    // Verify a progress bar fill rect with sky-blue color (#38BDF8) was painted
    let has_progress_fill = out.shapes.iter().any(|cs| {
        if let egui::epaint::Shape::Rect(r) = &cs.shape {
            r.fill == egui::Color32::from_rgb(56, 189, 248) && (r.rect.height() - 3.0).abs() < 0.5
        } else {
            false
        }
    });
    assert!(has_progress_fill, "Welcome Hub must paint a 3px sky-blue resume progress bar");
}

#[test]
fn test_audio_now_playing_card_with_cover_art() {
    let ctx = Context::default();
    let img = egui::ColorImage::filled([16, 16], egui::Color32::from_rgb(99, 102, 241));
    let tex = ctx.load_texture("test_cover", img, egui::TextureOptions::LINEAR);
    let mut vp = VideoViewport::new();

    for size in [vec2(800.0, 500.0), vec2(320.0, 170.0)] {
        let mut out = ctx.run_ui(
            RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
                ..Default::default()
            },
            |ui| {
                let hub = WelcomeHubContext {
                    audio_now_playing: Some(AudioNowPlayingContext {
                        filename: "album_track.flac",
                        is_playing: true,
                        stream_spec: Some("FLAC · Stereo · 48.0 kHz"),
                        cover_texture: Some(tex.id()),
                    }),
                    ..Default::default()
                };
                let _ = vp.show_with_hub_and_context_menu(ui, hub, |_| {});
            },
        );
        out.textures_delta.clear();
        let texts = collect_texts(&out.shapes);
        assert!(texts.iter().any(|t| t.contains("album_track.flac")));
        let has_cover_mesh = out.shapes.iter().any(|cs| {
            matches!(&cs.shape, egui::epaint::Shape::Mesh(m) if m.texture_id == tex.id())
        });
        assert!(
            has_cover_mesh,
            "Audio Now-Playing card must render cover art texture at viewport {size:?}"
        );
    }
}

#[test]
fn test_mini_player_toggle_and_restore() {
    let mut app = SyncverseApp::new();

    let ctx = Context::default();
    let mut out1 = ctx.run_ui(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0))),
            ..Default::default()
        },
        |_ui| {
            assert!(!app.is_mini_player());
            app.toggle_mini_player(&ctx);
            assert!(app.is_mini_player());
        },
    );
    out1.textures_delta.clear();
    let cmds_enter = &out1.viewport_output[&egui::ViewportId::ROOT].commands;
    assert!(cmds_enter.contains(&egui::ViewportCommand::WindowLevel(
        egui::WindowLevel::AlwaysOnTop
    )));
    assert!(cmds_enter.contains(&egui::ViewportCommand::InnerSize(Vec2::new(440.0, 248.0))));

    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(440.0, 248.0))),
            ..Default::default()
        },
        |_ui| {
            app.toggle_mini_player(&ctx);
            assert!(!app.is_mini_player());
        },
    );
    out2.textures_delta.clear();
    let cmds_exit = &out2.viewport_output[&egui::ViewportId::ROOT].commands;
    assert!(cmds_exit.contains(&egui::ViewportCommand::WindowLevel(
        egui::WindowLevel::Normal
    )));
}

#[test]
fn test_sidebar_export_button_emits_slash_command() {
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1024.0, 720.0));
    let mut sidebar = SidebarState::new();
    sidebar.is_expanded = true;
    let snapshot = PlayerUiSnapshot::default();
    let (cmd_tx, cmd_rx) = channel();

    let mut out1 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            sidebar.show(ui, &snapshot, &[], &cmd_tx);
        },
    );
    out1.textures_delta.clear();
    let export_pos = find_text_center(&out1.shapes, "Export")
        .expect("Smart Chat header must render Export button");

    let mut out2 = ctx.run_ui(
        RawInput {
            screen_rect: Some(screen),
            events: vec![
                Event::PointerMoved(export_pos),
                Event::PointerButton {
                    pos: export_pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
                Event::PointerButton {
                    pos: export_pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::NONE,
                },
            ],
            ..Default::default()
        },
        |ui| {
            sidebar.show(ui, &snapshot, &[], &cmd_tx);
        },
    );
    out2.textures_delta.clear();

    let cmd = cmd_rx
        .try_recv()
        .expect("Clicking Export must send ExecuteSlashCommand");
    assert_eq!(cmd, PlayerCommand::ExecuteSlashCommand("/export-chat md".to_string()));
}

#[test]
fn test_common_styled_subtitle_cue_forwards_to_overlay_painter() {
    use syncverse_common::subtitles::{SubtitleCue as CommonCue, SubtitleTextSpan};
    use syncverse_common::time::MediaTime;

    let common_cue = CommonCue::new_styled(
        MediaTime::from_millis(1_000),
        MediaTime::from_millis(4_000),
        "Bold Yellow Italic",
        vec![
            SubtitleTextSpan {
                text: "Bold Yellow ".to_string(),
                bold: true,
                italic: false,
                underline: false,
                color_rgba: Some([255, 255, 0, 255]),
            },
            SubtitleTextSpan {
                text: "Italic".to_string(),
                bold: false,
                italic: true,
                underline: true,
                color_rgba: None,
            },
        ],
        Some(8),
    );

    let ui_cue = SubtitleCue::from(&common_cue);
    assert_eq!(ui_cue.start_ms, 1_000);
    assert_eq!(ui_cue.end_ms, 4_000);
    assert_eq!(ui_cue.alignment, Some(8));
    assert!(ui_cue.is_styled());
    assert_eq!(ui_cue.style_spans.len(), 2);
    assert!(ui_cue.style_spans[0].bold);
    assert_eq!(ui_cue.style_spans[0].color, Some([255, 255, 0, 255]));
    assert!(ui_cue.style_spans[1].italic);
    assert!(ui_cue.style_spans[1].underline);

    let ctx = Context::default();
    let video_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 720.0));
    let overlay = SubtitleOverlay::new();
    let mut rendered_rect = None;
    let mut out = ctx.run_ui(
        RawInput {
            screen_rect: Some(video_rect),
            ..Default::default()
        },
        |ui| {
            rendered_rect = overlay.render_cue_with_painter(ui.painter(), video_rect, &ui_cue);
        },
    );
    out.textures_delta.clear();
    let r = rendered_rect.expect("forwarded styled cue must render via render_cue_with_painter");
    assert!(video_rect.contains_rect(r));
    assert!(
        r.center().y < video_rect.center().y,
        "forwarded \\an8 alignment must anchor cue in top half of video_rect"
    );
}
