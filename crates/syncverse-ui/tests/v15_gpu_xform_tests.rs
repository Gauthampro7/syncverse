//! Integration tests for Syncverse v1.5.0 GPU Video Geometry Transforms
//! (Mirror Flip H/V, Live 0/90/180/270° User Rotation) & Single-Pass GPU Spatial Deinterlacing.
//!
//! Validates:
//! 1. `VideoDeinterlaceMode` defaults, `ALL`, `label()`, `is_enabled()`, and shader discriminants.
//! 2. `VideoColorAdjustments` `rotate_cw_90()`, `normalized_rotation()`, `effective_rotation()`,
//!    `is_identity()`, and `reset()` across color, geometry, and deinterlacing fields.
//! 3. `VideoShaderUniforms` 16-byte WGSL std140 alignment (96 bytes), little-endian serialization,
//!    bit/lane packing for `flip_h`, `flip_v`, `deinterlace`, and additive `frame_rot + user_rot`.
//! 4. UV transform composition (`transform_uv_coords`, `transformed_quad_uvs`) matching WGSL.
//! 5. Single-pass 3-tap adaptive spatial bob/weave anti-combing math & CPU fallback parity.
//! 6. Live `wgpu`/Naga WGSL shader + pipeline compilation when a GPU/software adapter is present.
//! 7. Headless `GpuVideoPresenter` CPU fallback rotated/flipped UV meshes & cache invalidation,
//!    plus `wgpu` PaintCallback emission with zero CPU fallback conversion.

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
    bob_spatial_comb_weight, bob_spatial_deinterlace_sample, comb_energy_3tap,
    convert_planar_frame_cpu, sdr_bt709_colorimetry, transform_uv_coords, transformed_quad_uvs,
    GpuVideoPresenter, GpuVideoResources, ToneMapOperator, VideoShaderUniforms, GPU_VIDEO_WGSL,
    SHADER_DEINTERLACE_BOB_SPATIAL, SHADER_DEINTERLACE_OFF, SHADER_DEINTERLACE_SHIFT,
    SHADER_FLAG_FLIP_HORIZONTAL, SHADER_FLAG_FLIP_VERTICAL, SHADER_PIXEL_FORMAT_I420,
    SHADER_PIXEL_FORMAT_NV12, SHADER_PIXEL_FORMAT_P010LE, SHADER_PIXEL_FORMAT_P010LE_NATIVE16,
    SHADER_RANGE_FULL, SHADER_RANGE_LIMITED,
};
use syncverse_ui::gui::video_effects::{VideoColorAdjustments, VideoDeinterlaceMode};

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
fn test_deinterlace_mode_and_adjustments_rotation_flip_identity_reset() {
    assert_eq!(VideoDeinterlaceMode::default(), VideoDeinterlaceMode::Off);
    assert_eq!(
        VideoDeinterlaceMode::ALL,
        [VideoDeinterlaceMode::Off, VideoDeinterlaceMode::BobSpatial]
    );
    assert!(!VideoDeinterlaceMode::Off.is_enabled());
    assert!(VideoDeinterlaceMode::BobSpatial.is_enabled());
    assert!(!VideoDeinterlaceMode::Off.label().is_empty());
    assert!(!VideoDeinterlaceMode::BobSpatial.label().is_empty());
    assert_ne!(
        VideoDeinterlaceMode::Off.label(),
        VideoDeinterlaceMode::BobSpatial.label()
    );
    assert_eq!(
        VideoDeinterlaceMode::Off.as_shader_u32(),
        SHADER_DEINTERLACE_OFF
    );
    assert_eq!(
        VideoDeinterlaceMode::BobSpatial.as_shader_u32(),
        SHADER_DEINTERLACE_BOB_SPATIAL
    );

    // Defaults are neutral identity
    let mut adj = VideoColorAdjustments::default();
    assert!(!adj.flip_horizontal);
    assert!(!adj.flip_vertical);
    assert_eq!(adj.user_rotation_degrees, 0);
    assert_eq!(adj.normalized_rotation(), 0);
    assert_eq!(adj.deinterlace, VideoDeinterlaceMode::Off);
    assert!(adj.is_identity());

    // rotate_cw_90 cycles 0 -> 90 -> 180 -> 270 -> 0
    adj.rotate_cw_90();
    assert_eq!(adj.user_rotation_degrees, 90);
    assert_eq!(adj.normalized_rotation(), 90);
    assert!(!adj.is_identity());

    adj.rotate_cw_90();
    assert_eq!(adj.user_rotation_degrees, 180);
    assert!(!adj.is_identity());

    adj.rotate_cw_90();
    assert_eq!(adj.user_rotation_degrees, 270);
    assert!(!adj.is_identity());

    adj.rotate_cw_90();
    assert_eq!(adj.user_rotation_degrees, 0);
    assert!(adj.is_identity());

    // Arbitrary degree inputs normalize mod 360 to cardinal quadrants
    for (raw, expected) in [
        (0u16, 0u16),
        (44, 0),
        (45, 90),
        (90, 90),
        (135, 180),
        (180, 180),
        (225, 270),
        (270, 270),
        (315, 0),
        (360, 0),
        (450, 90),
        (630, 270),
        (720, 0),
    ] {
        adj.user_rotation_degrees = raw;
        assert_eq!(
            adj.normalized_rotation(),
            expected,
            "raw={raw} should normalize to {expected}"
        );
    }

    // effective_rotation combines container + user rotation modulo 360
    adj.user_rotation_degrees = 90;
    assert_eq!(adj.effective_rotation(0), 90);
    assert_eq!(adj.effective_rotation(90), 180);
    assert_eq!(adj.effective_rotation(180), 270);
    assert_eq!(adj.effective_rotation(270), 0);
    assert_eq!(adj.effective_rotation(360), 90);

    adj.user_rotation_degrees = 270;
    assert_eq!(adj.effective_rotation(90), 0);
    assert_eq!(adj.effective_rotation(180), 90);
    assert_eq!(adj.effective_rotation(270), 180);

    // Flip H, Flip V, and Deinterlace each mark is_identity() == false even with color enabled=false
    adj.reset();
    assert!(adj.is_identity());

    adj.flip_horizontal = true;
    assert!(!adj.is_identity());
    adj.reset();
    assert!(!adj.flip_horizontal);
    assert!(adj.is_identity());

    adj.flip_vertical = true;
    assert!(!adj.is_identity());
    adj.reset();
    assert!(!adj.flip_vertical);
    assert!(adj.is_identity());

    adj.deinterlace = VideoDeinterlaceMode::BobSpatial;
    assert!(!adj.is_identity());
    adj.reset();
    assert_eq!(adj.deinterlace, VideoDeinterlaceMode::Off);
    assert!(adj.is_identity());
}

