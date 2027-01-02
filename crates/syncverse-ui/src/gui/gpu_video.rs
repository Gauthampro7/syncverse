//! Hardware-accelerated `wgpu` planar YUV/NV12/P010LE video rendering pipeline with
//! ITU-R BT.601/BT.709/BT.2020 matrices, PQ/HLG HDR-to-SDR tone-mapping, GPU color
//! adjustments, and automatic CPU RGBA `egui::TextureHandle` fallback.

use std::num::NonZeroU64;
use std::sync::Arc;

use eframe::egui_wgpu;
use eframe::wgpu;
use egui::{Color32, ColorImage, PaintCallback, Rect, TextureHandle, TextureOptions, Ui};
use syncverse_codecs::{
    PlanarPixelFormat, VideoColorRange, VideoColorSpace, VideoColorimetry, VideoFramePlanar,
    VideoFrameRGBA, VideoTransferFunction,
};

use crate::gui::cube_lut::CubeLut3D;
use crate::gui::video_effects::{VideoColorAdjustments, VideoDeinterlaceMode, VideoScalingFilter};

/// Pixel format discriminant for 8-bit tri-planar YUV 4:2:0 (`I420`).
pub const SHADER_PIXEL_FORMAT_I420: u32 = 0;
/// Pixel format discriminant for 8-bit bi-planar `NV12`.
pub const SHADER_PIXEL_FORMAT_NV12: u32 = 1;
/// Pixel format discriminant for 10-bit MSB-aligned bi-planar `P010LE` packed in 8-bit textures.
pub const SHADER_PIXEL_FORMAT_P010LE: u32 = 2;
/// Pixel format discriminant for 10-bit MSB-aligned bi-planar `P010LE` using hardware-filtered
/// `R16Unorm` / `Rg16Unorm` textures (`wgpu::Features::TEXTURE_FORMAT_16BIT_NORM`).
pub const SHADER_PIXEL_FORMAT_P010LE_NATIVE16: u32 = 3;

/// Scaling filter discriminant for default hardware single-tap bilinear sampling.
pub const SHADER_SCALING_FILTER_BILINEAR: u32 = 0;
/// Scaling filter discriminant for 5-tap optimized bilinear-fetched Catmull-Rom bicubic sampling.
pub const SHADER_SCALING_FILTER_BICUBIC_CATMULL_ROM: u32 = 1;

/// Bitflag in [`VideoShaderUniforms::color_params`]`[2]` enabling horizontal mirror flip (`uv.x = 1.0 - uv.x`).
pub const SHADER_FLAG_FLIP_HORIZONTAL: u32 = 1 << 10;
/// Bitflag in [`VideoShaderUniforms::color_params`]`[2]` enabling vertical mirror flip (`uv.y = 1.0 - uv.y`).
pub const SHADER_FLAG_FLIP_VERTICAL: u32 = 1 << 11;
/// Bit shift in [`VideoShaderUniforms::color_params`]`[2]` for the 4-bit GPU deinterlacing mode discriminant.
pub const SHADER_DEINTERLACE_SHIFT: u32 = 12;
/// Deinterlacing discriminant for disabled deinterlacing (`0` = zero extra GPU taps).
pub const SHADER_DEINTERLACE_OFF: u32 = 0;
/// Deinterlacing discriminant for single-pass 3-tap adaptive spatial bob/weave anti-combing (`1`).
pub const SHADER_DEINTERLACE_BOB_SPATIAL: u32 = 1;

/// Bit shift in [`VideoShaderUniforms::color_params`]`[2]` for the 2-bit primaries gamut tag (`bits 16..=17`).
pub const SHADER_PRIMARIES_SHIFT: u32 = 16;
/// Primaries gamut tag for BT.709 / BT.601 SDR (zero extra gamut-mapping ALU cost).
pub const SHADER_PRIMARIES_BT709: u32 = 0;
/// Primaries gamut tag for ITU-R BT.2020 / BT.2100 wide color gamut.
pub const SHADER_PRIMARIES_BT2020: u32 = 1;
/// Primaries gamut tag for Display-P3 (DCI-P3 D65) wide color gamut.
pub const SHADER_PRIMARIES_DISPLAY_P3: u32 = 2;

/// Color space discriminant for ITU-R BT.601.
pub const SHADER_COLOR_SPACE_BT601: u32 = 0;
/// Color space discriminant for ITU-R BT.709.
pub const SHADER_COLOR_SPACE_BT709: u32 = 1;
/// Color space discriminant for ITU-R BT.2020 (NCL / CL).
pub const SHADER_COLOR_SPACE_BT2020: u32 = 2;

/// Color range discriminant for TV/Video limited range (`16..=235`, `16..=240`).
pub const SHADER_RANGE_LIMITED: u32 = 0;
/// Color range discriminant for PC/JPEG full range (`0..=255`).
pub const SHADER_RANGE_FULL: u32 = 1;

/// Transfer function discriminant for SDR gamma.
pub const SHADER_TRANSFER_SDR: u32 = 0;
/// Transfer function discriminant for PQ (SMPTE ST 2084 / HDR10).
pub const SHADER_TRANSFER_PQ: u32 = 1;
/// Transfer function discriminant for HLG (ARIB STD-B67 / BT.2100).
pub const SHADER_TRANSFER_HLG: u32 = 2;
/// Transfer function discriminant for linear light.
pub const SHADER_TRANSFER_LINEAR: u32 = 3;

/// Default SDR reference diffuse white luminance in nits (ITU-R BT.2408).
pub const DEFAULT_SDR_WHITE_NITS: f32 = 203.0;
/// Default HDR mastering peak luminance in nits.
pub const DEFAULT_HDR_PEAK_NITS: f32 = 1000.0;

/// Normalizes any signed rotation angle in degrees to one of the four clockwise
/// cardinal quadrants: `0`, `90`, `180`, or `270`.
#[inline]
pub fn normalize_rotation_degrees(degrees: i32) -> i32 {
    (((degrees.rem_euclid(360) + 45) / 90) % 4) * 90
}

/// Converts a rotation angle in degrees to its shader clockwise quadrant discriminant (`0..=3`).
#[inline]
pub fn rotation_degrees_to_quadrants(degrees: i32) -> u32 {
    (normalize_rotation_degrees(degrees) / 90) as u32
}

/// Transforms a normalized `[0.0, 1.0]` screen quad UV coordinate `(u, v)` into the
/// corresponding source-texture UV for clockwise rotation (`0°`, `90°`, `180°`, or `270°`).
///
/// Matches [`GPU_VIDEO_WGSL`]'s `rotate_uv` exactly.
#[inline]
pub fn rotate_uv_coords(u: f32, v: f32, rotation_degrees: i32) -> (f32, f32) {
    match rotation_degrees_to_quadrants(rotation_degrees) {
        1 => (v, 1.0 - u),
        2 => (1.0 - u, 1.0 - v),
        3 => (1.0 - v, u),
        _ => (u, v),
    }
}

/// Transforms a normalized `[0.0, 1.0]` screen quad UV coordinate `(u, v)` by optional screen-space
/// horizontal/vertical mirror flips followed by clockwise rotation (`0°`, `90°`, `180°`, or `270°`).
///
/// Matches [`GPU_VIDEO_WGSL`]'s `transform_uv` exactly.
#[inline]
pub fn transform_uv_coords(
    u: f32,
    v: f32,
    rotation_degrees: i32,
    flip_horizontal: bool,
    flip_vertical: bool,
) -> (f32, f32) {
    let fu = if flip_horizontal { 1.0 - u } else { u };
    let fv = if flip_vertical { 1.0 - v } else { v };
    rotate_uv_coords(fu, fv, rotation_degrees)
}

/// Returns the four source-texture UV coordinates `[top_left, top_right, bottom_right, bottom_left]`
/// for painting a screen quad rotated clockwise by `rotation_degrees` (`0`, `90`, `180`, or `270`)
/// with optional horizontal and vertical mirror flips.
#[inline]
pub fn transformed_quad_uvs(
    rotation_degrees: i32,
    flip_horizontal: bool,
    flip_vertical: bool,
) -> [egui::Pos2; 4] {
    let tl = transform_uv_coords(0.0, 0.0, rotation_degrees, flip_horizontal, flip_vertical);
    let tr = transform_uv_coords(1.0, 0.0, rotation_degrees, flip_horizontal, flip_vertical);
    let br = transform_uv_coords(1.0, 1.0, rotation_degrees, flip_horizontal, flip_vertical);
    let bl = transform_uv_coords(0.0, 1.0, rotation_degrees, flip_horizontal, flip_vertical);
    [
        egui::pos2(tl.0, tl.1),
        egui::pos2(tr.0, tr.1),
        egui::pos2(br.0, br.1),
        egui::pos2(bl.0, bl.1),
    ]
}

/// Returns the four source-texture UV coordinates `[top_left, top_right, bottom_right, bottom_left]`
/// for painting a screen quad rotated clockwise by `rotation_degrees` (`0`, `90`, `180`, or `270`).
#[inline]
pub fn rotated_quad_uvs(rotation_degrees: i32) -> [egui::Pos2; 4] {
    transformed_quad_uvs(rotation_degrees, false, false)
}

/// Paints an `egui::TextureId` into `video_rect` using `painter`, applying clockwise UV rotation
/// (`0°`, `90°`, `180°`, or `270°`) and optional horizontal/vertical mirror flips.
///
/// Uses an `egui::Mesh` with per-vertex UVs whenever any rotation or mirror flip is active so
/// quarter-turn rotations and mirror flips render cleanly without axis-aligned UV limitations.
pub fn paint_transformed_texture(
    painter: &egui::Painter,
    texture_id: egui::TextureId,
    video_rect: Rect,
    rotation_degrees: i32,
    flip_horizontal: bool,
    flip_vertical: bool,
) {
    let rot = normalize_rotation_degrees(rotation_degrees);
    if rot == 0 && !flip_horizontal && !flip_vertical {
        let uv = Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        painter.image(texture_id, video_rect, uv, Color32::WHITE);
        return;
    }

    let [uv_tl, uv_tr, uv_br, uv_bl] = transformed_quad_uvs(rot, flip_horizontal, flip_vertical);
    let mut mesh = egui::Mesh::with_texture(texture_id);
    mesh.vertices.push(egui::epaint::Vertex {
        pos: video_rect.left_top(),
        uv: uv_tl,
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: video_rect.right_top(),
        uv: uv_tr,
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: video_rect.right_bottom(),
        uv: uv_br,
        color: Color32::WHITE,
    });
    mesh.vertices.push(egui::epaint::Vertex {
        pos: video_rect.left_bottom(),
        uv: uv_bl,
        color: Color32::WHITE,
    });
    mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
    painter.add(egui::Shape::mesh(mesh));
}

/// Paints an `egui::TextureId` into `video_rect` using `painter`, applying clockwise UV rotation
/// (`0°`, `90°`, `180°`, or `270°`).
///
/// Uses an `egui::Mesh` with per-vertex UVs whenever `rotation_degrees != 0` so `90°` and `270°`
/// quarter-turn rotations render cleanly without axis-aligned UV limitations.
pub fn paint_rotated_texture(
    painter: &egui::Painter,
    texture_id: egui::TextureId,
    video_rect: Rect,
    rotation_degrees: i32,
) {
    paint_transformed_texture(painter, texture_id, video_rect, rotation_degrees, false, false);
}

/// HDR-to-SDR tone-mapping operator applied in both the WGSL shader and CPU fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToneMapOperator {
    /// No tone-mapping (used for SDR content or pass-through).
    None,
    /// Hable / Uncharted 2 filmic shoulder curve.
    Hable,
    /// Extended Reinhard luminance tone-mapping operator.
    Reinhard,
    /// Hue-preserving ITU-R BT.2390 maxRGB Hermite spline roll-off adaptive to HDR10 metadata (default).
    #[default]
    Bt2390,
    /// Narkowicz ACES Filmic tone-mapping curve.
    Aces,
}

impl ToneMapOperator {
    /// Returns the WGSL uniform scalar discriminant for this operator.
    #[inline]
    pub const fn as_shader_f32(self) -> f32 {
        match self {
            Self::None => 0.0,
            Self::Hable => 1.0,
            Self::Reinhard => 2.0,
            Self::Bt2390 => 3.0,
            Self::Aces => 4.0,
        }
    }
}

/// WGSL vertex + fragment shader performing planar YUV (`I420`/`NV12`/`P010LE` packed & native
/// `R16Unorm`/`Rg16Unorm`) → RGB conversion with optional single-pass 5-tap Catmull-Rom bicubic
/// luma upscaling, BT.601/BT.709/BT.2020 matrices, limited/full range scaling, single-pass
/// FidelityFX CAS luma sharpening + 4-tap stochastic debanding + triangular dither, PQ/HLG
/// HDR-to-SDR tone-mapping (BT.2390 maxRGB, Hable & Reinhard), and GPU color adjustments.
pub const GPU_VIDEO_WGSL: &str = r#"
struct VideoUniforms {
    // x: pixel_format (0=I420, 1=NV12, 2=P010LE_PACKED, 3=P010LE_NATIVE16)
    // y: color_space  (0=BT.601, 1=BT.709, 2=BT.2020)
    // z: color_range (bits 0..7: 0=Limited, 1=Full)
    //    | (rotation_quadrants << 8: 0=0°, 1=90°, 2=180°, 3=270° CW)
    //    | (flip_h << 10) | (flip_v << 11)
    //    | (deinterlace_mode << 12: 0=Off, 1=BobSpatial)
    //    | (primaries_tag << 16: 0=BT.709/BT.601, 1=BT.2020, 2=DisplayP3)
    // w: transfer_fn  (0=SDR, 1=PQ, 2=HLG, 3=Linear)
    color_params: vec4<u32>,
    // x: tonemap_mode (0=None, 1=Hable, 2=Reinhard, 3=BT.2390, 4=ACES)
    // y: sdr_white_nits (clamped 80.0..=400.0, default 203.0)
    // z: hdr_peak_nits (adaptive from MaxCLL/MDCV, fallback 1000.0)
    // w: output_is_srgb (1.0 if sRGB framebuffer, 0.0 if gamma)
    tonemap_params: vec4<f32>,
    // x: brightness, y: contrast, z: saturation, w: inv_gamma
    adjustments: vec4<f32>,
    // xy: y plane active UV scale, zw: chroma plane active UV scale
    tex_uv_scale: vec4<f32>,
    // x: width, y: height, z: chroma_width, w: chroma_height
    frame_dims: vec4<f32>,
    // x: sharpness (0..1), y: deband_threshold (0..1), z: deband_grain (0..1), w: scaling_filter (0=Bilinear, 1=BicubicCatmullRom)
    post_params: vec4<f32>,
    // x: lut_size (0 or >=2), y: lut_intensity (0..1), zw: reserved
    lut_params: vec4<f32>,
    // xyz: 3D LUT input domain minimum, w: unused
    lut_domain_min: vec4<f32>,
    // xyz: 3D LUT input domain maximum, w: unused
    lut_domain_max: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: VideoUniforms;
@group(0) @binding(1) var tex_y: texture_2d<f32>;
@group(0) @binding(2) var tex_uv: texture_2d<f32>;
@group(0) @binding(3) var tex_v: texture_2d<f32>;
@group(0) @binding(4) var video_sampler: sampler;
@group(0) @binding(5) var tex_lut: texture_2d<f32>;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

fn rotate_uv(uv: vec2<f32>, quadrants: u32) -> vec2<f32> {
    if (quadrants == 1u) {
        return vec2<f32>(uv.y, 1.0 - uv.x);
    } else if (quadrants == 2u) {
        return vec2<f32>(1.0 - uv.x, 1.0 - uv.y);
    } else if (quadrants == 3u) {
        return vec2<f32>(1.0 - uv.y, uv.x);
    }
    return uv;
}

fn transform_uv(uv: vec2<f32>, quadrants: u32, flip_h: bool, flip_v: bool) -> vec2<f32> {
    var flipped = uv;
    if (flip_h) {
        flipped.x = 1.0 - flipped.x;
    }
    if (flip_v) {
        flipped.y = 1.0 - flipped.y;
    }
    return rotate_uv(flipped, quadrants);
}

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOut {
    var positions = array<vec2<f32>, 6>(
        vec2<f32>(-1.0,  1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0, -1.0),
    );
    var uvs = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
    );

    let rotation_quadrants = (u.color_params.z >> 8u) & 3u;
    let flip_h = ((u.color_params.z >> 10u) & 1u) != 0u;
    let flip_v = ((u.color_params.z >> 11u) & 1u) != 0u;

    var out: VertexOut;
    out.position = vec4<f32>(positions[vertex_index], 0.0, 1.0);
    out.uv = transform_uv(uvs[vertex_index], rotation_quadrants, flip_h, flip_v);
    return out;
}

fn decode_u16_le(lo_norm: f32, hi_norm: f32) -> f32 {
    return (lo_norm * 255.0 + hi_norm * 65280.0) / 65535.0;
}

fn sample_p010_y(uv: vec2<f32>) -> f32 {
    let dims = max(u.frame_dims.xy, vec2<f32>(1.0, 1.0));
    let coord = clamp(uv * dims - vec2<f32>(0.5, 0.5), vec2<f32>(0.0, 0.0), dims - vec2<f32>(1.0, 1.0));
    let p0 = vec2<i32>(floor(coord));
    let p1 = min(p0 + vec2<i32>(1, 1), vec2<i32>(dims) - vec2<i32>(1, 1));
    let f = fract(coord);

    let s00 = textureLoad(tex_y, p0, 0);
    let s10 = textureLoad(tex_y, vec2<i32>(p1.x, p0.y), 0);
    let s01 = textureLoad(tex_y, vec2<i32>(p0.x, p1.y), 0);
    let s11 = textureLoad(tex_y, p1, 0);

    let y00 = decode_u16_le(s00.x, s00.y);
    let y10 = decode_u16_le(s10.x, s10.y);
    let y01 = decode_u16_le(s01.x, s01.y);
    let y11 = decode_u16_le(s11.x, s11.y);

    return mix(mix(y00, y10, f.x), mix(y01, y11, f.x), f.y);
}

fn sample_p010_uv(uv: vec2<f32>) -> vec2<f32> {
    let dims = max(u.frame_dims.zw, vec2<f32>(1.0, 1.0));
    let coord = clamp(uv * dims - vec2<f32>(0.5, 0.5), vec2<f32>(0.0, 0.0), dims - vec2<f32>(1.0, 1.0));
    let p0 = vec2<i32>(floor(coord));
    let p1 = min(p0 + vec2<i32>(1, 1), vec2<i32>(dims) - vec2<i32>(1, 1));
    let f = fract(coord);

    let s00 = textureLoad(tex_uv, p0, 0);
    let s10 = textureLoad(tex_uv, vec2<i32>(p1.x, p0.y), 0);
    let s01 = textureLoad(tex_uv, vec2<i32>(p0.x, p1.y), 0);
    let s11 = textureLoad(tex_uv, p1, 0);

    let c00 = vec2<f32>(decode_u16_le(s00.x, s00.y), decode_u16_le(s00.z, s00.w));
    let c10 = vec2<f32>(decode_u16_le(s10.x, s10.y), decode_u16_le(s10.z, s10.w));
    let c01 = vec2<f32>(decode_u16_le(s01.x, s01.y), decode_u16_le(s01.z, s01.w));
    let c11 = vec2<f32>(decode_u16_le(s11.x, s11.y), decode_u16_le(s11.z, s11.w));

    return mix(mix(c00, c10, f.x), mix(c01, c11, f.x), f.y);
}

