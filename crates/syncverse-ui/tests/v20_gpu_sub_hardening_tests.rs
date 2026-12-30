//! Deterministic hardening tests for Syncverse v2.0.0 Wave 1:
//! - Video Histogram limited-range luma expansion & BT.601/BT.709/BT.2020 matrix dispatch
//! - Subtitle delay sign parity, dual-subtitle `\an8` top-band collision avoidance, and multi-cue stacking
//! - 10-bit `P010LE` limited-range precision, SDR Linear tonemap guard parity, and live WGSL compilation
//! - `VideoViewport::capture_frame` parity for rotation, flip, color adjustments, and 3D Cube LUT

#![deny(warnings)]

use std::sync::Arc;
use std::task::{Context as TaskContext, Poll, Waker};

use eframe::wgpu;
use egui::{pos2, vec2, Context, Pos2, RawInput, Rect, Vec2};
use syncverse_codecs::{
    PlanarPixelFormat, VideoColorPrimaries, VideoColorRange, VideoColorSpace, VideoColorimetry,
    VideoFramePlanar, VideoFrameRGBA, VideoTransferFunction,
};
use syncverse_ui::gui::gpu_video::{
    convert_planar_frame_cpu, GpuVideoResources, ToneMapOperator, GPU_VIDEO_WGSL,
};
use syncverse_ui::{
    compute_effective_pts, SubtitleCue, SubtitleOverlay, VideoColorAdjustments, VideoHistogram,
    VideoViewport, HISTOGRAM_BINS,
};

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

fn fill_p010_words(frame: &mut VideoFramePlanar, y_word: u16, u_word: u16, v_word: u16) {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let cw = w.div_ceil(2);
    let ch = h.div_ceil(2);
    let yb = y_word.to_le_bytes();
    let ub = u_word.to_le_bytes();
    let vb = v_word.to_le_bytes();

    for row in 0..h {
        let start = row * frame.stride_y;
        for px in frame.y_plane[start..start + w * 2].as_chunks_mut::<2>().0 {
            px.copy_from_slice(&yb);
        }
    }
    for row in 0..ch {
        let start = row * frame.stride_uv;
        for quad in frame.uv_plane[start..start + cw * 4].as_chunks_mut::<4>().0 {
            quad[0..2].copy_from_slice(&ub);
            quad[2..4].copy_from_slice(&vb);
        }
    }
}

fn poll_ready_or_spin<F: std::future::Future>(fut: F) -> F::Output {
    let waker = Waker::noop();
    let mut cx = TaskContext::from_waker(waker);
    // SAFETY: `fut` is owned on the stack and never moved after pinning.
    let mut pinned = std::pin::pin!(fut);
    loop {
        if let Poll::Ready(val) = pinned.as_mut().poll(&mut cx) {
            return val;
        }
        std::thread::yield_now();
    }
}