#[test]
fn test_uniforms_alignment_bit_packing_and_additive_rotation() {
    // 16-byte WGSL std140 uniform buffer alignment invariant preserved at 144 bytes
    assert_eq!(std::mem::size_of::<VideoShaderUniforms>(), VideoShaderUniforms::SIZE_BYTES);
    assert_eq!(std::mem::size_of::<VideoShaderUniforms>() % 16, 0);
    assert_eq!(VideoShaderUniforms::SIZE_BYTES, 144);

    let full_range_color = VideoColorimetry {
        color_space: VideoColorSpace::Bt709,
        color_range: VideoColorRange::Full,
        transfer: VideoTransferFunction::Sdr,
        primaries: VideoColorPrimaries::Bt709,
        bit_depth: 8,
        max_cll_nits: None,
        mastering_max_nits: None,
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
        full_range_color,
    );
    let p010 = VideoFramePlanar::new(
        1920,
        1080,
        66,
        1,
        PlanarPixelFormat::P010Le,
        sdr_bt709_colorimetry(),
    );

    // 1. Default adjustments pack zero flip/deinterlace flags and preserve container rotation
    let default_adj = VideoColorAdjustments::default();
    let u0 = VideoShaderUniforms::from_frame_with_rotation(
        &i420,
        &default_adj,
        ToneMapOperator::None,
        false,
        90,
    );
    assert_eq!(u0.color_params[0], SHADER_PIXEL_FORMAT_I420);
    assert_eq!(u0.color_params[2] & 0xFF, SHADER_RANGE_LIMITED);
    assert_eq!(u0.rotation_degrees(), 90);
    assert!(!u0.flip_horizontal());
    assert!(!u0.flip_vertical());
    assert_eq!(u0.deinterlace_mode(), VideoDeinterlaceMode::Off);

    // 2. Flip H, Flip V, BobSpatial, and additive rotation pack cleanly even when color `enabled: false`
    let xform_adj = VideoColorAdjustments {
        enabled: false,
        flip_horizontal: true,
        flip_vertical: true,
        user_rotation_degrees: 180,
        deinterlace: VideoDeinterlaceMode::BobSpatial,
        ..Default::default()
    };
    let u_nv12 = VideoShaderUniforms::from_frame_with_rotation(
        &nv12,
        &xform_adj,
        ToneMapOperator::None,
        true,
        90, // container 90° + user 180° = 270°
    );
    assert_eq!(u_nv12.color_params[0], SHADER_PIXEL_FORMAT_NV12);
    assert_eq!(u_nv12.color_params[2] & 0xFF, SHADER_RANGE_FULL);
    assert_eq!(u_nv12.rotation_degrees(), 270);
    assert!(u_nv12.flip_horizontal());
    assert!(u_nv12.flip_vertical());
    assert_eq!(u_nv12.deinterlace_mode(), VideoDeinterlaceMode::BobSpatial);

    // Verify exact little-endian serialized word for color_params[2] (bytes 8..12)
    let bytes = u_nv12.to_bytes();
    assert_eq!(bytes.len(), VideoShaderUniforms::SIZE_BYTES);
    let packed_z = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let expected_z = SHADER_RANGE_FULL
        | (3u32 << 8)
        | SHADER_FLAG_FLIP_HORIZONTAL
        | SHADER_FLAG_FLIP_VERTICAL
        | (SHADER_DEINTERLACE_BOB_SPATIAL << SHADER_DEINTERLACE_SHIFT);
    assert_eq!(packed_z, expected_z);

    // Color sliders remain bypassed when `enabled == false`
    assert_eq!(u_nv12.adjustments, [0.0, 1.0, 1.0, 1.0]);
    assert_eq!(u_nv12.post_params, [0.0, 0.0, 0.0, 0.0]);

    // 3. Exhaustive additive rotation wraparound checks (frame_rot + user_rot) % 360
    for frame_rot in [-90, 0, 90, 180, 270] {
        for user_rot in [0u16, 90, 180, 270] {
            let adj = VideoColorAdjustments {
                user_rotation_degrees: user_rot,
                ..Default::default()
            };
            let u = VideoShaderUniforms::from_frame_with_rotation(
                &p010,
                &adj,
                ToneMapOperator::Bt2390,
                false,
                frame_rot,
            )
            .with_native_p010(true);
            assert_eq!(u.color_params[0], SHADER_PIXEL_FORMAT_P010LE_NATIVE16);
            let expected = (frame_rot.rem_euclid(360) + i32::from(user_rot)) % 360;
            assert_eq!(
                u.rotation_degrees(),
                expected,
                "frame_rot={frame_rot} + user_rot={user_rot} should yield {expected}"
            );
        }
    }

    // 4. Independent flip_h vs flip_v bit isolation
    let only_h = VideoColorAdjustments {
        flip_horizontal: true,
        ..Default::default()
    };
    let u_h = VideoShaderUniforms::from_frame(&i420, &only_h, ToneMapOperator::None, false);
    assert!(u_h.flip_horizontal());
    assert!(!u_h.flip_vertical());
    assert_eq!(u_h.deinterlace_mode(), VideoDeinterlaceMode::Off);
    assert_eq!(u_h.rotation_degrees(), 0);

    let only_v = VideoColorAdjustments {
        flip_vertical: true,
        ..Default::default()
    };
    let u_v = VideoShaderUniforms::from_frame(&p010, &only_v, ToneMapOperator::None, false);
    assert_eq!(u_v.color_params[0], SHADER_PIXEL_FORMAT_P010LE);
    assert!(!u_v.flip_horizontal());
    assert!(u_v.flip_vertical());
    assert_eq!(u_v.deinterlace_mode(), VideoDeinterlaceMode::Off);
}

