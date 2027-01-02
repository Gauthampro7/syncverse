//! v2.1.0 Track 3 (`v21-gpu-sub`) integration tests covering:
//! - [P0-6] GPU plane texture upload skip on identical `frame_seq` & uniform deduplication
//! - [P0-7] Plain SRT/VTT & secondary subtitle outlines using `override_text_color`
//! - [P0-8] Multi-rect bitmap subtitle rendering with 4-slot LRU texture ring
//! - [P1-5] ITU-R BT.2100 Table 5 HLG OOTF system gamma (`0.75` -> 203 nits, `0.50` -> 50.7 nits)
//! - [U4] ACES tone-mapping, `sdr_white_nits`, primaries-aware gamut mapping (BT.2020 & Display-P3),
//!   8-entry static `Galley` cache (60x render = 1 layout), and `\bord`/`\shad`/`\3c`/`\s` ASS tags.

use std::sync::Arc;

use egui::{pos2, vec2, Color32, Context, Pos2, Rect, Shape};
use syncverse_codecs::{
    PlanarPixelFormat, VideoColorPrimaries, VideoColorRange, VideoColorSpace, VideoColorimetry,
    VideoFramePlanar, VideoTransferFunction,
};
use syncverse_demux::subtitles::style::parse_ass_styled_text;
use syncverse_ui::event::SubtitleBitmapCue;
use syncverse_ui::gui::gpu_video::{
    bt2020_to_bt709_linear, convert_planar_frame_cpu_with_options, display_p3_to_bt709_linear,
    hlg_ootf_to_nits, tonemap_aces, GpuUploadSkipTracker, GpuVideoPresenter, PlaneTextureKey,
    ToneMapOperator, VideoShaderUniforms, DEFAULT_SDR_WHITE_NITS, GPU_VIDEO_WGSL,
    SHADER_PRIMARIES_BT2020, SHADER_PRIMARIES_BT709, SHADER_PRIMARIES_DISPLAY_P3,
};
use syncverse_ui::gui::subtitle_overlay::{
    SubtitleCue, SubtitleOverlay, SubtitleOverlayConfig, SubtitlePreset, SubtitleStyleSpan,
};
use syncverse_ui::gui::video_effects::VideoColorAdjustments;
use syncverse_ui::gui::viewport::VideoViewport;

fn make_solid_i420(
    width: u32,
    height: u32,
    pts_ms: u64,
    y_val: u8,
    u_val: u8,
    v_val: u8,
    colorimetry: VideoColorimetry,
) -> VideoFramePlanar {
    let mut frame = VideoFramePlanar::new(
        width,
        height,
        pts_ms,
        1,
        PlanarPixelFormat::Yuv420p8,
        colorimetry,
    );
    for row in 0..height as usize {
        for col in 0..width as usize {
            frame.y_plane[row * frame.stride_y + col] = y_val;
        }
    }
    let ch = height.div_ceil(2) as usize;
    let cw = width.div_ceil(2) as usize;
    for row in 0..ch {
        for col in 0..cw {
            frame.uv_plane[row * frame.stride_uv + col] = u_val;
            if let Some(ref mut vp) = frame.v_plane {
                vp[row * frame.stride_v + col] = v_val;
            }
        }
    }
    frame
}

fn make_solid_p010(
    width: u32,
    height: u32,
    pts_ms: u64,
    y10: u16,
    u10: u16,
    v10: u16,
    colorimetry: VideoColorimetry,
) -> VideoFramePlanar {
    let mut frame = VideoFramePlanar::new(
        width,
        height,
        pts_ms,
        1,
        PlanarPixelFormat::P010Le,
        colorimetry,
    );
    let y_word = (y10 << 6).to_le_bytes();
    let u_word = (u10 << 6).to_le_bytes();
    let v_word = (v10 << 6).to_le_bytes();
    for row in 0..height as usize {
        for col in 0..width as usize {
            let idx = row * frame.stride_y + col * 2;
            frame.y_plane[idx] = y_word[0];
            frame.y_plane[idx + 1] = y_word[1];
        }
    }
    let ch = height.div_ceil(2) as usize;
    let cw = width.div_ceil(2) as usize;
    for row in 0..ch {
        for col in 0..cw {
            let idx = row * frame.stride_uv + col * 4;
            frame.uv_plane[idx] = u_word[0];
            frame.uv_plane[idx + 1] = u_word[1];
            frame.uv_plane[idx + 2] = v_word[0];
            frame.uv_plane[idx + 3] = v_word[1];
        }
    }
    frame
}

