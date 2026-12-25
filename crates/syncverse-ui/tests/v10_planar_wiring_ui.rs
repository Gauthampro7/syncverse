//! Deterministic integration tests for Syncverse v0.10.0 Wave 2 planar GPU pipeline,
//! bitmap subtitle overlay event delivery, and audio output device / ReplayGain UI wiring.

#![deny(warnings)]

use std::sync::mpsc::channel;
use std::sync::Arc;
use std::time::Instant;

use egui::{Context, Pos2, RawInput, Rect, Vec2};
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::{
    PlanarPixelFormat, VideoColorPrimaries, VideoColorRange, VideoColorSpace, VideoColorimetry,
    VideoFramePlanar, VideoTransferFunction,
};
use syncverse_common::userdata::{Settings, UserDirs};
use syncverse_ui::gui::subtitle_overlay::BitmapSubtitleOverlay;
use syncverse_ui::{PlayerCommand, SyncverseApp, UiEvent};

fn run_frame_at(ctx: &Context, app: &mut SyncverseApp, now: Instant) {
    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |ui| {
        app.render_ui_at(ui, now);
    });
    out.textures_delta.clear();
}

fn make_hdr_p010_frame(width: u32, height: u32, pts_ms: u64, generation: u64) -> VideoFramePlanar {
    let color = VideoColorimetry {
        color_space: VideoColorSpace::Bt2020Ncl,
        color_range: VideoColorRange::Limited,
        transfer: VideoTransferFunction::Pq,
        primaries: VideoColorPrimaries::Bt2020,
        bit_depth: 10,
        max_cll_nits: None,
        mastering_max_nits: None,
    };
    let mut frame =
        VideoFramePlanar::new(width, height, pts_ms, generation, PlanarPixelFormat::P010Le, color);
    // Neutral bright luma (Y=640 in 10-bit << 6) and mid chroma (Cb=Cr=512 << 6)
    let y_word: u16 = 640 << 6;
    let c_word: u16 = 512 << 6;
    for y in 0..height as usize {
        for x in 0..width as usize {
            let off = y * frame.stride_y + x * 2;
            frame.y_plane[off..off + 2].copy_from_slice(&y_word.to_le_bytes());
        }
    }
    let ch = height.div_ceil(2) as usize;
    let cw = width.div_ceil(2) as usize;
    for y in 0..ch {
        for x in 0..cw {
            let off = y * frame.stride_uv + x * 4;
            frame.uv_plane[off..off + 2].copy_from_slice(&c_word.to_le_bytes());
            frame.uv_plane[off + 2..off + 4].copy_from_slice(&c_word.to_le_bytes());
        }
    }
    frame
}

#[test]
fn test_planar_gpu_ring_consumption_and_screenshot_from_planar() {
    let exchange = Arc::new(syncverse_ui::TripleBufferSnapshotExchange::new());
    let planar_ring = Arc::new(SpscRingBuffer::<VideoFramePlanar, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, _cmd_rx) = channel::<PlayerCommand>();
    let (_ev_tx, ev_rx) = channel::<UiEvent>();

    let mut app = SyncverseApp::with_headless_planar_subsystems(
        exchange,
        Arc::clone(&planar_ring),
        Arc::clone(&clock),
        cmd_tx,
        ev_rx,
    );
    let ctx = Context::default();
    let t0 = Instant::now();

    // Push a 10-bit HDR10 P010LE frame into the planar SPSC ring with matching seek generation.
    let gen = clock.seek_generation();
    let frame = make_hdr_p010_frame(20, 12, 250, gen);
    planar_ring.try_push(frame).expect("planar ring push");
    assert_eq!(planar_ring.len(), 1);

    // Run one headless frame: SyncverseApp must consume from the planar ring into VideoViewport.
    run_frame_at(&ctx, &mut app, t0);
    assert!(
        planar_ring.is_empty(),
        "SyncverseApp must drain planar frames from VideoRingSource::Planar"
    );
    assert!(app.viewport().has_texture());
    assert!(app.viewport().current_planar_frame().is_some());
    assert_eq!(app.viewport().video_dimensions(), (20, 12));
    assert_eq!(
        app.viewport().current_colorimetry().map(|c| c.transfer),
        Some(VideoTransferFunction::Pq)
    );

    // On-demand screenshot conversion from planar HDR frame must yield valid non-black RGBA pixels.
    let rgba = app
        .viewport()
        .take_screenshot_rgba()
        .expect("take_screenshot_rgba must convert active planar frame on-demand");
    assert_eq!(rgba.width, 20);
    assert_eq!(rgba.height, 12);
    assert_eq!(rgba.pts_ms, 250);
    assert!(
        rgba.data[0] > 20 && rgba.data[1] > 20 && rgba.data[2] > 20,
        "tone-mapped PQ planar screenshot must produce visible non-black pixels, got {:?}",
        &rgba.data[..4]
    );
    assert_eq!(rgba.data[3], 255);

    // Viewport reset clears planar frame state cleanly.
    app.viewport_mut().reset();
    assert!(!app.viewport().has_texture());
    assert!(app.viewport().current_planar_frame().is_none());
    assert!(app.viewport().take_screenshot_rgba().is_none());
}

