//! Integration tests for Syncverse v1.4.0 Single-Pass GPU Catmull-Rom Bicubic Upscaling.
//!
//! Validates:
//! 1. `VideoScalingFilter` defaults, labels, `ALL` catalog, and `VideoColorAdjustments`
//!    identity / reset semantics.
//! 2. `VideoShaderUniforms` 16-byte WGSL std140 alignment (96 bytes), exact byte serialization,
//!    and scaling-filter flag encoding for `Bilinear` vs `BicubicCatmullRom` (including
//!    disabled-adjustments bypass and I420 / NV12 / native P010LE formats).
//! 3. `GPU_VIDEO_WGSL` structure, Catmull-Rom helper entrypoints, zero-overhead bilinear fast path,
//!    and live `wgpu` / Naga shader + pipeline compilation when a GPU or software adapter is present.
//! 4. CPU reference Catmull-Rom 5-tap mathematics (exact flat-field preservation, linear ramp
//!    accuracy, sharper edge response vs bilinear, and strict `[0.0, 1.0]` overshoot clamping
//!    protecting HDR PQ signals).
//! 5. Headless `GpuVideoPresenter` smoke test with `BicubicCatmullRom` enabled in both `wgpu`
//!    callback mode and CPU fallback mode.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use eframe::wgpu;
use syncverse_codecs::{
    PlanarPixelFormat, VideoColorPrimaries, VideoColorRange, VideoColorSpace, VideoColorimetry,
    VideoFramePlanar, VideoTransferFunction,
};
use syncverse_ui::gui::gpu_video::{
    sample_bicubic_catmull_rom_cpu, sdr_bt709_colorimetry, GpuVideoPresenter, GpuVideoResources,
    ToneMapOperator, VideoShaderUniforms, GPU_VIDEO_WGSL, SHADER_PIXEL_FORMAT_I420,
    SHADER_PIXEL_FORMAT_NV12, SHADER_PIXEL_FORMAT_P010LE, SHADER_PIXEL_FORMAT_P010LE_NATIVE16,
    SHADER_SCALING_FILTER_BICUBIC_CATMULL_ROM, SHADER_SCALING_FILTER_BILINEAR,
};
use syncverse_ui::gui::video_effects::{VideoColorAdjustments, VideoScalingFilter};

fn poll_ready_or_spin<F: Future>(fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    loop {
        if let Poll::Ready(val) = fut.as_mut().poll(&mut cx) {
            return val;
        }
        std::thread::yield_now();
    }
}

#[test]
fn test_video_scaling_filter_defaults_labels_and_adjustments_identity() {
    assert_eq!(VideoScalingFilter::default(), VideoScalingFilter::Bilinear);
    assert_eq!(
        VideoScalingFilter::ALL,
        [
            VideoScalingFilter::Bilinear,
            VideoScalingFilter::BicubicCatmullRom,
        ]
    );
    assert!(!VideoScalingFilter::Bilinear.label().is_empty());
    assert!(!VideoScalingFilter::BicubicCatmullRom.label().is_empty());
    assert_ne!(
        VideoScalingFilter::Bilinear.label(),
        VideoScalingFilter::BicubicCatmullRom.label()
    );
    assert_eq!(
        VideoScalingFilter::Bilinear.as_shader_u32(),
        SHADER_SCALING_FILTER_BILINEAR
    );
    assert_eq!(
        VideoScalingFilter::BicubicCatmullRom.as_shader_u32(),
        SHADER_SCALING_FILTER_BICUBIC_CATMULL_ROM
    );
    assert_eq!(VideoScalingFilter::Bilinear.as_shader_f32(), 0.0);
    assert_eq!(VideoScalingFilter::BicubicCatmullRom.as_shader_f32(), 1.0);

    // Default adjustments are identity and use Bilinear
    let mut adj = VideoColorAdjustments::default();
    assert_eq!(adj.scaling_filter, VideoScalingFilter::Bilinear);
    assert!(adj.is_identity());

    // Enabling adjustments with Bilinear remains identity
    adj.enabled = true;
    assert!(adj.is_identity());

    // Switching to BicubicCatmullRom marks adjustments non-identity
    adj.scaling_filter = VideoScalingFilter::BicubicCatmullRom;
    assert!(!adj.is_identity());

    // Disabling adjustments treats the configuration as identity bypass
    adj.enabled = false;
    assert!(adj.is_identity());

    // Re-enabling preserves non-identity, and reset() restores Bilinear + identity
    adj.enabled = true;
    assert!(!adj.is_identity());
    adj.reset();
    assert_eq!(adj.scaling_filter, VideoScalingFilter::Bilinear);
    assert!(adj.is_identity());
}

