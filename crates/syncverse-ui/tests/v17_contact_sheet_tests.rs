//! Unit and integration tests for the pure-Rust contact sheet / storyboard PNG exporter.

use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use syncverse_ui::gui::contact_sheet::{
    compute_sample_timestamps_ms, export_contact_sheet_png, render_contact_sheet_rgba,
    ContactSheetConfig, ContactSheetError,
};

fn unique_temp_path(name: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("syncverse_cs_test_{}_{}_{}", std::process::id(), nanos, name))
}

#[test]
fn sample_timestamps_monotonic_and_interior_margins() {
    let duration_ms = 100_000;
    let ts = compute_sample_timestamps_ms(duration_ms, 16);
    assert_eq!(ts.len(), 16);
    assert_eq!(ts[0], 5_000, "first sample should start at 5%");
    assert_eq!(ts[15], 95_000, "last sample should end at 95%");
    for win in ts.windows(2) {
        assert!(win[1] > win[0], "timestamps must be strictly increasing: {:?}", ts);
    }
}

#[test]
fn sample_timestamps_edge_cases() {
    assert!(compute_sample_timestamps_ms(10_000, 0).is_empty());
    assert_eq!(compute_sample_timestamps_ms(0, 4), vec![0, 0, 0, 0]);
    assert_eq!(compute_sample_timestamps_ms(12_000, 1), vec![6_000]);

    // Very short duration must remain monotonic and within bounds.
    let short = compute_sample_timestamps_ms(5, 8);
    assert_eq!(short.len(), 8);
    for win in short.windows(2) {
        assert!(win[1] >= win[0]);
    }
    assert!(*short.last().unwrap() <= 5);
}

#[test]
fn render_contact_sheet_dimensions_text_tiles_and_png_roundtrip() {
    let cfg = ContactSheetConfig {
        columns: 2,
        rows: 2,
        tile_width: 120,
        tile_height: 80,
        padding: 8,
        header_height: 56,
    };

    let (expected_w, expected_h) = cfg.canvas_dimensions();
    assert_eq!(expected_w, 8 + 2 * (120 + 8));
    assert_eq!(expected_h, 56 + 8 + 2 * (80 + 8));

    // Create 4 solid-color tiles with distinct colors.
    let tile_colors: [[u8; 4]; 4] = [
        [220, 40, 40, 255],
        [40, 200, 60, 255],
        [40, 90, 230, 255],
        [230, 200, 40, 255],
    ];
    let buffers: Vec<Vec<u8>> = tile_colors
        .iter()
        .map(|c| {
            let mut b = Vec::with_capacity(64 * 64 * 4);
            for _ in 0..(64 * 64) {
                b.extend_from_slice(c);
            }
            b
        })
        .collect();

    let tiles: Vec<(u64, u32, u32, &[u8])> = buffers
        .iter()
        .enumerate()
        .map(|(i, buf)| ((i as u64 + 1) * 65_000, 64, 64, buf.as_slice()))
        .collect();

    let (w, h, rgba) =
        render_contact_sheet_rgba("demo_movie.mkv", 300_000, (1920, 1080), &tiles, &cfg);
    assert_eq!((w, h), (expected_w, expected_h));
    assert_eq!(rgba.len(), (w as usize) * (h as usize) * 4);

    // Header must contain non-background text pixels.
    let header_bg = [0x14u8, 0x17, 0x1F];
    let header_text_pixels = (0..(cfg.header_height.saturating_sub(1) as usize))
        .flat_map(|y| (0..(w as usize)).map(move |x| (y * (w as usize) + x) * 4))
        .filter(|&idx| {
            rgba[idx] != header_bg[0]
                || rgba[idx + 1] != header_bg[1]
                || rgba[idx + 2] != header_bg[2]
        })
        .count();
    assert!(
        header_text_pixels > 100,
        "header should render legible text pixels, found {header_text_pixels}"
    );

    // Center of tile 0 (red square aspect-fitted inside 120x80 cell) must be red.
    let cell0_cx = (cfg.padding + cfg.tile_width / 2) as usize;
    let cell0_cy = (cfg.header_height + cfg.padding + cfg.tile_height / 2) as usize;
    let c0_idx = (cell0_cy * (w as usize) + cell0_cx) * 4;
    assert_eq!(&rgba[c0_idx..c0_idx + 4], &[220, 40, 40, 255]);

    // Bottom-right region of tile 0 must contain timestamp pill pixels darker than pure red tile.
    let pill_x = (cfg.padding + cfg.tile_width - 18) as usize;
    let pill_y = (cfg.header_height + cfg.padding + cfg.tile_height - 10) as usize;
    let p_idx = (pill_y * (w as usize) + pill_x) * 4;
    // Note: tile 0 is a 64x64 square letterboxed in 120x80, so right edge is TILE_BG_COLOR or pill.
    // Check tile 1 with a widescreen 120x80 tile to verify pill sits directly over bright green frame.
    let wide_green: Vec<u8> = [0, 220, 0, 255].repeat(120 * 80);
    let wide_tiles = [(65_000u64, 120u32, 80u32, wide_green.as_slice())];
    let (ww, wh, wrgba) =
        render_contact_sheet_rgba("wide.mp4", 120_000, (1280, 720), &wide_tiles, &cfg);
    let wp_idx = (pill_y * (ww as usize) + pill_x) * 4;
    assert_ne!(
        &wrgba[wp_idx..wp_idx + 3],
        &[0, 220, 0],
        "timestamp pill must draw over the bottom-right corner of the tile"
    );
    let _ = p_idx;

    // Encode to PNG in memory and round-trip decode via `image::load_from_memory`.
    let mut png_bytes = Vec::new();
    image::write_buffer_with_format(
        &mut Cursor::new(&mut png_bytes),
        &wrgba,
        ww,
        wh,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .expect("PNG encoding should succeed");

    let decoded = image::load_from_memory(&png_bytes).expect("PNG round-trip decode should succeed");
    assert_eq!(decoded.width(), ww);
    assert_eq!(decoded.height(), wh);
}

#[test]
fn export_contact_sheet_precancelled_leaves_no_file() {
    let out_path = unique_temp_path("cancelled.png");
    let cancel = Arc::new(AtomicBool::new(true));
    let progress = Arc::new(AtomicU8::new(0));
    let cfg = ContactSheetConfig::default();

    let err = export_contact_sheet_png(
        Path::new("/nonexistent/video.mkv"),
        &out_path,
        &cfg,
        Some(&cancel),
        Some(&progress),
    )
    .expect_err("pre-cancelled export must return Cancelled");

    assert!(matches!(err, ContactSheetError::Cancelled));
    assert!(!out_path.exists(), "cancelled export must not leave output file");
    assert_eq!(progress.load(Ordering::Acquire), 0);
}

#[test]
fn export_contact_sheet_missing_input_returns_open_failed() {
    let out_path = unique_temp_path("missing.png");
    let missing_input = unique_temp_path("does_not_exist.mkv");
    let cfg = ContactSheetConfig::default();

    let err = export_contact_sheet_png(&missing_input, &out_path, &cfg, None, None)
        .expect_err("missing input must return OpenFailed");

    assert!(matches!(err, ContactSheetError::OpenFailed(_)));
    assert!(!out_path.exists(), "failed export must not leave output file");
}