// Optimized 5-tap bilinear-fetched Catmull-Rom bicubic luma sampler (Jimenez / MJP).
// Uses 5 hardware bilinear taps (center + N/S/E/W cross) instead of 16 point taps,
// normalizes out the 4 dropped corner weights for exact flat-field reproduction, and
// clamps overshoot to [0.0, 1.0] to prevent negative ringing on sharp edges / HDR PQ.
fn sample_bicubic_catmull_rom(
    tex: texture_2d<f32>,
    samp: sampler,
    uv: vec2<f32>,
    tex_size: vec2<f32>,
) -> f32 {
    let size = max(tex_size, vec2<f32>(1.0, 1.0));
    let inv_size = vec2<f32>(1.0) / size;

    let sample_pos = uv * size;
    let tex_pos1 = floor(sample_pos - vec2<f32>(0.5)) + vec2<f32>(0.5);
    let f = sample_pos - tex_pos1;

    let f2 = f * f;
    let f3 = f2 * f;

    // 1D Catmull-Rom spline basis weights (B = 0, C = 0.5)
    let w0 = f2 - 0.5 * (f3 + f);
    let w1 = 1.5 * f3 - 2.5 * f2 + vec2<f32>(1.0);
    let w3 = 0.5 * (f3 - f2);
    let w2 = vec2<f32>(1.0) - w0 - w1 - w3;

    // Fold the two positive central taps (w1, w2) into a single hardware bilinear fetch
    let w12 = w1 + w2;
    let offset12 = w2 / max(w12, vec2<f32>(1e-5));

    let tex_pos0 = (tex_pos1 - vec2<f32>(1.0)) * inv_size;
    let tex_pos3 = (tex_pos1 + vec2<f32>(2.0)) * inv_size;
    let tex_pos12 = (tex_pos1 + offset12) * inv_size;

    let wt_top = w12.x * w0.y;
    let wt_left = w0.x * w12.y;
    let wt_center = w12.x * w12.y;
    let wt_right = w3.x * w12.y;
    let wt_bottom = w12.x * w3.y;

    var result: f32 = 0.0;
    result += textureSampleLevel(tex, samp, vec2<f32>(tex_pos12.x, tex_pos0.y), 0.0).x * wt_top;
    result += textureSampleLevel(tex, samp, vec2<f32>(tex_pos0.x, tex_pos12.y), 0.0).x * wt_left;
    result += textureSampleLevel(tex, samp, vec2<f32>(tex_pos12.x, tex_pos12.y), 0.0).x * wt_center;
    result += textureSampleLevel(tex, samp, vec2<f32>(tex_pos3.x, tex_pos12.y), 0.0).x * wt_right;
    result += textureSampleLevel(tex, samp, vec2<f32>(tex_pos12.x, tex_pos3.y), 0.0).x * wt_bottom;

    let weight_sum = wt_top + wt_left + wt_center + wt_right + wt_bottom;
    return clamp(result / max(weight_sum, 1e-5), 0.0, 1.0);
}

fn sample_y_at(uv: vec2<f32>, fmt: u32) -> f32 {
    let clamped_uv = clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0));
    if (fmt == 2u) {
        return sample_p010_y(clamped_uv);
    }
    return textureSample(tex_y, video_sampler, clamped_uv * u.tex_uv_scale.xy).x;
}

fn sample_y_level0(uv: vec2<f32>, fmt: u32) -> f32 {
    let clamped_uv = clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0));
    if (fmt == 2u) {
        return sample_p010_y(clamped_uv);
    }
    return textureSampleLevel(tex_y, video_sampler, clamped_uv * u.tex_uv_scale.xy, 0.0).x;
}

fn sample_chroma_level0(uv: vec2<f32>, fmt: u32) -> vec2<f32> {
    let clamped_uv = clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0));
    if (fmt == 0u) {
        let c_uv = clamped_uv * u.tex_uv_scale.zw;
        let cb = textureSampleLevel(tex_uv, video_sampler, c_uv, 0.0).x;
        let cr = textureSampleLevel(tex_v, video_sampler, c_uv, 0.0).x;
        return vec2<f32>(cb, cr);
    } else if (fmt == 1u || fmt == 3u) {
        return textureSampleLevel(tex_uv, video_sampler, clamped_uv * u.tex_uv_scale.zw, 0.0).xy;
    }
    return sample_p010_uv(clamped_uv);
}

// Measures vertical combing energy (overshoot/undershoot of center scanline relative to
// same-field neighbors above and below). Strictly 0.0 on flat fields, linear gradients,
// and monotonic progressive step edges; positive on alternating interlaced comb teeth.
fn comb_energy_3tap(up: f32, center: f32, down: f32) -> f32 {
    let field_mid = 0.5 * (up + down);
    let edge_span = 0.5 * abs(up - down);
    return max(abs(center - field_mid) - edge_span, 0.0);
}

fn ign_hash(p: vec2<f32>) -> f32 {
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}

fn pq_eotf_nits_scalar(v_in: f32) -> f32 {
    let m1: f32 = 0.1593017578125;
    let m2: f32 = 78.84375;
    let c1: f32 = 0.8359375;
    let c2: f32 = 18.8515625;
    let c3: f32 = 18.6875;

    let v = clamp(v_in, 0.0, 1.0);
    let p = pow(v, 1.0 / m2);
    let num = max(p - c1, 0.0);
    let den = max(c2 - c3 * p, 1e-6);
    return pow(num / den, 1.0 / m1) * 10000.0;
}

fn pq_oetf_from_nits(nits: f32) -> f32 {
    let m1: f32 = 0.1593017578125;
    let m2: f32 = 78.84375;
    let c1: f32 = 0.8359375;
    let c2: f32 = 18.8515625;
    let c3: f32 = 18.6875;

    let y = pow(clamp(nits / 10000.0, 0.0, 1.0), m1);
    return pow((c1 + c2 * y) / (1.0 + c3 * y), m2);
}

fn pq_eotf_nits(v_in: vec3<f32>) -> vec3<f32> {
    let m1: f32 = 0.1593017578125;
    let m2: f32 = 78.84375;
    let c1: f32 = 0.8359375;
    let c2: f32 = 18.8515625;
    let c3: f32 = 18.6875;

    let v = clamp(v_in, vec3<f32>(0.0), vec3<f32>(1.0));
    let p = pow(v, vec3<f32>(1.0 / m2));
    let num = max(p - vec3<f32>(c1), vec3<f32>(0.0));
    let den = max(vec3<f32>(c2) - vec3<f32>(c3) * p, vec3<f32>(1e-6));
    return pow(num / den, vec3<f32>(1.0 / m1)) * 10000.0;
}

fn hlg_inverse_oetf_channel(v: f32) -> f32 {
    let a: f32 = 0.17883277;
    let b: f32 = 0.28466892;
    let c: f32 = 0.55991073;
    let clamped = clamp(v, 0.0, 1.0);
    if (clamped <= 0.5) {
        return (clamped * clamped) / 3.0;
    }
    return (exp((clamped - c) / a) + b) / 12.0;
}

fn hlg_inverse_oetf(v: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        hlg_inverse_oetf_channel(v.x),
        hlg_inverse_oetf_channel(v.y),
        hlg_inverse_oetf_channel(v.z),
    );
}

// ITU-R BT.2100 Table 5 HLG OOTF: F_D = Y_S^(gamma - 1) * E_S
// where Y_S = max(0.2627*R_S + 0.6780*G_S + 0.0593*B_S, 1e-6)
// and gamma = 1.2 + 0.42 * log10(L_W / 1000.0).
fn hlg_ootf_nits(v: vec3<f32>, hdr_peak_nits: f32) -> vec3<f32> {
    let e_s = hlg_inverse_oetf(v);
    let y_s = max(0.2627 * e_s.x + 0.6780 * e_s.y + 0.0593 * e_s.z, 1e-6);
    let lw = max(hdr_peak_nits, 1.0);
    let gamma = 1.2 + 0.42 * (log2(lw / 1000.0) * 0.30102999566);
    let ootf_gain = pow(y_s, gamma - 1.0);
    return e_s * ootf_gain * lw;
}

fn tonemap_aces(color: vec3<f32>) -> vec3<f32> {
    let x = max(color, vec3<f32>(0.0));
    let num = x * (2.51 * x + vec3<f32>(0.03));
    let den = x * (2.43 * x + vec3<f32>(0.59)) + vec3<f32>(0.14);
    return clamp(num / max(den, vec3<f32>(1e-6)), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn hable_partial(x: vec3<f32>) -> vec3<f32> {
    let a: f32 = 0.15;
    let b: f32 = 0.50;
    let c: f32 = 0.10;
    let d: f32 = 0.20;
    let e: f32 = 0.02;
    let f: f32 = 0.30;
    return ((x * (a * x + c * b) + d * e) / (x * (a * x + b) + d * f)) - (e / f);
}

fn tonemap_hable(color: vec3<f32>) -> vec3<f32> {
    let exposure_bias: f32 = 2.0;
    let curr = hable_partial(max(color, vec3<f32>(0.0)) * exposure_bias);
    let white_scale = vec3<f32>(1.0) / hable_partial(vec3<f32>(11.2));
    return clamp(curr * white_scale, vec3<f32>(0.0), vec3<f32>(1.0));
}

fn tonemap_reinhard(color: vec3<f32>) -> vec3<f32> {
    let c = max(color, vec3<f32>(0.0));
    return clamp(c / (vec3<f32>(1.0) + c), vec3<f32>(0.0), vec3<f32>(1.0));
}

// Hue-preserving ITU-R BT.2390 EETF Hermite spline roll-off on maxRGB.
fn tonemap_bt2390(color: vec3<f32>, sdr_white_nits: f32, hdr_peak_nits: f32) -> vec3<f32> {
    let c = max(color, vec3<f32>(0.0));
    let max_c = max(max(c.x, c.y), c.z);
    if (max_c <= 1e-6) {
        return vec3<f32>(0.0);
    }

    let lw = max(hdr_peak_nits, sdr_white_nits);
    if (lw <= sdr_white_nits + 1e-3) {
        return clamp(c, vec3<f32>(0.0), vec3<f32>(1.0));
    }

    let e_max = max(pq_oetf_from_nits(lw), 1e-5);
    let max_lum = clamp(pq_oetf_from_nits(sdr_white_nits) / e_max, 0.0, 1.0);
    let ks = clamp(1.5 * max_lum - 0.5, 0.0, max_lum);

    let e1 = clamp(pq_oetf_from_nits(max_c * sdr_white_nits) / e_max, 0.0, 1.0);
    var e2: f32 = e1;
    if (e1 >= ks) {
        let t = clamp((e1 - ks) / max(1.0 - ks, 1e-5), 0.0, 1.0);
        let t2 = t * t;
        let t3 = t2 * t;
        e2 = (2.0 * t3 - 3.0 * t2 + 1.0) * ks
            + (t3 - 2.0 * t2 + t) * (1.0 - ks)
            + (-2.0 * t3 + 3.0 * t2) * max_lum;
    }

    let mapped_nits = pq_eotf_nits_scalar(e2 * e_max);
    let mapped_peak = clamp(mapped_nits / sdr_white_nits, 0.0, 1.0);
    return clamp(c * (mapped_peak / max_c), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn linear_to_srgb_channel(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    if (x <= 0.0031308) {
        return x * 12.92;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn linear_to_srgb(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        linear_to_srgb_channel(rgb.x),
        linear_to_srgb_channel(rgb.y),
        linear_to_srgb_channel(rgb.z),
    );
}

fn srgb_to_linear_channel(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    if (x <= 0.04045) {
        return x / 12.92;
    }
    return pow((x + 0.055) / 1.055, 2.4);
}

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_to_linear_channel(rgb.x),
        srgb_to_linear_channel(rgb.y),
        srgb_to_linear_channel(rgb.z),
    );
}

// Hue-preserving soft desaturation for negative out-of-gamut channels in linear BT.709.
fn desaturate_negative_gamut(rgb: vec3<f32>) -> vec3<f32> {
    let min_c = min(rgb.x, min(rgb.y, rgb.z));
    if (min_c >= 0.0) {
        return rgb;
    }
    let luma = max(dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722)), 0.0);
    let denom = luma - min_c;
    if (denom <= 1e-6) {
        return vec3<f32>(0.0);
    }
    let t = luma / denom;
    return max(vec3<f32>(luma) + (rgb - vec3<f32>(luma)) * t, vec3<f32>(0.0));
}

fn bt2020_to_bt709(rgb: vec3<f32>) -> vec3<f32> {
    let r =  1.6604910 * rgb.x - 0.5876411 * rgb.y - 0.0728499 * rgb.z;
    let g = -0.1245505 * rgb.x + 1.1328999 * rgb.y - 0.0083494 * rgb.z;
    let b = -0.0181508 * rgb.x - 0.1005789 * rgb.y + 1.1187297 * rgb.z;
    return desaturate_negative_gamut(vec3<f32>(r, g, b));
}

fn display_p3_to_bt709(rgb: vec3<f32>) -> vec3<f32> {
    let r =  1.2249401 * rgb.x - 0.2249401 * rgb.y;
    let g = -0.0420569 * rgb.x + 1.0420569 * rgb.y;
    let b = -0.0196376 * rgb.x - 0.0786361 * rgb.y + 1.0982737 * rgb.z;
    return desaturate_negative_gamut(vec3<f32>(r, g, b));
}

// Single-pass hardware-bilinear trilinear 3D LUT sampler over a horizontal strip atlas
// packed as width = N*N, height = N, where lattice entry (r, g, b) sits at texel (b*N + r, g).
fn sample_cube_lut_3d(
    rgb: vec3<f32>,
    lut_size: f32,
    dom_min: vec3<f32>,
    dom_max: vec3<f32>,
) -> vec3<f32> {
    let span = max(dom_max - dom_min, vec3<f32>(1e-5));
    let norm = clamp((rgb - dom_min) / span, vec3<f32>(0.0), vec3<f32>(1.0));
    let max_idx = lut_size - 1.0;

    let b_coord = norm.z * max_idx;
    let b0 = floor(b_coord);
    let b1 = min(b0 + 1.0, max_idx);
    let b_frac = clamp(b_coord - b0, 0.0, 1.0);

    let atlas_w = lut_size * lut_size;
    let r_off = norm.x * max_idx + 0.5;
    let v = (norm.y * max_idx + 0.5) / lut_size;
    let u0 = (b0 * lut_size + r_off) / atlas_w;
    let u1 = (b1 * lut_size + r_off) / atlas_w;

    let c0 = textureSampleLevel(tex_lut, video_sampler, vec2<f32>(u0, v), 0.0).rgb;
    let c1 = textureSampleLevel(tex_lut, video_sampler, vec2<f32>(u1, v), 0.0).rgb;
    return mix(c0, c1, b_frac);
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let y_uv = in.uv * u.tex_uv_scale.xy;
    let c_uv = in.uv * u.tex_uv_scale.zw;

    var y_raw: f32 = 0.0;
    var cb_raw: f32 = 0.5;
    var cr_raw: f32 = 0.5;

    let scaling_filter = u32(max(u.post_params.w, 0.0) + 0.5);
    let fmt = u.color_params.x;
    if (fmt == 0u) {
        // I420 (8-bit tri-planar)
        if (scaling_filter == 1u) {
            y_raw = sample_bicubic_catmull_rom(tex_y, video_sampler, y_uv, u.frame_dims.xy);
        } else {
            y_raw = textureSample(tex_y, video_sampler, y_uv).x;
        }
        cb_raw = textureSample(tex_uv, video_sampler, c_uv).x;
        cr_raw = textureSample(tex_v, video_sampler, c_uv).x;
    } else if (fmt == 1u || fmt == 3u) {
        // NV12 (R8Unorm/Rg8Unorm) or P010LE native 16-bit (R16Unorm/Rg16Unorm) hardware-filtered
        if (scaling_filter == 1u) {
            y_raw = sample_bicubic_catmull_rom(tex_y, video_sampler, y_uv, u.frame_dims.xy);
        } else {
            y_raw = textureSample(tex_y, video_sampler, y_uv).x;
        }
        let uv_sample = textureSample(tex_uv, video_sampler, c_uv).xy;
        cb_raw = uv_sample.x;
        cr_raw = uv_sample.y;
    } else {
        // P010LE fallback (10-bit MSB-aligned bi-planar packed in Rg8Unorm / Rgba8Unorm)
        y_raw = sample_p010_y(in.uv);
        let uv_sample = sample_p010_uv(in.uv);
        cb_raw = uv_sample.x;
        cr_raw = uv_sample.y;
    }

    // Single-pass 3-tap vertical weave/bob anti-combing deinterlacer on luma + chroma.
    // Uniform early-branch guarantees 0 extra texture reads when deinterlace_mode == 0u (Off).
    let deinterlace_mode = (u.color_params.z >> 12u) & 0xFu;
    if (deinterlace_mode == 1u) {
        let dy_y = 1.0 / max(u.frame_dims.y, 1.0);
        let dy_c = 1.0 / max(u.frame_dims.w, 1.0);

        let y_up = sample_y_level0(in.uv + vec2<f32>(0.0, -dy_y), fmt);
        let y_dn = sample_y_level0(in.uv + vec2<f32>(0.0,  dy_y), fmt);
        let c_up = sample_chroma_level0(in.uv + vec2<f32>(0.0, -dy_c), fmt);
        let c_dn = sample_chroma_level0(in.uv + vec2<f32>(0.0,  dy_c), fmt);

        let e_y = comb_energy_3tap(y_up, y_raw, y_dn);
        let e_cb = comb_energy_3tap(c_up.x, cb_raw, c_dn.x);
        let e_cr = comb_energy_3tap(c_up.y, cr_raw, c_dn.y);
        let comb_energy = max(e_y, max(e_cb, e_cr));
        let w_comb = smoothstep(0.02, 0.14, comb_energy);

        let y_bob = 0.25 * y_up + 0.50 * y_raw + 0.25 * y_dn;
        let cb_bob = 0.25 * c_up.x + 0.50 * cb_raw + 0.25 * c_dn.x;
        let cr_bob = 0.25 * c_up.y + 0.50 * cr_raw + 0.25 * c_dn.y;

        y_raw = mix(y_raw, y_bob, w_comb);
        cb_raw = mix(cb_raw, cb_bob, w_comb);
        cr_raw = mix(cr_raw, cr_bob, w_comb);
    }

    // Single-pass stochastic debanding (4-tap) + FidelityFX CAS sharpening (5-tap luma).
    // Early-branches on uniform parameters so zero extra texture taps run when both are 0.0.
    let sharpness = clamp(u.post_params.x, 0.0, 1.0);
    let deband_thresh_param = clamp(u.post_params.y, 0.0, 1.0);
    let deband_grain = clamp(u.post_params.z, 0.0, 1.0);

    if (sharpness > 0.0 || deband_thresh_param > 0.0) {
        let texel = vec2<f32>(1.0) / max(u.frame_dims.xy, vec2<f32>(1.0, 1.0));

        if (deband_thresh_param > 0.0) {
            let h_rad = ign_hash(in.position.xy);
            let h_ang = ign_hash(in.position.xy + vec2<f32>(17.0, 31.0));
            let range = mix(2.0, 16.0, h_rad);
            let angle = 6.2831853 * h_ang;
            let dir = vec2<f32>(cos(angle), sin(angle)) * range * texel;
            let perp = vec2<f32>(-dir.y, dir.x);

            let y1 = sample_y_at(in.uv + dir, fmt);
            let y2 = sample_y_at(in.uv - dir, fmt);
            let y3 = sample_y_at(in.uv + perp, fmt);
            let y4 = sample_y_at(in.uv - perp, fmt);

            let avg = 0.25 * (y1 + y2 + y3 + y4);
            let diff = abs(y_raw - avg);
            let max_diff = max(max(abs(y1 - y_raw), abs(y2 - y_raw)), max(abs(y3 - y_raw), abs(y4 - y_raw)));
            let thresh = deband_thresh_param * 0.06;
            let w_deband = (1.0 - smoothstep(thresh * 0.5, thresh, diff))
                * (1.0 - smoothstep(thresh, thresh * 2.0, max_diff));
            y_raw = mix(y_raw, avg, w_deband);

            // Triangular PDF dither (-1..1) breaks residual 8-bit quantization contours.
            let n1 = ign_hash(in.position.xy + vec2<f32>(0.5, 0.5));
            let n2 = ign_hash(in.position.xy + vec2<f32>(13.37, 29.71));
            let tri_dither = (n1 + n2 - 1.0);
            y_raw = clamp(y_raw + tri_dither * (deband_grain * 0.025 + 0.002), 0.0, 1.0);
        }

        if (sharpness > 0.0) {
            // 5-tap luma FidelityFX Contrast Adaptive Sharpening (center + N/S/E/W)
            let b = sample_y_at(in.uv + vec2<f32>(0.0, -texel.y), fmt);
            let d = sample_y_at(in.uv + vec2<f32>(-texel.x, 0.0), fmt);
            let f = sample_y_at(in.uv + vec2<f32>(texel.x, 0.0), fmt);
            let h = sample_y_at(in.uv + vec2<f32>(0.0, texel.y), fmt);

            let mn = min(min(min(d, y_raw), min(f, b)), h);
            let mx = max(max(max(d, y_raw), max(f, b)), h);
            let rcp_mx = 1.0 / max(mx, 1e-4);
            let amp = clamp(min(mn, 1.0 - mx) * rcp_mx, 0.0, 1.0);
            let peak = -1.0 / mix(8.0, 5.0, sharpness);
            let w = sqrt(amp) * peak * sharpness;
            let rcp_weight = 1.0 / (1.0 + 4.0 * w);
            y_raw = clamp(((b + d + f + h) * w + y_raw) * rcp_weight, 0.0, 1.0);
        }
    } else if (deband_grain > 0.0) {
        // Zero extra texture taps: subtle triangular dither grain only
        let n1 = ign_hash(in.position.xy + vec2<f32>(0.5, 0.5));
        let n2 = ign_hash(in.position.xy + vec2<f32>(13.37, 29.71));
        y_raw = clamp(y_raw + (n1 + n2 - 1.0) * (deband_grain * 0.025), 0.0, 1.0);
    }

    // Quantization range rescaling (bits 0..7: 0 = Limited, 1 = Full)
    let color_range = u.color_params.z & 0xFFu;
    var y_val: f32 = y_raw;
    var cb: f32 = cb_raw - 0.5;
    var cr: f32 = cr_raw - 0.5;
    if (color_range == 0u) {
        if (fmt == 2u || fmt == 3u) {
            // Exact 10-bit P010LE limited range (Y: 64..940 << 6 = 4096..60160, UV: 64..960 << 6 = 4096..61440)
            y_val = (y_raw - (4096.0 / 65535.0)) * (65535.0 / 56064.0);
            cb = (cb_raw - (32768.0 / 65535.0)) * (65535.0 / 57344.0);
            cr = (cr_raw - (32768.0 / 65535.0)) * (65535.0 / 57344.0);
        } else {
            y_val = (y_raw - (16.0 / 255.0)) * (255.0 / 219.0);
            cb = (cb_raw - (128.0 / 255.0)) * (255.0 / 224.0);
            cr = (cr_raw - (128.0 / 255.0)) * (255.0 / 224.0);
        }
    }

    // YCbCr -> R'G'B' matrix (0 = BT.601, 1 = BT.709, 2 = BT.2020)
    var rgb: vec3<f32>;
    let space = u.color_params.y;
    if (space == 0u) {
        rgb = vec3<f32>(
            y_val + 1.402000 * cr,
            y_val - 0.344136 * cb - 0.714136 * cr,
            y_val + 1.772000 * cb,
        );
    } else if (space == 2u) {
        rgb = vec3<f32>(
            y_val + 1.474600 * cr,
            y_val - 0.164553 * cb - 0.571353 * cr,
            y_val + 1.881400 * cb,
        );
    } else {
        rgb = vec3<f32>(
            y_val + 1.574800 * cr,
            y_val - 0.187324 * cb - 0.468124 * cr,
            y_val + 1.855600 * cb,
        );
    }
    rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));

    // HDR EOTF / HLG OOTF + Primaries-aware gamut mapping (BT.2020 & Display-P3 -> BT.709) + SDR tone-mapping.
    // Bits 16..17 of color_params.z carry the 2-bit primaries tag (0=BT.709/BT.601, 1=BT.2020, 2=DisplayP3).
    // Standard BT.709/BT.601 SDR skips this entire block with 0 extra ALU cost.
    let transfer = u.color_params.w;
    let primaries = (u.color_params.z >> 16u) & 3u;
    if (transfer == 1u || transfer == 2u || transfer == 3u) {
        let sdr_white = clamp(u.tonemap_params.y, 80.0, 400.0);
        let hdr_peak = max(u.tonemap_params.z, sdr_white);
        var linear_rgb: vec3<f32>;
        if (transfer == 1u) {
            linear_rgb = pq_eotf_nits(rgb) / sdr_white;
        } else if (transfer == 2u) {
            linear_rgb = hlg_ootf_nits(rgb, hdr_peak) / sdr_white;
        } else {
            linear_rgb = rgb;
        }

        if (primaries == 1u || (primaries == 0u && space == 2u)) {
            linear_rgb = bt2020_to_bt709(linear_rgb);
        } else if (primaries == 2u) {
            linear_rgb = display_p3_to_bt709(linear_rgb);
        }

        let tm_mode = u.tonemap_params.x;
        if (tm_mode > 3.5) {
            linear_rgb = tonemap_aces(linear_rgb);
        } else if (tm_mode > 2.5) {
            linear_rgb = tonemap_bt2390(linear_rgb, sdr_white, hdr_peak);
        } else if (tm_mode > 1.5) {
            linear_rgb = tonemap_reinhard(linear_rgb);
        } else if (tm_mode > 0.5) {
            linear_rgb = tonemap_hable(linear_rgb);
        } else {
            linear_rgb = clamp(linear_rgb, vec3<f32>(0.0), vec3<f32>(1.0));
        }
        rgb = linear_to_srgb(linear_rgb);
    } else if (primaries == 1u || primaries == 2u) {
        // Wide-gamut SDR (BT.2020 or Display-P3) -> linear BT.709 with hue-preserving soft desaturation.
        var linear_rgb = srgb_to_linear(rgb);
        if (primaries == 1u) {
            linear_rgb = bt2020_to_bt709(linear_rgb);
        } else {
            linear_rgb = display_p3_to_bt709(linear_rgb);
        }
        rgb = linear_to_srgb(clamp(linear_rgb, vec3<f32>(0.0), vec3<f32>(1.0)));
    }

    // GPU-side Brightness / Contrast / Gamma / Saturation adjustments
    let brightness = u.adjustments.x;
    let contrast = u.adjustments.y;
    let saturation = u.adjustments.z;
    let inv_gamma = u.adjustments.w;

    rgb = clamp((rgb - vec3<f32>(0.5)) * contrast + vec3<f32>(0.5 + brightness), vec3<f32>(0.0), vec3<f32>(1.0));
    if (abs(inv_gamma - 1.0) > 0.001) {
        rgb = pow(max(rgb, vec3<f32>(0.0)), vec3<f32>(inv_gamma));
    }
    if (abs(saturation - 1.0) > 0.001) {
        let luma = dot(rgb, vec3<f32>(0.299, 0.587, 0.114));
        rgb = clamp(mix(vec3<f32>(luma), rgb, saturation), vec3<f32>(0.0), vec3<f32>(1.0));
    }

    // Single-pass 3D Cube LUT color grading (0 GPU cost when disabled)
    let lut_size = u.lut_params.x;
    let lut_intensity = clamp(u.lut_params.y, 0.0, 1.0);
    if (lut_intensity > 0.0 && lut_size >= 2.0) {
        let graded = sample_cube_lut_3d(rgb, lut_size, u.lut_domain_min.xyz, u.lut_domain_max.xyz);
        rgb = clamp(mix(rgb, graded, lut_intensity), vec3<f32>(0.0), vec3<f32>(1.0));
    }

    // Convert to linear light if presenting into an sRGB-aware framebuffer
    if (u.tonemap_params.w > 0.5) {
        rgb = srgb_to_linear(rgb);
    }

    return vec4<f32>(rgb, 1.0);
}
"#;