fn run_ui_frame(ctx: &Context, f: impl FnMut(&mut egui::Ui)) -> Vec<egui::epaint::ClippedShape> {
    let mut out = ctx.run_ui(egui::RawInput::default(), f);
    out.textures_delta.clear();
    out.shapes
}

fn make_bitmap_cue(x: u32, y: u32, w: u32, h: u32, rgba_color: [u8; 4]) -> SubtitleBitmapCue {
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..(w * h) {
        data.extend_from_slice(&rgba_color);
    }
    SubtitleBitmapCue {
        start_ms: 0,
        end_ms: 5_000,
        x,
        y,
        width: w,
        height: h,
        canvas_width: 1920,
        canvas_height: 1080,
        rgba: Arc::from(data),
    }
}

#[test]
fn test_p0_6_gpu_upload_skip_identical_frame_seq_and_viewport_seq() {
    let mut tracker = GpuUploadSkipTracker::new();
    let key = PlaneTextureKey {
        width: 1920,
        height: 1080,
        format: PlanarPixelFormat::Nv12,
    };
    let u1 = [1u8; VideoShaderUniforms::SIZE_BYTES];
    let u2 = [2u8; VideoShaderUniforms::SIZE_BYTES];

    // First presentation of frame_seq=1 allocates textures and uploads planes + uniforms.
    let (realloc, planes, uniforms) = tracker.plan_upload(1, key, &u1);
    assert!(realloc);
    assert!(planes);
    assert!(uniforms);
    assert_eq!(tracker.plane_upload_count(), 1);
    assert_eq!(tracker.uniform_upload_count(), 1);
    assert_eq!(tracker.last_uploaded_frame_seq(), Some(1));

    // 60 repeated UI repaints of the identical frame_seq perform 0 plane uploads and 0 uniform uploads.
    for _ in 0..60 {
        let (realloc, planes, uniforms) = tracker.plan_upload(1, key, &u1);
        assert!(!realloc);
        assert!(!planes);
        assert!(!uniforms);
    }
    assert_eq!(tracker.plane_upload_count(), 1);
    assert_eq!(tracker.uniform_upload_count(), 1);

    // Uniform-only change (e.g., slider drag while paused) uploads uniforms only, skipping planes.
    let (realloc, planes, uniforms) = tracker.plan_upload(1, key, &u2);
    assert!(!realloc);
    assert!(!planes);
    assert!(uniforms);
    assert_eq!(tracker.plane_upload_count(), 1);
    assert_eq!(tracker.uniform_upload_count(), 2);

    // New frame_seq triggers a plane upload without reallocating textures.
    let (realloc, planes, uniforms) = tracker.plan_upload(2, key, &u2);
    assert!(!realloc);
    assert!(planes);
    assert!(!uniforms);
    assert_eq!(tracker.plane_upload_count(), 2);
    assert_eq!(tracker.uniform_upload_count(), 2);

    // Resolution change triggers reallocation and plane upload even with same frame_seq.
    let key_4k = PlaneTextureKey {
        width: 3840,
        height: 2160,
        format: PlanarPixelFormat::Nv12,
    };
    let (realloc, planes, _) = tracker.plan_upload(2, key_4k, &u2);
    assert!(realloc);
    assert!(planes);
    assert_eq!(tracker.plane_upload_count(), 3);

    // VideoViewport increments frame_seq strictly on new planar frame uploads.
    let mut vp = VideoViewport::new();
    let seq0 = vp.frame_seq();
    let f1 = make_solid_i420(16, 16, 100, 128, 128, 128, VideoColorimetry::default());
    vp.upload_planar_frame(f1);
    assert_eq!(vp.frame_seq(), seq0 + 1);
    // Re-uploading the exact same (pts_ms, generation) is deduplicated.
    let f1_dup = make_solid_i420(16, 16, 100, 128, 128, 128, VideoColorimetry::default());
    vp.upload_planar_frame(f1_dup);
    assert_eq!(vp.frame_seq(), seq0 + 1);
    // Next frame advances frame_seq.
    let f2 = make_solid_i420(16, 16, 133, 128, 128, 128, VideoColorimetry::default());
    vp.upload_planar_frame(f2);
    assert_eq!(vp.frame_seq(), seq0 + 2);
}

