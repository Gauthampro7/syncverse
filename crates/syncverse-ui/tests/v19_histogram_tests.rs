//! Deterministic integration tests for the v1.9.0 zero-allocation 64-bin
//! video luma/RGB histogram analyzer and compact `egui` overlay renderer.

#![deny(warnings)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};

use egui::{Context, Pos2, RawInput, Rect, Vec2};
use syncverse_codecs::{PlanarPixelFormat, VideoColorRange, VideoColorimetry, VideoFramePlanar};
use syncverse_ui::{
    render_video_histogram, HistogramMode, VideoHistogram, HISTOGRAM_BINS,
};

struct CountingAllocator;

/// Fast global count of active tracking scopes so unrelated test threads avoid TLS traffic.
static ACTIVE_TRACKERS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static TRACKING_THIS_THREAD: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOC_CALLS: Cell<usize> = const { Cell::new(0) };
}

#[inline]
fn record_if_tracked() {
    if ACTIVE_TRACKERS.load(Ordering::Relaxed) != 0 {
        let _ = TRACKING_THIS_THREAD.try_with(|flag| {
            if flag.get() {
                let _ = THREAD_ALLOC_CALLS.try_with(|c| c.set(c.get() + 1));
            }
        });
    }
}

// SAFETY: Delegates directly to `std::alloc::System` while counting allocation calls exclusively
// on the thread currently inside `assert_zero_allocs` (immune to parallel `#[test]` threads).
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_if_tracked();
        // SAFETY: Forwards exact layout to System allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwards exact pointer and layout to System allocator.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_if_tracked();
        // SAFETY: Forwards exact arguments to System allocator.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn assert_zero_allocs<F: FnOnce()>(label: &str, f: F) {
    THREAD_ALLOC_CALLS.with(|c| c.set(0));
    TRACKING_THIS_THREAD.with(|flag| flag.set(true));
    ACTIVE_TRACKERS.fetch_add(1, Ordering::SeqCst);
    f();
    ACTIVE_TRACKERS.fetch_sub(1, Ordering::SeqCst);
    TRACKING_THIS_THREAD.with(|flag| flag.set(false));
    let allocs = THREAD_ALLOC_CALLS.with(|c| c.get());
    assert_eq!(
        allocs, 0,
        "expected 0 heap allocations in {}, got {}",
        label, allocs
    );
}

fn fill_planar_solid(frame: &mut VideoFramePlanar, y_val: u8, u_val: u8, v_val: u8) {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);

    match frame.format {
        PlanarPixelFormat::Yuv420p8 => {
            for row in 0..h {
                let start = row * frame.stride_y;
                frame.y_plane[start..start + w].fill(y_val);
            }
            for row in 0..ch {
                let start = row * frame.stride_uv;
                frame.uv_plane[start..start + cw].fill(u_val);
            }
            if let Some(v_plane) = frame.v_plane.as_mut() {
                for row in 0..ch {
                    let start = row * frame.stride_v;
                    v_plane[start..start + cw].fill(v_val);
                }
            }
        }
        PlanarPixelFormat::Nv12 => {
            for row in 0..h {
                let start = row * frame.stride_y;
                frame.y_plane[start..start + w].fill(y_val);
            }
            for row in 0..ch {
                let start = row * frame.stride_uv;
                for pair in frame.uv_plane[start..start + cw * 2].as_chunks_mut::<2>().0 {
                    pair[0] = u_val;
                    pair[1] = v_val;
                }
            }
        }
        PlanarPixelFormat::P010Le => {
            let y10 = ((y_val as u16) << 8).to_le_bytes();
            let u10 = ((u_val as u16) << 8).to_le_bytes();
            let v10 = ((v_val as u16) << 8).to_le_bytes();
            for row in 0..h {
                let start = row * frame.stride_y;
                for px in frame.y_plane[start..start + w * 2].as_chunks_mut::<2>().0 {
                    px.copy_from_slice(&y10);
                }
            }
            for row in 0..ch {
                let start = row * frame.stride_uv;
                for quad in frame.uv_plane[start..start + cw * 4].as_chunks_mut::<4>().0 {
                    quad[0..2].copy_from_slice(&u10);
                    quad[2..4].copy_from_slice(&v10);
                }
            }
        }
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
                    "NaN/infinite line point {:?} in {}",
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

fn collect_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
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
    let mut out = Vec::new();
    for clipped in shapes {
        visit(&clipped.shape, &mut out);
    }
    out
}