/// 16-byte WGSL std140-aligned uniform buffer uploaded to the GPU video shader.
///
/// Exact memory size: `9 * 16 = 144` bytes (strictly aligned to 16-byte uniform boundaries).
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct VideoShaderUniforms {
    /// `[pixel_format, color_space, color_range | (rot << 8) | flip_flags | (deinterlace << 12), transfer_fn]`.
    pub color_params: [u32; 4],
    /// `[tonemap_mode, sdr_white_nits, hdr_peak_nits, output_is_srgb]`.
    pub tonemap_params: [f32; 4],
    /// `[brightness, contrast, saturation, inv_gamma]`.
    pub adjustments: [f32; 4],
    /// `[y_u_scale, y_v_scale, chroma_u_scale, chroma_v_scale]`.
    pub tex_uv_scale: [f32; 4],
    /// `[width, height, chroma_width, chroma_height]`.
    pub frame_dims: [f32; 4],
    /// `[sharpness, deband_threshold, deband_grain, scaling_filter]`.
    pub post_params: [f32; 4],
    /// `[lut_size, lut_intensity, 0.0, 0.0]`.
    pub lut_params: [f32; 4],
    /// `[domain_min_r, domain_min_g, domain_min_b, 0.0]`.
    pub lut_domain_min: [f32; 4],
    /// `[domain_max_r, domain_max_g, domain_max_b, 1.0]`.
    pub lut_domain_max: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<VideoShaderUniforms>() == 144);
const _: () = assert!(std::mem::size_of::<VideoShaderUniforms>().is_multiple_of(16));

impl VideoShaderUniforms {
    /// Exact byte size of [`VideoShaderUniforms`] in WGSL std140 uniform layout (`144` bytes).
    pub const SIZE_BYTES: usize = 144;

    /// Builds GPU shader uniforms from a [`VideoFramePlanar`], color adjustments, and tone-mapper
    /// with `0°` rotation.
    pub fn from_frame(
        frame: &VideoFramePlanar,
        adjustments: &VideoColorAdjustments,
        tonemap: ToneMapOperator,
        output_is_srgb: bool,
    ) -> Self {
        Self::from_frame_with_rotation(frame, adjustments, tonemap, output_is_srgb, 0)
    }

    /// Builds GPU shader uniforms from a [`VideoFramePlanar`], color adjustments, tone-mapper,
    /// and clockwise rotation angle (`0`, `90`, `180`, or `270` degrees).
    pub fn from_frame_with_rotation(
        frame: &VideoFramePlanar,
        adjustments: &VideoColorAdjustments,
        tonemap: ToneMapOperator,
        output_is_srgb: bool,
        rotation_degrees: i32,
    ) -> Self {
        let pixel_format = match frame.format {
            PlanarPixelFormat::Yuv420p8 => SHADER_PIXEL_FORMAT_I420,
            PlanarPixelFormat::Nv12 => SHADER_PIXEL_FORMAT_NV12,
            PlanarPixelFormat::P010Le => SHADER_PIXEL_FORMAT_P010LE,
        };

        let effective_space = frame.colorimetry.effective_color_space(frame.height);
        let color_space = match effective_space {
            VideoColorSpace::Bt601 => SHADER_COLOR_SPACE_BT601,
            VideoColorSpace::Bt709 | VideoColorSpace::Unspecified => SHADER_COLOR_SPACE_BT709,
            VideoColorSpace::Bt2020Ncl | VideoColorSpace::Bt2020Cl => SHADER_COLOR_SPACE_BT2020,
        };

        let color_range = if frame.colorimetry.is_full_range() {
            SHADER_RANGE_FULL
        } else {
            SHADER_RANGE_LIMITED
        };
        let combined_rotation = normalize_rotation_degrees(
            normalize_rotation_degrees(rotation_degrees)
                + i32::from(adjustments.normalized_rotation()),
        );
        let rotation_quadrants = rotation_degrees_to_quadrants(combined_rotation);
        let flip_h_flag = if adjustments.flip_horizontal {
            SHADER_FLAG_FLIP_HORIZONTAL
        } else {
            0
        };
        let flip_v_flag = if adjustments.flip_vertical {
            SHADER_FLAG_FLIP_VERTICAL
        } else {
            0
        };
        let deinterlace_bits =
            (adjustments.deinterlace.as_shader_u32() & 0xF) << SHADER_DEINTERLACE_SHIFT;
        let primaries_tag = match frame.colorimetry.primaries {
            syncverse_codecs::VideoColorPrimaries::Bt2020 => SHADER_PRIMARIES_BT2020,
            syncverse_codecs::VideoColorPrimaries::DisplayP3 => SHADER_PRIMARIES_DISPLAY_P3,
            _ => SHADER_PRIMARIES_BT709,
        };
        let primaries_bits = (primaries_tag & 0x3) << SHADER_PRIMARIES_SHIFT;
        let packed_range_and_rotation = color_range
            | (rotation_quadrants << 8)
            | flip_h_flag
            | flip_v_flag
            | deinterlace_bits
            | primaries_bits;

        let transfer_fn = match frame.colorimetry.transfer {
            VideoTransferFunction::Sdr | VideoTransferFunction::Unspecified => SHADER_TRANSFER_SDR,
            VideoTransferFunction::Pq => SHADER_TRANSFER_PQ,
            VideoTransferFunction::Hlg => SHADER_TRANSFER_HLG,
            VideoTransferFunction::Linear => SHADER_TRANSFER_LINEAR,
        };

        let effective_tonemap = if frame.colorimetry.is_hdr() {
            tonemap
        } else {
            ToneMapOperator::None
        };

        let hdr_peak_nits = frame
            .colorimetry
            .effective_hdr_peak_nits(DEFAULT_HDR_PEAK_NITS);

        let (adj, post) = if adjustments.enabled {
            let gamma = adjustments.gamma.clamp(0.2, 2.5);
            let inv_gamma = if (gamma - 1.0).abs() > 0.005 {
                1.0 / gamma
            } else {
                1.0
            };
            (
                [
                    adjustments.brightness.clamp(-1.0, 1.0),
                    adjustments.contrast.clamp(0.0, 2.0),
                    adjustments.saturation.clamp(0.0, 3.0),
                    inv_gamma,
                ],
                [
                    adjustments.sharpness.clamp(0.0, 1.0),
                    adjustments.deband_threshold.clamp(0.0, 1.0),
                    adjustments.deband_grain.clamp(0.0, 1.0),
                    adjustments.scaling_filter.as_shader_f32(),
                ],
            )
        } else {
            ([0.0, 1.0, 1.0, 1.0], [0.0, 0.0, 0.0, 0.0])
        };

        let chroma_w = frame.width.div_ceil(2).max(1);
        let chroma_h = frame.height.div_ceil(2).max(1);

        Self {
            color_params: [
                pixel_format,
                color_space,
                packed_range_and_rotation,
                transfer_fn,
            ],
            tonemap_params: [
                effective_tonemap.as_shader_f32(),
                DEFAULT_SDR_WHITE_NITS,
                hdr_peak_nits,
                if output_is_srgb { 1.0 } else { 0.0 },
            ],
            adjustments: adj,
            tex_uv_scale: [1.0, 1.0, 1.0, 1.0],
            frame_dims: [
                frame.width.max(1) as f32,
                frame.height.max(1) as f32,
                chroma_w as f32,
                chroma_h as f32,
            ],
            post_params: post,
            lut_params: [0.0, 0.0, 0.0, 0.0],
            lut_domain_min: [0.0, 0.0, 0.0, 0.0],
            lut_domain_max: [1.0, 1.0, 1.0, 1.0],
        }
    }