#[test]
fn test_p0_7_classic_yellow_and_secondary_outlines_use_override_text_color() {
    let ctx = Context::default();
    let config = SubtitleOverlayConfig::from_preset(SubtitlePreset::ClassicYellow);
    let expected_shadow = config.text_shadow_color;
    assert_ne!(expected_shadow, config.text_color);
    let overlay = SubtitleOverlay::with_config(config);
    let video_rect = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));

    let shapes = run_ui_frame(&ctx, |ui| {
        let r = overlay.render_with_painter(ui.painter(), video_rect, "Plain SRT Line");
        assert!(r.is_some());

        let sec = SubtitleCue::new(0, 5_000, "Secondary Track Line");
        let sec_r = overlay.render_secondary_with_painter_avoiding(
            ui.painter(),
            video_rect,
            &[&sec],
            1_000,
            None,
        );
        assert!(sec_r.is_some());
    });

    let mut plain_outline_overrides = 0usize;
    let mut secondary_outline_overrides = 0usize;
    for clipped in &shapes {
        if let Shape::Text(ts) = &clipped.shape {
            let text = ts.galley.text();
            if text == "Plain SRT Line" && ts.override_text_color == Some(expected_shadow) {
                plain_outline_overrides += 1;
            }
            if text == "Secondary Track Line" && ts.override_text_color == Some(expected_shadow) {
                secondary_outline_overrides += 1;
            }
        }
    }

    assert_eq!(
        plain_outline_overrides, 5,
        "all 5 plain SRT/VTT outline taps must use override_text_color = shadow"
    );
    assert_eq!(
        secondary_outline_overrides, 5,
        "all 5 secondary subtitle outline taps must use override_text_color = shadow"
    );
}

#[test]
fn test_p0_8_multi_rect_bitmap_rendering_and_4_slot_lru_ring() {
    let ctx = Context::default();
    let mut overlay = SubtitleOverlay::new();
    let video_rect = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));

    let bmp_top = make_bitmap_cue(100, 60, 320, 64, [255, 255, 255, 255]);
    let bmp_bottom = make_bitmap_cue(640, 900, 480, 80, [255, 224, 64, 255]);

    let mut rects_frame1 = Vec::new();
    let _ = run_ui_frame(&ctx, |ui| {
        let active = [(101u64, &bmp_top), (102u64, &bmp_bottom)];
        rects_frame1 = overlay.render_bitmaps(ui.ctx(), ui.painter(), video_rect, &active);
    });

    assert_eq!(rects_frame1.len(), 2, "both simultaneous bitmap rects must render");
    assert!(
        !rects_frame1[0].intersects(rects_frame1[1]),
        "top and bottom PGS bitmap rects must render into distinct screen rects"
    );
    assert_eq!(overlay.bitmap_cache_len(), 2);
    assert_eq!(overlay.bitmap_upload_count(), 2);

    // 10 repeated frames with the same 2 active bitmaps must perform 0 new texture uploads.
    for _ in 0..10 {
        let _ = run_ui_frame(&ctx, |ui| {
            let active = [(101u64, &bmp_top), (102u64, &bmp_bottom)];
            let rects = overlay.render_bitmaps(ui.ctx(), ui.painter(), video_rect, &active);
            assert_eq!(rects.len(), 2);
        });
    }
    assert_eq!(
        overlay.bitmap_upload_count(),
        2,
        "cached 4-slot ring must eliminate per-frame re-uploads for simultaneous bitmaps"
    );

    // Adding 3 more unique bitmaps caps the LRU ring at 4 slots.
    let b3 = make_bitmap_cue(20, 20, 64, 32, [255, 0, 0, 255]);
    let b4 = make_bitmap_cue(120, 20, 64, 32, [0, 255, 0, 255]);
    let b5 = make_bitmap_cue(220, 20, 64, 32, [0, 0, 255, 255]);
    let _ = run_ui_frame(&ctx, |ui| {
        let active = [(103u64, &b3), (104u64, &b4), (105u64, &b5)];
        let rects = overlay.render_bitmaps(ui.ctx(), ui.painter(), video_rect, &active);
        assert_eq!(rects.len(), 3);
    });
    assert_eq!(overlay.bitmap_cache_len(), 4);
    assert_eq!(overlay.bitmap_upload_count(), 5);
}