fn count_meshes(shapes: &[egui::epaint::ClippedShape]) -> usize {
    fn visit(shape: &egui::epaint::Shape) -> usize {
        match shape {
            egui::epaint::Shape::Mesh(m) if !m.vertices.is_empty() => 1,
            egui::epaint::Shape::Vec(v) => v.iter().map(visit).sum(),
            _ => 0,
        }
    }
    shapes.iter().map(|c| visit(&c.shape)).sum()
}

fn render_histogram_at_width(
    hist: &VideoHistogram,
    mode: HistogramMode,
    width: f32,
) -> Vec<egui::epaint::ClippedShape> {
    let ctx = Context::default();
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width + 20.0, 220.0))),
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        egui::Panel::right("hist_overlay_panel")
            .exact_size(width)
            .show(ui, |ui| {
                render_video_histogram(ui, hist, mode);
            });
    });
    output.textures_delta.clear();
    output.shapes
}

#[test]
fn mode_toggle_and_labels() {
    let luma = HistogramMode::default();
    assert_eq!(luma, HistogramMode::Luma);
    assert_eq!(luma.label(), "Luma");
    let rgb = luma.toggle();
    assert_eq!(rgb, HistogramMode::RgbParade);
    assert_eq!(rgb.label(), "RGB");
    assert_eq!(rgb.toggle(), HistogramMode::Luma);
}

#[test]
fn zero_alloc_rgba_and_planar_formats() {
    let rgba = vec![128_u8; 640 * 360 * 4];
    let mut i420 = VideoFramePlanar::new(
        640,
        360,
        0,
        1,
        PlanarPixelFormat::Yuv420p8,
        VideoColorimetry::default(),
    );
    fill_planar_solid(&mut i420, 128, 128, 128);

    let mut nv12 = VideoFramePlanar::new(
        640,
        360,
        0,
        1,
        PlanarPixelFormat::Nv12,
        VideoColorimetry::default(),
    );
    fill_planar_solid(&mut nv12, 128, 128, 128);

    let mut p010 = VideoFramePlanar::new(
        640,
        360,
        0,
        1,
        PlanarPixelFormat::P010Le,
        VideoColorimetry::default(),
    );
    fill_planar_solid(&mut p010, 128, 128, 128);

    let mut hist = VideoHistogram::new();

    assert_zero_allocs("analyze_rgba", || {
        hist.analyze_rgba(640, 360, &rgba);
    });
    assert!(hist.sampled_pixels > 0 && hist.sampled_pixels <= 8_192);
    assert!(hist.has_rgb);

    assert_zero_allocs("analyze_planar I420", || {
        hist.analyze_planar(&i420);
    });
    assert!(hist.sampled_pixels > 0 && hist.sampled_pixels <= 8_192);
    assert!(hist.has_rgb);

    assert_zero_allocs("analyze_planar NV12", || {
        hist.analyze_planar(&nv12);
    });
    assert!(hist.sampled_pixels > 0 && hist.sampled_pixels <= 8_192);
    assert!(hist.has_rgb);

    assert_zero_allocs("analyze_planar P010LE", || {
        hist.analyze_planar(&p010);
    });
    assert!(hist.sampled_pixels > 0 && hist.sampled_pixels <= 8_192);
    assert!(hist.has_rgb);
}