    /// Attaches active 3D Cube LUT dimensions, blend intensity (`[0.0, 1.0]`), and input domain
    /// bounds to these shader uniforms. Passing `None` or `intensity <= 0.0` leaves the LUT
    /// disabled (`0` GPU shader cost).
    #[inline]
    pub fn with_cube_lut(mut self, lut: Option<&CubeLut3D>, intensity: f32) -> Self {
        let clamped_intensity = if intensity.is_finite() {
            intensity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if let Some(cube) = lut {
            if cube.size >= 2 && clamped_intensity > 0.0 {
                self.lut_params = [cube.size as f32, clamped_intensity, 0.0, 0.0];
                self.lut_domain_min = [
                    cube.domain_min[0],
                    cube.domain_min[1],
                    cube.domain_min[2],
                    0.0,
                ];
                self.lut_domain_max = [
                    cube.domain_max[0],
                    cube.domain_max[1],
                    cube.domain_max[2],
                    1.0,
                ];
                return self;
            }
        }
        self.lut_params = [0.0, 0.0, 0.0, 0.0];
        self.lut_domain_min = [0.0, 0.0, 0.0, 0.0];
        self.lut_domain_max = [1.0, 1.0, 1.0, 1.0];
        self
    }

    /// Selects hardware-filtered `R16Unorm`/`Rg16Unorm` sampling for `P010LE` frames when
    /// `native_p010` is `true` (device supports `wgpu::Features::TEXTURE_FORMAT_16BIT_NORM`).
    #[inline]
    pub const fn with_native_p010(mut self, native_p010: bool) -> Self {
        if native_p010 && self.color_params[0] == SHADER_PIXEL_FORMAT_P010LE {
            self.color_params[0] = SHADER_PIXEL_FORMAT_P010LE_NATIVE16;
        }
        self
    }

    /// Sets the SDR diffuse white reference luminance in nits (clamped to `80.0..=400.0`)
    /// in `tonemap_params[1]` without adding any uniform bytes.
    #[inline]
    pub fn with_sdr_white_nits(mut self, nits: f32) -> Self {
        let clamped = if nits.is_finite() {
            nits.clamp(80.0, 400.0)
        } else {
            DEFAULT_SDR_WHITE_NITS
        };
        self.tonemap_params[1] = clamped;
        self
    }

    /// Overrides the 2-bit primaries gamut tag in `color_params[2]` bits `16..=17`
    /// (`0 = BT.709/BT.601`, `1 = BT.2020`, `2 = DisplayP3`) without adding any uniform bytes.
    #[inline]
    pub const fn with_primaries_tag(mut self, primaries_tag: u32) -> Self {
        self.color_params[2] = (self.color_params[2] & !(0x3 << SHADER_PRIMARIES_SHIFT))
            | ((primaries_tag & 0x3) << SHADER_PRIMARIES_SHIFT);
        self
    }

    /// Returns the packed 2-bit primaries gamut tag (`0 = BT.709/BT.601`, `1 = BT.2020`, `2 = DisplayP3`).
    #[inline]
    pub const fn primaries_tag(&self) -> u32 {
        (self.color_params[2] >> SHADER_PRIMARIES_SHIFT) & 0x3
    }

    /// Returns the configured SDR diffuse white luminance in nits (`tonemap_params[1]`).
    #[inline]
    pub const fn sdr_white_nits(&self) -> f32 {
        self.tonemap_params[1]
    }

    /// Returns the packed clockwise rotation angle in degrees (`0`, `90`, `180`, or `270`).
    #[inline]
    pub const fn rotation_degrees(&self) -> i32 {
        (((self.color_params[2] >> 8) & 3) * 90) as i32
    }

    /// Returns `true` if horizontal mirror flip is enabled in the packed shader uniforms.
    #[inline]
    pub const fn flip_horizontal(&self) -> bool {
        (self.color_params[2] & SHADER_FLAG_FLIP_HORIZONTAL) != 0
    }

    /// Returns `true` if vertical mirror flip is enabled in the packed shader uniforms.
    #[inline]
    pub const fn flip_vertical(&self) -> bool {
        (self.color_params[2] & SHADER_FLAG_FLIP_VERTICAL) != 0
    }

    /// Returns the packed GPU deinterlacing mode (`Off` or `BobSpatial`).
    #[inline]
    pub const fn deinterlace_mode(&self) -> VideoDeinterlaceMode {
        let mode = (self.color_params[2] >> SHADER_DEINTERLACE_SHIFT) & 0xF;
        if mode == SHADER_DEINTERLACE_BOB_SPATIAL {
            VideoDeinterlaceMode::BobSpatial
        } else {
            VideoDeinterlaceMode::Off
        }
    }

    /// Returns the packed GPU scaling filter mode (`Bilinear` or `BicubicCatmullRom`).
    #[inline]
    pub fn scaling_filter(&self) -> VideoScalingFilter {
        if self.post_params[3] > 0.5 {
            VideoScalingFilter::BicubicCatmullRom
        } else {
            VideoScalingFilter::Bilinear
        }
    }

    /// Serializes the uniform struct into little-endian bytes conforming to WGSL std140 layout
    /// without using any `unsafe` transmutation.
    pub fn to_bytes(&self) -> [u8; Self::SIZE_BYTES] {
        let mut out = [0u8; Self::SIZE_BYTES];
        let mut offset = 0usize;

        for word in self.color_params {
            out[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
            offset += 4;
        }
        for group in [
            self.tonemap_params,
            self.adjustments,
            self.tex_uv_scale,
            self.frame_dims,
            self.post_params,
            self.lut_params,
            self.lut_domain_min,
            self.lut_domain_max,
        ] {
            for val in group {
                out[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
                offset += 4;
            }
        }
        debug_assert_eq!(offset, Self::SIZE_BYTES);
        out
    }
}

/// Cached GPU texture geometry key used to detect when plane textures need reallocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneTextureKey {
    /// Active video frame width in pixels.
    pub width: u32,
    /// Active video frame height in pixels.
    pub height: u32,
    /// Planar pixel format layout (`I420`, `NV12`, or `P010LE`).
    pub format: PlanarPixelFormat,
}

/// Pure-state upload deduplication tracker embedded in [`GpuVideoResources`] to skip redundant
/// GPU plane texture and uniform buffer uploads on UI repaints when `frame_seq` and uniforms
/// have not changed.
#[derive(Debug, Default)]
pub struct GpuUploadSkipTracker {
    current_key: Option<PlaneTextureKey>,
    last_uploaded_frame_seq: Option<u64>,
    last_uploaded_uniforms: Option<[u8; VideoShaderUniforms::SIZE_BYTES]>,
    plane_upload_count: u64,
    uniform_upload_count: u64,
}

impl GpuUploadSkipTracker {
    /// Creates a new empty upload skip tracker.
    pub const fn new() -> Self {
        Self {
            current_key: None,
            last_uploaded_frame_seq: None,
            last_uploaded_uniforms: None,
            plane_upload_count: 0,
            uniform_upload_count: 0,
        }
    }

    /// Evaluates whether plane textures and/or uniform bytes need uploading for `(frame_seq, key, uniform_bytes)`,
    /// updating internal state and upload counters accordingly.
    ///
    /// Returns `(needs_reallocate, needs_plane_upload, needs_uniform_upload)`.
    pub fn plan_upload(
        &mut self,
        frame_seq: u64,
        key: PlaneTextureKey,
        uniform_bytes: &[u8; VideoShaderUniforms::SIZE_BYTES],
    ) -> (bool, bool, bool) {
        let needs_reallocate = self.current_key != Some(key);
        let skip_planes = !needs_reallocate && self.last_uploaded_frame_seq == Some(frame_seq);
        let needs_plane_upload = !skip_planes;
        if needs_reallocate {
            self.current_key = Some(key);
        }
        if needs_plane_upload {
            self.last_uploaded_frame_seq = Some(frame_seq);
            self.plane_upload_count = self.plane_upload_count.saturating_add(1);
        }

        let needs_uniform_upload = self.last_uploaded_uniforms.as_ref() != Some(uniform_bytes);
        if needs_uniform_upload {
            self.last_uploaded_uniforms = Some(*uniform_bytes);
            self.uniform_upload_count = self.uniform_upload_count.saturating_add(1);
        }

        (needs_reallocate, needs_plane_upload, needs_uniform_upload)
    }

    /// Total number of planar texture upload batches executed.
    #[inline]
    pub const fn plane_upload_count(&self) -> u64 {
        self.plane_upload_count
    }

    /// Total number of uniform buffer writes executed.
    #[inline]
    pub const fn uniform_upload_count(&self) -> u64 {
        self.uniform_upload_count
    }

    /// Most recently uploaded frame sequence number, if any.
    #[inline]
    pub const fn last_uploaded_frame_seq(&self) -> Option<u64> {
        self.last_uploaded_frame_seq
    }
}

/// Persistent `wgpu` pipeline and plane textures stored inside `egui_wgpu::CallbackResources`.
pub struct GpuVideoResources {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform_buffer: wgpu::Buffer,
    tex_y: wgpu::Texture,
    tex_uv: wgpu::Texture,
    tex_v: wgpu::Texture,
    tex_lut: wgpu::Texture,
    lut_dims: (u32, u32),
    lut_generation: u64,
    bind_group: wgpu::BindGroup,
    upload_tracker: GpuUploadSkipTracker,
    target_is_srgb: bool,
    supports_16bit_norm: bool,
}

impl GpuVideoResources {
    /// Creates the `wgpu` shader module, bind group layout, render pipeline, and initial dummy textures.
    pub fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let supports_16bit_norm = device
            .features()
            .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM);
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("syncverse_gpu_video_shader"),
            source: wgpu::ShaderSource::Wgsl(GPU_VIDEO_WGSL.into()),
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("syncverse_gpu_video_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: NonZeroU64::new(VideoShaderUniforms::SIZE_BYTES as u64),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("syncverse_gpu_video_pipeline_layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("syncverse_gpu_video_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("syncverse_gpu_video_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("syncverse_gpu_video_uniforms"),
            size: VideoShaderUniforms::SIZE_BYTES as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let tex_y = Self::create_plane_texture(device, "syncverse_y", 1, 1, wgpu::TextureFormat::R8Unorm);
        let tex_uv = Self::create_plane_texture(device, "syncverse_uv", 1, 1, wgpu::TextureFormat::R8Unorm);
        let tex_v = Self::create_plane_texture(device, "syncverse_v", 1, 1, wgpu::TextureFormat::R8Unorm);
        let tex_lut =
            Self::create_plane_texture(device, "syncverse_cube_lut", 1, 1, wgpu::TextureFormat::Rgba8Unorm);

        let bind_group = Self::create_bind_group(
            device,
            &bind_group_layout,
            &uniform_buffer,
            &tex_y,
            &tex_uv,
            &tex_v,
            &tex_lut,
            &sampler,
        );

        Self {
            pipeline,
            bind_group_layout,
            sampler,
            uniform_buffer,
            tex_y,
            tex_uv,
            tex_v,
            tex_lut,
            lut_dims: (1, 1),
            lut_generation: 0,
            bind_group,
            upload_tracker: GpuUploadSkipTracker::new(),
            target_is_srgb: target_format.is_srgb(),
            supports_16bit_norm,
        }
    }

    /// Returns the total number of planar texture upload batches executed by this resource instance.
    #[inline]
    pub const fn plane_upload_count(&self) -> u64 {
        self.upload_tracker.plane_upload_count()
    }

    /// Returns the total number of uniform buffer uploads executed by this resource instance.
    #[inline]
    pub const fn uniform_upload_count(&self) -> u64 {
        self.upload_tracker.uniform_upload_count()
    }

    /// Returns the most recently uploaded frame sequence number, if any.
    #[inline]
    pub const fn last_uploaded_frame_seq(&self) -> Option<u64> {
        self.upload_tracker.last_uploaded_frame_seq()
    }

    /// Returns whether the bound `wgpu` presentation target uses an sRGB framebuffer.
    #[inline]
    pub fn target_is_srgb(&self) -> bool {
        self.target_is_srgb
    }

    /// Returns `true` when the `wgpu::Device` supports `TEXTURE_FORMAT_16BIT_NORM` for
    /// hardware-filtered `R16Unorm` / `Rg16Unorm` P010LE uploads.
    #[inline]
    pub fn supports_native_p010(&self) -> bool {
        self.supports_16bit_norm
    }

    fn create_plane_texture(
        device: &wgpu::Device,
        label: &str,
        width: u32,
        height: u32,
        format: wgpu::TextureFormat,
    ) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width: width.max(1),
                height: height.max(1),
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn create_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        uniform_buffer: &wgpu::Buffer,
        tex_y: &wgpu::Texture,
        tex_uv: &wgpu::Texture,
        tex_v: &wgpu::Texture,
        tex_lut: &wgpu::Texture,
        sampler: &wgpu::Sampler,
    ) -> wgpu::BindGroup {
        let view_y = tex_y.create_view(&wgpu::TextureViewDescriptor::default());
        let view_uv = tex_uv.create_view(&wgpu::TextureViewDescriptor::default());
        let view_v = tex_v.create_view(&wgpu::TextureViewDescriptor::default());
        let view_lut = tex_lut.create_view(&wgpu::TextureViewDescriptor::default());

        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("syncverse_gpu_video_bg"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view_y),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&view_uv),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&view_v),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&view_lut),
                },
            ],
        })
    }

    /// Uploads a 3D LUT 2D horizontal strip atlas ONLY when `lut_generation` changes,
    /// keeping steady-state per-frame GPU LUT upload cost strictly zero.
    fn ensure_lut_uploaded(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        cube_lut: Option<&CubeLut3D>,
        lut_generation: u64,
    ) {
        if self.lut_generation == lut_generation {
            return;
        }
        self.lut_generation = lut_generation;

        let Some(cube) = cube_lut else {
            return;
        };
        let (w, h, pixels) = cube.pack_rgba8_atlas();
        if w == 0 || h == 0 || pixels.len() < (w as usize) * (h as usize) * 4 {
            return;
        }
        if self.lut_dims != (w, h) {
            self.tex_lut = Self::create_plane_texture(
                device,
                "syncverse_cube_lut",
                w,
                h,
                wgpu::TextureFormat::Rgba8Unorm,
            );
            self.lut_dims = (w, h);
            self.bind_group = Self::create_bind_group(
                device,
                &self.bind_group_layout,
                &self.uniform_buffer,
                &self.tex_y,
                &self.tex_uv,
                &self.tex_v,
                &self.tex_lut,
                &self.sampler,
            );
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.tex_lut,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
    }

    /// Ensures plane textures match `frame` dimensions/format and uploads plane data + uniforms
    /// only when `frame_seq`, texture geometry, uniforms, or `lut_generation` have changed.
    #[allow(clippy::too_many_arguments)]
    fn upload_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &VideoFramePlanar,
        frame_seq: u64,
        adjustments: &VideoColorAdjustments,
        tonemap: ToneMapOperator,
        sdr_white_nits: f32,
        primaries_override: Option<u32>,
        rotation_degrees: i32,
        cube_lut: Option<&CubeLut3D>,
        lut_intensity: f32,
        lut_generation: u64,
    ) {
        if frame.width == 0 || frame.height == 0 {
            return;
        }

        let key = PlaneTextureKey {
            width: frame.width,
            height: frame.height,
            format: frame.format,
        };
        let chroma_w = frame.width.div_ceil(2).max(1);
        let chroma_h = frame.height.div_ceil(2).max(1);

        let mut uniforms = VideoShaderUniforms::from_frame_with_rotation(
            frame,
            adjustments,
            tonemap,
            self.target_is_srgb,
            rotation_degrees,
        )
        .with_native_p010(self.supports_16bit_norm)
        .with_sdr_white_nits(sdr_white_nits)
        .with_cube_lut(cube_lut, lut_intensity);
        if let Some(tag) = primaries_override {
            uniforms = uniforms.with_primaries_tag(tag);
        }
        let uniform_bytes = uniforms.to_bytes();

        let (needs_reallocate, needs_plane_upload, needs_uniform_upload) =
            self.upload_tracker.plan_upload(frame_seq, key, &uniform_bytes);

        if needs_reallocate {
            let (fmt_y, fmt_uv, fmt_v, v_w, v_h) = match frame.format {
                PlanarPixelFormat::Yuv420p8 => (
                    wgpu::TextureFormat::R8Unorm,
                    wgpu::TextureFormat::R8Unorm,
                    wgpu::TextureFormat::R8Unorm,
                    chroma_w,
                    chroma_h,
                ),
                PlanarPixelFormat::Nv12 => (
                    wgpu::TextureFormat::R8Unorm,
                    wgpu::TextureFormat::Rg8Unorm,
                    wgpu::TextureFormat::R8Unorm,
                    1,
                    1,
                ),
                PlanarPixelFormat::P010Le => {
                    if self.supports_16bit_norm {
                        (
                            wgpu::TextureFormat::R16Unorm,
                            wgpu::TextureFormat::Rg16Unorm,
                            wgpu::TextureFormat::R8Unorm,
                            1,
                            1,
                        )
                    } else {
                        (
                            wgpu::TextureFormat::Rg8Unorm,
                            wgpu::TextureFormat::Rgba8Unorm,
                            wgpu::TextureFormat::R8Unorm,
                            1,
                            1,
                        )
                    }
                }
            };

            self.tex_y = Self::create_plane_texture(device, "syncverse_y", frame.width, frame.height, fmt_y);
            self.tex_uv = Self::create_plane_texture(device, "syncverse_uv", chroma_w, chroma_h, fmt_uv);
            self.tex_v = Self::create_plane_texture(device, "syncverse_v", v_w, v_h, fmt_v);
            self.bind_group = Self::create_bind_group(
                device,
                &self.bind_group_layout,
                &self.uniform_buffer,
                &self.tex_y,
                &self.tex_uv,
                &self.tex_v,
                &self.tex_lut,
                &self.sampler,
            );
        }

        // Upload 3D LUT atlas only when LUT generation changes (0 GPU upload cost otherwise).
        self.ensure_lut_uploaded(device, queue, cube_lut, lut_generation);

        if needs_plane_upload {
            // Upload plane 0 (Y)
            let y_bytes = frame.y_plane.as_slice();
            let y_min_bytes = frame.stride_y.saturating_mul(frame.height as usize);
            if y_bytes.len() >= y_min_bytes && frame.stride_y > 0 {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &self.tex_y,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &y_bytes[..y_min_bytes],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(frame.stride_y as u32),
                        rows_per_image: Some(frame.height),
                    },
                    wgpu::Extent3d {
                        width: frame.width,
                        height: frame.height,
                        depth_or_array_layers: 1,
                    },
                );
            }

            // Upload plane 1 (U for I420, interleaved UV for NV12/P010LE)
            let uv_bytes = frame.uv_plane.as_slice();
            let uv_min_bytes = frame.stride_uv.saturating_mul(chroma_h as usize);
            if uv_bytes.len() >= uv_min_bytes && frame.stride_uv > 0 {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &self.tex_uv,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &uv_bytes[..uv_min_bytes],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(frame.stride_uv as u32),
                        rows_per_image: Some(chroma_h),
                    },
                    wgpu::Extent3d {
                        width: chroma_w,
                        height: chroma_h,
                        depth_or_array_layers: 1,
                    },
                );
            }

            // Upload plane 2 (V for I420)
            if frame.format == PlanarPixelFormat::Yuv420p8 {
                if let Some(ref v_plane) = frame.v_plane {
                    let v_bytes = v_plane.as_slice();
                    let v_min_bytes = frame.stride_v.saturating_mul(chroma_h as usize);
                    if v_bytes.len() >= v_min_bytes && frame.stride_v > 0 {
                        queue.write_texture(
                            wgpu::TexelCopyTextureInfo {
                                texture: &self.tex_v,
                                mip_level: 0,
                                origin: wgpu::Origin3d::ZERO,
                                aspect: wgpu::TextureAspect::All,
                            },
                            &v_bytes[..v_min_bytes],
                            wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(frame.stride_v as u32),
                                rows_per_image: Some(chroma_h),
                            },
                            wgpu::Extent3d {
                                width: chroma_w,
                                height: chroma_h,
                                depth_or_array_layers: 1,
                            },
                        );
                    }
                }
            }
        }

        if needs_uniform_upload {
            queue.write_buffer(&self.uniform_buffer, 0, &uniform_bytes);
        }
    }
}