#[test]
fn test_p1_5_bt2100_hlg_ootf_exact_targets_and_wgsl_parity() {
    // BT.2100 Table 5 at L_W = 1000 nits (gamma = 1.2):
    // E' = 0.75 -> ~203.0 nits (±1.0)
    // E' = 0.50 -> ~50.7 nits (±0.5)
    let nits_75 = hlg_ootf_to_nits([0.75, 0.75, 0.75], 1000.0);
    assert!(
        (nits_75[0] - 203.0).abs() <= 1.0,
        "HLG 0.75 @ 1000 nits must be 203.0 ± 1.0 nits, got {}",
        nits_75[0]
    );
    assert!((nits_75[0] - nits_75[1]).abs() < 1e-4 && (nits_75[1] - nits_75[2]).abs() < 1e-4);

    let nits_50 = hlg_ootf_to_nits([0.50, 0.50, 0.50], 1000.0);
    assert!(
        (nits_50[0] - 50.7).abs() <= 0.5,
        "HLG 0.50 @ 1000 nits must be 50.7 ± 0.5 nits, got {}",
        nits_50[0]
    );

    // Peak white E'=1.0 -> 1000 nits; black E'=0.0 -> 0 nits.
    let nits_100 = hlg_ootf_to_nits([1.0, 1.0, 1.0], 1000.0);
    assert!((nits_100[0] - 1000.0).abs() <= 1.0);
    let nits_0 = hlg_ootf_to_nits([0.0, 0.0, 0.0], 1000.0);
    assert!(nits_0[0].abs() < 1e-4);

    // Verify WGSL shader implements exact BT.2100 Table 5 OOTF constants.
    assert!(GPU_VIDEO_WGSL.contains("fn hlg_ootf_nits("));
    assert!(GPU_VIDEO_WGSL.contains("0.2627"));
    assert!(GPU_VIDEO_WGSL.contains("0.6780"));
    assert!(GPU_VIDEO_WGSL.contains("0.0593"));
    assert!(GPU_VIDEO_WGSL.contains("1.2 + 0.42"));

    // Verify CPU P010LE HLG conversion maps 75% signal (~203 nits) near SDR diffuse white (~255)
    // under ToneMapOperator::None with sdr_white_nits = 203.0.
    let hlg_color = VideoColorimetry {
        color_space: VideoColorSpace::Bt2020Ncl,
        color_range: VideoColorRange::Limited,
        transfer: VideoTransferFunction::Hlg,
        primaries: VideoColorPrimaries::Bt2020,
        bit_depth: 10,
        max_cll_nits: None,
        mastering_max_nits: Some(1000.0),
    };
    // Limited-range 10-bit Y for 0.75: 64 + 0.75 * 876 = 721
    let frame_75 = make_solid_p010(4, 4, 0, 721, 512, 512, hlg_color);
    let rgba_75 = convert_planar_frame_cpu_with_options(
        &frame_75,
        &VideoColorAdjustments::default(),
        ToneMapOperator::None,
        DEFAULT_SDR_WHITE_NITS,
        None,
    );
    assert!(
        rgba_75.data[0] >= 250,
        "HLG 75% @ 1000 nits should map to SDR white (~255), got {}",
        rgba_75.data[0]
    );
}

