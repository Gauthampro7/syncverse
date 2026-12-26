//! Real-time video picture adjustments (brightness, contrast, saturation, gamma, scaling,
//! geometry transforms, and GPU spatial deinterlacing) with LUT acceleration.

/// Single-pass GPU spatial deinterlacing mode for interlaced video streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoDeinterlaceMode {
    /// Deinterlacing disabled (zero extra GPU texture taps or arithmetic).
    #[default]
    Off,
    /// Single-pass 3-tap adaptive spatial bob/weave anti-combing filter on luma and chroma.
    BobSpatial,
}

impl VideoDeinterlaceMode {
    /// All supported GPU deinterlacing modes in UI display order.
    pub const ALL: [Self; 2] = [Self::Off, Self::BobSpatial];

    /// Human-readable display label for menus and picture-adjustment controls.
    #[inline]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::BobSpatial => "Bob / Spatial (GPU)",
        }
    }

    /// Returns `true` when GPU spatial deinterlacing is active.
    #[inline]
    pub const fn is_enabled(&self) -> bool {
        !matches!(self, Self::Off)
    }

    /// Returns the WGSL uniform integer discriminant (`0` = Off, `1` = BobSpatial).
    #[inline]
    pub const fn as_shader_u32(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::BobSpatial => 1,
        }
    }
}

/// GPU texture upscaling filter mode for planar video presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoScalingFilter {
    /// Default hardware single-tap bilinear filtering (zero extra GPU cost).
    #[default]
    Bilinear,
    /// Single-pass 5-tap optimized bilinear-fetched Catmull-Rom bicubic luma upscaler
    /// for sharp upscaling (e.g. anime / 720p→4K) without extra render passes.
    BicubicCatmullRom,
}

impl VideoScalingFilter {
    /// All supported GPU video scaling filters in UI display order.
    pub const ALL: [Self; 2] = [Self::Bilinear, Self::BicubicCatmullRom];

    /// Human-readable display label for menus and picture-adjustment controls.
    #[inline]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Bilinear => "Bilinear (Fast)",
            Self::BicubicCatmullRom => "Catmull-Rom Bicubic (Sharp)",
        }
    }

    /// Returns the WGSL uniform scalar discriminant (`0.0` = Bilinear, `1.0` = Catmull-Rom Bicubic).
    #[inline]
    pub const fn as_shader_f32(self) -> f32 {
        match self {
            Self::Bilinear => 0.0,
            Self::BicubicCatmullRom => 1.0,
        }
    }

    /// Returns the integer uniform discriminant (`0` = Bilinear, `1` = Catmull-Rom Bicubic).
    #[inline]
    pub const fn as_shader_u32(self) -> u32 {
        match self {
            Self::Bilinear => 0,
            Self::BicubicCatmullRom => 1,
        }
    }
}

/// Real-time video picture color adjustments.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoColorAdjustments {
    /// Whether color adjustment post-processing is enabled.
    pub enabled: bool,
    /// Brightness offset in range [-1.0, 1.0], default 0.0.
    pub brightness: f32,
    /// Contrast multiplier in range [0.0, 2.0], default 1.0.
    pub contrast: f32,
    /// Saturation multiplier in range [0.0, 3.0], default 1.0.
    pub saturation: f32,
    /// Gamma correction power in range [0.2, 2.5], default 1.0.
    pub gamma: f32,
    /// FidelityFX Contrast Adaptive Sharpening (CAS) strength in range [0.0, 1.0], default 0.0.
    pub sharpness: f32,
    /// Stochastic debanding threshold in range [0.0, 1.0], default 0.0.
    pub deband_threshold: f32,
    /// Debanding triangular dither / grain amplitude in range [0.0, 1.0], default 0.0.
    pub deband_grain: f32,
    /// GPU texture upscaling filter mode, default [`VideoScalingFilter::Bilinear`].
    pub scaling_filter: VideoScalingFilter,
    /// Mirror video horizontally across the vertical center axis (`uv.x = 1.0 - uv.x`), default `false`.
    pub flip_horizontal: bool,
    /// Mirror video vertically across the horizontal center axis (`uv.y = 1.0 - uv.y`), default `false`.
    pub flip_vertical: bool,
    /// User-applied clockwise video rotation in degrees (`0`, `90`, `180`, or `270`), default `0`.
    pub user_rotation_degrees: u16,
    /// Single-pass GPU spatial deinterlacing mode, default [`VideoDeinterlaceMode::Off`].
    pub deinterlace: VideoDeinterlaceMode,
}

impl Default for VideoColorAdjustments {
    fn default() -> Self {
        Self {
            enabled: false,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            gamma: 1.0,
            sharpness: 0.0,
            deband_threshold: 0.0,
            deband_grain: 0.0,
            scaling_filter: VideoScalingFilter::Bilinear,
            flip_horizontal: false,
            flip_vertical: false,
            user_rotation_degrees: 0,
            deinterlace: VideoDeinterlaceMode::Off,
        }
    }
}

impl VideoColorAdjustments {
    /// Constructs default (identity) video adjustments.
    pub fn new() -> Self {
        Self::default()
    }