/// Initializes [`GpuVideoResources`] on the `eframe` `wgpu` render state at application startup.
///
/// Returns `true` if the target surface is sRGB-encoded.
pub fn init_gpu_video_resources(render_state: &egui_wgpu::RenderState) -> bool {
    let resources = GpuVideoResources::new(&render_state.device, render_state.target_format);
    let is_srgb = resources.target_is_srgb();
    render_state
        .renderer
        .write()
        .callback_resources
        .insert(resources);
    is_srgb
}

/// Custom `egui_wgpu` paint callback rendering a planar [`VideoFramePlanar`] directly on the GPU.
pub struct GpuVideoCallback {
    /// Planar YUV/NV12/P010LE video frame to upload and present.
    pub frame: Arc<VideoFramePlanar>,
    /// Monotonic frame sequence number used to skip redundant GPU plane texture uploads on repaints.
    pub frame_seq: u64,
    /// GPU-side brightness/contrast/saturation/gamma adjustments.
    pub adjustments: VideoColorAdjustments,
    /// HDR-to-SDR tone-mapping operator.
    pub tonemap: ToneMapOperator,
    /// SDR reference diffuse white luminance in nits (clamped to `80.0..=400.0`, default `203.0`).
    pub sdr_white_nits: f32,
    /// Optional 2-bit primaries override tag (`0 = BT.709/BT.601`, `1 = BT.2020`, `2 = DisplayP3`).
    pub primaries_override: Option<u32>,
    /// Clockwise rotation in degrees (`0`, `90`, `180`, or `270`).
    pub rotation_degrees: i32,
    /// Optional active 3D Cube LUT applied on the GPU fragment shader.
    pub cube_lut: Option<Arc<CubeLut3D>>,
    /// Blend intensity for `cube_lut` in `[0.0, 1.0]`.
    pub lut_intensity: f32,
    /// Monotonic generation counter for caching 3D LUT GPU atlas uploads.
    pub lut_generation: u64,
}

impl egui_wgpu::CallbackTrait for GpuVideoCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        if let Some(res) = callback_resources.get_mut::<GpuVideoResources>() {
            res.upload_frame(
                device,
                queue,
                &self.frame,
                self.frame_seq,
                &self.adjustments,
                self.tonemap,
                self.sdr_white_nits,
                self.primaries_override,
                self.rotation_degrees,
                self.cube_lut.as_deref(),
                self.lut_intensity,
                self.lut_generation,
            );
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        if let Some(res) = callback_resources.get::<GpuVideoResources>() {
            render_pass.set_pipeline(&res.pipeline);
            render_pass.set_bind_group(0, &res.bind_group, &[]);
            render_pass.draw(0..6, 0..1);
        }
    }
}

/// Creates an [`egui::PaintCallback`] backed by [`GpuVideoCallback`] targeting `video_rect`
/// with `0°` rotation.
pub fn create_gpu_video_paint_callback(
    video_rect: Rect,
    frame: Arc<VideoFramePlanar>,
    adjustments: VideoColorAdjustments,
    tonemap: ToneMapOperator,
) -> PaintCallback {
    create_gpu_video_paint_callback_with_rotation(video_rect, frame, adjustments, tonemap, 0)
}

/// Creates an [`egui::PaintCallback`] backed by [`GpuVideoCallback`] targeting `video_rect`
/// with clockwise rotation (`0°`, `90°`, `180°`, or `270°`).
pub fn create_gpu_video_paint_callback_with_rotation(
    video_rect: Rect,
    frame: Arc<VideoFramePlanar>,
    adjustments: VideoColorAdjustments,
    tonemap: ToneMapOperator,
    rotation_degrees: i32,
) -> PaintCallback {
    create_gpu_video_paint_callback_with_lut(
        video_rect,
        frame,
        adjustments,
        tonemap,
        rotation_degrees,
        None,
        0.0,
        0,
    )
}

/// Creates an [`egui::PaintCallback`] backed by [`GpuVideoCallback`] targeting `video_rect`
/// with clockwise rotation and optional single-pass 3D Cube LUT grading.
#[allow(clippy::too_many_arguments)]
pub fn create_gpu_video_paint_callback_with_lut(
    video_rect: Rect,
    frame: Arc<VideoFramePlanar>,
    adjustments: VideoColorAdjustments,
    tonemap: ToneMapOperator,
    rotation_degrees: i32,
    cube_lut: Option<Arc<CubeLut3D>>,
    lut_intensity: f32,
    lut_generation: u64,
) -> PaintCallback {
    let fallback_seq = frame.pts_ms ^ frame.generation.rotate_left(32) ^ (Arc::as_ptr(&frame) as u64);
    create_gpu_video_paint_callback_full(
        video_rect,
        frame,
        fallback_seq,
        adjustments,
        tonemap,
        DEFAULT_SDR_WHITE_NITS,
        None,
        rotation_degrees,
        cube_lut,
        lut_intensity,
        lut_generation,
    )
}

/// Creates an [`egui::PaintCallback`] backed by [`GpuVideoCallback`] with explicit `frame_seq`,
/// `sdr_white_nits`, optional primaries override, clockwise rotation, and 3D Cube LUT grading.
#[allow(clippy::too_many_arguments)]
pub fn create_gpu_video_paint_callback_full(
    video_rect: Rect,
    frame: Arc<VideoFramePlanar>,
    frame_seq: u64,
    adjustments: VideoColorAdjustments,
    tonemap: ToneMapOperator,
    sdr_white_nits: f32,
    primaries_override: Option<u32>,
    rotation_degrees: i32,
    cube_lut: Option<Arc<CubeLut3D>>,
    lut_intensity: f32,
    lut_generation: u64,
) -> PaintCallback {
    egui_wgpu::Callback::new_paint_callback(
        video_rect,
        GpuVideoCallback {
            frame,
            frame_seq,
            adjustments,
            tonemap,
            sdr_white_nits: if sdr_white_nits.is_finite() {
                sdr_white_nits.clamp(80.0, 400.0)
            } else {
                DEFAULT_SDR_WHITE_NITS
            },
            primaries_override,
            rotation_degrees: normalize_rotation_degrees(rotation_degrees),
            cube_lut,
            lut_intensity,
            lut_generation,
        },
    )
}

// =============================================================================
// CPU Reference Colorimetry, HDR Tone-Mapping & Automatic Fallback Path
// =============================================================================

/// Converts normalized YCbCr (`[0.0, 1.0]`) into clamped R'G'B' (`[0.0, 1.0]`)
/// using ITU-R BT.601, BT.709, or BT.2020 NCL color matrices and limited/full range.
pub fn yuv_to_rgb_f32(
    y_raw: f32,
    cb_raw: f32,
    cr_raw: f32,
    space: VideoColorSpace,
    full_range: bool,
) -> [f32; 3] {
    yuv_to_rgb_f32_with_p010(y_raw, cb_raw, cr_raw, space, full_range, false)
}

/// Internal YCbCr-to-RGB helper supporting exact 10-bit `P010LE` limited-range constants
/// (`4096/65535` black, `56064/65535` Y span, `32768/65535` UV center, `57344/65535` UV span).
fn yuv_to_rgb_f32_with_p010(
    y_raw: f32,
    cb_raw: f32,
    cr_raw: f32,
    space: VideoColorSpace,
    full_range: bool,
    is_p010: bool,
) -> [f32; 3] {
    let (y, cb, cr) = if full_range {
        (y_raw, cb_raw - 0.5, cr_raw - 0.5)
    } else if is_p010 {
        (
            (y_raw - 4096.0 / 65535.0) * (65535.0 / 56064.0),
            (cb_raw - 32768.0 / 65535.0) * (65535.0 / 57344.0),
            (cr_raw - 32768.0 / 65535.0) * (65535.0 / 57344.0),
        )
    } else {
        (
            (y_raw - 16.0 / 255.0) * (255.0 / 219.0),
            (cb_raw - 128.0 / 255.0) * (255.0 / 224.0),
            (cr_raw - 128.0 / 255.0) * (255.0 / 224.0),
        )
    };

    let (r, g, b) = match space {
        VideoColorSpace::Bt601 => (
            y + 1.402 * cr,
            y - 0.344_136 * cb - 0.714_136 * cr,
            y + 1.772 * cb,
        ),
        VideoColorSpace::Bt2020Ncl | VideoColorSpace::Bt2020Cl => (
            y + 1.474_6 * cr,
            y - 0.164_553 * cb - 0.571_353 * cr,
            y + 1.881_4 * cb,
        ),
        VideoColorSpace::Bt709 | VideoColorSpace::Unspecified => (
            y + 1.574_8 * cr,
            y - 0.187_324 * cb - 0.468_124 * cr,
            y + 1.855_6 * cb,
        ),
    };

    [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0)]
}

/// Evaluates the SMPTE ST 2084 (PQ) electro-optical transfer function, returning luminance in nits (`0..=10000`).
pub fn pq_eotf_to_nits(v: f32) -> f32 {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.843_75;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 18.851_563;
    const C3: f32 = 18.687_5;

    let clamped = v.clamp(0.0, 1.0);
    let p = clamped.powf(1.0 / M2);
    let num = (p - C1).max(0.0);
    let den = (C2 - C3 * p).max(1e-6);
    (num / den).powf(1.0 / M1) * 10_000.0
}

/// Evaluates the SMPTE ST 2084 (PQ) opto-electronic transfer function, mapping luminance in nits
/// (`0..=10000`) to normalized PQ code value (`[0.0, 1.0]`).
pub fn pq_oetf_from_nits(nits: f32) -> f32 {
    const M1: f32 = 0.159_301_76;
    const M2: f32 = 78.843_75;
    const C1: f32 = 0.835_937_5;
    const C2: f32 = 18.851_563;
    const C3: f32 = 18.687_5;

    let y = (nits / 10_000.0).clamp(0.0, 1.0).powf(M1);
    ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2)
}

/// Computes vertical combing energy for 3 vertically adjacent scanlines (`up`, `center`, `down`),
/// matching [`GPU_VIDEO_WGSL`]'s `comb_energy_3tap` exactly.
///
/// Strictly `0.0` on flat fields, linear vertical gradients, and monotonic progressive step edges;
/// positive on alternating interlaced comb teeth.
#[inline]
pub fn comb_energy_3tap(up: f32, center: f32, down: f32) -> f32 {
    let field_mid = 0.5 * (up + down);
    let edge_span = 0.5 * (up - down).abs();
    ((center - field_mid).abs() - edge_span).max(0.0)
}

#[inline]
fn smoothstep_f32(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(1e-6)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Evaluates the single-pass adaptive spatial bob/weave comb blend weight (`[0.0, 1.0]`) across
/// luma and chroma vertical 3-tap neighborhoods, matching [`GPU_VIDEO_WGSL`].
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn bob_spatial_comb_weight(
    y_up: f32,
    y_c: f32,
    y_dn: f32,
    cb_up: f32,
    cb_c: f32,
    cb_dn: f32,
    cr_up: f32,
    cr_c: f32,
    cr_dn: f32,
) -> f32 {
    let e_y = comb_energy_3tap(y_up, y_c, y_dn);
    let e_cb = comb_energy_3tap(cb_up, cb_c, cb_dn);
    let e_cr = comb_energy_3tap(cr_up, cr_c, cr_dn);
    let comb_energy = e_y.max(e_cb.max(e_cr));
    smoothstep_f32(0.02, 0.14, comb_energy)
}

/// Blends a single channel (`center`) with its 3-tap vertical bob kernel
/// `0.25 * up + 0.50 * center + 0.25 * down` using `comb_weight` (`[0.0, 1.0]`).
#[inline]
pub fn bob_spatial_deinterlace_sample(up: f32, center: f32, down: f32, comb_weight: f32) -> f32 {
    let bob = 0.25 * up + 0.50 * center + 0.25 * down;
    let w = comb_weight.clamp(0.0, 1.0);
    center + (bob - center) * w
}

/// Evaluates the 5-tap luma FidelityFX Contrast Adaptive Sharpening (CAS) filter matching
/// [`GPU_VIDEO_WGSL`] for center sample `center` and cardinal neighbors `north`, `south`, `east`, `west`.
pub fn cas_luma_5tap(
    center: f32,
    north: f32,
    south: f32,
    east: f32,
    west: f32,
    sharpness: f32,
) -> f32 {
    let s = sharpness.clamp(0.0, 1.0);
    if s <= 0.0 {
        return center.clamp(0.0, 1.0);
    }
    let mn = west.min(center).min(east.min(north)).min(south);
    let mx = west.max(center).max(east.max(north)).max(south);
    let rcp_mx = 1.0 / mx.max(1e-4);
    let amp = (mn.min(1.0 - mx) * rcp_mx).clamp(0.0, 1.0);
    let peak = -1.0 / (8.0 + (5.0 - 8.0) * s);
    let w = amp.sqrt() * peak * s;
    let rcp_weight = 1.0 / (1.0 + 4.0 * w);
    (((north + west + east + south) * w + center) * rcp_weight).clamp(0.0, 1.0)
}

#[inline]
fn sample_bilinear_clamp_cpu(
    plane: &[f32],
    width: usize,
    height: usize,
    u: f32,
    v: f32,
) -> f32 {
    if width == 0 || height == 0 || plane.len() < width * height {
        return 0.0;
    }
    let x = (u * width as f32 - 0.5).clamp(0.0, (width - 1) as f32);
    let y = (v * height as f32 - 0.5).clamp(0.0, (height - 1) as f32);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(width - 1);
    let y1 = (y0 + 1).min(height - 1);
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;

    let s00 = plane[y0 * width + x0];
    let s10 = plane[y0 * width + x1];
    let s01 = plane[y1 * width + x0];
    let s11 = plane[y1 * width + x1];

    let top = s00 + (s10 - s00) * fx;
    let bot = s01 + (s11 - s01) * fx;
    top + (bot - top) * fy
}

/// Evaluates the 5-tap optimized bilinear-fetched Catmull-Rom bicubic filter on a normalized
/// `[0.0, 1.0]` 2D luma plane, matching [`GPU_VIDEO_WGSL`]'s `sample_bicubic_catmull_rom`.
///
/// Reproduces constant flat fields identically via 5-tap weight normalization and clamps
/// ringing overshoot to `[0.0, 1.0]` to protect sharp edges and HDR PQ signals.
pub fn sample_bicubic_catmull_rom_cpu(
    plane: &[f32],
    width: usize,
    height: usize,
    u: f32,
    v: f32,
) -> f32 {
    if width == 0 || height == 0 || plane.len() < width * height {
        return 0.0;
    }
    let size_x = (width as f32).max(1.0);
    let size_y = (height as f32).max(1.0);
    let inv_x = 1.0 / size_x;
    let inv_y = 1.0 / size_y;

    let sample_x = u * size_x;
    let sample_y = v * size_y;
    let tex_pos1_x = (sample_x - 0.5).floor() + 0.5;
    let tex_pos1_y = (sample_y - 0.5).floor() + 0.5;
    let fx = sample_x - tex_pos1_x;
    let fy = sample_y - tex_pos1_y;

    let fx2 = fx * fx;
    let fx3 = fx2 * fx;
    let fy2 = fy * fy;
    let fy3 = fy2 * fy;

    let w0x = fx2 - 0.5 * (fx3 + fx);
    let w1x = 1.5 * fx3 - 2.5 * fx2 + 1.0;
    let w3x = 0.5 * (fx3 - fx2);
    let w2x = 1.0 - w0x - w1x - w3x;

    let w0y = fy2 - 0.5 * (fy3 + fy);
    let w1y = 1.5 * fy3 - 2.5 * fy2 + 1.0;
    let w3y = 0.5 * (fy3 - fy2);
    let w2y = 1.0 - w0y - w1y - w3y;

    let w12x = w1x + w2x;
    let w12y = w1y + w2y;
    let offset12x = w2x / w12x.max(1e-5);
    let offset12y = w2y / w12y.max(1e-5);

    let tex_pos0_x = (tex_pos1_x - 1.0) * inv_x;
    let tex_pos0_y = (tex_pos1_y - 1.0) * inv_y;
    let tex_pos3_x = (tex_pos1_x + 2.0) * inv_x;
    let tex_pos3_y = (tex_pos1_y + 2.0) * inv_y;
    let tex_pos12_x = (tex_pos1_x + offset12x) * inv_x;
    let tex_pos12_y = (tex_pos1_y + offset12y) * inv_y;

    let wt_top = w12x * w0y;
    let wt_left = w0x * w12y;
    let wt_center = w12x * w12y;
    let wt_right = w3x * w12y;
    let wt_bottom = w12x * w3y;

    let mut result = 0.0f32;
    result += sample_bilinear_clamp_cpu(plane, width, height, tex_pos12_x, tex_pos0_y) * wt_top;
    result += sample_bilinear_clamp_cpu(plane, width, height, tex_pos0_x, tex_pos12_y) * wt_left;
    result += sample_bilinear_clamp_cpu(plane, width, height, tex_pos12_x, tex_pos12_y) * wt_center;
    result += sample_bilinear_clamp_cpu(plane, width, height, tex_pos3_x, tex_pos12_y) * wt_right;
    result += sample_bilinear_clamp_cpu(plane, width, height, tex_pos12_x, tex_pos3_y) * wt_bottom;

    let weight_sum = wt_top + wt_left + wt_center + wt_right + wt_bottom;
    (result / weight_sum.max(1e-5)).clamp(0.0, 1.0)
}

/// Evaluates the ARIB STD-B67 / BT.2100 HLG inverse OETF, returning normalized scene-referred linear light (`[0.0, 1.0]`).
pub fn hlg_inverse_oetf(v: f32) -> f32 {
    const A: f32 = 0.178_832_77;
    const B: f32 = 0.284_668_92;
    const C: f32 = 0.559_910_7;

    let clamped = v.clamp(0.0, 1.0);
    if clamped <= 0.5 {
        (clamped * clamped) / 3.0
    } else {
        (((clamped - C) / A).exp() + B) / 12.0
    }
}

/// Evaluates the ITU-R BT.2100 Table 5 HLG EOTF (inverse OETF + system gamma OOTF),
/// returning display-referred luminance in nits for display peak luminance `hdr_peak_nits`.
///
/// Matches [`GPU_VIDEO_WGSL`]'s `hlg_ootf_nits` exactly:
/// $F_D = Y_S^{\gamma - 1} E_S$ where $Y_S = \max(0.2627 R_S + 0.6780 G_S + 0.0593 B_S, 10^{-6})$
/// and $\gamma = 1.2 + 0.42 \log_{10}(L_W / 1000.0)$.
pub fn hlg_ootf_to_nits(rgb: [f32; 3], hdr_peak_nits: f32) -> [f32; 3] {
    let e_s = [
        hlg_inverse_oetf(rgb[0]),
        hlg_inverse_oetf(rgb[1]),
        hlg_inverse_oetf(rgb[2]),
    ];
    let y_s = (0.2627 * e_s[0] + 0.6780 * e_s[1] + 0.0593 * e_s[2]).max(1e-6);
    let lw = hdr_peak_nits.max(1.0);
    let gamma = 1.2 + 0.42 * (lw / 1000.0).log10();
    let ootf_gain = y_s.powf(gamma - 1.0);
    [
        e_s[0] * ootf_gain * lw,
        e_s[1] * ootf_gain * lw,
        e_s[2] * ootf_gain * lw,
    ]
}

/// Hue-preserving soft desaturation for negative out-of-gamut linear BT.709 channels.
///
/// Pulls negative channels up to `0.0` along the constant-luminance vector toward
/// `Y = 0.2126*R + 0.7152*G + 0.0722*B`, preserving both luminance and hue angle.
#[inline]
fn desaturate_negative_gamut_linear(rgb: [f32; 3]) -> [f32; 3] {
    let min_c = rgb[0].min(rgb[1]).min(rgb[2]);
    if min_c >= 0.0 {
        return rgb;
    }
    let luma = (0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]).max(0.0);
    let denom = luma - min_c;
    if denom <= 1e-6 {
        return [0.0, 0.0, 0.0];
    }
    let t = luma / denom;
    [
        (luma + (rgb[0] - luma) * t).max(0.0),
        (luma + (rgb[1] - luma) * t).max(0.0),
        (luma + (rgb[2] - luma) * t).max(0.0),
    ]
}