#[test]
fn test_u4_aces_monotonicity_sdr_white_and_primaries_gamut_mapping() {
    // 1. ACES Filmic monotonicity and [0, 1] bounds.
    let samples = [0.0f32, 0.05, 0.18, 0.5, 1.0, 2.0, 5.0];
    let mut prev = -1.0f32;
    for s in samples {
        let out = tonemap_aces([s, s, s]);
        assert!(
            out[0] >= 0.0 && out[0] <= 1.0,
            "ACES output out of [0, 1] for input {s}: {}",
            out[0]
        );
        assert!(
            out[0] > prev,
            "ACES must be strictly monotonic on shoulder: f({s})={} <= prev={prev}",
            out[0]
        );
        prev = out[0];
    }
    // Extreme HDR peaks saturate monotonically to 1.0.
    let peak_10 = tonemap_aces([10.0, 10.0, 10.0]);
    let peak_50 = tonemap_aces([50.0, 50.0, 50.0]);
    assert!(peak_10[0] >= prev && peak_10[0] <= 1.0);
    assert!(peak_50[0] >= peak_10[0] && peak_50[0] <= 1.0);
    assert_eq!(tonemap_aces([0.0, 0.0, 0.0]), [0.0, 0.0, 0.0]);
    assert_eq!(ToneMapOperator::Aces.as_shader_f32(), 4.0);
    assert!(GPU_VIDEO_WGSL.contains("fn tonemap_aces("));

    // 2. sdr_white_nits clamping (80..=400, default 203.0) on Presenter, Viewport, and Uniforms.
    let mut presenter = GpuVideoPresenter::new(false);
    assert_eq!(presenter.sdr_white_nits(), DEFAULT_SDR_WHITE_NITS);
    presenter.set_sdr_white_nits(50.0);
    assert_eq!(presenter.sdr_white_nits(), 80.0);
    presenter.set_sdr_white_nits(600.0);
    assert_eq!(presenter.sdr_white_nits(), 400.0);
    presenter.set_sdr_white_nits(250.0);
    assert_eq!(presenter.sdr_white_nits(), 250.0);

    let mut vp = VideoViewport::new();
    assert_eq!(vp.sdr_white_nits(), DEFAULT_SDR_WHITE_NITS);
    vp.set_sdr_white_nits(300.0);
    assert_eq!(vp.sdr_white_nits(), 300.0);
    vp.set_tonemap_operator(ToneMapOperator::Aces);
    assert_eq!(vp.tonemap_operator(), ToneMapOperator::Aces);

    // 3. Uniform size stays strictly 144 bytes with primaries tag packed into bits 16..17.
    assert_eq!(std::mem::size_of::<VideoShaderUniforms>(), 144);
    assert_eq!(VideoShaderUniforms::SIZE_BYTES, 144);
    let bt709_frame = make_solid_i420(4, 4, 0, 128, 128, 128, VideoColorimetry::default());
    let u709 = VideoShaderUniforms::from_frame(
        &bt709_frame,
        &VideoColorAdjustments::default(),
        ToneMapOperator::Aces,
        false,
    )
    .with_sdr_white_nits(300.0);
    assert_eq!(u709.primaries_tag(), SHADER_PRIMARIES_BT709);
    assert_eq!(u709.sdr_white_nits(), 300.0);

    let u_p3 = u709.with_primaries_tag(SHADER_PRIMARIES_DISPLAY_P3);
    assert_eq!(u_p3.primaries_tag(), SHADER_PRIMARIES_DISPLAY_P3);
    let u_2020 = u709.with_primaries_tag(SHADER_PRIMARIES_BT2020);
    assert_eq!(u_2020.primaries_tag(), SHADER_PRIMARIES_BT2020);

    // 4. Hue-preserving soft desaturation for BT.2020 and Display-P3 -> BT.709.
    // Neutral grays are invariant.
    let gray_2020 = bt2020_to_bt709_linear([0.5, 0.5, 0.5]);
    assert!((gray_2020[0] - 0.5).abs() < 1e-4 && (gray_2020[1] - 0.5).abs() < 1e-4);
    let gray_p3 = display_p3_to_bt709_linear([0.5, 0.5, 0.5]);
    assert!((gray_p3[0] - 0.5).abs() < 1e-4 && (gray_p3[1] - 0.5).abs() < 1e-4);

    // Saturated BT.2020 red [1, 0, 0] maps with non-negative channels and preserves luminance (~0.2627).
    let red_2020 = bt2020_to_bt709_linear([1.0, 0.0, 0.0]);
    assert!(red_2020[0] > 0.0 && red_2020[1] >= 0.0 && red_2020[2] >= 0.0);
    let luma_red_2020 = 0.2126 * red_2020[0] + 0.7152 * red_2020[1] + 0.0722 * red_2020[2];
    assert!(
        (luma_red_2020 - 0.2627).abs() < 0.01,
        "BT.2020 red soft desaturation must preserve luminance ~0.2627, got {luma_red_2020}"
    );
    // Blue channel must be lifted > 0 (hue-preserving desaturation, unlike hard clip which sets B=0).
    assert!(red_2020[2] > 0.01);

    // Saturated Display-P3 green [0, 1, 0] maps with non-negative channels and preserves P3 green luma.
    let green_p3 = display_p3_to_bt709_linear([0.0, 1.0, 0.0]);
    assert!(green_p3[0] >= 0.0 && green_p3[1] > 0.0 && green_p3[2] >= 0.0);

    // Wide-gamut SDR frame (BT.2020 SDR) differs from BT.709 SDR pass-through on saturated color.
    let sdr_709 = VideoColorimetry {
        color_space: VideoColorSpace::Bt709,
        color_range: VideoColorRange::Limited,
        transfer: VideoTransferFunction::Sdr,
        primaries: VideoColorPrimaries::Bt709,
        bit_depth: 8,
        max_cll_nits: None,
        mastering_max_nits: None,
    };
    let sdr_2020 = VideoColorimetry {
        color_space: VideoColorSpace::Bt709,
        color_range: VideoColorRange::Limited,
        transfer: VideoTransferFunction::Sdr,
        primaries: VideoColorPrimaries::Bt2020,
        bit_depth: 8,
        max_cll_nits: None,
        mastering_max_nits: None,
    };
    // Saturated reddish YCbCr pixel (Y=120, U=90, V=210)
    let f709 = make_solid_i420(4, 4, 0, 120, 90, 210, sdr_709);
    let f2020 = make_solid_i420(4, 4, 0, 120, 90, 210, sdr_2020);
    let out_709 = convert_planar_frame_cpu_with_options(
        &f709,
        &VideoColorAdjustments::default(),
        ToneMapOperator::None,
        DEFAULT_SDR_WHITE_NITS,
        None,
    );
    let out_2020 = convert_planar_frame_cpu_with_options(
        &f2020,
        &VideoColorAdjustments::default(),
        ToneMapOperator::None,
        DEFAULT_SDR_WHITE_NITS,
        None,
    );
    let out_p3 = convert_planar_frame_cpu_with_options(
        &f709,
        &VideoColorAdjustments::default(),
        ToneMapOperator::None,
        DEFAULT_SDR_WHITE_NITS,
        Some(SHADER_PRIMARIES_DISPLAY_P3),
    );
    assert_ne!(
        &out_709.data[0..3],
        &out_2020.data[0..3],
        "BT.2020 SDR must apply gamut mapping"
    );
    assert_ne!(
        &out_709.data[0..3],
        &out_p3.data[0..3],
        "Display-P3 SDR override must apply gamut mapping"
    );
}