fn collect_filled_rect_shapes(shapes: &[egui::epaint::ClippedShape]) -> Vec<Rect> {
    fn visit(shape: &egui::epaint::Shape, out: &mut Vec<Rect>) {
        match shape {
            egui::epaint::Shape::Rect(r) if r.fill.a() > 0 => out.push(r.rect),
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

#[test]
fn histogram_limited_range_luma_and_color_matrix_dispatch() {
    let mut hist = VideoHistogram::new();
    let limited_bt709 = VideoColorimetry {
        color_space: VideoColorSpace::Bt709,
        color_range: VideoColorRange::Limited,
        ..VideoColorimetry::default()
    };

    for fmt in [
        PlanarPixelFormat::Yuv420p8,
        PlanarPixelFormat::Nv12,
        PlanarPixelFormat::P010Le,
    ] {
        // Legal limited-range black (Y = 16, U = 128, V = 128) -> bin 0, 100% crushed blacks
        let mut black = VideoFramePlanar::new(64, 32, 0, 1, fmt, limited_bt709);
        fill_planar_solid(&mut black, 16, 128, 128);
        hist.analyze_planar(&black);
        assert_eq!(hist.luma[0], 1.0, "{fmt:?} Y=16 must land in luma bin 0");
        assert_eq!(
            hist.crushed_blacks_pct, 100.0,
            "{fmt:?} Y=16 must report 100% crushed blacks"
        );
        assert_eq!(hist.clipped_highlights_pct, 0.0);
        assert_eq!(hist.red[0], 1.0);
        assert_eq!(hist.green[0], 1.0);
        assert_eq!(hist.blue[0], 1.0);

        // Legal limited-range white (Y = 235, U = 128, V = 128) -> bin 63, 100% clipped highlights
        let mut white = VideoFramePlanar::new(64, 32, 0, 1, fmt, limited_bt709);
        fill_planar_solid(&mut white, 235, 128, 128);
        hist.analyze_planar(&white);
        assert_eq!(
            hist.luma[HISTOGRAM_BINS - 1],
            1.0,
            "{fmt:?} Y=235 must land in luma bin 63"
        );
        assert_eq!(
            hist.clipped_highlights_pct, 100.0,
            "{fmt:?} Y=235 must report 100% clipped highlights"
        );
        assert_eq!(hist.crushed_blacks_pct, 0.0);
        assert_eq!(hist.red[HISTOGRAM_BINS - 1], 1.0);
        assert_eq!(hist.green[HISTOGRAM_BINS - 1], 1.0);
        assert_eq!(hist.blue[HISTOGRAM_BINS - 1], 1.0);
    }

    // Matrix dispatch: BT.601 vs BT.709 vs BT.2020 must produce distinct RGB histograms
    // on a saturated chroma sample (Y=128, U=200, V=220).
    let mut f601 = VideoFramePlanar::new(
        64,
        32,
        0,
        1,
        PlanarPixelFormat::Yuv420p8,
        VideoColorimetry {
            color_space: VideoColorSpace::Bt601,
            color_range: VideoColorRange::Limited,
            ..VideoColorimetry::default()
        },
    );
    fill_planar_solid(&mut f601, 128, 200, 220);

    let mut f709 = VideoFramePlanar::new(
        64,
        32,
        0,
        1,
        PlanarPixelFormat::Yuv420p8,
        VideoColorimetry {
            color_space: VideoColorSpace::Bt709,
            color_range: VideoColorRange::Limited,
            ..VideoColorimetry::default()
        },
    );
    fill_planar_solid(&mut f709, 128, 200, 220);

    let mut f2020 = VideoFramePlanar::new(
        64,
        32,
        0,
        1,
        PlanarPixelFormat::Yuv420p8,
        VideoColorimetry {
            color_space: VideoColorSpace::Bt2020Ncl,
            color_range: VideoColorRange::Limited,
            ..VideoColorimetry::default()
        },
    );
    fill_planar_solid(&mut f2020, 128, 200, 220);

    let mut h601 = VideoHistogram::new();
    let mut h709 = VideoHistogram::new();
    let mut h2020 = VideoHistogram::new();
    h601.analyze_planar(&f601);
    h709.analyze_planar(&f709);
    h2020.analyze_planar(&f2020);

    assert_ne!(
        (h601.red, h601.green, h601.blue),
        (h709.red, h709.green, h709.blue),
        "BT.601 and BT.709 matrices must produce distinct RGB histograms"
    );
    assert_ne!(
        (h601.red, h601.green, h601.blue),
        (h2020.red, h2020.green, h2020.blue),
        "BT.601 and BT.2020 matrices must produce distinct RGB histograms"
    );
}

#[test]
fn subtitle_delay_sign_dual_top_collision_and_multi_cue_stacking() {
    // 1. Delay sign parity with runtime (`(pts_ms as i64).saturating_sub(delay_ms)`)
    assert_eq!(compute_effective_pts(5_000_000_000, 0), 5000);
    assert_eq!(compute_effective_pts(5_000_000_000, 300), 4700);
    assert_eq!(compute_effective_pts(5_000_000_000, -300), 5300);

    let ctx = Context::default();
    let video_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 720.0));
    let raw = RawInput {
        screen_rect: Some(video_rect),
        ..Default::default()
    };
    let overlay = SubtitleOverlay::new();

    // 2. Dual subtitle when primary has `\an8` (top-center): secondary must offset below primary
    //    with zero overlap and stay within the top half of `video_rect`.
    let mut primary_top = SubtitleCue::new(1000, 5000, "Primary Top Sign (\\an8)");
    primary_top.alignment = Some(8);
    let secondary = SubtitleCue::new(1000, 5000, "Secondary Dual Translation");

    let mut dual_rects = (None, None);
    let mut out_dual = ctx.run_ui(raw.clone(), |ui| {
        dual_rects = overlay.render_dual_cues(ui, video_rect, &[&primary_top], &[&secondary], 2000);
    });
    out_dual.textures_delta.clear();

    let p_rect = dual_rects.0.expect("primary \\an8 cue should render");
    let s_rect = dual_rects.1.expect("secondary cue should render");
    assert!(
        !p_rect.intersects(s_rect),
        "Secondary cue {s_rect:?} must NOT overlap primary \\an8 cue {p_rect:?}"
    );
    assert!(
        s_rect.top() >= p_rect.bottom() + 3.5,
        "Secondary cue top ({}) must be offset at least 4px below primary bottom ({})",
        s_rect.top(),
        p_rect.bottom()
    );
    assert!(
        s_rect.bottom() <= video_rect.top() + video_rect.height() * 0.50,
        "Secondary cue bottom ({}) must remain inside top half of video_rect",
        s_rect.bottom()
    );

    // 3. Multi-cue vertical stacking: two simultaneous unpositioned styled `\an2` primary cues
    //    must stack vertically with a >= 4 px gap instead of painting on top of each other.
    let mut cue_a = SubtitleCue::new(1000, 5000, "Speaker A: First line");
    cue_a.alignment = Some(2);
    let mut cue_b = SubtitleCue::new(1000, 5000, "Speaker B: Second line");
    cue_b.alignment = Some(2);

    let mut out_stack = ctx.run_ui(raw, |ui| {
        let (p_union, _) = overlay.render_dual_cues(ui, video_rect, &[&cue_a, &cue_b], &[], 2000);
        assert!(p_union.is_some());
    });
    out_stack.textures_delta.clear();

    let pill_rects = collect_filled_rect_shapes(&out_stack.shapes);
    assert!(
        pill_rects.len() >= 2,
        "Expected 2 stacked pill rects, got {}",
        pill_rects.len()
    );
    let r0 = pill_rects[0];
    let r1 = pill_rects[1];
    assert!(
        !r0.intersects(r1),
        "Simultaneous \\an2 primary cues must not overlap: r0={r0:?}, r1={r1:?}"
    );
    let vertical_gap = (r0.top() - r1.bottom()).max(r1.top() - r0.bottom());
    assert!(
        vertical_gap >= 3.5,
        "Expected >= 4 px vertical gap between stacked cues, got {vertical_gap:.2} px"
    );
}

#[test]
fn p010le_10bit_limited_range_precision_linear_guard_and_wgsl_compile() {
    let bt709_limited = VideoColorimetry {
        color_space: VideoColorSpace::Bt709,
        color_range: VideoColorRange::Limited,
        transfer: VideoTransferFunction::Sdr,
        primaries: VideoColorPrimaries::Bt709,
        bit_depth: 10,
        ..VideoColorimetry::default()
    };

    // Exact 10-bit P010LE limited-range black (Y = 64 << 6 = 4096, UV = 512 << 6 = 32768) -> (0, 0, 0)
    let mut black = VideoFramePlanar::new(4, 4, 0, 1, PlanarPixelFormat::P010Le, bt709_limited);
    fill_p010_words(&mut black, 4096, 32768, 32768);
    let black_rgba =
        convert_planar_frame_cpu(&black, &VideoColorAdjustments::default(), ToneMapOperator::None);
    assert_eq!(
        &black_rgba.data[0..3],
        &[0, 0, 0],
        "P010LE limited-range black (4096) must decode to exact RGB (0, 0, 0)"
    );

    // Exact 10-bit P010LE limited-range white (Y = 940 << 6 = 60160, UV = 32768) -> (255, 255, 255)
    let mut white = VideoFramePlanar::new(4, 4, 0, 2, PlanarPixelFormat::P010Le, bt709_limited);
    fill_p010_words(&mut white, 60160, 32768, 32768);
    let white_rgba =
        convert_planar_frame_cpu(&white, &VideoColorAdjustments::default(), ToneMapOperator::None);
    assert_eq!(
        &white_rgba.data[0..3],
        &[255, 255, 255],
        "P010LE limited-range white (60160) must decode to exact RGB (255, 255, 255)"
    );

    // SDR Linear transfer (`is_hdr() == false`) must NOT apply HDR tonemapper in CPU path (GPU parity)
    let linear_sdr = VideoColorimetry {
        color_space: VideoColorSpace::Bt709,
        color_range: VideoColorRange::Full,
        transfer: VideoTransferFunction::Linear,
        primaries: VideoColorPrimaries::Bt709,
        bit_depth: 8,
        ..VideoColorimetry::default()
    };
    assert!(!linear_sdr.is_hdr());
    let mut lin_frame = VideoFramePlanar::new(4, 4, 0, 3, PlanarPixelFormat::Yuv420p8, linear_sdr);
    fill_planar_solid(&mut lin_frame, 180, 128, 128);
    let lin_none = convert_planar_frame_cpu(
        &lin_frame,
        &VideoColorAdjustments::default(),
        ToneMapOperator::None,
    );
    let lin_hable = convert_planar_frame_cpu(
        &lin_frame,
        &VideoColorAdjustments::default(),
        ToneMapOperator::Hable,
    );
    assert_eq!(
        lin_none.data.as_slice(),
        lin_hable.data.as_slice(),
        "SDR Linear frame must ignore HDR tonemapper on CPU just like GPU"
    );

    // WGSL structural verification + live wgpu / Naga shader compilation
    assert!(GPU_VIDEO_WGSL.contains("4096.0 / 65535.0"));
    assert!(GPU_VIDEO_WGSL.contains("65535.0 / 56064.0"));
    assert!(GPU_VIDEO_WGSL.contains("32768.0 / 65535.0"));
    assert!(GPU_VIDEO_WGSL.contains("65535.0 / 57344.0"));
    assert_eq!(
        GPU_VIDEO_WGSL.chars().filter(|&c| c == '{').count(),
        GPU_VIDEO_WGSL.chars().filter(|&c| c == '}').count(),
        "WGSL braces must be balanced"
    );
    assert_eq!(
        GPU_VIDEO_WGSL.chars().filter(|&c| c == '(').count(),
        GPU_VIDEO_WGSL.chars().filter(|&c| c == ')').count(),
        "WGSL parentheses must be balanced"
    );

    let instance = wgpu::Instance::default();
    let adapter = poll_ready_or_spin(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: None,
        force_fallback_adapter: false,
        ..Default::default()
    }))
    .or_else(|_| {
        poll_ready_or_spin(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: true,
            ..Default::default()
        }))
    });

    if let Ok(adapter) = adapter {
        if let Ok((device, _queue)) =
            poll_ready_or_spin(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        {
            let resources = GpuVideoResources::new(&device, wgpu::TextureFormat::Bgra8UnormSrgb);
            assert!(resources.target_is_srgb());
        }
    }
}