/// Maps linear BT.2020 wide-gamut RGB into linear BT.709 / sRGB primaries with hue-preserving
/// soft desaturation for out-of-gamut colors.
pub fn bt2020_to_bt709_linear(rgb: [f32; 3]) -> [f32; 3] {
    let r = 1.660_491 * rgb[0] - 0.587_641_1 * rgb[1] - 0.072_849_9 * rgb[2];
    let g = -0.124_550_5 * rgb[0] + 1.132_899_9 * rgb[1] - 0.008_349_4 * rgb[2];
    let b = -0.018_150_8 * rgb[0] - 0.100_578_9 * rgb[1] + 1.118_729_7 * rgb[2];
    desaturate_negative_gamut_linear([r, g, b])
}

/// Maps linear Display-P3 (D65) wide-gamut RGB into linear BT.709 / sRGB primaries with
/// hue-preserving soft desaturation for out-of-gamut colors.
pub fn display_p3_to_bt709_linear(rgb: [f32; 3]) -> [f32; 3] {
    let r = 1.224_940_1 * rgb[0] - 0.224_940_1 * rgb[1];
    let g = -0.042_056_9 * rgb[0] + 1.042_056_9 * rgb[1];
    let b = -0.019_637_6 * rgb[0] - 0.078_636_1 * rgb[1] + 1.098_273_7 * rgb[2];
    desaturate_negative_gamut_linear([r, g, b])
}

/// Applies the Narkowicz ACES Filmic tone-mapping curve to linear HDR RGB values.
pub fn tonemap_aces(rgb: [f32; 3]) -> [f32; 3] {
    let map = |v: f32| {
        let x = v.max(0.0);
        let num = x * (2.51 * x + 0.03);
        let den = (x * (2.43 * x + 0.59) + 0.14).max(1e-6);
        (num / den).clamp(0.0, 1.0)
    };
    [map(rgb[0]), map(rgb[1]), map(rgb[2])]
}

#[inline]
fn hable_partial_scalar(x: f32) -> f32 {
    const A: f32 = 0.15;
    const B: f32 = 0.50;
    const C: f32 = 0.10;
    const D: f32 = 0.20;
    const E: f32 = 0.02;
    const F: f32 = 0.30;
    ((x * (A * x + C * B) + D * E) / (x * (A * x + B) + D * F)) - (E / F)
}

/// Applies the Hable (Uncharted 2) filmic tone-mapping curve to linear HDR RGB values.
pub fn tonemap_hable(rgb: [f32; 3]) -> [f32; 3] {
    let white_scale = 1.0 / hable_partial_scalar(11.2);
    [
        (hable_partial_scalar(rgb[0].max(0.0) * 2.0) * white_scale).clamp(0.0, 1.0),
        (hable_partial_scalar(rgb[1].max(0.0) * 2.0) * white_scale).clamp(0.0, 1.0),
        (hable_partial_scalar(rgb[2].max(0.0) * 2.0) * white_scale).clamp(0.0, 1.0),
    ]
}

/// Applies the Reinhard tone-mapping operator `c / (1 + c)` to linear HDR RGB values.
pub fn tonemap_reinhard(rgb: [f32; 3]) -> [f32; 3] {
    [
        (rgb[0].max(0.0) / (1.0 + rgb[0].max(0.0))).clamp(0.0, 1.0),
        (rgb[1].max(0.0) / (1.0 + rgb[1].max(0.0))).clamp(0.0, 1.0),
        (rgb[2].max(0.0) / (1.0 + rgb[2].max(0.0))).clamp(0.0, 1.0),
    ]
}

/// Applies hue-preserving ITU-R BT.2390 EETF maxRGB Hermite spline roll-off to linear HDR RGB
/// values normalized to `sdr_white_nits` (`1.0 == sdr_white_nits`), adapting the highlight
/// shoulder to `hdr_peak_nits` (e.g. `MaxCLL` / `MDCV` mastering peak).
pub fn tonemap_bt2390(rgb: [f32; 3], sdr_white_nits: f32, hdr_peak_nits: f32) -> [f32; 3] {
    let c = [rgb[0].max(0.0), rgb[1].max(0.0), rgb[2].max(0.0)];
    let max_c = c[0].max(c[1]).max(c[2]);
    if max_c <= 1e-6 {
        return [0.0, 0.0, 0.0];
    }

    let sdr_white = sdr_white_nits.max(80.0);
    let lw = hdr_peak_nits.max(sdr_white);
    if lw <= sdr_white + 1e-3 {
        return [
            c[0].clamp(0.0, 1.0),
            c[1].clamp(0.0, 1.0),
            c[2].clamp(0.0, 1.0),
        ];
    }

    let e_max = pq_oetf_from_nits(lw).max(1e-5);
    let max_lum = (pq_oetf_from_nits(sdr_white) / e_max).clamp(0.0, 1.0);
    let ks = (1.5 * max_lum - 0.5).clamp(0.0, max_lum);

    let e1 = (pq_oetf_from_nits(max_c * sdr_white) / e_max).clamp(0.0, 1.0);
    let e2 = if e1 < ks {
        e1
    } else {
        let t = ((e1 - ks) / (1.0 - ks).max(1e-5)).clamp(0.0, 1.0);
        let t2 = t * t;
        let t3 = t2 * t;
        (2.0 * t3 - 3.0 * t2 + 1.0) * ks
            + (t3 - 2.0 * t2 + t) * (1.0 - ks)
            + (-2.0 * t3 + 3.0 * t2) * max_lum
    };

    let mapped_nits = pq_eotf_to_nits(e2 * e_max);
    let mapped_peak = (mapped_nits / sdr_white).clamp(0.0, 1.0);
    let scale = mapped_peak / max_c;
    [
        (c[0] * scale).clamp(0.0, 1.0),
        (c[1] * scale).clamp(0.0, 1.0),
        (c[2] * scale).clamp(0.0, 1.0),
    ]
}