    /// Normalizes [`Self::user_rotation_degrees`] modulo 360° to the nearest cardinal clockwise
    /// quadrant (`0`, `90`, `180`, or `270`).
    #[inline]
    pub fn normalized_rotation(&self) -> u16 {
        ((((u32::from(self.user_rotation_degrees) % 360) + 45) / 90) % 4 * 90) as u16
    }

    /// Advances [`Self::user_rotation_degrees`] clockwise by 90°, normalized to `0`/`90`/`180`/`270`.
    #[inline]
    pub fn rotate_cw_90(&mut self) {
        self.user_rotation_degrees = (self.normalized_rotation() + 90) % 360;
    }

    /// Combines a container/stream metadata rotation (`container_rotation`) with the user's live
    /// rotation override (`(container_rotation + user_rotation_degrees) % 360`), normalized to
    /// `0`, `90`, `180`, or `270` degrees clockwise.
    #[inline]
    pub fn effective_rotation(&self, container_rotation: u16) -> u16 {
        let base = (((u32::from(container_rotation) % 360) + 45) / 90) % 4 * 90;
        let user = u32::from(self.normalized_rotation());
        ((base + user) % 360) as u16
    }

    /// Resets all adjustment sliders, scaling filters, geometry transforms, and deinterlacing
    /// back to their neutral identity values.
    pub fn reset(&mut self) {
        self.brightness = 0.0;
        self.contrast = 1.0;
        self.saturation = 1.0;
        self.gamma = 1.0;
        self.sharpness = 0.0;
        self.deband_threshold = 0.0;
        self.deband_grain = 0.0;
        self.scaling_filter = VideoScalingFilter::Bilinear;
        self.flip_horizontal = false;
        self.flip_vertical = false;
        self.user_rotation_degrees = 0;
        self.deinterlace = VideoDeinterlaceMode::Off;
    }

    /// Returns `true` if the color-grading sliders (brightness, contrast, saturation, gamma)
    /// are inactive or at neutral identity values.
    #[inline]
    fn is_color_grading_identity(&self) -> bool {
        if !self.enabled {
            return true;
        }
        self.brightness.abs() < 0.005
            && (self.contrast - 1.0).abs() < 0.005
            && (self.saturation - 1.0).abs() < 0.005
            && (self.gamma - 1.0).abs() < 0.005
    }

    /// Returns `true` if the configuration results in a bit-exact no-op identity transformation
    /// across color grading, post-processing, geometry transforms, and deinterlacing.
    pub fn is_identity(&self) -> bool {
        if self.flip_horizontal
            || self.flip_vertical
            || self.normalized_rotation() != 0
            || self.deinterlace.is_enabled()
        {
            return false;
        }
        if !self.enabled {
            return true;
        }
        self.brightness.abs() < 0.005
            && (self.contrast - 1.0).abs() < 0.005
            && (self.saturation - 1.0).abs() < 0.005
            && (self.gamma - 1.0).abs() < 0.005
            && self.sharpness.abs() < 0.005
            && self.deband_threshold.abs() < 0.005
            && self.deband_grain.abs() < 0.005
            && self.scaling_filter == VideoScalingFilter::Bilinear
    }