#[test]
fn test_uv_flip_and_rotation_composition_algebra() {
    // 1. Horizontal flip at 0° swaps left/right corners
    assert_eq!(
        transformed_quad_uvs(0, true, false),
        [
            egui::pos2(1.0, 0.0), // TL -> TR
            egui::pos2(0.0, 0.0), // TR -> TL
            egui::pos2(0.0, 1.0), // BR -> BL
            egui::pos2(1.0, 1.0), // BL -> BR
        ]
    );

    // 2. Vertical flip at 0° swaps top/bottom corners
    assert_eq!(
        transformed_quad_uvs(0, false, true),
        [
            egui::pos2(0.0, 1.0), // TL -> BL
            egui::pos2(1.0, 1.0), // TR -> BR
            egui::pos2(1.0, 0.0), // BR -> TR
            egui::pos2(0.0, 0.0), // BL -> TL
        ]
    );

    // 3. Both H + V flip at 0° is identical to 180° rotation
    assert_eq!(
        transformed_quad_uvs(0, true, true),
        transformed_quad_uvs(180, false, false)
    );

    // 4. Horizontal flip on a 90° CW rotated video mirrors left-to-right on screen
    // (screen TL=(0,0) -> flipped (1,0) -> rot90 (0,0), which was screen TR before flipping)
    let rot90 = transformed_quad_uvs(90, false, false);
    let rot90_fliph = transformed_quad_uvs(90, true, false);
    assert_eq!(rot90_fliph[0], rot90[1]); // new TL == old TR
    assert_eq!(rot90_fliph[1], rot90[0]); // new TR == old TL
    assert_eq!(rot90_fliph[2], rot90[3]); // new BR == old BL
    assert_eq!(rot90_fliph[3], rot90[2]); // new BL == old BR

    // 5. Vertical flip on a 90° CW rotated video mirrors top-to-bottom on screen
    let rot90_flipv = transformed_quad_uvs(90, false, true);
    assert_eq!(rot90_flipv[0], rot90[3]); // new TL == old BL
    assert_eq!(rot90_flipv[1], rot90[2]); // new TR == old BR
    assert_eq!(rot90_flipv[2], rot90[1]); // new BR == old TR
    assert_eq!(rot90_flipv[3], rot90[0]); // new BL == old TL

    // 6. Flip is an involution at 0°
    let p = (0.25f32, 0.75f32);
    let once = transform_uv_coords(p.0, p.1, 0, true, true);
    let twice = transform_uv_coords(once.0, once.1, 0, true, true);
    assert!((twice.0 - p.0).abs() < 1e-6);
    assert!((twice.1 - p.1).abs() < 1e-6);
}