#[test]
fn test_u4_galley_cache_60x_static_cue_equals_1_layout_and_bypasses_animated() {
    let ctx = Context::default();
    let overlay = SubtitleOverlay::new();
    let video_rect = Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0));

    let static_cue = SubtitleCue::new(0, 5_000, "Cached static subtitle").with_rich_spans(vec![
        SubtitleStyleSpan {
            text: "Cached static subtitle".to_string(),
            bold: true,
            ..Default::default()
        },
    ]);

    for _ in 0..60 {
        let _ = run_ui_frame(&ctx, |ui| {
            let r = overlay.render_cue_with_painter_at(
                ui.painter(),
                video_rect,
                &static_cue,
                1_000,
            );
            assert!(r.is_some());
        });
    }
    assert_eq!(
        overlay.galley_layout_count(),
        1,
        "60 repeated renders of a static subtitle cue must perform exactly 1 Galley layout"
    );
    assert_eq!(overlay.galley_cache_len(), 1);

    // Animated \fad cue bypasses the cache so each frame lays out with updated fade alpha.
    let fade_cue = SubtitleCue::new(0, 2_000, "Fading subtitle").with_fade_ms(Some((500, 500)));
    for t in [100i64, 250, 400] {
        let _ = run_ui_frame(&ctx, |ui| {
            let r =
                overlay.render_cue_with_painter_at(ui.painter(), video_rect, &fade_cue, t);
            assert!(r.is_some());
        });
    }
    assert_eq!(
        overlay.galley_layout_count(),
        4,
        "animated \\fad cue must bypass static Galley cache"
    );
}