    /// Computes a 256-entry lookup table for the non-linear brightness, contrast, and gamma stage.
    pub fn compute_lut(&self) -> [u8; 256] {
        let mut lut = [0u8; 256];
        let contrast = self.contrast.clamp(0.0, 2.0);
        let brightness = self.brightness.clamp(-1.0, 1.0);
        let gamma = self.gamma.clamp(0.2, 2.5);
        let inv_gamma = if (gamma - 1.0).abs() > 0.005 {
            1.0 / gamma
        } else {
            1.0
        };

        for (i, slot) in lut.iter_mut().enumerate() {
            let mut v = (i as f32) / 255.0;
            // Contrast centered around 0.5 + brightness shift
            v = (v - 0.5) * contrast + 0.5 + brightness;
            let clamped = v.clamp(0.0, 1.0);
            let final_val = if inv_gamma != 1.0 && clamped > 0.0 {
                clamped.powf(inv_gamma)
            } else {
                clamped
            };
            *slot = (final_val * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
        }
        lut
    }

    /// Applies brightness, contrast, gamma, and saturation adjustments from `src` to `dst`.
    ///
    /// If `stride == width * 4`, reads contiguously; otherwise unpacks row padding.
    pub fn apply_to_rgba(
        &self,
        src: &[u8],
        dst: &mut Vec<u8>,
        width: usize,
        height: usize,
        stride: usize,
    ) {
        let total_bytes = width * height * 4;
        dst.clear();
        dst.reserve(total_bytes);

        if self.is_color_grading_identity() {
            if stride == width * 4 {
                dst.extend_from_slice(&src[..total_bytes]);
            } else {
                for y in 0..height {
                    let start = y * stride;
                    let end = start + width * 4;
                    dst.extend_from_slice(&src[start..end]);
                }
            }
            return;
        }

        let lut = self.compute_lut();
        let sat = self.saturation.clamp(0.0, 3.0);
        let has_saturation = (sat - 1.0).abs() >= 0.01;
        let sat_q8 = (sat * 256.0 + 0.5) as i32;

        dst.resize(total_bytes, 0);
        let out = dst.as_mut_slice();

        for y in 0..height {
            let in_row = &src[y * stride..y * stride + width * 4];
            let out_row = &mut out[y * width * 4..(y + 1) * width * 4];

            for x in 0..width {
                let px_in = &in_row[x * 4..x * 4 + 4];
                let px_out = &mut out_row[x * 4..x * 4 + 4];

                let mut r = lut[px_in[0] as usize] as i32;
                let mut g = lut[px_in[1] as usize] as i32;
                let mut b = lut[px_in[2] as usize] as i32;
                let a = px_in[3];

                if has_saturation {
                    // Q8 standard Rec.601/709 luma approximation: Y = (77*R + 150*G + 29*B) >> 8
                    let y_luma = (77 * r + 150 * g + 29 * b) >> 8;
                    r = y_luma + (((r - y_luma) * sat_q8) >> 8);
                    g = y_luma + (((g - y_luma) * sat_q8) >> 8);
                    b = y_luma + (((b - y_luma) * sat_q8) >> 8);
                    r = r.clamp(0, 255);
                    g = g.clamp(0, 255);
                    b = b.clamp(0, 255);
                }

                px_out[0] = r as u8;
                px_out[1] = g as u8;
                px_out[2] = b as u8;
                px_out[3] = a;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_video_adjustments_default_and_identity() {
        let adj = VideoColorAdjustments::default();
        assert!(!adj.enabled);
        assert_eq!(adj.sharpness, 0.0);
        assert_eq!(adj.deband_threshold, 0.0);
        assert_eq!(adj.deband_grain, 0.0);
        assert!(adj.is_identity());

        let mut adj_enabled = VideoColorAdjustments {
            enabled: true,
            ..Default::default()
        };
        assert!(adj_enabled.is_identity());

        adj_enabled.brightness = 0.1;
        assert!(!adj_enabled.is_identity());
        adj_enabled.reset();
        assert!(adj_enabled.is_identity());

        adj_enabled.sharpness = 0.5;
        assert!(!adj_enabled.is_identity());
        adj_enabled.reset();
        assert!(adj_enabled.is_identity());

        adj_enabled.deband_threshold = 0.25;
        assert!(!adj_enabled.is_identity());
        adj_enabled.reset();
        assert!(adj_enabled.is_identity());

        adj_enabled.deband_grain = 0.15;
        assert!(!adj_enabled.is_identity());
        adj_enabled.reset();
        assert!(adj_enabled.is_identity());

        adj_enabled.scaling_filter = VideoScalingFilter::BicubicCatmullRom;
        assert!(!adj_enabled.is_identity());
        adj_enabled.reset();
        assert_eq!(adj_enabled.scaling_filter, VideoScalingFilter::Bilinear);
        assert!(adj_enabled.is_identity());

        // Geometry transforms & deinterlacing are tracked independently of color-grading `enabled`
        let mut geom = VideoColorAdjustments {
            flip_horizontal: true,
            ..Default::default()
        };
        assert!(!geom.is_identity());
        geom.reset();
        assert!(geom.is_identity());

        geom.flip_vertical = true;
        assert!(!geom.is_identity());
        geom.reset();
        assert!(geom.is_identity());

        geom.rotate_cw_90();
        assert_eq!(geom.user_rotation_degrees, 90);
        assert_eq!(geom.effective_rotation(90), 180);
        assert!(!geom.is_identity());
        geom.reset();
        assert_eq!(geom.user_rotation_degrees, 0);
        assert!(geom.is_identity());

        geom.deinterlace = VideoDeinterlaceMode::BobSpatial;
        assert!(!geom.is_identity());
        geom.reset();
        assert_eq!(geom.deinterlace, VideoDeinterlaceMode::Off);
        assert!(geom.is_identity());
    }

    #[test]
    fn test_lut_contrast_and_brightness() {
        let adj = VideoColorAdjustments {
            enabled: true,
            brightness: 0.1,
            ..Default::default()
        };
        let lut = adj.compute_lut();
        // Midpoint 128 should be brighter
        assert!(lut[128] > 128);

        let adj_dark = VideoColorAdjustments {
            enabled: true,
            brightness: -0.1,
            ..Default::default()
        };
        let lut_dark = adj_dark.compute_lut();
        assert!(lut_dark[128] < 128);
    }

    #[test]
    fn test_apply_saturation_grayscale() {
        let adj_grayscale = VideoColorAdjustments {
            enabled: true,
            saturation: 0.0,
            ..Default::default()
        };
        let src = vec![255, 0, 0, 255]; // Pure red
        let mut dst = Vec::new();
        adj_grayscale.apply_to_rgba(&src, &mut dst, 1, 1, 4);

        assert_eq!(dst.len(), 4);
        // In grayscale (saturation = 0), R, G, and B should be identical to luma (77 for pure red)
        assert_eq!(dst[0], dst[1]);
        assert_eq!(dst[1], dst[2]);
        assert_eq!(dst[3], 255);
    }
}