#[test]
fn test_bob_spatial_deinterlace_math_and_cpu_fallback_parity() {
    // 1. Progressive flat field, linear vertical ramp, and sharp horizontal step edge -> 0 comb energy
    assert_eq!(comb_energy_3tap(0.5, 0.5, 0.5), 0.0);
    assert_eq!(comb_energy_3tap(0.2, 0.4, 0.6), 0.0);
    assert_eq!(comb_energy_3tap(0.0, 0.0, 1.0), 0.0);
    assert_eq!(comb_energy_3tap(0.0, 1.0, 1.0), 0.0);

    let w_step = bob_spatial_comb_weight(0.0, 0.0, 1.0, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5);
    assert_eq!(w_step, 0.0, "Progressive step edges must stay razor-sharp");

    // 2. Combed alternating scanlines (1, 0, 1) and (0, 1, 0) produce maximum comb weight and blend to 0.5
    assert!((comb_energy_3tap(1.0, 0.0, 1.0) - 1.0).abs() < 1e-6);
    let w_comb = bob_spatial_comb_weight(1.0, 0.0, 1.0, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5);
    assert!((w_comb - 1.0).abs() < 1e-6);
    let blended = bob_spatial_deinterlace_sample(1.0, 0.0, 1.0, w_comb);
    assert!((blended - 0.5).abs() < 1e-6);

    // 3. Chroma-only interlaced combing triggers blend weight even when luma is flat
    let w_chroma = bob_spatial_comb_weight(0.5, 0.5, 0.5, 0.8, 0.2, 0.8, 0.5, 0.5, 0.5);
    assert!((w_chroma - 1.0).abs() < 1e-6);

    // 4. Synthetic combed I420 frame: alternating white (Y=235) and black (Y=16) rows
    let mut combed = VideoFramePlanar::new(
        4,
        6,
        100,
        1,
        PlanarPixelFormat::Yuv420p8,
        sdr_bt709_colorimetry(),
    );
    for y in 0..6usize {
        let luma = if y % 2 == 0 { 235u8 } else { 16u8 };
        for x in 0..4usize {
            combed.y_plane[y * combed.stride_y + x] = luma;
        }
    }
    for cy in 0..3usize {
        for cx in 0..2usize {
            combed.uv_plane[cy * combed.stride_uv + cx] = 128;
            combed.v_plane.as_mut().unwrap()[cy * combed.stride_v + cx] = 128;
        }
    }

    let off_rgba = convert_planar_frame_cpu(
        &combed,
        &VideoColorAdjustments::default(),
        ToneMapOperator::None,
    );
    let bob_adj = VideoColorAdjustments {
        deinterlace: VideoDeinterlaceMode::BobSpatial,
        ..Default::default()
    };
    let bob_rgba = convert_planar_frame_cpu(&combed, &bob_adj, ToneMapOperator::None);

    // Without deinterlacing: row 1 is pure black (~0), row 2 is pure white (~255)
    let off_row1 = off_rgba.data[off_rgba.stride];
    let off_row2 = off_rgba.data[2 * off_rgba.stride];
    assert!(off_row1 <= 2 && off_row2 >= 253);

    // With BobSpatial: alternating interior rows blend smoothly toward mid-gray (~128)
    let bob_row1 = bob_rgba.data[bob_rgba.stride];
    let bob_row2 = bob_rgba.data[2 * bob_rgba.stride];
    assert!(
        (bob_row1 as i32 - 128).abs() <= 4,
        "Expected deinterlaced row 1 ~128, got {bob_row1}"
    );
    assert!(
        (bob_row2 as i32 - 128).abs() <= 4,
        "Expected deinterlaced row 2 ~128, got {bob_row2}"
    );

    // 5. Progressive horizontal step edge frame stays bit-identical under BobSpatial
    let mut step_frame = VideoFramePlanar::new(
        4,
        6,
        200,
        1,
        PlanarPixelFormat::Yuv420p8,
        sdr_bt709_colorimetry(),
    );
    for y in 0..6usize {
        let luma = if y < 3 { 16u8 } else { 235u8 };
        for x in 0..4usize {
            step_frame.y_plane[y * step_frame.stride_y + x] = luma;
        }
    }
    for cy in 0..3usize {
        for cx in 0..2usize {
            step_frame.uv_plane[cy * step_frame.stride_uv + cx] = 128;
            step_frame.v_plane.as_mut().unwrap()[cy * step_frame.stride_v + cx] = 128;
        }
    }
    let step_off = convert_planar_frame_cpu(
        &step_frame,
        &VideoColorAdjustments::default(),
        ToneMapOperator::None,
    );
    let step_bob = convert_planar_frame_cpu(&step_frame, &bob_adj, ToneMapOperator::None);
    assert_eq!(
        step_off.data.as_slice(),
        step_bob.data.as_slice(),
        "Progressive step edge must remain untouched by BobSpatial"
    );
}