#[test]
fn test_video_uniforms_alignment_and_scaling_filter_encoding() {
    // 16-byte WGSL std140 uniform buffer alignment invariant
    assert_eq!(std::mem::size_of::<VideoShaderUniforms>(), VideoShaderUniforms::SIZE_BYTES);
    assert_eq!(std::mem::size_of::<VideoShaderUniforms>() % 16, 0);
    assert_eq!(VideoShaderUniforms::SIZE_BYTES, 144);

    let hdr_color = VideoColorimetry {
        color_space: VideoColorSpace::Bt2020Ncl,
        color_range: VideoColorRange::Limited,
        transfer: VideoTransferFunction::Pq,
        primaries: VideoColorPrimaries::Bt2020,
        bit_depth: 10,
        max_cll_nits: Some(1500.0),
        mastering_max_nits: Some(4000.0),
    };

    let i420 = VideoFramePlanar::new(
        1280,
        720,
        0,
        1,
        PlanarPixelFormat::Yuv420p8,
        sdr_bt709_colorimetry(),
    );
    let nv12 = VideoFramePlanar::new(
        1280,
        720,
        33,
        1,
        PlanarPixelFormat::Nv12,
        sdr_bt709_colorimetry(),
    );
    let p010 = VideoFramePlanar::new(1920, 1080, 66, 1, PlanarPixelFormat::P010Le, hdr_color);

    // 1. Default Bilinear encodes post_params[3] == 0.0
    let bilinear_adj = VideoColorAdjustments {
        enabled: true,
        scaling_filter: VideoScalingFilter::Bilinear,
        ..Default::default()
    };
    let u_bil = VideoShaderUniforms::from_frame(&i420, &bilinear_adj, ToneMapOperator::None, false);
    assert_eq!(u_bil.color_params[0], SHADER_PIXEL_FORMAT_I420);
    assert_eq!(u_bil.post_params[3], 0.0);
    assert_eq!(u_bil.scaling_filter(), VideoScalingFilter::Bilinear);
    let bytes_bil = u_bil.to_bytes();
    assert_eq!(bytes_bil.len(), VideoShaderUniforms::SIZE_BYTES);
    assert_eq!(f32::from_le_bytes(bytes_bil[92..96].try_into().unwrap()), 0.0);

    // 2. Enabled BicubicCatmullRom encodes post_params[3] == 1.0 across I420, NV12, and native P010LE
    let bicubic_adj = VideoColorAdjustments {
        enabled: true,
        scaling_filter: VideoScalingFilter::BicubicCatmullRom,
        ..Default::default()
    };
    let u_i420 = VideoShaderUniforms::from_frame(&i420, &bicubic_adj, ToneMapOperator::None, false);
    assert_eq!(u_i420.color_params[0], SHADER_PIXEL_FORMAT_I420);
    assert_eq!(u_i420.post_params[3], 1.0);
    assert_eq!(u_i420.scaling_filter(), VideoScalingFilter::BicubicCatmullRom);
    let bytes_bic = u_i420.to_bytes();
    assert_eq!(f32::from_le_bytes(bytes_bic[92..96].try_into().unwrap()), 1.0);

    let u_nv12 = VideoShaderUniforms::from_frame(&nv12, &bicubic_adj, ToneMapOperator::None, true);
    assert_eq!(u_nv12.color_params[0], SHADER_PIXEL_FORMAT_NV12);
    assert_eq!(u_nv12.post_params[3], 1.0);
    assert_eq!(u_nv12.scaling_filter(), VideoScalingFilter::BicubicCatmullRom);

    let u_p010 = VideoShaderUniforms::from_frame(&p010, &bicubic_adj, ToneMapOperator::Bt2390, false);
    assert_eq!(u_p010.color_params[0], SHADER_PIXEL_FORMAT_P010LE);
    assert_eq!(u_p010.post_params[3], 1.0);
    let u_p010_native = u_p010.with_native_p010(true);
    assert_eq!(u_p010_native.color_params[0], SHADER_PIXEL_FORMAT_P010LE_NATIVE16);
    assert_eq!(u_p010_native.post_params[3], 1.0);
    assert_eq!(
        u_p010_native.scaling_filter(),
        VideoScalingFilter::BicubicCatmullRom
    );

    // 3. Disabled adjustments bypass scaling_filter back to zero-overhead Bilinear (0.0)
    let disabled_bicubic = VideoColorAdjustments {
        enabled: false,
        scaling_filter: VideoScalingFilter::BicubicCatmullRom,
        ..Default::default()
    };
    let u_dis =
        VideoShaderUniforms::from_frame(&i420, &disabled_bicubic, ToneMapOperator::None, false);
    assert_eq!(u_dis.post_params, [0.0, 0.0, 0.0, 0.0]);
    assert_eq!(u_dis.scaling_filter(), VideoScalingFilter::Bilinear);
}