/// Converts a single linear-light channel `[0.0, 1.0]` to sRGB display-encoded gamma.
pub fn linear_to_srgb(c: f32) -> f32 {
    let x = c.clamp(0.0, 1.0);
    if x <= 0.003_130_8 {
        x * 12.92
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

/// Converts a single sRGB display-encoded channel `[0.0, 1.0]` to linear light.
pub fn srgb_to_linear(c: f32) -> f32 {
    let x = c.clamp(0.0, 1.0);
    if x <= 0.040_45 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

/// Applies [`VideoColorAdjustments`] (contrast, brightness, gamma, saturation) in floating-point RGB.
pub fn apply_color_adjustments_f32(rgb: [f32; 3], adj: &VideoColorAdjustments) -> [f32; 3] {
    if !adj.enabled || adj.is_identity() {
        return rgb;
    }

    let brightness = adj.brightness.clamp(-1.0, 1.0);
    let contrast = adj.contrast.clamp(0.0, 2.0);
    let saturation = adj.saturation.clamp(0.0, 3.0);
    let gamma = adj.gamma.clamp(0.2, 2.5);
    let inv_gamma = if (gamma - 1.0).abs() > 0.005 {
        1.0 / gamma
    } else {
        1.0
    };

    let mut out = [0.0f32; 3];
    for i in 0..3 {
        let mut v = ((rgb[i] - 0.5) * contrast + 0.5 + brightness).clamp(0.0, 1.0);
        if (inv_gamma - 1.0).abs() > 0.001 && v > 0.0 {
            v = v.powf(inv_gamma);
        }
        out[i] = v;
    }

    if (saturation - 1.0).abs() > 0.001 {
        let luma = 0.299 * out[0] + 0.587 * out[1] + 0.114 * out[2];
        for c in &mut out {
            *c = (luma + (*c - luma) * saturation).clamp(0.0, 1.0);
        }
    }

    out
}

/// Converts a [`VideoFramePlanar`] (`I420`/`NV12`/`P010LE`) into a packed [`VideoFrameRGBA`] on CPU.
///
/// Mirrors the exact colorimetry, HDR-to-SDR tone-mapping, and picture adjustments of [`GPU_VIDEO_WGSL`]
/// so headless tests and non-`wgpu` backends render identical output.
pub fn convert_planar_frame_cpu(
    frame: &VideoFramePlanar,
    adjustments: &VideoColorAdjustments,
    tonemap: ToneMapOperator,
) -> VideoFrameRGBA {
    convert_planar_frame_cpu_with_options(
        frame,
        adjustments,
        tonemap,
        DEFAULT_SDR_WHITE_NITS,
        None,
    )
}

/// Converts a [`VideoFramePlanar`] (`I420`/`NV12`/`P010LE`) into a packed [`VideoFrameRGBA`] on CPU
/// with explicit `sdr_white_nits` (`80.0..=400.0`) and optional 2-bit primaries tag override
/// (`0 = BT.709/BT.601`, `1 = BT.2020`, `2 = DisplayP3`).
pub fn convert_planar_frame_cpu_with_options(
    frame: &VideoFramePlanar,
    adjustments: &VideoColorAdjustments,
    tonemap: ToneMapOperator,
    sdr_white_nits: f32,
    primaries_override: Option<u32>,
) -> VideoFrameRGBA {
    let w = frame.width as usize;
    let h = frame.height as usize;
    let mut out = VideoFrameRGBA::new(frame.width, frame.height, frame.pts_ms);
    out.generation = frame.generation;

    if w == 0 || h == 0 {
        return out;
    }

    let space = frame.colorimetry.effective_color_space(frame.height);
    let full_range = frame.colorimetry.is_full_range();
    let is_p010 = frame.format == PlanarPixelFormat::P010Le;
    let transfer = frame.colorimetry.transfer;
    let is_hdr_transfer = matches!(
        transfer,
        VideoTransferFunction::Pq | VideoTransferFunction::Hlg | VideoTransferFunction::Linear
    );
    let sdr_white = if sdr_white_nits.is_finite() {
        sdr_white_nits.clamp(80.0, 400.0)
    } else {
        DEFAULT_SDR_WHITE_NITS
    };
    let primaries_tag = primaries_override.map(|t| t & 0x3).unwrap_or_else(|| {
        match frame.colorimetry.primaries {
            syncverse_codecs::VideoColorPrimaries::Bt2020 => SHADER_PRIMARIES_BT2020,
            syncverse_codecs::VideoColorPrimaries::DisplayP3 => SHADER_PRIMARIES_DISPLAY_P3,
            _ => SHADER_PRIMARIES_BT709,
        }
    });
    let effective_tonemap = if frame.colorimetry.is_hdr() {
        tonemap
    } else {
        ToneMapOperator::None
    };
    let y_buf = frame.y_plane.as_slice();
    let uv_buf = frame.uv_plane.as_slice();
    let v_buf = frame.v_plane.as_ref().map(|b| b.as_slice());

    let dst_stride = out.stride;
    let dst = out.data.as_mut_slice();
    let deinterlace_bob = adjustments.deinterlace == VideoDeinterlaceMode::BobSpatial;
    let chroma_h = h.div_ceil(2).max(1);

    let sample_yuv = |px: usize, py: usize, cy: usize| -> (f32, f32, f32) {
        let cx = px / 2;
        match frame.format {
            PlanarPixelFormat::Yuv420p8 => {
                let y_idx = py * frame.stride_y + px;
                let c_idx = cy * frame.stride_uv + cx;
                let v_idx = cy * frame.stride_v + cx;
                let y_v = y_buf.get(y_idx).copied().unwrap_or(16) as f32 / 255.0;
                let u_v = uv_buf.get(c_idx).copied().unwrap_or(128) as f32 / 255.0;
                let v_v = v_buf
                    .and_then(|b| b.get(v_idx).copied())
                    .unwrap_or(128) as f32
                    / 255.0;
                (y_v, u_v, v_v)
            }
            PlanarPixelFormat::Nv12 => {
                let y_idx = py * frame.stride_y + px;
                let uv_idx = cy * frame.stride_uv + cx * 2;
                let y_v = y_buf.get(y_idx).copied().unwrap_or(16) as f32 / 255.0;
                let u_v = uv_buf.get(uv_idx).copied().unwrap_or(128) as f32 / 255.0;
                let v_v = uv_buf.get(uv_idx + 1).copied().unwrap_or(128) as f32 / 255.0;
                (y_v, u_v, v_v)
            }
            PlanarPixelFormat::P010Le => {
                let y_idx = py * frame.stride_y + px * 2;
                let uv_idx = cy * frame.stride_uv + cx * 4;
                let y_word = u16::from_le_bytes([
                    y_buf.get(y_idx).copied().unwrap_or(0),
                    y_buf.get(y_idx + 1).copied().unwrap_or(16),
                ]);
                let u_word = u16::from_le_bytes([
                    uv_buf.get(uv_idx).copied().unwrap_or(0),
                    uv_buf.get(uv_idx + 1).copied().unwrap_or(128),
                ]);
                let v_word = u16::from_le_bytes([
                    uv_buf.get(uv_idx + 2).copied().unwrap_or(0),
                    uv_buf.get(uv_idx + 3).copied().unwrap_or(128),
                ]);
                (
                    y_word as f32 / 65535.0,
                    u_word as f32 / 65535.0,
                    v_word as f32 / 65535.0,
                )
            }
        }
    };

    for py in 0..h {
        let cy = py / 2;
        let py_up = py.saturating_sub(1);
        let py_dn = (py + 1).min(h - 1);
        let cy_up = cy.saturating_sub(1);
        let cy_dn = (cy + 1).min(chroma_h - 1);
        let dst_row = &mut dst[py * dst_stride..py * dst_stride + w * 4];

        for px in 0..w {
            let (mut y_norm, mut cb_norm, mut cr_norm) = sample_yuv(px, py, cy);
            if deinterlace_bob {
                let (y_up, cb_up, cr_up) = sample_yuv(px, py_up, cy_up);
                let (y_dn, cb_dn, cr_dn) = sample_yuv(px, py_dn, cy_dn);
                let w_comb = bob_spatial_comb_weight(
                    y_up, y_norm, y_dn, cb_up, cb_norm, cb_dn, cr_up, cr_norm, cr_dn,
                );
                y_norm = bob_spatial_deinterlace_sample(y_up, y_norm, y_dn, w_comb);
                cb_norm = bob_spatial_deinterlace_sample(cb_up, cb_norm, cb_dn, w_comb);
                cr_norm = bob_spatial_deinterlace_sample(cr_up, cr_norm, cr_dn, w_comb);
            }

            let mut rgb =
                yuv_to_rgb_f32_with_p010(y_norm, cb_norm, cr_norm, space, full_range, is_p010);

            if is_hdr_transfer {
                let hdr_peak = frame
                    .colorimetry
                    .effective_hdr_peak_nits(DEFAULT_HDR_PEAK_NITS)
                    .max(sdr_white);
                let mut lin = match transfer {
                    VideoTransferFunction::Pq => [
                        pq_eotf_to_nits(rgb[0]) / sdr_white,
                        pq_eotf_to_nits(rgb[1]) / sdr_white,
                        pq_eotf_to_nits(rgb[2]) / sdr_white,
                    ],
                    VideoTransferFunction::Hlg => {
                        let nits = hlg_ootf_to_nits(rgb, hdr_peak);
                        [nits[0] / sdr_white, nits[1] / sdr_white, nits[2] / sdr_white]
                    }
                    _ => rgb,
                };
                if primaries_tag == SHADER_PRIMARIES_BT2020
                    || (primaries_tag == SHADER_PRIMARIES_BT709
                        && matches!(space, VideoColorSpace::Bt2020Ncl | VideoColorSpace::Bt2020Cl))
                {
                    lin = bt2020_to_bt709_linear(lin);
                } else if primaries_tag == SHADER_PRIMARIES_DISPLAY_P3 {
                    lin = display_p3_to_bt709_linear(lin);
                }
                let mapped = match effective_tonemap {
                    ToneMapOperator::Aces => tonemap_aces(lin),
                    ToneMapOperator::Bt2390 => tonemap_bt2390(lin, sdr_white, hdr_peak),
                    ToneMapOperator::Hable => tonemap_hable(lin),
                    ToneMapOperator::Reinhard => tonemap_reinhard(lin),
                    ToneMapOperator::None => [
                        lin[0].clamp(0.0, 1.0),
                        lin[1].clamp(0.0, 1.0),
                        lin[2].clamp(0.0, 1.0),
                    ],
                };
                rgb = [
                    linear_to_srgb(mapped[0]),
                    linear_to_srgb(mapped[1]),
                    linear_to_srgb(mapped[2]),
                ];
            } else if primaries_tag == SHADER_PRIMARIES_BT2020
                || primaries_tag == SHADER_PRIMARIES_DISPLAY_P3
            {
                let lin = [
                    srgb_to_linear(rgb[0]),
                    srgb_to_linear(rgb[1]),
                    srgb_to_linear(rgb[2]),
                ];
                let mapped = if primaries_tag == SHADER_PRIMARIES_BT2020 {
                    bt2020_to_bt709_linear(lin)
                } else {
                    display_p3_to_bt709_linear(lin)
                };
                rgb = [
                    linear_to_srgb(mapped[0].clamp(0.0, 1.0)),
                    linear_to_srgb(mapped[1].clamp(0.0, 1.0)),
                    linear_to_srgb(mapped[2].clamp(0.0, 1.0)),
                ];
            }

            rgb = apply_color_adjustments_f32(rgb, adjustments);

            let o = px * 4;
            dst_row[o] = (rgb[0] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            dst_row[o + 1] = (rgb[1] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            dst_row[o + 2] = (rgb[2] * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
            dst_row[o + 3] = 255;
        }
    }

    out
}

/// Cache key identifying the exact planar frame, colorimetry, tone-mapper, and
/// picture adjustments baked into [`GpuVideoPresenter`]'s CPU fallback texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FallbackCacheKey {
    pts_ms: u64,
    generation: u64,
    width: u32,
    height: u32,
    format: PlanarPixelFormat,
    color_space: VideoColorSpace,
    color_range: VideoColorRange,
    transfer: VideoTransferFunction,
    primaries: syncverse_codecs::VideoColorPrimaries,
    bit_depth: u8,
    max_cll_bits: Option<u32>,
    mastering_max_bits: Option<u32>,
    tonemap: ToneMapOperator,
    sdr_white_nits_bits: u32,
    primaries_override: Option<u32>,
    adjustments_enabled: bool,
    brightness_bits: u32,
    contrast_bits: u32,
    saturation_bits: u32,
    gamma_bits: u32,
    flip_horizontal: bool,
    flip_vertical: bool,
    user_rotation_degrees: u16,
    deinterlace: VideoDeinterlaceMode,
    lut_generation: u64,
    lut_intensity_bits: u32,
}

impl FallbackCacheKey {
    fn new(
        frame: &VideoFramePlanar,
        adjustments: &VideoColorAdjustments,
        tonemap: ToneMapOperator,
        sdr_white_nits: f32,
        primaries_override: Option<u32>,
        lut_generation: u64,
        lut_intensity: f32,
    ) -> Self {
        Self {
            pts_ms: frame.pts_ms,
            generation: frame.generation,
            width: frame.width,
            height: frame.height,
            format: frame.format,
            color_space: frame.colorimetry.color_space,
            color_range: frame.colorimetry.color_range,
            transfer: frame.colorimetry.transfer,
            primaries: frame.colorimetry.primaries,
            bit_depth: frame.colorimetry.bit_depth,
            max_cll_bits: frame.colorimetry.max_cll_nits.map(f32::to_bits),
            mastering_max_bits: frame.colorimetry.mastering_max_nits.map(f32::to_bits),
            tonemap,
            sdr_white_nits_bits: sdr_white_nits.to_bits(),
            primaries_override,
            adjustments_enabled: adjustments.enabled,
            brightness_bits: adjustments.brightness.to_bits(),
            contrast_bits: adjustments.contrast.to_bits(),
            saturation_bits: adjustments.saturation.to_bits(),
            gamma_bits: adjustments.gamma.to_bits(),
            flip_horizontal: adjustments.flip_horizontal,
            flip_vertical: adjustments.flip_vertical,
            user_rotation_degrees: adjustments.normalized_rotation(),
            deinterlace: adjustments.deinterlace,
            lut_generation,
            lut_intensity_bits: lut_intensity.to_bits(),
        }
    }
}

/// Presenter managing GPU `wgpu` custom paint callbacks with automatic CPU RGBA fallback.
pub struct GpuVideoPresenter {
    wgpu_available: bool,
    fallback_texture: Option<TextureHandle>,
    fallback_packed_rgba: Vec<u8>,
    last_fallback_key: Option<FallbackCacheKey>,
    tonemap: ToneMapOperator,
    sdr_white_nits: f32,
    primaries_override: Option<u32>,
    cube_lut: Option<Arc<CubeLut3D>>,
    lut_intensity: f32,
    lut_generation: u64,
}

impl Default for GpuVideoPresenter {
    fn default() -> Self {
        Self::new(false)
    }
}

impl GpuVideoPresenter {
    /// Creates a new `GpuVideoPresenter`.
    ///
    /// Pass `wgpu_available = true` when `eframe::CreationContext::wgpu_render_state` is present
    /// and [`init_gpu_video_resources`] has succeeded; otherwise falls back automatically to CPU RGBA.
    pub fn new(wgpu_available: bool) -> Self {
        Self {
            wgpu_available,
            fallback_texture: None,
            fallback_packed_rgba: Vec::new(),
            last_fallback_key: None,
            tonemap: ToneMapOperator::Bt2390,
            sdr_white_nits: DEFAULT_SDR_WHITE_NITS,
            primaries_override: None,
            cube_lut: None,
            lut_intensity: 0.0,
            lut_generation: 0,
        }
    }

    /// Returns a reference to the active 3D Cube LUT, if any.
    #[inline]
    pub fn cube_lut(&self) -> Option<&Arc<CubeLut3D>> {
        self.cube_lut.as_ref()
    }

    /// Returns the active 3D Cube LUT blend intensity (`[0.0, 1.0]`).
    #[inline]
    pub fn lut_intensity(&self) -> f32 {
        self.lut_intensity
    }

    /// Returns the monotonic generation counter bumped whenever the active LUT table changes.
    #[inline]
    pub fn lut_generation(&self) -> u64 {
        self.lut_generation
    }

    /// Sets the active 3D Cube LUT and blend intensity (`[0.0, 1.0]`).
    ///
    /// Increments `lut_generation` only when the underlying `Arc<CubeLut3D>` changes so sliding
    /// `intensity` updates uniforms with zero GPU texture re-uploads.
    pub fn set_cube_lut(&mut self, lut: Option<Arc<CubeLut3D>>, intensity: f32) {
        let clamped_intensity = if intensity.is_finite() {
            intensity.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let lut_changed = match (&self.cube_lut, &lut) {
            (None, None) => false,
            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
            _ => true,
        };
        if lut_changed {
            self.cube_lut = lut;
            self.lut_generation = self.lut_generation.wrapping_add(1);
            self.last_fallback_key = None;
        }
        if (self.lut_intensity - clamped_intensity).abs() > f32::EPSILON {
            self.lut_intensity = clamped_intensity;
            self.last_fallback_key = None;
        }
    }

    /// Returns `true` if GPU `wgpu` custom shader rendering is active.
    #[inline]
    pub fn is_wgpu_available(&self) -> bool {
        self.wgpu_available
    }

    /// Enables or disables the `wgpu` paint callback path.
    pub fn set_wgpu_available(&mut self, available: bool) {
        self.wgpu_available = available;
    }

    /// Returns the active HDR-to-SDR tone-mapping operator.
    #[inline]
    pub fn tonemap_operator(&self) -> ToneMapOperator {
        self.tonemap
    }

    /// Sets the HDR-to-SDR tone-mapping operator (e.g. BT.2390, ACES, Hable, Reinhard).
    pub fn set_tonemap_operator(&mut self, op: ToneMapOperator) {
        self.tonemap = op;
        self.last_fallback_key = None;
    }

    /// Returns the configured SDR reference diffuse white luminance in nits (`80.0..=400.0`).
    #[inline]
    pub fn sdr_white_nits(&self) -> f32 {
        self.sdr_white_nits
    }

    /// Sets the SDR reference diffuse white luminance in nits, clamped to `80.0..=400.0`.
    pub fn set_sdr_white_nits(&mut self, nits: f32) {
        let clamped = if nits.is_finite() {
            nits.clamp(80.0, 400.0)
        } else {
            DEFAULT_SDR_WHITE_NITS
        };
        if (self.sdr_white_nits - clamped).abs() > f32::EPSILON {
            self.sdr_white_nits = clamped;
            self.last_fallback_key = None;
        }
    }

    /// Returns the optional 2-bit primaries gamut override tag (`0=BT.709`, `1=BT.2020`, `2=DisplayP3`).
    #[inline]
    pub fn primaries_override(&self) -> Option<u32> {
        self.primaries_override
    }

    /// Sets an optional 2-bit primaries gamut override tag (`0=BT.709`, `1=BT.2020`, `2=DisplayP3`),
    /// or `None` to derive automatically from the frame's `VideoColorPrimaries`.
    pub fn set_primaries_override(&mut self, primaries: Option<u32>) {
        let masked = primaries.map(|p| p & 0x3);
        if self.primaries_override != masked {
            self.primaries_override = masked;
            self.last_fallback_key = None;
        }
    }

    /// Resets cached fallback textures (e.g. when switching media files).
    pub fn reset(&mut self) {
        self.fallback_texture = None;
        self.last_fallback_key = None;
    }

    /// Returns `true` if a CPU fallback texture is currently loaded.
    #[inline]
    pub fn has_fallback_texture(&self) -> bool {
        self.fallback_texture.is_some()
    }

    /// Converts and uploads `frame` to the CPU fallback `egui::TextureHandle` when cached state is stale.
    ///
    /// Used automatically by [`Self::paint_planar_rotated`] when `wgpu` is unavailable, and can also be
    /// invoked eagerly on planar frame upload in headless/software environments.
    pub fn prepare_fallback_texture(
        &mut self,
        ctx: &egui::Context,
        frame: &VideoFramePlanar,
        adjustments: VideoColorAdjustments,
    ) {
        if frame.width == 0 || frame.height == 0 {
            return;
        }
        let key = FallbackCacheKey::new(
            frame,
            &adjustments,
            self.tonemap,
            self.sdr_white_nits,
            self.primaries_override,
            self.lut_generation,
            self.lut_intensity,
        );
        if self.last_fallback_key == Some(key) && self.fallback_texture.is_some() {
            return;
        }

        let rgba = convert_planar_frame_cpu_with_options(
            frame,
            &adjustments,
            self.tonemap,
            self.sdr_white_nits,
            self.primaries_override,
        );
        let w = rgba.width as usize;
        let h = rgba.height as usize;
        let total = w * h * 4;
        self.fallback_packed_rgba.clear();
        self.fallback_packed_rgba.reserve(total);
        if rgba.stride == w * 4 {
            self.fallback_packed_rgba
                .extend_from_slice(&rgba.data[..total]);
        } else {
            for y in 0..h {
                let start = y * rgba.stride;
                self.fallback_packed_rgba
                    .extend_from_slice(&rgba.data[start..start + w * 4]);
            }
        }
        if let Some(ref lut) = self.cube_lut {
            if self.lut_intensity > 0.0 {
                lut.apply_to_rgba_in_place(&mut self.fallback_packed_rgba, self.lut_intensity);
            }
        }
        let img = ColorImage::from_rgba_unmultiplied([w, h], &self.fallback_packed_rgba);
        if let Some(ref mut tex) = self.fallback_texture {
            if tex.size() == [w, h] {
                tex.set(img, TextureOptions::LINEAR);
            } else {
                *tex = ctx.load_texture(
                    "syncverse_video_cpu_fallback",
                    img,
                    TextureOptions::LINEAR,
                );
            }
        } else {
            self.fallback_texture = Some(ctx.load_texture(
                "syncverse_video_cpu_fallback",
                img,
                TextureOptions::LINEAR,
            ));
        }
        self.last_fallback_key = Some(key);
    }

    /// Paints `frame` into `video_rect` clipped by `clip_rect` with `0°` rotation, automatically
    /// selecting the `wgpu` custom shader callback when available or the CPU RGBA `egui::TextureHandle`
    /// fallback.
    pub fn paint_planar(
        &mut self,
        ui: &mut Ui,
        clip_rect: Rect,
        video_rect: Rect,
        frame: &Arc<VideoFramePlanar>,
        adjustments: VideoColorAdjustments,
    ) {
        self.paint_planar_rotated(ui, clip_rect, video_rect, frame, adjustments, 0);
    }

    /// Paints `frame` into `video_rect` clipped by `clip_rect` with clockwise rotation
    /// (`0°`, `90°`, `180°`, or `270°`), automatically selecting the `wgpu` custom shader callback
    /// when available or the CPU RGBA `egui::TextureHandle` fallback.
    pub fn paint_planar_rotated(
        &mut self,
        ui: &mut Ui,
        clip_rect: Rect,
        video_rect: Rect,
        frame: &Arc<VideoFramePlanar>,
        adjustments: VideoColorAdjustments,
        rotation_degrees: i32,
    ) {
        let derived_seq =
            frame.pts_ms ^ frame.generation.rotate_left(32) ^ (Arc::as_ptr(frame) as u64);
        self.paint_planar_rotated_with_seq(
            ui,
            clip_rect,
            video_rect,
            frame,
            derived_seq,
            adjustments,
            rotation_degrees,
        );
    }

    /// Paints `frame` into `video_rect` with an explicit monotonic `frame_seq` so the GPU
    /// callback skips redundant plane texture uploads across repaints of the same frame.
    #[allow(clippy::too_many_arguments)]
    pub fn paint_planar_rotated_with_seq(
        &mut self,
        ui: &mut Ui,
        clip_rect: Rect,
        video_rect: Rect,
        frame: &Arc<VideoFramePlanar>,
        frame_seq: u64,
        adjustments: VideoColorAdjustments,
        rotation_degrees: i32,
    ) {
        if frame.width == 0 || frame.height == 0 {
            return;
        }

        let rot = normalize_rotation_degrees(rotation_degrees);
        let painter = ui.painter().with_clip_rect(clip_rect);
        if self.wgpu_available {
            let cb = create_gpu_video_paint_callback_full(
                video_rect,
                Arc::clone(frame),
                frame_seq,
                adjustments,
                self.tonemap,
                self.sdr_white_nits,
                self.primaries_override,
                rot,
                self.cube_lut.clone(),
                self.lut_intensity,
                self.lut_generation,
            );
            painter.add(cb);
        } else {
            let effective_rot =
                normalize_rotation_degrees(rot + i32::from(adjustments.normalized_rotation()));
            self.prepare_fallback_texture(ui.ctx(), frame, adjustments);
            if let Some(ref tex) = self.fallback_texture {
                paint_transformed_texture(
                    &painter,
                    tex.id(),
                    video_rect,
                    effective_rot,
                    adjustments.flip_horizontal,
                    adjustments.flip_vertical,
                );
            }
        }
    }
}

/// Helper constructing default SDR BT.709 colorimetry for tests and callers.
pub fn sdr_bt709_colorimetry() -> VideoColorimetry {
    VideoColorimetry {
        color_space: VideoColorSpace::Bt709,
        color_range: VideoColorRange::Limited,
        transfer: VideoTransferFunction::Sdr,
        primaries: syncverse_codecs::VideoColorPrimaries::Bt709,
        bit_depth: 8,
        max_cll_nits: None,
        mastering_max_nits: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syncverse_codecs::VideoColorPrimaries;

    #[test]
    fn test_wgsl_shader_contains_required_entrypoints_and_features() {
        assert!(GPU_VIDEO_WGSL.contains("struct VideoUniforms"));
        assert!(GPU_VIDEO_WGSL.contains("post_params: vec4<f32>"));
        assert!(GPU_VIDEO_WGSL.contains("@vertex"));
        assert!(GPU_VIDEO_WGSL.contains("fn vs_main("));
        assert!(GPU_VIDEO_WGSL.contains("@fragment"));
        assert!(GPU_VIDEO_WGSL.contains("fn fs_main("));
        assert!(GPU_VIDEO_WGSL.contains("sample_p010_y"));
        assert!(GPU_VIDEO_WGSL.contains("sample_p010_uv"));
        assert!(GPU_VIDEO_WGSL.contains("sample_y_at"));
        assert!(GPU_VIDEO_WGSL.contains("ign_hash"));
        assert!(GPU_VIDEO_WGSL.contains("pq_eotf_nits"));
        assert!(GPU_VIDEO_WGSL.contains("pq_oetf_from_nits"));
        assert!(GPU_VIDEO_WGSL.contains("hlg_inverse_oetf"));
        assert!(GPU_VIDEO_WGSL.contains("tonemap_bt2390"));
        assert!(GPU_VIDEO_WGSL.contains("tonemap_hable"));
        assert!(GPU_VIDEO_WGSL.contains("tonemap_reinhard"));
        assert!(GPU_VIDEO_WGSL.contains("bt2020_to_bt709"));

        // Verify balanced braces in WGSL source
        let open_braces = GPU_VIDEO_WGSL.chars().filter(|&c| c == '{').count();
        let close_braces = GPU_VIDEO_WGSL.chars().filter(|&c| c == '}').count();
        assert_eq!(open_braces, close_braces, "WGSL shader braces must be balanced");
    }

    #[test]
    fn test_uniform_buffer_16_byte_std140_alignment_and_serialization() {
        assert_eq!(std::mem::size_of::<VideoShaderUniforms>(), 144);
        assert_eq!(std::mem::size_of::<VideoShaderUniforms>() % 16, 0);
        assert_eq!(VideoShaderUniforms::SIZE_BYTES, 144);

        let colorimetry = VideoColorimetry {
            color_space: VideoColorSpace::Bt2020Ncl,
            color_range: VideoColorRange::Limited,
            transfer: VideoTransferFunction::Pq,
            primaries: VideoColorPrimaries::Bt2020,
            bit_depth: 10,
            max_cll_nits: Some(2000.0),
            mastering_max_nits: Some(4000.0),
        };
        let frame = VideoFramePlanar::new(1920, 1080, 1000, 1, PlanarPixelFormat::P010Le, colorimetry);
        let adj = VideoColorAdjustments {
            enabled: true,
            brightness: 0.1,
            contrast: 1.25,
            saturation: 1.15,
            gamma: 2.0,
            sharpness: 0.65,
            deband_threshold: 0.4,
            deband_grain: 0.2,
            scaling_filter: VideoScalingFilter::Bilinear,
            ..Default::default()
        };

        let uniforms = VideoShaderUniforms::from_frame(&frame, &adj, ToneMapOperator::Bt2390, false);
        let expected_packed_range_primaries =
            SHADER_RANGE_LIMITED | (SHADER_PRIMARIES_BT2020 << SHADER_PRIMARIES_SHIFT);
        assert_eq!(
            uniforms.color_params,
            [
                SHADER_PIXEL_FORMAT_P010LE,
                SHADER_COLOR_SPACE_BT2020,
                expected_packed_range_primaries,
                SHADER_TRANSFER_PQ,
            ]
        );
        assert_eq!(uniforms.tonemap_params[0], ToneMapOperator::Bt2390.as_shader_f32());
        assert!((uniforms.tonemap_params[2] - 2000.0).abs() < 1e-4);
        assert!((uniforms.adjustments[0] - 0.1).abs() < 1e-5);
        assert!((uniforms.adjustments[1] - 1.25).abs() < 1e-5);
        assert!((uniforms.adjustments[2] - 1.15).abs() < 1e-5);
        assert!((uniforms.adjustments[3] - 0.5).abs() < 1e-5); // inv_gamma = 1 / 2.0
        assert!((uniforms.post_params[0] - 0.65).abs() < 1e-5);
        assert!((uniforms.post_params[1] - 0.4).abs() < 1e-5);
        assert!((uniforms.post_params[2] - 0.2).abs() < 1e-5);
        assert_eq!(uniforms.post_params[3], 0.0);

        let native = uniforms.with_native_p010(true);
        assert_eq!(native.color_params[0], SHADER_PIXEL_FORMAT_P010LE_NATIVE16);

        let bytes = uniforms.to_bytes();
        assert_eq!(bytes.len(), 144);
        assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), SHADER_PIXEL_FORMAT_P010LE);
        assert_eq!(u32::from_le_bytes(bytes[4..8].try_into().unwrap()), SHADER_COLOR_SPACE_BT2020);
        assert_eq!(
            u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
            expected_packed_range_primaries
        );
        assert_eq!(u32::from_le_bytes(bytes[12..16].try_into().unwrap()), SHADER_TRANSFER_PQ);
        assert!((f32::from_le_bytes(bytes[80..84].try_into().unwrap()) - 0.65).abs() < 1e-5);
        assert!((f32::from_le_bytes(bytes[84..88].try_into().unwrap()) - 0.4).abs() < 1e-5);
        assert!((f32::from_le_bytes(bytes[88..92].try_into().unwrap()) - 0.2).abs() < 1e-5);
    }

    #[test]
    fn test_color_matrix_math_bt601_bt709_bt2020_and_range() {
        // Limited-range reference black (Y=16/255, Cb=128/255, Cr=128/255) -> (0, 0, 0)
        for space in [
            VideoColorSpace::Bt601,
            VideoColorSpace::Bt709,
            VideoColorSpace::Bt2020Ncl,
        ] {
            let black = yuv_to_rgb_f32(16.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0, space, false);
            assert!(black[0].abs() < 1e-4 && black[1].abs() < 1e-4 && black[2].abs() < 1e-4);

            // Limited-range reference white (Y=235/255, Cb=128/255, Cr=128/255) -> (1, 1, 1)
            let white = yuv_to_rgb_f32(235.0 / 255.0, 128.0 / 255.0, 128.0 / 255.0, space, false);
            assert!((white[0] - 1.0).abs() < 1e-4);
            assert!((white[1] - 1.0).abs() < 1e-4);
            assert!((white[2] - 1.0).abs() < 1e-4);

            // Full-range reference white (Y=1.0, Cb=0.5, Cr=0.5) -> (1, 1, 1)
            let full_white = yuv_to_rgb_f32(1.0, 0.5, 0.5, space, true);
            assert!((full_white[0] - 1.0).abs() < 1e-4);
            assert!((full_white[1] - 1.0).abs() < 1e-4);
            assert!((full_white[2] - 1.0).abs() < 1e-4);
        }

        // Non-clamping red chroma differs distinctly between BT.601 and BT.709 matrices
        let red_601 = yuv_to_rgb_f32(0.5, 0.3, 0.75, VideoColorSpace::Bt601, true);
        let red_709 = yuv_to_rgb_f32(0.5, 0.3, 0.75, VideoColorSpace::Bt709, true);
        assert!((red_601[0] - red_709[0]).abs() > 0.03);
    }

    #[test]
    fn test_hdr_pq_hlg_and_tonemapping_curves() {
        // PQ ST 2084: 0 -> 0 nits, 1.0 -> 10000 nits, ~0.58 -> ~203 nits
        assert!(pq_eotf_to_nits(0.0).abs() < 1e-4);
        assert!((pq_eotf_to_nits(1.0) - 10_000.0).abs() < 1.0);
        let nits_mid = pq_eotf_to_nits(0.58069);
        assert!(nits_mid > 180.0 && nits_mid < 230.0, "PQ 0.58 should be ~203 nits, got {nits_mid}");

        // HLG: monotonic [0, 1] -> [0, 1]
        assert_eq!(hlg_inverse_oetf(0.0), 0.0);
        assert!((hlg_inverse_oetf(0.5) - (1.0 / 12.0)).abs() < 1e-5);
        assert!((hlg_inverse_oetf(1.0) - 1.0).abs() < 1e-3);

        // Hable and Reinhard compress high HDR peaks into [0, 1] monotonically
        let h_lo = tonemap_hable([0.5, 0.5, 0.5]);
        let h_hi = tonemap_hable([5.0, 5.0, 5.0]);
        assert!(h_lo[0] > 0.0 && h_lo[0] < h_hi[0] && h_hi[0] <= 1.0);

        let r_lo = tonemap_reinhard([1.0, 1.0, 1.0]);
        let r_hi = tonemap_reinhard([10.0, 10.0, 10.0]);
        assert!((r_lo[0] - 0.5).abs() < 1e-5);
        assert!(r_hi[0] > r_lo[0] && r_hi[0] < 1.0);
    }

    #[test]
    fn test_cpu_fallback_planar_i420_nv12_p010le_and_headless_paint() {
        // 1. I420 white frame
        let mut i420 = VideoFramePlanar::new(
            4,
            4,
            100,
            1,
            PlanarPixelFormat::Yuv420p8,
            sdr_bt709_colorimetry(),
        );
        for y in 0..4 {
            for x in 0..4 {
                i420.y_plane[y * i420.stride_y + x] = 235;
            }
        }
        for y in 0..2 {
            for x in 0..2 {
                i420.uv_plane[y * i420.stride_uv + x] = 128;
                i420.v_plane.as_mut().unwrap()[y * i420.stride_v + x] = 128;
            }
        }
        let rgba_i420 = convert_planar_frame_cpu(&i420, &VideoColorAdjustments::default(), ToneMapOperator::Hable);
        assert_eq!(rgba_i420.width, 4);
        assert_eq!(rgba_i420.height, 4);
        assert!(rgba_i420.data[0] >= 254 && rgba_i420.data[1] >= 254 && rgba_i420.data[2] >= 254);

        // 2. NV12 mid-gray frame
        let mut nv12 = VideoFramePlanar::new(
            4,
            4,
            200,
            1,
            PlanarPixelFormat::Nv12,
            sdr_bt709_colorimetry(),
        );
        for y in 0..4 {
            for x in 0..4 {
                nv12.y_plane[y * nv12.stride_y + x] = 126;
            }
        }
        for y in 0..2 {
            for x in 0..2 {
                nv12.uv_plane[y * nv12.stride_uv + x * 2] = 128;
                nv12.uv_plane[y * nv12.stride_uv + x * 2 + 1] = 128;
            }
        }
        let rgba_nv12 = convert_planar_frame_cpu(&nv12, &VideoColorAdjustments::default(), ToneMapOperator::Hable);
        assert!((rgba_nv12.data[0] as i32 - 128).abs() <= 2);

        // 3. P010LE HDR PQ frame with Reinhard and BT.2390 tone-mapping
        let hdr_color = VideoColorimetry {
            color_space: VideoColorSpace::Bt2020Ncl,
            color_range: VideoColorRange::Limited,
            transfer: VideoTransferFunction::Pq,
            primaries: VideoColorPrimaries::Bt2020,
            bit_depth: 10,
            max_cll_nits: Some(4000.0),
            mastering_max_nits: Some(4000.0),
        };
        let mut p010 = VideoFramePlanar::new(4, 4, 300, 2, PlanarPixelFormat::P010Le, hdr_color);
        let y_word: u16 = 500 << 6;
        let c_word: u16 = 512 << 6;
        for y in 0..4 {
            for x in 0..4 {
                let off = y * p010.stride_y + x * 2;
                p010.y_plane[off..off + 2].copy_from_slice(&y_word.to_le_bytes());
            }
        }
        for y in 0..2 {
            for x in 0..2 {
                let off = y * p010.stride_uv + x * 4;
                p010.uv_plane[off..off + 2].copy_from_slice(&c_word.to_le_bytes());
                p010.uv_plane[off + 2..off + 4].copy_from_slice(&c_word.to_le_bytes());
            }
        }
        let rgba_hdr = convert_planar_frame_cpu(&p010, &VideoColorAdjustments::default(), ToneMapOperator::Reinhard);
        assert!(rgba_hdr.data[0] > 40 && rgba_hdr.data[0] < 245);
        assert_eq!(rgba_hdr.data[3], 255);

        // 4. Headless egui CPU fallback path via GpuVideoPresenter
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(320.0, 180.0));
        let mut presenter = GpuVideoPresenter::new(false);
        assert!(!presenter.is_wgpu_available());
        let arc_frame = Arc::new(i420);
        let raw = egui::RawInput {
            screen_rect: Some(rect),
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            presenter.paint_planar(ui, rect, rect, &arc_frame, VideoColorAdjustments::default());
        });
        out.textures_delta.clear();
        assert!(presenter.has_fallback_texture());
    }

    #[test]
    fn test_rotation_normalization_and_uv_transforms() {
        assert_eq!(normalize_rotation_degrees(0), 0);
        assert_eq!(normalize_rotation_degrees(90), 90);
        assert_eq!(normalize_rotation_degrees(180), 180);
        assert_eq!(normalize_rotation_degrees(270), 270);
        assert_eq!(normalize_rotation_degrees(360), 0);
        assert_eq!(normalize_rotation_degrees(450), 90);
        assert_eq!(normalize_rotation_degrees(-90), 270);
        assert_eq!(normalize_rotation_degrees(-180), 180);
        assert_eq!(normalize_rotation_degrees(-270), 90);
        assert_eq!(normalize_rotation_degrees(-360), 0);
        assert_eq!(normalize_rotation_degrees(44), 0);
        assert_eq!(normalize_rotation_degrees(45), 90);
        assert_eq!(normalize_rotation_degrees(315), 0);
        let min_norm = normalize_rotation_degrees(i32::MIN);
        assert!(matches!(min_norm, 0 | 90 | 180 | 270));

        // 0° identity: [TL, TR, BR, BL]
        assert_eq!(
            rotated_quad_uvs(0),
            [
                egui::pos2(0.0, 0.0),
                egui::pos2(1.0, 0.0),
                egui::pos2(1.0, 1.0),
                egui::pos2(0.0, 1.0),
            ]
        );
        // 90° CW: TL samples src BL (0,1), TR samples src TL (0,0), BR samples src TR (1,0), BL samples src BR (1,1)
        assert_eq!(
            rotated_quad_uvs(90),
            [
                egui::pos2(0.0, 1.0),
                egui::pos2(0.0, 0.0),
                egui::pos2(1.0, 0.0),
                egui::pos2(1.0, 1.0),
            ]
        );
        // 180°: TL->(1,1), TR->(0,1), BR->(0,0), BL->(1,0)
        assert_eq!(
            rotated_quad_uvs(180),
            [
                egui::pos2(1.0, 1.0),
                egui::pos2(0.0, 1.0),
                egui::pos2(0.0, 0.0),
                egui::pos2(1.0, 0.0),
            ]
        );
        // 270° CW: TL->(1,0), TR->(1,1), BR->(0,1), BL->(0,0)
        assert_eq!(
            rotated_quad_uvs(270),
            [
                egui::pos2(1.0, 0.0),
                egui::pos2(1.0, 1.0),
                egui::pos2(0.0, 1.0),
                egui::pos2(0.0, 0.0),
            ]
        );

        // Verify C4 cyclic group property: applying 90° four times returns exact identity
        let mut p = (0.25_f32, 0.75_f32);
        for _ in 0..4 {
            p = rotate_uv_coords(p.0, p.1, 90);
        }
        assert!((p.0 - 0.25).abs() < 1e-6);
        assert!((p.1 - 0.75).abs() < 1e-6);

        // Verify WGSL shader contains UV rotation entrypoint & uniform extraction
        assert!(GPU_VIDEO_WGSL.contains("fn rotate_uv("));
        assert!(GPU_VIDEO_WGSL.contains("rotation_quadrants"));
    }

    #[test]
    fn test_uniforms_rotation_and_color_adjustments_packing() {
        let colorimetry = VideoColorimetry {
            color_space: VideoColorSpace::Bt709,
            color_range: VideoColorRange::Full,
            transfer: VideoTransferFunction::Sdr,
            primaries: VideoColorPrimaries::Bt709,
            bit_depth: 8,
            max_cll_nits: None,
            mastering_max_nits: None,
        };
        let frame = VideoFramePlanar::new(1280, 720, 42, 1, PlanarPixelFormat::Nv12, colorimetry);
        let adj = VideoColorAdjustments {
            enabled: true,
            brightness: -0.2,
            contrast: 1.4,
            saturation: 0.75,
            gamma: 1.25,
            sharpness: 0.5,
            deband_threshold: 0.3,
            deband_grain: 0.1,
            scaling_filter: VideoScalingFilter::Bilinear,
            ..Default::default()
        };

        for (input_deg, expected_deg) in [(0, 0), (90, 90), (180, 180), (270, 270), (-90, 270)] {
            let u = VideoShaderUniforms::from_frame_with_rotation(
                &frame,
                &adj,
                ToneMapOperator::None,
                true,
                input_deg,
            );
            assert_eq!(std::mem::size_of_val(&u), VideoShaderUniforms::SIZE_BYTES);
            assert_eq!(u.color_params[0], SHADER_PIXEL_FORMAT_NV12);
            assert_eq!(u.color_params[2] & 0xFF, SHADER_RANGE_FULL);
            assert_eq!(u.rotation_degrees(), expected_deg);
            assert!((u.adjustments[0] - (-0.2)).abs() < 1e-5);
            assert!((u.adjustments[1] - 1.4).abs() < 1e-5);
            assert!((u.adjustments[2] - 0.75).abs() < 1e-5);
            assert!((u.adjustments[3] - 0.8).abs() < 1e-5);
            assert_eq!(u.tonemap_params[3], 1.0);
            assert!((u.post_params[0] - 0.5).abs() < 1e-5);
            assert!((u.post_params[1] - 0.3).abs() < 1e-5);
            assert!((u.post_params[2] - 0.1).abs() < 1e-5);
        }

        // Disabled adjustments pack neutral identity values
        let disabled = VideoColorAdjustments {
            enabled: false,
            brightness: 0.9,
            contrast: 0.1,
            saturation: 2.5,
            gamma: 0.5,
            sharpness: 0.9,
            deband_threshold: 0.8,
            deband_grain: 0.7,
            scaling_filter: VideoScalingFilter::BicubicCatmullRom,
            ..Default::default()
        };
        let u_neutral = VideoShaderUniforms::from_frame_with_rotation(
            &frame,
            &disabled,
            ToneMapOperator::Hable,
            false,
            90,
        );
        assert_eq!(u_neutral.adjustments, [0.0, 1.0, 1.0, 1.0]);
        assert_eq!(u_neutral.post_params, [0.0, 0.0, 0.0, 0.0]);
        assert_eq!(u_neutral.rotation_degrees(), 90);
    }

    #[test]
    fn test_paint_planar_rotated_fallback_mesh_uvs_and_wgpu_callback_path() {
        let mut frame = VideoFramePlanar::new(
            4,
            4,
            100,
            1,
            PlanarPixelFormat::Yuv420p8,
            sdr_bt709_colorimetry(),
        );
        for y in 0..4 {
            for x in 0..4 {
                frame.y_plane[y * frame.stride_y + x] = 128;
            }
        }
        let arc_frame = Arc::new(frame);
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200.0, 200.0));

        // 1. CPU fallback path with 90°/180°/270° emits Mesh with rotated UVs
        let mut presenter = GpuVideoPresenter::new(false);
        for rot in [90, 180, 270] {
            let raw = egui::RawInput {
                screen_rect: Some(rect),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| {
                presenter.paint_planar_rotated(
                    ui,
                    rect,
                    rect,
                    &arc_frame,
                    VideoColorAdjustments::default(),
                    rot,
                );
            });
            out.textures_delta.clear();
            let expected_uvs = rotated_quad_uvs(rot);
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
            assert!(found_mesh, "Expected rotated Mesh UVs for {rot}°");
        }
        assert!(presenter.has_fallback_texture());

        // 2. Changing color adjustments or scaling filter invalidates CPU fallback cache and re-converts
        let prev_key = presenter.last_fallback_key;
        let bright = VideoColorAdjustments {
            enabled: true,
            brightness: 0.35,
            ..Default::default()
        };
        presenter.prepare_fallback_texture(&ctx, &arc_frame, bright);
        assert_ne!(presenter.last_fallback_key, prev_key);

        let key_before_scaler = presenter.last_fallback_key;
        let bicubic = VideoColorAdjustments {
            scaling_filter: VideoScalingFilter::BicubicCatmullRom,
            sharpness: 0.75,
            deband_threshold: 0.4,
            deband_grain: 0.2,
            ..bright
        };
        presenter.prepare_fallback_texture(&ctx, &arc_frame, bicubic);
        assert_eq!(
            presenter.last_fallback_key, key_before_scaler,
            "GPU-only post-params (scaling_filter/sharpness/deband) must not invalidate FallbackCacheKey"
        );

        // 3. wgpu path emits PaintCallback and performs zero CPU fallback conversion
        let mut gpu_presenter = GpuVideoPresenter::new(true);
        let raw = egui::RawInput {
            screen_rect: Some(rect),
            ..Default::default()
        };
        let mut out_gpu = ctx.run_ui(raw, |ui| {
            gpu_presenter.paint_planar_rotated(ui, rect, rect, &arc_frame, bright, 90);
        });
        out_gpu.textures_delta.clear();
        assert!(
            !gpu_presenter.has_fallback_texture(),
            "wgpu path must not run CPU fallback conversion"
        );
        let has_callback = out_gpu
            .shapes
            .iter()
            .any(|cs| matches!(cs.shape, egui::epaint::Shape::Callback(_)));
        assert!(has_callback, "wgpu path must emit a PaintCallback");
    }

    #[test]
    fn test_bt2390_hue_preservation_monotonicity_and_cas_luma() {
        // PQ OETF <-> EOTF round-trip accuracy
        for nits in [10.0f32, 203.0, 1000.0, 4000.0, 10_000.0] {
            let pq = pq_oetf_from_nits(nits);
            let rt = pq_eotf_to_nits(pq);
            assert!(
                (rt - nits).abs() / nits.max(1.0) < 1e-3,
                "PQ round-trip mismatch at {nits} nits: got {rt}"
            );
        }

        // BT.2390 preserves exact chromaticity / hue ratios (R:G:B) on bright HDR highlights
        let hdr_orange = [6.0, 3.0, 1.5]; // ratio 4 : 2 : 1
        let mapped = tonemap_bt2390(hdr_orange, DEFAULT_SDR_WHITE_NITS, 4000.0);
        assert!(mapped[0] > 0.5 && mapped[0] <= 1.0);
        assert!(((mapped[0] / mapped[1]) - 2.0).abs() < 1e-5);
        assert!(((mapped[1] / mapped[2]) - 2.0).abs() < 1e-5);

        // Monotonic luminance roll-off from 0.1x to 20x SDR white on a 4000-nit master
        let mut prev = 0.0f32;
        for step in [0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 19.7] {
            let out = tonemap_bt2390([step, step, step], DEFAULT_SDR_WHITE_NITS, 4000.0);
            assert!(out[0] >= prev && out[0] <= 1.0);
            prev = out[0];
        }

        // Higher mastering peak compresses mid-bright HDR highlights more gently than lower peak
        let m_1000 = tonemap_bt2390([4.0, 4.0, 4.0], DEFAULT_SDR_WHITE_NITS, 1000.0);
        let m_4000 = tonemap_bt2390([4.0, 4.0, 4.0], DEFAULT_SDR_WHITE_NITS, 4000.0);
        assert!(m_1000[0] > m_4000[0]);

        // CAS 5-tap luma preserves flat fields and enhances local contrast at edges
        assert!((cas_luma_5tap(0.5, 0.5, 0.5, 0.5, 0.5, 1.0) - 0.5).abs() < 1e-5);
        assert!((cas_luma_5tap(0.6, 0.4, 0.4, 0.4, 0.4, 0.0) - 0.6).abs() < 1e-5);
        let sharp = cas_luma_5tap(0.6, 0.4, 0.4, 0.4, 0.4, 0.8);
        assert!(sharp > 0.6 && sharp <= 1.0);
    }
}