#[test]
fn test_u4_ass_bord_shad_3c_strikeout_parsing_and_rendering() {
    let raw = r#"{\s1\3c&H0000FF&\bord3\shad2}Struck Red Outline{\s0\bord0\shad0}Clean"#;
    let styled = parse_ass_styled_text(raw);
    assert_eq!(styled.plain_text(), "Struck Red OutlineClean");
    assert_eq!(styled.spans.len(), 2);

    let s0 = &styled.spans[0];
    assert!(s0.strikeout);
    assert_eq!(s0.outline_color_rgba, Some([255, 0, 0, 255]));
    assert_eq!(s0.border_width, Some(3.0));
    assert_eq!(s0.shadow_depth, Some(2.0));

    let s1 = &styled.spans[1];
    assert!(!s1.strikeout);
    assert_eq!(s1.outline_color_rgba, Some([255, 0, 0, 255]));
    assert_eq!(s1.border_width, Some(0.0));
    assert_eq!(s1.shadow_depth, Some(0.0));

    // Render a cue with \s1\3c&H0000FF&\bord3\shad2 and verify custom red outline + strikeout.
    let ctx = Context::default();
    let overlay = SubtitleOverlay::new();
    let video_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 720.0));

    let single = parse_ass_styled_text(r#"{\s1\3c&H0000FF&\bord3\shad2}Styled ASS"#);
    let cue = SubtitleCue::new(0, 5_000, single.plain_text()).with_rich_spans(single.spans);

    let shapes = run_ui_frame(&ctx, |ui| {
        let r = overlay.render_cue_with_painter(ui.painter(), video_rect, &cue);
        assert!(r.is_some());
    });

    let red = Color32::from_rgba_unmultiplied(255, 0, 0, 255);
    let mut red_outline_taps = 0usize;
    let mut has_strikethrough = false;
    for clipped in &shapes {
        if let Shape::Text(ts) = &clipped.shape {
            if ts.galley.text() == "Styled ASS" {
                if ts.override_text_color == Some(red) {
                    red_outline_taps += 1;
                }
                if ts
                    .galley
                    .job
                    .sections
                    .iter()
                    .any(|sec| sec.format.strikethrough != egui::Stroke::NONE)
                {
                    has_strikethrough = true;
                }
            }
        }
    }
    assert!(
        red_outline_taps >= 5,
        "expected >=5 red outline/shadow taps for \\bord3\\shad2\\3c&H0000FF&, got {red_outline_taps}"
    );
    assert!(has_strikethrough, "\\s1 must apply strikethrough stroke to rendered Galley");

    // \bord0\shad0 must suppress outline/shadow taps completely.
    let no_outline = parse_ass_styled_text(r#"{\bord0\shad0}No Outline"#);
    let cue_clean =
        SubtitleCue::new(0, 5_000, no_outline.plain_text()).with_rich_spans(no_outline.spans);
    let clean_shapes = run_ui_frame(&ctx, |ui| {
        let r = overlay.render_cue_with_painter(ui.painter(), video_rect, &cue_clean);
        assert!(r.is_some());
    });
    let text_draws = clean_shapes
        .iter()
        .filter(|c| matches!(&c.shape, Shape::Text(ts) if ts.galley.text() == "No Outline"))
        .count();
    assert_eq!(
        text_draws, 1,
        "\\bord0\\shad0 must emit only the 1 main text draw without outline/shadow taps"
    );
}