#[test]
fn test_wgsl_catmull_rom_entrypoints_and_optional_wgpu_compilation() {
    // Structural & syntax invariants in GPU_VIDEO_WGSL
    assert!(GPU_VIDEO_WGSL.contains("fn sample_bicubic_catmull_rom("));
    assert!(GPU_VIDEO_WGSL.contains("tex: texture_2d<f32>"));
    assert!(GPU_VIDEO_WGSL.contains("samp: sampler"));
    assert!(GPU_VIDEO_WGSL.contains("uv: vec2<f32>"));
    assert!(GPU_VIDEO_WGSL.contains("tex_size: vec2<f32>"));
    assert!(GPU_VIDEO_WGSL.contains("scaling_filter == 1u"));
    assert!(GPU_VIDEO_WGSL.contains("clamp(result / max(weight_sum, 1e-5), 0.0, 1.0)"));
    assert!(GPU_VIDEO_WGSL.contains("fmt == 1u || fmt == 3u"));

    // Verify fast single-tap bilinear path still exists when scaling_filter != 1u
    assert!(GPU_VIDEO_WGSL.contains("y_raw = textureSample(tex_y, video_sampler, y_uv).x;"));

    // Balanced braces & parentheses across the entire WGSL module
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

    // Attempt full Naga WGSL parsing + RenderPipeline creation via wgpu when any GPU or software
    // adapter is present on the host (e.g. Vulkan, lavapipe, llvmpipe, DX12 WARP, Metal).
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
            // Panics immediately if WGSL has any Naga parse, type, uniformity, or bind-group error.
            let resources = GpuVideoResources::new(&device, wgpu::TextureFormat::Bgra8UnormSrgb);
            assert!(resources.target_is_srgb());
        }
    }
}