fn pixel_at(frame: &VideoFrameRGBA, x: usize, y: usize) -> [u8; 4] {
    let off = y * frame.stride + x * 4;
    [
        frame.data[off],
        frame.data[off + 1],
        frame.data[off + 2],
        frame.data[off + 3],
    ]
}

#[test]
fn viewport_capture_frame_applies_rotation_flip_and_adjustments() {
    let ctx = Context::default();
    let mut viewport = VideoViewport::new();

    // Build a 4x2 asymmetric RGBA test frame:
    // Row 0: [Red,  Yellow, Cyan,  Green]
    // Row 1: [Blue, Magenta, Gray, White]
    let mut src = VideoFrameRGBA::new(4, 2, 100);
    let colors: [[[u8; 4]; 4]; 2] = [
        [
            [220, 20, 20, 255],   // (0,0) Red
            [220, 220, 20, 255],  // (1,0) Yellow
            [20, 220, 220, 255],  // (2,0) Cyan
            [20, 220, 20, 255],   // (3,0) Green
        ],
        [
            [20, 20, 220, 255],   // (0,1) Blue
            [220, 20, 220, 255],  // (1,1) Magenta
            [120, 120, 120, 255], // (2,1) Gray
            [240, 240, 240, 255], // (3,1) White
        ],
    ];
    for (y, row) in colors.iter().enumerate() {
        for (x, px) in row.iter().enumerate() {
            let off = y * src.stride + x * 4;
            src.data[off..off + 4].copy_from_slice(px);
        }
    }

    let raw = RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(320.0, 180.0))),
        ..Default::default()
    };
    let mut out = ctx.run_ui(raw, |_ui| {
        viewport.upload_frame(&ctx, src.clone());
    });
    out.textures_delta.clear();

    // 1. 90° clockwise rotation swaps dimensions (4x2 -> 2x4) and rotates pixels accurately
    viewport.set_video_adjustments(
        &ctx,
        VideoColorAdjustments {
            user_rotation_degrees: 90,
            ..Default::default()
        },
    );
    let rot90 = viewport
        .capture_frame()
        .expect("capture_frame must return Some for RGBA frame");
    assert_eq!((rot90.width, rot90.height), (2, 4));
    assert_eq!(pixel_at(&rot90, 0, 0), colors[1][0], "90° CW TL = src BL");
    assert_eq!(pixel_at(&rot90, 1, 0), colors[0][0], "90° CW TR = src TL");
    assert_eq!(pixel_at(&rot90, 1, 3), colors[0][3], "90° CW BR = src TR");
    assert_eq!(pixel_at(&rot90, 0, 3), colors[1][3], "90° CW BL = src BR");

    // 2. Horizontal flip keeps dimensions (4x2) and mirrors horizontally
    viewport.set_video_adjustments(
        &ctx,
        VideoColorAdjustments {
            flip_horizontal: true,
            ..Default::default()
        },
    );
    let flipped = viewport
        .capture_frame()
        .expect("capture_frame must return Some for flipped RGBA frame");
    assert_eq!((flipped.width, flipped.height), (4, 2));
    assert_eq!(pixel_at(&flipped, 0, 0), colors[0][3], "FlipH TL = src TR");
    assert_eq!(pixel_at(&flipped, 3, 0), colors[0][0], "FlipH TR = src TL");
    assert_eq!(pixel_at(&flipped, 0, 1), colors[1][3], "FlipH BL = src BR");
    assert_eq!(pixel_at(&flipped, 3, 1), colors[1][0], "FlipH BR = src BL");

    // 3. Video adjustments (brightness boost) are reflected in RGBA capture_frame
    viewport.set_video_adjustments(
        &ctx,
        VideoColorAdjustments {
            enabled: true,
            brightness: 0.25,
            ..Default::default()
        },
    );
    let brightened = viewport
        .capture_frame()
        .expect("capture_frame must return Some with brightness adjustment");
    assert!(
        pixel_at(&brightened, 2, 1)[0] > colors[1][2][0] + 40,
        "Brightness adjustment must be applied to RGBA capture_frame"
    );

    // 4. Planar path also swaps dimensions on 90° rotation
    let mut planar = VideoFramePlanar::new(
        4,
        2,
        200,
        2,
        PlanarPixelFormat::Yuv420p8,
        VideoColorimetry::default(),
    );
    fill_planar_solid(&mut planar, 128, 128, 128);
    viewport.upload_planar_frame(Arc::new(planar));
    viewport.set_video_adjustments(
        &ctx,
        VideoColorAdjustments {
            user_rotation_degrees: 90,
            ..Default::default()
        },
    );
    let planar_rot = viewport
        .capture_frame()
        .expect("capture_frame must return Some for planar frame");
    assert_eq!((planar_rot.width, planar_rot.height), (2, 4));
}