#[test]
fn rgba_black_white_and_pure_red_accuracy() {
    let mut hist = VideoHistogram::new();

    // Pure black.
    let black = vec![0_u8; 32 * 32 * 4];
    hist.analyze_rgba(32, 32, &black);
    assert_eq!(hist.luma[0], 1.0);
    assert_eq!(hist.red[0], 1.0);
    assert_eq!(hist.green[0], 1.0);
    assert_eq!(hist.blue[0], 1.0);
    assert_eq!(hist.mean_luma, 0.0);
    assert_eq!(hist.crushed_blacks_pct, 100.0);
    assert_eq!(hist.clipped_highlights_pct, 0.0);
    assert!(hist.has_rgb);

    // Pure white.
    let white = vec![255_u8; 32 * 32 * 4];
    hist.analyze_rgba(32, 32, &white);
    assert_eq!(hist.luma[HISTOGRAM_BINS - 1], 1.0);
    assert_eq!(hist.red[HISTOGRAM_BINS - 1], 1.0);
    assert_eq!(hist.green[HISTOGRAM_BINS - 1], 1.0);
    assert_eq!(hist.blue[HISTOGRAM_BINS - 1], 1.0);
    assert!((hist.mean_luma - 1.0).abs() < 1e-5);
    assert_eq!(hist.clipped_highlights_pct, 100.0);
    assert_eq!(hist.crushed_blacks_pct, 0.0);

    // Pure red (255, 0, 0, 255).
    let mut red = vec![0_u8; 32 * 32 * 4];
    for px in red.as_chunks_mut::<4>().0 {
        px[0] = 255;
        px[1] = 0;
        px[2] = 0;
        px[3] = 255;
    }
    hist.analyze_rgba(32, 32, &red);
    assert_eq!(hist.red[HISTOGRAM_BINS - 1], 1.0);
    assert_eq!(hist.green[0], 1.0);
    assert_eq!(hist.blue[0], 1.0);
    // BT.709 luma of (255, 0, 0) = 54.213 -> round 54 -> bin 13.
    assert_eq!(hist.luma[13], 1.0);
    assert!((hist.mean_luma - (54.0 / 255.0)).abs() < 1e-4);
}

#[test]
fn planar_black_and_white_accuracy_all_formats() {
    let mut hist = VideoHistogram::new();
    let full = VideoColorimetry {
        color_range: VideoColorRange::Full,
        ..VideoColorimetry::default()
    };

    for fmt in [
        PlanarPixelFormat::Yuv420p8,
        PlanarPixelFormat::Nv12,
        PlanarPixelFormat::P010Le,
    ] {
        for colorimetry in [VideoColorimetry::default(), full] {
            let mut black = VideoFramePlanar::new(64, 32, 0, 1, fmt, colorimetry);
            fill_planar_solid(&mut black, 0, 128, 128);
            hist.analyze_planar(&black);
            assert_eq!(hist.luma[0], 1.0, "{fmt:?} black luma[0]");
            assert_eq!(hist.red[0], 1.0, "{fmt:?} black red[0]");
            assert_eq!(hist.green[0], 1.0, "{fmt:?} black green[0]");
            assert_eq!(hist.blue[0], 1.0, "{fmt:?} black blue[0]");
            assert_eq!(hist.crushed_blacks_pct, 100.0, "{fmt:?} black crushed");
            assert_eq!(hist.clipped_highlights_pct, 0.0, "{fmt:?} black clipped");

            let mut white = VideoFramePlanar::new(64, 32, 0, 1, fmt, colorimetry);
            fill_planar_solid(&mut white, 255, 128, 128);
            hist.analyze_planar(&white);
            assert_eq!(
                hist.luma[HISTOGRAM_BINS - 1],
                1.0,
                "{fmt:?} white luma[63]"
            );
            assert_eq!(hist.red[HISTOGRAM_BINS - 1], 1.0, "{fmt:?} white red[63]");
            assert_eq!(
                hist.green[HISTOGRAM_BINS - 1],
                1.0,
                "{fmt:?} white green[63]"
            );
            assert_eq!(
                hist.blue[HISTOGRAM_BINS - 1],
                1.0,
                "{fmt:?} white blue[63]"
            );
            assert_eq!(hist.clipped_highlights_pct, 100.0, "{fmt:?} white clipped");
            assert_eq!(hist.crushed_blacks_pct, 0.0, "{fmt:?} white crushed");
        }
    }
}