#[test]
fn test_bitmap_subtitle_overlay_event_delivery_and_clear() {
    let exchange = Arc::new(syncverse_ui::TripleBufferSnapshotExchange::new());
    let planar_ring = Arc::new(SpscRingBuffer::<VideoFramePlanar, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, _cmd_rx) = channel::<PlayerCommand>();
    let (ev_tx, ev_rx) = channel::<UiEvent>();

    let mut app = SyncverseApp::with_headless_planar_subsystems(
        exchange,
        Arc::clone(&planar_ring),
        Arc::clone(&clock),
        cmd_tx,
        ev_rx,
    );
    let ctx = Context::default();
    let t0 = Instant::now();

    // Stage a planar frame so video_rect is active and bitmap overlay renders on top of it.
    let frame = make_hdr_p010_frame(32, 18, 100, clock.seek_generation());
    planar_ring.try_push(frame).unwrap();

    let overlay = BitmapSubtitleOverlay {
        rgba: Arc::from(vec![255u8; 4 * 4 * 2]),
        width: 4,
        height: 2,
        x: 640,
        y: 900,
        canvas_w: 1920,
        canvas_h: 1080,
    };

    ev_tx
        .send(UiEvent::BitmapSubtitleOverlay(Some(overlay.clone())))
        .unwrap();
    run_frame_at(&ctx, &mut app, t0);
    assert_eq!(app.viewport().bitmap_subtitle(), Some(&overlay));

    // Sending None clears the bitmap subtitle overlay.
    ev_tx.send(UiEvent::BitmapSubtitleOverlay(None)).unwrap();
    run_frame_at(&ctx, &mut app, t0);
    assert!(app.viewport().bitmap_subtitle().is_none());

    // Re-staging and then turning subtitles off via SubtitleTrackSelected also clears overlay.
    ev_tx
        .send(UiEvent::BitmapSubtitleOverlay(Some(overlay)))
        .unwrap();
    run_frame_at(&ctx, &mut app, t0);
    assert!(app.viewport().bitmap_subtitle().is_some());

    ev_tx
        .send(UiEvent::SubtitleTrackSelected {
            track_index: None,
            name: "Off".to_string(),
        })
        .unwrap();
    run_frame_at(&ctx, &mut app, t0);
    assert!(app.viewport().bitmap_subtitle().is_none());
}

#[test]
fn test_audio_output_devices_discovered_and_replay_gain_settings_loading() {
    let exchange = Arc::new(syncverse_ui::TripleBufferSnapshotExchange::new());
    let planar_ring = Arc::new(SpscRingBuffer::<VideoFramePlanar, 8>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, _cmd_rx) = channel::<PlayerCommand>();
    let (ev_tx, ev_rx) = channel::<UiEvent>();

    let mut app = SyncverseApp::with_headless_planar_subsystems(
        exchange,
        planar_ring,
        clock,
        cmd_tx,
        ev_rx,
    );
    let ctx = Context::default();
    let t0 = Instant::now();

    // AudioOutputDevicesDiscovered populates audio_dialog.available_output_devices.
    ev_tx
        .send(UiEvent::AudioOutputDevicesDiscovered(vec![
            "Built-in Analog".to_string(),
            "USB DAC Pro".to_string(),
        ]))
        .unwrap();
    run_frame_at(&ctx, &mut app, t0);
    assert_eq!(
        app.controls_state().audio_dialog.available_output_devices,
        vec!["Built-in Analog".to_string(), "USB DAC Pro".to_string()]
    );

    // Persisted replay_gain_mode is restored into audio_dialog via load_settings_from_dirs.
    let tmp = std::env::temp_dir().join(format!(
        "syncverse_v10_ui_rg_settings_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let dirs = UserDirs {
        config: tmp.join("config"),
        state: tmp.join("state"),
    };
    let mut settings = Settings::default();
    settings.set_replay_gain_mode("album");
    settings.save(&dirs.settings_path()).unwrap();

    app.load_settings_from_dirs(&dirs);
    assert_eq!(app.controls_state().audio_dialog.replay_gain_mode, "album");

    let _ = std::fs::remove_dir_all(&tmp);
}