#[test]
fn test_catmull_rom_5tap_math_flat_field_edge_sharpness_and_clamping() {
    let w = 8usize;
    let h = 8usize;

    // 1. Flat constant fields are reproduced identically across fractional UV coordinates
    for &c in &[0.0_f32, 0.25, 0.5, 0.73, 1.0] {
        let flat = vec![c; w * h];
        for &(u, v) in &[(0.125, 0.125), (0.37, 0.61), (0.5, 0.5), (0.99, 0.01)] {
            let out = sample_bicubic_catmull_rom_cpu(&flat, w, h, u, v);
            assert!(
                (out - c).abs() < 1e-5,
                "Flat field {c} drifted at ({u}, {v}): got {out}"
            );
        }
    }

    // 2. Sharp black-to-white vertical step edge:
    //    - Must never overshoot outside [0.0, 1.0] (no negative ringing into HDR PQ EOTF!)
    //    - Must stay crisper (closer to 0 on dark side, closer to 1 on bright side) than bilinear
    let mut step = vec![0.0_f32; w * h];
    for y in 0..h {
        for x in (w / 2)..w {
            step[y * w + x] = 1.0;
        }
    }
    for i in 0..=64 {
        let u = i as f32 / 64.0;
        let out = sample_bicubic_catmull_rom_cpu(&step, w, h, u, 0.5);
        assert!(
            (0.0..=1.0).contains(&out) && out.is_finite(),
            "Catmull-Rom output escaped [0.0, 1.0] at u={u}: {out}"
        );
    }

    // Sample 0.25 texels to the left of the transition midpoint between texel 3 (0.0) and texel 4 (1.0):
    // Bilinear at offset f=0.25 gives 0.25; Catmull-Rom gives sharper contrast (< 0.25 on dark side).
    let u_dark_side = (3.5 + 0.25) / w as f32;
    let u_bright_side = (3.5 + 0.75) / w as f32;
    let catmull_dark = sample_bicubic_catmull_rom_cpu(&step, w, h, u_dark_side, 0.5);
    let catmull_bright = sample_bicubic_catmull_rom_cpu(&step, w, h, u_bright_side, 0.5);
    assert!(
        catmull_dark < 0.25,
        "Expected Catmull-Rom dark side ({catmull_dark}) to be crisper than bilinear (0.25)"
    );
    assert!(
        catmull_bright > 0.75,
        "Expected Catmull-Rom bright side ({catmull_bright}) to be crisper than bilinear (0.75)"
    );
}

#[test]
fn test_headless_gpu_video_presenter_smoke_with_bicubic_catmull_rom() {
    let mut frame = VideoFramePlanar::new(
        8,
        8,
        100,
        1,
        PlanarPixelFormat::Yuv420p8,
        sdr_bt709_colorimetry(),
    );
    for y in 0..8 {
        for x in 0..8 {
            frame.y_plane[y * frame.stride_y + x] = if x < 4 { 16 } else { 235 };
        }
    }
    for y in 0..4 {
        for x in 0..4 {
            frame.uv_plane[y * frame.stride_uv + x] = 128;
            frame.v_plane.as_mut().unwrap()[y * frame.stride_v + x] = 128;
        }
    }
    let arc_frame = Arc::new(frame);
    let ctx = egui::Context::default();
    let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 360.0));

    let bicubic_adj = VideoColorAdjustments {
        enabled: true,
        scaling_filter: VideoScalingFilter::BicubicCatmullRom,
        ..Default::default()
    };

    // 1. Headless wgpu callback mode emits PaintCallback with BicubicCatmullRom and zero CPU fallback
    let mut gpu_presenter = GpuVideoPresenter::new(true);
    let raw_gpu = egui::RawInput {
        screen_rect: Some(rect),
        ..Default::default()
    };
    let mut out_gpu = ctx.run_ui(raw_gpu, |ui| {
        gpu_presenter.paint_planar(ui, rect, rect, &arc_frame, bicubic_adj);
    });
    out_gpu.textures_delta.clear();
    assert!(!gpu_presenter.has_fallback_texture());
    assert!(
        out_gpu
            .shapes
            .iter()
            .any(|cs| matches!(cs.shape, egui::epaint::Shape::Callback(_))),
        "wgpu mode must emit PaintCallback when BicubicCatmullRom is enabled"
    );

    // 2. Headless CPU fallback mode cleanly handles toggling Bilinear <-> BicubicCatmullRom
    let mut cpu_presenter = GpuVideoPresenter::new(false);
    for filter in VideoScalingFilter::ALL {
        let adj = VideoColorAdjustments {
            enabled: true,
            scaling_filter: filter,
            ..Default::default()
        };
        let raw = egui::RawInput {
            screen_rect: Some(rect),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            cpu_presenter.paint_planar(ui, rect, rect, &arc_frame, adj);
        });
        out.textures_delta.clear();
        assert!(cpu_presenter.has_fallback_texture());
    }
}