#[test]
fn degenerate_and_truncated_inputs_never_panic() {
    let mut hist = VideoHistogram::new();

    // 0x0 RGBA & empty slice.
    hist.analyze_rgba(0, 0, &[]);
    assert_eq!(hist.sampled_pixels, 0);
    assert!(!hist.has_rgb);

    hist.analyze_rgba(16, 0, &[1, 2, 3, 4]);
    assert_eq!(hist.sampled_pixels, 0);

    // Truncated RGBA claiming 1920x1080 with only 10 bytes (step_x=16, samples pixel 0 only).
    hist.analyze_rgba(1920, 1080, &[200; 10]);
    assert_eq!(hist.sampled_pixels, 1);

    // Truncated small RGBA claiming 8x1 with only 10 bytes (step_x=1, samples pixels 0 and 1).
    hist.analyze_rgba(8, 1, &[200; 10]);
    assert_eq!(hist.sampled_pixels, 2);

    // 0x0 planar frames across all formats.
    for fmt in [
        PlanarPixelFormat::Yuv420p8,
        PlanarPixelFormat::Nv12,
        PlanarPixelFormat::P010Le,
    ] {
        let empty = VideoFramePlanar::new(0, 0, 0, 1, fmt, VideoColorimetry::default());
        hist.analyze_planar(&empty);
        assert_eq!(hist.sampled_pixels, 0);
        assert!(!hist.has_rgb);
    }

    // Planar frame claiming larger dimensions than underlying buffer.
    let mut oversized = VideoFramePlanar::new(
        16,
        16,
        0,
        1,
        PlanarPixelFormat::Yuv420p8,
        VideoColorimetry::default(),
    );
    oversized.width = 4096;
    oversized.height = 4096;
    hist.analyze_planar(&oversized);
    assert!(hist.sampled_pixels <= 8_192);
}

#[test]
fn headless_egui_renders_luma_and_rgb_at_narrow_and_wide_widths() {
    let mut rgba = Vec::with_capacity(64 * 32 * 4);
    for y in 0..32_u32 {
        for x in 0..64_u32 {
            let r = ((x * 255) / 63) as u8;
            let g = ((y * 255) / 31) as u8;
            let b = (((63 - x) * 255) / 63) as u8;
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }

    let mut hist = VideoHistogram::new();
    hist.analyze_rgba(64, 32, &rgba);

    for width in [180.0_f32, 320.0_f32] {
        for mode in [HistogramMode::Luma, HistogramMode::RgbParade] {
            let shapes = render_histogram_at_width(&hist, mode, width);
            for clipped in &shapes {
                check_shape_finite(&clipped.shape, "histogram");
            }
            let expected_meshes = match mode {
                HistogramMode::Luma => 1,
                HistogramMode::RgbParade => 3,
            };
            assert!(
                count_meshes(&shapes) >= expected_meshes,
                "expected at least {} curve meshes for {:?} at {}px",
                expected_meshes,
                mode,
                width
            );
            let texts = collect_texts(&shapes);
            let joined = texts.join(" | ");
            assert!(
                joined.contains("Mean"),
                "missing Mean readout in {:?}",
                joined
            );
            assert!(
                joined.contains("Black"),
                "missing Black readout in {:?}",
                joined
            );
            assert!(
                joined.contains("Clip"),
                "missing Clip readout in {:?}",
                joined
            );
        }
    }

    // Empty histogram also renders cleanly without NaN shapes.
    let empty = VideoHistogram::new();
    let shapes = render_histogram_at_width(&empty, HistogramMode::Luma, 180.0);
    for clipped in &shapes {
        check_shape_finite(&clipped.shape, "empty_histogram");
    }
    assert!(collect_texts(&shapes).iter().any(|t| t.contains("No frame data")));

    // 4K planar frame caps sampled pixels cleanly at <= 8,192 with zero heap allocations.
    let mut uhd = VideoFramePlanar::new(
        3840,
        2160,
        0,
        1,
        PlanarPixelFormat::P010Le,
        VideoColorimetry::default(),
    );
    fill_planar_solid(&mut uhd, 255, 128, 128);
    let mut hist_4k = VideoHistogram::new();
    assert_zero_allocs("analyze_planar 4K P010LE", || {
        hist_4k.analyze_planar(&uhd);
    });
    assert!(hist_4k.sampled_pixels > 0 && hist_4k.sampled_pixels <= 8_192);
    assert_eq!(hist_4k.clipped_highlights_pct, 100.0);

    // RGB mode renders cleanly when has_rgb == false.
    let mut luma_only = hist;
    luma_only.has_rgb = false;
    let no_rgb_shapes = render_histogram_at_width(&luma_only, HistogramMode::RgbParade, 240.0);
    assert!(collect_texts(&no_rgb_shapes)
        .iter()
        .any(|t| t.contains("No RGB data")));
}