#[test]
fn test_wgsl_transform_deinterlace_and_live_wgpu_naga_compilation() {
    // Structural WGSL checks
    assert!(GPU_VIDEO_WGSL.contains("fn transform_uv("));
    assert!(GPU_VIDEO_WGSL.contains("flipped.x = 1.0 - flipped.x;"));
    assert!(GPU_VIDEO_WGSL.contains("flipped.y = 1.0 - flipped.y;"));
    assert!(GPU_VIDEO_WGSL.contains("fn sample_y_level0("));
    assert!(GPU_VIDEO_WGSL.contains("fn sample_chroma_level0("));
    assert!(GPU_VIDEO_WGSL.contains("fn comb_energy_3tap("));
    assert!(GPU_VIDEO_WGSL.contains("let deinterlace_mode = (u.color_params.z >> 12u) & 0xFu;"));
    assert!(GPU_VIDEO_WGSL.contains("if (deinterlace_mode == 1u)"));
    assert!(GPU_VIDEO_WGSL.contains("0.25 * y_up + 0.50 * y_raw + 0.25 * y_dn"));

    // Balanced braces and parentheses across WGSL source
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

    // Live wgpu / Naga compilation + RenderPipeline creation whenever a hardware or software
    // adapter (Vulkan, lavapipe, llvmpipe, DX12 WARP, Metal) is available.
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

#[test]
fn test_headless_presenter_cpu_fallback_flipped_rotated_uvs_and_wgpu_callback() {
    let mut frame = VideoFramePlanar::new(
        4,
        6,
        500,
        1,
        PlanarPixelFormat::Yuv420p8,
        sdr_bt709_colorimetry(),
    );
    for y in 0..6usize {
        let luma = if y % 2 == 0 { 235u8 } else { 16u8 };
        for x in 0..4usize {
            frame.y_plane[y * frame.stride_y + x] = luma;
        }
    }
    for cy in 0..3usize {
        for cx in 0..2usize {
            frame.uv_plane[cy * frame.stride_uv + cx] = 128;
            frame.v_plane.as_mut().unwrap()[cy * frame.stride_v + cx] = 128;
        }
    }
    let arc_frame = Arc::new(frame);
    let ctx = egui::Context::default();
    let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 180.0));

    // 1. CPU fallback path emits transformed Mesh UVs for flip H/V and additive frame+user rotation
    let mut cpu_presenter = GpuVideoPresenter::new(false);
    let cases: &[(i32, u16, bool, bool, VideoDeinterlaceMode)] = &[
        (0, 0, true, false, VideoDeinterlaceMode::Off),
        (0, 0, false, true, VideoDeinterlaceMode::Off),
        (0, 0, true, true, VideoDeinterlaceMode::BobSpatial),
        (90, 90, false, false, VideoDeinterlaceMode::Off), // combined 180°
        (90, 180, true, false, VideoDeinterlaceMode::BobSpatial), // combined 270° + flip H
        (270, 90, false, true, VideoDeinterlaceMode::Off), // combined 0° + flip V
    ];

    for &(frame_rot, user_rot, flip_h, flip_v, deinterlace) in cases {
        let adj = VideoColorAdjustments {
            flip_horizontal: flip_h,
            flip_vertical: flip_v,
            user_rotation_degrees: user_rot,
            deinterlace,
            ..Default::default()
        };
        let raw = egui::RawInput {
            screen_rect: Some(rect),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            cpu_presenter.paint_planar_rotated(ui, rect, rect, &arc_frame, adj, frame_rot);
        });
        out.textures_delta.clear();

        let expected_rot = (frame_rot.rem_euclid(360) + i32::from(user_rot)) % 360;
        let expected_uvs = transformed_quad_uvs(expected_rot, flip_h, flip_v);
        let found_mesh = out.shapes.iter().any(|cs| {
            if let egui::epaint::Shape::Mesh(ref mesh) = cs.shape {
                mesh.vertices.len() == 4
                    && mesh
                        .vertices
                        .iter()
                        .zip(expected_uvs.iter())
                        .all(|(v, &eu)| (v.uv - eu).length() < 1e-5)
            } else {
                false
            }
        });
        assert!(
            found_mesh,
            "Expected transformed Mesh UVs for frame_rot={frame_rot}, user_rot={user_rot}, flip_h={flip_h}, flip_v={flip_v}"
        );
    }
    assert!(cpu_presenter.has_fallback_texture());

    // 2. FallbackCacheKey invalidates and re-uploads texture delta when toggling deinterlace or flips
    let mut cache_presenter = GpuVideoPresenter::new(false);
    let raw1 = egui::RawInput {
        screen_rect: Some(rect),
        ..Default::default()
    };
    let mut out1 = ctx.run_ui(raw1, |ui| {
        cache_presenter.paint_planar(ui, rect, rect, &arc_frame, VideoColorAdjustments::default());
    });
    assert!(
        !out1.textures_delta.set.is_empty(),
        "First upload must produce a texture delta"
    );
    out1.textures_delta.clear();

    // Same key -> cache hit (no texture re-upload)
    let raw2 = egui::RawInput {
        screen_rect: Some(rect),
        ..Default::default()
    };
    let mut out2 = ctx.run_ui(raw2, |ui| {
        cache_presenter.paint_planar(ui, rect, rect, &arc_frame, VideoColorAdjustments::default());
    });
    assert!(
        out2.textures_delta.set.is_empty(),
        "Identical frame + adjustments must hit FallbackCacheKey"
    );
    out2.textures_delta.clear();

    // Toggling BobSpatial invalidates cache and uploads deinterlaced pixels
    let raw3 = egui::RawInput {
        screen_rect: Some(rect),
        ..Default::default()
    };
    let bob_adj = VideoColorAdjustments {
        deinterlace: VideoDeinterlaceMode::BobSpatial,
        ..Default::default()
    };
    let mut out3 = ctx.run_ui(raw3, |ui| {
        cache_presenter.paint_planar(ui, rect, rect, &arc_frame, bob_adj);
    });
    assert!(
        !out3.textures_delta.set.is_empty(),
        "Enabling BobSpatial must invalidate FallbackCacheKey"
    );
    out3.textures_delta.clear();

    // Toggling flip_horizontal invalidates FallbackCacheKey as well
    let raw4 = egui::RawInput {
        screen_rect: Some(rect),
        ..Default::default()
    };
    let flip_adj = VideoColorAdjustments {
        flip_horizontal: true,
        ..bob_adj
    };
    let mut out4 = ctx.run_ui(raw4, |ui| {
        cache_presenter.paint_planar(ui, rect, rect, &arc_frame, flip_adj);
    });
    assert!(
        !out4.textures_delta.set.is_empty(),
        "Toggling flip_horizontal must invalidate FallbackCacheKey"
    );
    out4.textures_delta.clear();

    // 3. wgpu mode emits PaintCallback with zero CPU fallback texture allocation
    let mut gpu_presenter = GpuVideoPresenter::new(true);
    let raw_gpu = egui::RawInput {
        screen_rect: Some(rect),
        ..Default::default()
    };
    let mut out_gpu = ctx.run_ui(raw_gpu, |ui| {
        gpu_presenter.paint_planar_rotated(ui, rect, rect, &arc_frame, flip_adj, 90);
    });
    out_gpu.textures_delta.clear();
    assert!(!gpu_presenter.has_fallback_texture());
    assert!(
        out_gpu
            .shapes
            .iter()
            .any(|cs| matches!(cs.shape, egui::epaint::Shape::Callback(_))),
        "wgpu mode must emit PaintCallback for geometry/deinterlace transforms"
    );
}
