//! Zero-allocation audio DSP primitives: peak/RMS metering, decibel/linear conversion,
//! feed-forward dynamic range compression with soft-knee limiter, and constant-power stereo panning.

use crate::audio::{soft_clip_sample, true_peak_limit_sample};

/// Floor limit for decibel calculations corresponding to -120 dBFS.
pub const DB_FLOOR: f32 = -120.0;

/// Linear threshold corresponding to `DB_FLOOR` ($10^{-6}$).
pub const LINEAR_FLOOR: f32 = 0.000001;

/// Maximum number of interleaved audio channels processed inline with per-channel filter state
/// (up to 7.1 surround) with zero heap allocations.
pub const MAX_DSP_CHANNELS: usize = 8;

/// Calculates the peak absolute amplitude across an audio sample slice.
///
/// Ignores non-finite and `NaN` samples. Returns `0.0` if the slice is empty.
pub fn calculate_peak(samples: &[f32]) -> f32 {
    let mut peak: f32 = 0.0;
    for &s in samples {
        if s.is_finite() {
            let abs = s.abs();
            if abs > peak {
                peak = abs;
            }
        }
    }
    peak
}

/// Calculates the root-mean-square (RMS) loudness across an audio sample slice.
///
/// Returns `0.0` if the slice is empty.
pub fn calculate_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut sum_sq: f64 = 0.0;
    let mut count: usize = 0;

    for &s in samples {
        if s.is_finite() {
            sum_sq += (s as f64) * (s as f64);
            count += 1;
        }
    }

    if count == 0 {
        0.0
    } else {
        (sum_sq / count as f64).sqrt() as f32
    }
}

/// Converts linear amplitude to decibels full scale (dBFS): $20 \cdot \log_{10}(\max(linear, 10^{-6}))$.
///
/// Clamped at a floor of `-120.0` dB. Non-finite or non-positive inputs return `DB_FLOOR`.
#[inline]
pub fn linear_to_db(linear: f32) -> f32 {
    if !linear.is_finite() || linear <= LINEAR_FLOOR {
        DB_FLOOR
    } else {
        (20.0 * linear.log10()).max(DB_FLOOR)
    }
}

/// Converts decibels full scale (dBFS) to linear amplitude: $10^{\text{db} / 20}$.
///
/// Inputs at or below `DB_FLOOR` return `0.0`.
#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    if !db.is_finite() || db <= DB_FLOOR {
        0.0
    } else {
        10.0_f32.powf(db / 20.0)
    }
}

/// In-place gain amplification with soft-knee saturation protection.
///
/// Multiplies each sample by `gain_linear` and runs it through `soft_clip_sample`
/// to eliminate digital clipping buzz.
pub fn apply_gain(samples: &mut [f32], gain_linear: f32) {
    if !gain_linear.is_finite() || gain_linear <= 0.0 {
        samples.fill(0.0);
        return;
    }
    for s in samples.iter_mut() {
        *s = soft_clip_sample(*s * gain_linear);
    }
}

/// Feed-forward audio dynamic range compressor / peak limiter with soft-knee saturation.
///
/// Protects against excessive dynamic range spikes and whispers/explosions disparity
/// without allocating heap memory during runtime execution.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioDynamicsCompressor {
    threshold_db: f32,
    threshold_linear: f32,
    ratio: f32,
    attack_ms: f32,
    release_ms: f32,
    attack_coeff: f32,
    release_coeff: f32,
    makeup_gain_linear: f32,
    sample_rate: u32,
    envelope_linear: f32,
}

impl AudioDynamicsCompressor {
    /// Constructs a new dynamic range compressor with specified acoustic parameters.
    ///
    /// - `threshold_db`: Decibel level above which compression activates (e.g. `-14.0` dB).
    /// - `ratio`: Compression ratio $\ge 1.0$ (e.g. `4.0` for 4:1 compression).
    /// - `attack_ms`: Attack response time in milliseconds (e.g. `10.0` ms).
    /// - `release_ms`: Release recovery time in milliseconds (e.g. `100.0` ms).
    /// - `makeup_gain_db`: Post-compression amplification in decibels (e.g. `2.0` dB).
    /// - `sample_rate`: Audio sampling rate in Hertz (clamped to `8_000..=384_000`).
    pub fn new(
        threshold_db: f32,
        ratio: f32,
        attack_ms: f32,
        release_ms: f32,
        makeup_gain_db: f32,
        sample_rate: u32,
    ) -> Self {
        let clamped_sr = sample_rate.clamp(8_000, 384_000);
        let threshold_db = threshold_db.clamp(-60.0, 0.0);

        let mut comp = Self {
            threshold_db,
            threshold_linear: db_to_linear(threshold_db),
            ratio: ratio.max(1.0),
            attack_ms: attack_ms.max(0.1),
            release_ms: release_ms.max(1.0),
            attack_coeff: 0.0,
            release_coeff: 0.0,
            makeup_gain_linear: db_to_linear(makeup_gain_db),
            sample_rate: clamped_sr,
            envelope_linear: 0.0,
        };
        comp.recompute_time_coeffs();
        comp
    }

    /// Recomputes attack and release exponential smoothing coefficients for the active sample rate.
    fn recompute_time_coeffs(&mut self) {
        let sr = self.sample_rate as f64;
        let attack_sec = (self.attack_ms as f64) / 1000.0;
        let release_sec = (self.release_ms as f64) / 1000.0;
        self.attack_coeff = (-1.0_f64 / (attack_sec * sr)).exp() as f32;
        self.release_coeff = (-1.0_f64 / (release_sec * sr)).exp() as f32;
    }

    /// Returns the currently configured sample rate in Hertz (`8_000..=384_000`).
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Updates the sample rate (`clamped to 8_000..=384_000`) and recomputes attack/release
    /// coefficients in-place with zero heap allocations.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = sample_rate.clamp(8_000, 384_000);
        if sr == self.sample_rate {
            return;
        }
        self.sample_rate = sr;
        self.recompute_time_coeffs();
    }

    /// Resets the internal envelope follower state to silence (`0.0`).
    pub fn reset(&mut self) {
        self.envelope_linear = 0.0;
    }

    /// Updates the linear-domain envelope follower by one frame and computes the combined linear gain.
    #[inline(always)]
    fn step_envelope_gain(&mut self, detector_abs: f32, slope: f32) -> f32 {
        let coeff = if detector_abs > self.envelope_linear {
            self.attack_coeff
        } else {
            self.release_coeff
        };
        self.envelope_linear = coeff * self.envelope_linear + (1.0 - coeff) * detector_abs;

        if self.envelope_linear > self.threshold_linear {
            let env_db = linear_to_db(self.envelope_linear);
            let gain_reduction_db = -slope * (env_db - self.threshold_db);
            db_to_linear(gain_reduction_db) * self.makeup_gain_linear
        } else {
            self.makeup_gain_linear
        }
    }

    /// Processes an in-place interleaved stereo slice (`[L, R, L, R, ...]`) with zero memory allocations.
    ///
    /// Performs stereo-linked per-frame peak envelope detection (`max(|L|, |R|)`) once per stereo
    /// sample frame so attack/release time constants match `sample_rate` accurately and identical
    /// gain reduction is applied to both channels (eliminating L/R cross-modulation and stereo image
    /// shifts). Any trailing odd sample is handled cleanly.
    pub fn process(&mut self, samples: &mut [f32]) {
        self.process_interleaved(samples, 2);
    }

    /// Processes an in-place mono audio buffer with per-sample envelope detection.
    pub fn process_mono(&mut self, samples: &mut [f32]) {
        let slope = 1.0 - (1.0 / self.ratio);
        for s in samples.iter_mut() {
            let val = if s.is_finite() { *s } else { 0.0 };
            let gain_linear = self.step_envelope_gain(val.abs(), slope);
            *s = true_peak_limit_sample(val * gain_linear);
        }
    }

    /// Processes an in-place interleaved audio buffer for any `channels >= 1` (mono, stereo,
    /// 5.1, 7.1 surround, etc.) with frame-linked peak detection and zero heap allocations.
    ///
    /// Computing a single maximum peak across all channels in each frame guarantees identical
    /// gain reduction across the entire soundfield so stereo and surround imaging never shift.
    pub fn process_interleaved(&mut self, samples: &mut [f32], channels: usize) {
        if samples.is_empty() || channels == 0 {
            return;
        }
        if channels == 1 {
            self.process_mono(samples);
            return;
        }

        let slope = 1.0 - (1.0 / self.ratio);
        if channels == 2 {
            let (chunks, remainder) = samples.as_chunks_mut::<2>();
            for [left, right] in chunks {
                let l = if left.is_finite() { *left } else { 0.0 };
                let r = if right.is_finite() { *right } else { 0.0 };
                let linked_abs = l.abs().max(r.abs());
                let gain_linear = self.step_envelope_gain(linked_abs, slope);
                *left = true_peak_limit_sample(l * gain_linear);
                *right = true_peak_limit_sample(r * gain_linear);
            }
            for s in remainder {
                let val = if s.is_finite() { *s } else { 0.0 };
                let gain_linear = self.step_envelope_gain(val.abs(), slope);
                *s = true_peak_limit_sample(val * gain_linear);
            }
            return;
        }

        let frames = samples.len() / channels;
        for frame_idx in 0..frames {
            let base = frame_idx * channels;
            let frame = &mut samples[base..base + channels];
            let mut linked_abs = 0.0_f32;
            for s in frame.iter() {
                if s.is_finite() {
                    let abs = s.abs();
                    if abs > linked_abs {
                        linked_abs = abs;
                    }
                }
            }
            let gain_linear = self.step_envelope_gain(linked_abs, slope);
            for s in frame.iter_mut() {
                let val = if s.is_finite() { *s } else { 0.0 };
                *s = true_peak_limit_sample(val * gain_linear);
            }
        }

        let rem = &mut samples[(frames * channels)..];
        if !rem.is_empty() {
            let mut linked_abs = 0.0_f32;
            for s in rem.iter() {
                if s.is_finite() {
                    let abs = s.abs();
                    if abs > linked_abs {
                        linked_abs = abs;
                    }
                }
            }
            let gain_linear = self.step_envelope_gain(linked_abs, slope);
            for s in rem.iter_mut() {
                let val = if s.is_finite() { *s } else { 0.0 };
                *s = true_peak_limit_sample(val * gain_linear);
            }
        }
    }
}

/// Night Mode compressor threshold in dBFS (`-18.0` dB).
pub const NIGHT_MODE_THRESHOLD_DB: f32 = -18.0;

/// Night Mode compression ratio (`4.0`, i.e. 4:1).
pub const NIGHT_MODE_RATIO: f32 = 4.0;

/// Night Mode compressor attack time in milliseconds (`5.0` ms).
pub const NIGHT_MODE_ATTACK_MS: f32 = 5.0;

/// Night Mode compressor release time in milliseconds (`120.0` ms).
pub const NIGHT_MODE_RELEASE_MS: f32 = 120.0;

/// Night Mode post-compression makeup gain in decibels (`+6.0` dB).
pub const NIGHT_MODE_MAKEUP_GAIN_DB: f32 = 6.0;

/// Night Mode true-peak limiter ceiling (`0.98`, approx `-0.175` dBFS).
pub const NIGHT_MODE_PEAK_CEILING: f32 = 0.98;

/// Speech-presence peaking filter center frequency in Hertz (geometric mean of 300 Hz – 3 kHz).
pub const NIGHT_MODE_SPEECH_CENTER_HZ: f32 = 950.0;

/// Speech-presence peaking filter Q factor spanning the 300 Hz – 3 kHz vocal band.
pub const NIGHT_MODE_SPEECH_Q: f32 = 0.6;

/// Speech-presence peaking filter gain in decibels (`+3.5` dB).
pub const NIGHT_MODE_SPEECH_BOOST_DB: f32 = 3.5;

/// Constructs a Night Mode compressor preset (`-18 dB` threshold, `4:1` ratio, `5 ms` attack,
/// `120 ms` release, `+6 dB` makeup gain).
impl AudioDynamicsCompressor {
    /// Creates an [`AudioDynamicsCompressor`] tuned for late-night viewing: lifts quiet whispers
    /// by `+6 dB` while gently taming loud explosions above `-18 dBFS` at a `4:1` ratio.
    pub fn night_mode(sample_rate: u32) -> Self {
        Self::new(
            NIGHT_MODE_THRESHOLD_DB,
            NIGHT_MODE_RATIO,
            NIGHT_MODE_ATTACK_MS,
            NIGHT_MODE_RELEASE_MS,
            NIGHT_MODE_MAKEUP_GAIN_DB,
            sample_rate,
        )
    }
}

/// Zero-allocation peaking biquad filter (Direct Form II Transposed) used by [`NightModeProcessor`]
/// to emphasize the 300 Hz – 3 kHz speech presence band across up to [`MAX_DSP_CHANNELS`] channels.
#[derive(Debug, Clone, PartialEq)]
struct SpeechPresenceBiquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: [f64; MAX_DSP_CHANNELS],
    z2: [f64; MAX_DSP_CHANNELS],
}

impl SpeechPresenceBiquad {
    /// Computes Audio EQ Cookbook peaking EQ coefficients in `f64` precision.
    fn new(sample_rate: u32, center_hz: f32, q: f32, gain_db: f32) -> Self {
        let mut filter = Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: [0.0; MAX_DSP_CHANNELS],
            z2: [0.0; MAX_DSP_CHANNELS],
        };
        filter.set_params(sample_rate, center_hz, q, gain_db);
        filter
    }

    /// Updates peaking EQ coefficients in-place for `sample_rate` (`8_000..=384_000` Hz)
    /// without clearing delay states (`z1`, `z2`).
    fn set_params(&mut self, sample_rate: u32, center_hz: f32, q: f32, gain_db: f32) {
        let sr = sample_rate.clamp(8_000, 384_000) as f64;
        // Clamp center frequency safely below Nyquist.
        let f0 = (center_hz as f64).clamp(20.0, sr * 0.45);
        let q = (q as f64).max(0.1);
        let a = 10.0_f64.powf(gain_db as f64 / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * f0 / sr;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;

        let inv_a0 = 1.0 / a0;
        self.b0 = b0 * inv_a0;
        self.b1 = b1 * inv_a0;
        self.b2 = b2 * inv_a0;
        self.a1 = a1 * inv_a0;
        self.a2 = a2 * inv_a0;
    }

    fn reset(&mut self) {
        self.z1 = [0.0; MAX_DSP_CHANNELS];
        self.z2 = [0.0; MAX_DSP_CHANNELS];
    }

    #[inline(always)]
    fn process_channel(&mut self, x: f32, ch: usize) -> f32 {
        if ch >= MAX_DSP_CHANNELS {
            return if x.is_finite() { x } else { 0.0 };
        }
        let x = if x.is_finite() { x as f64 } else { 0.0 };
        let y = self.b0 * x + self.z1[ch];
        if y.is_finite() {
            self.z1[ch] = self.b1 * x - self.a1 * y + self.z2[ch];
            self.z2[ch] = self.b2 * x - self.a2 * y;
            y as f32
        } else {
            self.z1[ch] = 0.0;
            self.z2[ch] = 0.0;
            0.0
        }
    }

    #[inline(always)]
    fn process_left(&mut self, x: f32) -> f32 {
        self.process_channel(x, 0)
    }

    #[inline(always)]
    fn process_right(&mut self, x: f32) -> f32 {
        self.process_channel(x, 1)
    }
}

/// Smooth $C^1$ soft-knee ceiling limiter strictly bounded within `[-0.98, 0.98]`.
///
/// Passes samples with `|s| <= 0.90` unchanged and smoothly saturates peaks above `0.90`
/// asymptotically toward `NIGHT_MODE_PEAK_CEILING` (`0.98`). Non-finite inputs return `0.0`.
#[inline(always)]
fn night_mode_ceiling_limit(s: f32) -> f32 {
    const KNEE: f32 = 0.90;
    const CEILING: f32 = NIGHT_MODE_PEAK_CEILING;
    const HEADROOM: f32 = CEILING - KNEE;
    if !s.is_finite() {
        return 0.0;
    }
    if s.abs() <= KNEE {
        s
    } else if s > KNEE {
        (KNEE + HEADROOM * ((s - KNEE) / HEADROOM).tanh()).min(CEILING)
    } else {
        (-KNEE - HEADROOM * ((-s - KNEE) / HEADROOM).tanh()).max(-CEILING)
    }
}

/// Late-night dialogue-boost and dynamic-range-control DSP processor.
///
/// Combines three zero-allocation stages for comfortable low-volume movie watching:
/// 1. **Speech-Presence Boost**: A peaking EQ centered at ~950 Hz (`Q = 0.6`, `+3.5 dB`) covering
///    the `300 Hz – 3 kHz` vocal intelligibility band without boosting sub-bass rumble (skipped on
///    the LFE channel index `3` for 5.1/7.1 surround layouts).
/// 2. **Night Mode Dynamics Compressor**: `-18 dB` threshold, `4:1` ratio, `5 ms` attack, `120 ms`
///    release, and `+6 dB` makeup gain (`AudioDynamicsCompressor::night_mode`) with frame-linked
///    peak detection across all channels.
/// 3. **True-Peak Ceiling Limiter**: Smooth $C^1$ saturation strictly bounding every output sample
///    within `[-0.98, 0.98]` so sudden explosion transients never clip or startle.
#[derive(Debug, Clone, PartialEq)]
pub struct NightModeProcessor {
    enabled: bool,
    sample_rate: u32,
    speech_filter: SpeechPresenceBiquad,
    compressor: AudioDynamicsCompressor,
}

impl NightModeProcessor {
    /// Creates a new enabled [`NightModeProcessor`] configured for `sample_rate` Hz
    /// (clamped to `8_000..=384_000`).
    pub fn new(sample_rate: u32) -> Self {
        let clamped_sr = sample_rate.clamp(8_000, 384_000);
        Self {
            enabled: true,
            sample_rate: clamped_sr,
            speech_filter: SpeechPresenceBiquad::new(
                clamped_sr,
                NIGHT_MODE_SPEECH_CENTER_HZ,
                NIGHT_MODE_SPEECH_Q,
                NIGHT_MODE_SPEECH_BOOST_DB,
            ),
            compressor: AudioDynamicsCompressor::night_mode(clamped_sr),
        }
    }

    /// Returns the currently configured sample rate in Hertz (`8_000..=384_000`).
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Updates the sample rate (`clamped to 8_000..=384_000`) for both the speech-presence
    /// biquad and the dynamics compressor in-place with zero heap allocations.
    ///
    /// Clears speech-filter delay state only on drastic rate jumps (`> 2x`).
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = sample_rate.clamp(8_000, 384_000);
        if sr == self.sample_rate {
            return;
        }
        let drastic_change = sr.max(self.sample_rate) > sr.min(self.sample_rate).saturating_mul(2);
        self.sample_rate = sr;
        if drastic_change {
            self.speech_filter.reset();
        }
        self.speech_filter.set_params(
            sr,
            NIGHT_MODE_SPEECH_CENTER_HZ,
            NIGHT_MODE_SPEECH_Q,
            NIGHT_MODE_SPEECH_BOOST_DB,
        );
        self.compressor.set_sample_rate(sr);
    }

    /// Enables or disables Night Mode processing. When disabled, `process` / `process_mono` /
    /// `process_interleaved` act as a zero-cost pass-through.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.reset();
        }
    }

    /// Returns `true` when Night Mode processing is active.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Resets the internal speech-presence filter delay lines and compressor envelope to silence.
    pub fn reset(&mut self) {
        self.speech_filter.reset();
        self.compressor.reset();
    }

    /// Processes an in-place interleaved stereo buffer (`[L, R, L, R, ...]`) with zero allocations.
    pub fn process(&mut self, samples: &mut [f32]) {
        self.process_interleaved(samples, 2);
    }

    /// Processes an in-place mono audio buffer with zero allocations.
    pub fn process_mono(&mut self, samples: &mut [f32]) {
        self.process_interleaved(samples, 1);
    }

    /// Processes an in-place interleaved audio buffer supporting `1..=8` channels (mono through
    /// 7.1 surround) with zero heap allocations.
    ///
    /// For 5.1/7.1 SMPTE surround layouts (`channels >= 6`: FL, FR, FC, LFE, SL, SR, ...), the
    /// speech-presence boost is applied to all non-LFE channels (skipping LFE channel index `3`
    /// so sub-bass rumble is never boosted), followed by frame-linked dynamic range compression
    /// and the `[-0.98, 0.98]` true-peak ceiling limiter across the full frame.
    pub fn process_interleaved(&mut self, samples: &mut [f32], channels: usize) {
        if !self.enabled || samples.is_empty() || channels == 0 {
            return;
        }

        if channels == 1 {
            for s in samples.iter_mut() {
                *s = self.speech_filter.process_left(*s);
            }
            self.compressor.process_mono(samples);
            for s in samples.iter_mut() {
                *s = night_mode_ceiling_limit(*s);
            }
            return;
        }

        if channels == 2 {
            let (chunks, remainder) = samples.as_chunks_mut::<2>();
            for [left, right] in chunks {
                *left = self.speech_filter.process_left(*left);
                *right = self.speech_filter.process_right(*right);
            }
            for s in remainder {
                *s = self.speech_filter.process_left(*s);
            }
            self.compressor.process(samples);
            for s in samples.iter_mut() {
                *s = night_mode_ceiling_limit(*s);
            }
            return;
        }

        let active_ch = channels.min(MAX_DSP_CHANNELS);
        let skip_lfe = channels >= 6;
        let frames = samples.len() / channels;
        for frame_idx in 0..frames {
            let base = frame_idx * channels;
            for ch in 0..active_ch {
                if skip_lfe && ch == 3 {
                    if !samples[base + ch].is_finite() {
                        samples[base + ch] = 0.0;
                    }
                    continue;
                }
                samples[base + ch] = self.speech_filter.process_channel(samples[base + ch], ch);
            }
            for s in &mut samples[(base + active_ch)..(base + channels)] {
                if !s.is_finite() {
                    *s = 0.0;
                }
            }
        }
        for s in &mut samples[(frames * channels)..] {
            if !s.is_finite() {
                *s = 0.0;
            }
        }

        self.compressor.process_interleaved(samples, channels);

        for s in samples.iter_mut() {
            *s = night_mode_ceiling_limit(*s);
        }
    }
}

/// Constant-power stereo panning operator conforming to the $3\text{ dB}$ panning law.
///
/// Ensures perceptual volume remains identical regardless of left/right pan position ($L^2 + R^2 = 1.0$).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioStereoPan;

impl AudioStereoPan {
    /// Applies constant-power panning to interleaved stereo audio samples (`[L, R, L, R, ...]`).
    ///
    /// - `pan`: Position in range `[-1.0, 1.0]`, where `-1.0` is full left, `0.0` is center,
    ///   and `1.0` is full right.
    pub fn pan_interleaved(samples: &mut [f32], pan: f32) {
        let pan = if pan.is_finite() { pan.clamp(-1.0, 1.0) } else { 0.0 };
        // Normalized angle in [0, pi/2]
        let angle = (pan + 1.0) * (std::f32::consts::FRAC_PI_4);
        let left_gain = angle.cos();
        let right_gain = angle.sin();

        let (chunks, remainder) = samples.as_chunks_mut::<2>();
        for [left_sample, right_sample] in chunks {
            let left = if left_sample.is_finite() { *left_sample * left_gain } else { 0.0 };
            let right = if right_sample.is_finite() { *right_sample * right_gain } else { 0.0 };
            *left_sample = left;
            *right_sample = right;
        }

        for rem in remainder {
            if !rem.is_finite() {
                *rem = 0.0;
            }
        }
    }
}

/// Minimum stereo width multiplier for [`StereoSpatializer`] (pure mono collapse).
pub const SPATIALIZER_MIN_WIDTH: f32 = 0.0;

/// Default unity stereo width multiplier for [`StereoSpatializer`] (bit-exact bypass).
pub const SPATIALIZER_DEFAULT_WIDTH: f32 = 1.0;

/// Maximum stereo width multiplier for [`StereoSpatializer`] (expanded side energy).
pub const SPATIALIZER_MAX_WIDTH: f32 = 2.0;

/// Zero-allocation Mid/Side stereo width spatializer.
///
/// Decomposes interleaved stereo frames into Mid (`(L + R) * 0.5`) and Side (`(L - R) * 0.5`)
/// components, scales Side energy by `width` in `[0.0, 2.0]`, and reconstructs `L' = M + S'`,
/// `R' = M - S'`.
///
/// - `width == 0.0`: pure mono collapse (`(L + R) * 0.5` on both channels).
/// - `width == 1.0`: fast bit-exact unity bypass (zero floating-point drift).
/// - `width > 1.0`: expanded stereo image with smooth [`true_peak_limit_sample`] soft limiting
///   so widened mixes never clip harshly.
///
/// Performs zero heap allocations on construction and processing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StereoSpatializer {
    width: f32,
}

impl Default for StereoSpatializer {
    fn default() -> Self {
        Self {
            width: SPATIALIZER_DEFAULT_WIDTH,
        }
    }
}

impl StereoSpatializer {
    /// Constructs a new [`StereoSpatializer`] with `width` clamped to `[0.0, 2.0]`.
    ///
    /// Non-finite inputs (`NaN`, `+/-inf`) fall back to the unity bypass width (`1.0`).
    pub fn new(width: f32) -> Self {
        let mut s = Self::default();
        s.set_width(width);
        s
    }

    /// Returns the active stereo width multiplier in `[0.0, 2.0]`.
    #[inline]
    pub fn width(&self) -> f32 {
        self.width
    }

    /// Updates the stereo width multiplier (clamped to `[0.0, 2.0]`).
    ///
    /// Non-finite inputs (`NaN`, `+/-inf`) fall back to unity bypass (`1.0`).
    #[inline]
    pub fn set_width(&mut self, width: f32) {
        self.width = if width.is_finite() {
            width.clamp(SPATIALIZER_MIN_WIDTH, SPATIALIZER_MAX_WIDTH)
        } else {
            SPATIALIZER_DEFAULT_WIDTH
        };
    }

    /// Processes an in-place interleaved stereo buffer (`[L, R, L, R, ...]`) with zero heap
    /// allocations.
    ///
    /// Non-finite samples (`NaN`, `+/-inf`) are safely silenced to `0.0`. Any trailing odd sample
    /// is sanitized without panicking.
    pub fn process(&mut self, samples: &mut [f32]) {
        if self.width == SPATIALIZER_DEFAULT_WIDTH {
            // Fast bit-exact unity bypass for all finite samples; sanitize non-finite values.
            for s in samples.iter_mut() {
                if !s.is_finite() {
                    *s = 0.0;
                }
            }
            return;
        }

        let width = self.width;
        let (chunks, remainder) = samples.as_chunks_mut::<2>();

        if width == SPATIALIZER_MIN_WIDTH {
            for [left, right] in chunks {
                let l = if left.is_finite() { *left } else { 0.0 };
                let r = if right.is_finite() { *right } else { 0.0 };
                let mono = (l + r) * 0.5;
                *left = mono;
                *right = mono;
            }
        } else if width > SPATIALIZER_DEFAULT_WIDTH {
            for [left, right] in chunks {
                let l = if left.is_finite() { *left } else { 0.0 };
                let r = if right.is_finite() { *right } else { 0.0 };
                let mid = (l + r) * 0.5;
                let side = (l - r) * 0.5 * width;
                *left = true_peak_limit_sample(mid + side);
                *right = true_peak_limit_sample(mid - side);
            }
        } else {
            for [left, right] in chunks {
                let l = if left.is_finite() { *left } else { 0.0 };
                let r = if right.is_finite() { *right } else { 0.0 };
                let mid = (l + r) * 0.5;
                let side = (l - r) * 0.5 * width;
                *left = mid + side;
                *right = mid - side;
            }
        }

        for rem in remainder {
            if !rem.is_finite() {
                *rem = 0.0;
            }
        }
    }
}

/// Minimum supported sample rate for [`MomentaryLoudnessMeter`] (`8 kHz`).
pub const LOUDNESS_MIN_SAMPLE_RATE: u32 = 8_000;

/// Maximum supported sample rate for [`MomentaryLoudnessMeter`] (`384 kHz`).
pub const LOUDNESS_MAX_SAMPLE_RATE: u32 = 384_000;

/// Floor returned by [`MomentaryLoudnessMeter::momentary_lufs`] on silence (`-70.0 LUFS`).
pub const LUFS_FLOOR: f32 = -70.0;

/// Ceiling returned by [`MomentaryLoudnessMeter::momentary_lufs`] (`0.0 LUFS`).
pub const LUFS_CEILING: f32 = 0.0;

/// Number of 10 ms sub-blocks forming the 400 ms ITU-R BS.1770 momentary window.
const MOMENTARY_BLOCK_COUNT: usize = 40;

/// Maximum number of channels filtered inline by [`MomentaryLoudnessMeter`] (up to 7.1 surround).
const MAX_LOUDNESS_CHANNELS: usize = 8;

/// Normalized `f64` biquad coefficients (Direct Form II Transposed).
#[derive(Debug, Clone, Copy, PartialEq)]
struct BiquadCoeffs {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

impl BiquadCoeffs {
    /// Computes ITU-R BS.1770-4 Stage 1 head-related high-shelf pre-filter coefficients
    /// via bilinear transform in `f64` precision for any sample rate in `8_000..=384_000` Hz.
    fn k_weighting_stage1_shelf(sample_rate: u32) -> Self {
        const F0: f64 = 1_681.974_450_955_533;
        const GAIN_DB: f64 = 3.999_843_853_973_347;
        const Q: f64 = 0.707_175_236_955_419_6;

        let sr = sample_rate.clamp(LOUDNESS_MIN_SAMPLE_RATE, LOUDNESS_MAX_SAMPLE_RATE) as f64;
        let k = (std::f64::consts::PI * F0 / sr).tan();
        let vh = 10.0_f64.powf(GAIN_DB / 20.0);
        let vb = vh.powf(0.499_666_774_154_541_6);
        let a0 = 1.0 + k / Q + k * k;

        Self {
            b0: (vh + vb * k / Q + k * k) / a0,
            b1: 2.0 * (k * k - vh) / a0,
            b2: (vh - vb * k / Q + k * k) / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / Q + k * k) / a0,
        }
    }

    /// Computes ITU-R BS.1770-4 Stage 2 RLB high-pass weighting filter coefficients
    /// via bilinear transform in `f64` precision for any sample rate in `8_000..=384_000` Hz.
    fn k_weighting_stage2_highpass(sample_rate: u32) -> Self {
        const F0: f64 = 38.135_470_876_024_44;
        const Q: f64 = 0.500_327_037_323_877_3;

        let sr = sample_rate.clamp(LOUDNESS_MIN_SAMPLE_RATE, LOUDNESS_MAX_SAMPLE_RATE) as f64;
        let k = (std::f64::consts::PI * F0 / sr).tan();
        let a0 = 1.0 + k / Q + k * k;

        Self {
            b0: 1.0 / a0,
            b1: -2.0 / a0,
            b2: 1.0 / a0,
            a1: 2.0 * (k * k - 1.0) / a0,
            a2: (1.0 - k / Q + k * k) / a0,
        }
    }
}

/// Returns the ITU-R BS.1770-4 channel weighting factor $G_i$ for channel `idx` in a
/// `channels`-channel interleaved layout (LFE excluded with weight `0.0`, surrounds at `1.41`).
#[inline(always)]
fn bs1770_channel_weight(channels: usize, idx: usize) -> f64 {
    match channels {
        1..=3 => 1.0,
        4 | 5 => {
            if idx < channels.saturating_sub(2) {
                1.0
            } else {
                1.41
            }
        }
        6..=8 => match idx {
            0..=2 => 1.0, // FL, FR, FC
            3 => 0.0,     // LFE (excluded per ITU-R BS.1770-4)
            _ => 1.41,    // Surround / back channels
        },
        _ => 1.0,
    }
}

/// Zero-allocation ITU-R BS.1770-4 momentary loudness meter (400 ms sliding window).
///
/// Implements the two-stage K-weighting pre-filter (head-related high-shelf + RLB high-pass)
/// using inline `f64` bilinear-transform biquads supporting any sample rate in
/// `8_000..=384_000` Hz, paired with a fixed-size inline ring buffer of `40 x 10 ms` block
/// energies (`400 ms` momentary integration window).
///
/// All state is stack/inline-allocated: neither [`MomentaryLoudnessMeter::new`] nor
/// [`MomentaryLoudnessMeter::process`] ever allocates on the heap.
#[derive(Debug, Clone, PartialEq)]
pub struct MomentaryLoudnessMeter {
    sample_rate: u32,
    block_samples: usize,
    stage1: BiquadCoeffs,
    stage2: BiquadCoeffs,
    z1_s1: [f64; MAX_LOUDNESS_CHANNELS],
    z2_s1: [f64; MAX_LOUDNESS_CHANNELS],
    z1_s2: [f64; MAX_LOUDNESS_CHANNELS],
    z2_s2: [f64; MAX_LOUDNESS_CHANNELS],
    ring_weighted_energy: [f64; MOMENTARY_BLOCK_COUNT],
    ring_index: usize,
    blocks_filled: usize,
    current_weighted_sum_sq: f64,
    current_block_frames: usize,
    sample_peak: f32,
}

impl MomentaryLoudnessMeter {
    /// Constructs a new ITU-R BS.1770-4 [`MomentaryLoudnessMeter`] for `sample_rate` Hz
    /// (clamped to `8_000..=384_000` Hz) with zero heap allocations.
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.clamp(LOUDNESS_MIN_SAMPLE_RATE, LOUDNESS_MAX_SAMPLE_RATE);
        let block_samples = ((sr / 100) as usize).max(1);
        Self {
            sample_rate: sr,
            block_samples,
            stage1: BiquadCoeffs::k_weighting_stage1_shelf(sr),
            stage2: BiquadCoeffs::k_weighting_stage2_highpass(sr),
            z1_s1: [0.0; MAX_LOUDNESS_CHANNELS],
            z2_s1: [0.0; MAX_LOUDNESS_CHANNELS],
            z1_s2: [0.0; MAX_LOUDNESS_CHANNELS],
            z2_s2: [0.0; MAX_LOUDNESS_CHANNELS],
            ring_weighted_energy: [0.0; MOMENTARY_BLOCK_COUNT],
            ring_index: 0,
            blocks_filled: 0,
            current_weighted_sum_sq: 0.0,
            current_block_frames: 0,
            sample_peak: 0.0,
        }
    }

    /// Returns the configured sample rate in Hz (clamped to `8_000..=384_000`).
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Resets K-weighting filter delay lines, the 400 ms energy ring buffer, and sample peak.
    pub fn reset(&mut self) {
        self.z1_s1 = [0.0; MAX_LOUDNESS_CHANNELS];
        self.z2_s1 = [0.0; MAX_LOUDNESS_CHANNELS];
        self.z1_s2 = [0.0; MAX_LOUDNESS_CHANNELS];
        self.z2_s2 = [0.0; MAX_LOUDNESS_CHANNELS];
        self.ring_weighted_energy = [0.0; MOMENTARY_BLOCK_COUNT];
        self.ring_index = 0;
        self.blocks_filled = 0;
        self.current_weighted_sum_sq = 0.0;
        self.current_block_frames = 0;
        self.sample_peak = 0.0;
    }

    /// Feeds interleaved PCM audio frames into the K-weighting filters and 400 ms momentary
    /// loudness ring buffer with zero heap allocations.
    ///
    /// - `channels == 0` is safely ignored as a no-op.
    /// - Non-finite samples (`NaN`, `+/-inf`) are treated as `0.0` so filter state is never poisoned.
    /// - Supports 1..=8 channels inline (channel weights follow ITU-R BS.1770-4, excluding LFE).
    pub fn process(&mut self, interleaved: &[f32], channels: u16) {
        let ch = channels as usize;
        if ch == 0 || interleaved.is_empty() {
            return;
        }
        let active_ch = ch.min(MAX_LOUDNESS_CHANNELS);
        let frames = interleaved.len() / ch;

        for frame_idx in 0..frames {
            let base = frame_idx * ch;
            let mut frame_weighted_sq = 0.0_f64;

            for c in 0..active_ch {
                let raw = interleaved[base + c];
                let x = if raw.is_finite() {
                    let abs = raw.abs();
                    if abs > self.sample_peak {
                        self.sample_peak = abs;
                    }
                    raw as f64
                } else {
                    0.0
                };

                // Stage 1: head-related high-shelf (Direct Form II Transposed)
                let y1 = self.stage1.b0 * x + self.z1_s1[c];
                self.z1_s1[c] = self.stage1.b1 * x - self.stage1.a1 * y1 + self.z2_s1[c];
                self.z2_s1[c] = self.stage1.b2 * x - self.stage1.a2 * y1;

                // Stage 2: RLB high-pass (Direct Form II Transposed)
                let y2 = self.stage2.b0 * y1 + self.z1_s2[c];
                self.z1_s2[c] = self.stage2.b1 * y1 - self.stage2.a1 * y2 + self.z2_s2[c];
                self.z2_s2[c] = self.stage2.b2 * y1 - self.stage2.a2 * y2;

                let weight = bs1770_channel_weight(active_ch, c);
                frame_weighted_sq += weight * y2 * y2;
            }

            // Still track sample peak on any extra channels beyond 8.
            for &extra in &interleaved[(base + active_ch)..(base + ch)] {
                if extra.is_finite() {
                    let abs = extra.abs();
                    if abs > self.sample_peak {
                        self.sample_peak = abs;
                    }
                }
            }

            self.current_weighted_sum_sq += frame_weighted_sq;
            self.current_block_frames += 1;

            if self.current_block_frames >= self.block_samples {
                let block_mean_sq = self.current_weighted_sum_sq / (self.block_samples as f64);
                self.ring_weighted_energy[self.ring_index] = block_mean_sq;
                self.ring_index = (self.ring_index + 1) % MOMENTARY_BLOCK_COUNT;
                if self.blocks_filled < MOMENTARY_BLOCK_COUNT {
                    self.blocks_filled += 1;
                }
                self.current_weighted_sum_sq = 0.0;
                self.current_block_frames = 0;
            }
        }
    }

    /// Returns the current momentary loudness in LUFS clamped to `[-70.0, 0.0]`.
    ///
    /// Returns `-70.0` on silence or before any audio has been processed.
    pub fn momentary_lufs(&self) -> f32 {
        let mean_sq = if self.blocks_filled > 0 {
            let sum: f64 = self.ring_weighted_energy.iter().take(self.blocks_filled).sum();
            sum / (self.blocks_filled as f64)
        } else if self.current_block_frames > 0 {
            self.current_weighted_sum_sq / (self.current_block_frames as f64)
        } else {
            return LUFS_FLOOR;
        };

        if !mean_sq.is_finite() || mean_sq <= 1e-12 {
            return LUFS_FLOOR;
        }
        (-0.691 + 10.0 * mean_sq.log10()).clamp(LUFS_FLOOR as f64, LUFS_CEILING as f64) as f32
    }

    /// Returns the maximum observed sample peak amplitude in dBFS (`DB_FLOOR` on silence).
    #[inline]
    pub fn sample_peak_dbfs(&self) -> f32 {
        linear_to_db(self.sample_peak)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_peak_and_rms_calculations() {
        let samples = [0.0, 0.5, -0.8, 0.2];
        assert!((calculate_peak(&samples) - 0.8).abs() < 1e-6);

        // RMS of [1.0, -1.0, 1.0, -1.0] is 1.0
        let unit_samples = [1.0, -1.0, 1.0, -1.0];
        assert!((calculate_rms(&unit_samples) - 1.0).abs() < 1e-6);

        // Empty slice returns 0.0
        assert_eq!(calculate_peak(&[]), 0.0);
        assert_eq!(calculate_rms(&[]), 0.0);
    }

    #[test]
    fn test_db_linear_roundtrip() {
        let test_dbs = [0.0, -6.0, -12.0, -20.0, -60.0, -100.0];
        for &db in &test_dbs {
            let linear = db_to_linear(db);
            let roundtrip = linear_to_db(linear);
            assert!((roundtrip - db).abs() < 0.05, "failed for db {}", db);
        }

        assert_eq!(linear_to_db(0.0), DB_FLOOR);
        assert_eq!(db_to_linear(DB_FLOOR), 0.0);
    }

    #[test]
    fn test_compressor_gain_reduction() {
        let mut comp = AudioDynamicsCompressor::new(-10.0, 4.0, 1.0, 20.0, 0.0, 48000);
        let mut loud_burst = vec![1.0; 480]; // 10ms of 0 dBFS signal (exceeding -10 dB threshold)

        comp.process(&mut loud_burst);

        // The loud burst should have been compressed below 1.0
        let final_peak = calculate_peak(&loud_burst[240..]);
        assert!(final_peak < 0.8, "peak should be compressed: {}", final_peak);
    }

    #[test]
    fn test_compressor_stereo_linked_preserves_image_and_attack_rate() {
        // Stereo-linked detector must apply identical gain to L and R (preserving 4:1 L/R ratio)
        let mut comp = AudioDynamicsCompressor::new(-12.0, 4.0, 5.0, 50.0, 0.0, 48_000);
        let frames = 960; // 20ms at 48 kHz
        let mut buf = Vec::with_capacity(frames * 2);
        for _ in 0..frames {
            buf.push(0.8); // Left channel loud
            buf.push(0.2); // Right channel 4x quieter
        }

        comp.process(&mut buf);

        // Verify steady-state frames keep exact 4:1 L/R balance (zero cross-modulation shift)
        for frame_idx in (frames / 2)..frames {
            let l = buf[frame_idx * 2];
            let r = buf[frame_idx * 2 + 1];
            assert!(l < 0.75, "left channel should be compressed, got {l}");
            assert!(
                (l / r - 4.0).abs() < 1e-4,
                "stereo L/R ratio must remain 4.0, got {} (l={l}, r={r})",
                l / r
            );
        }

        // Verify attack rate runs at frame rate (1 step per stereo frame, NOT 2x faster):
        // After 1 frame of 0 dBFS stereo input, envelope must equal mono 1-sample progression.
        let mut stereo_comp = AudioDynamicsCompressor::new(-12.0, 4.0, 10.0, 100.0, 0.0, 48_000);
        let mut mono_comp = AudioDynamicsCompressor::new(-12.0, 4.0, 10.0, 100.0, 0.0, 48_000);
        let mut stereo_sig = vec![1.0; 480 * 2]; // 10ms stereo = 480 frames
        let mut mono_sig = vec![1.0; 480]; // 10ms mono = 480 samples
        stereo_comp.process(&mut stereo_sig);
        mono_comp.process_mono(&mut mono_sig);
        assert!(
            (stereo_comp.envelope_linear - mono_comp.envelope_linear).abs() < 1e-5,
            "stereo attack envelope {} must match mono frame-rate envelope {}",
            stereo_comp.envelope_linear,
            mono_comp.envelope_linear
        );
    }

    #[test]
    fn test_constant_power_stereo_panning() {
        let mut samples = vec![1.0, 1.0];
        // Center pan (0.0): left_gain = cos(pi/4) = 0.7071, right_gain = sin(pi/4) = 0.7071
        AudioStereoPan::pan_interleaved(&mut samples, 0.0);

        let power = samples[0] * samples[0] + samples[1] * samples[1];
        assert!((power - 1.0).abs() < 1e-4, "Power should be 1.0: {}", power);

        // Full left (-1.0): left_gain = cos(0) = 1.0, right_gain = sin(0) = 0.0
        let mut samples_left = vec![1.0, 1.0];
        AudioStereoPan::pan_interleaved(&mut samples_left, -1.0);
        assert!((samples_left[0] - 1.0).abs() < 1e-4);
        assert!(samples_left[1].abs() < 1e-4);

        // Full right (1.0): left_gain = cos(pi/2) = 0.0, right_gain = sin(pi/2) = 1.0
        let mut samples_right = vec![1.0, 1.0];
        AudioStereoPan::pan_interleaved(&mut samples_right, 1.0);
        assert!(samples_right[0].abs() < 1e-4);
        assert!((samples_right[1] - 1.0).abs() < 1e-4);
    }

    #[test]
    fn test_constant_power_stereo_panning_adversarial() {
        let mut samples = vec![f32::NAN, f32::INFINITY, -f32::INFINITY, 0.5, f32::NAN];
        AudioStereoPan::pan_interleaved(&mut samples, 0.5);

        assert_eq!(samples[0], 0.0);
        assert_eq!(samples[1], 0.0);
        assert_eq!(samples[2], 0.0);
        assert!(samples[3].is_finite());
        assert_eq!(samples[4], 0.0);
    }

    #[test]
    fn test_night_mode_lifts_quiet_dialogue_and_emphasizes_speech_band() {
        let sr = 48_000u32;
        let frames = 4800; // 100 ms

        // Quiet 1 kHz dialogue whisper (-26 dBFS, peak 0.05) in stereo
        let make_stereo_sine = |freq_hz: f32, amp: f32| -> Vec<f32> {
            let mut buf = Vec::with_capacity(frames * 2);
            for i in 0..frames {
                let t = i as f32 / sr as f32;
                let s = amp * (2.0 * std::f32::consts::PI * freq_hz * t).sin();
                buf.push(s);
                buf.push(s);
            }
            buf
        };

        let mut speech = make_stereo_sine(1000.0, 0.05);
        let speech_in_rms = calculate_rms(&speech);

        let mut proc_speech = NightModeProcessor::new(sr);
        proc_speech.process(&mut speech);
        // Evaluate steady-state second half
        let speech_out_rms = calculate_rms(&speech[frames..]);

        // Quiet dialogue must be lifted substantially (+6 dB makeup + ~3.5 dB presence boost -> >2.2x RMS)
        assert!(
            speech_out_rms > speech_in_rms * 2.2,
            "expected quiet 1kHz dialogue to be lifted >2.2x: in_rms={speech_in_rms}, out_rms={speech_out_rms}"
        );

        // Compare against quiet 60 Hz sub-bass rumble at the same amplitude:
        // Speech band (1 kHz) must receive noticeably more boost than 60 Hz rumble.
        let mut bass = make_stereo_sine(60.0, 0.05);
        let bass_in_rms = calculate_rms(&bass);
        let mut proc_bass = NightModeProcessor::new(sr);
        proc_bass.process(&mut bass);
        let bass_out_rms = calculate_rms(&bass[frames..]);

        let speech_gain = speech_out_rms / speech_in_rms;
        let bass_gain = bass_out_rms / bass_in_rms;
        assert!(
            speech_gain > bass_gain * 1.25,
            "1kHz speech gain ({speech_gain:.2}x) should exceed 60Hz bass gain ({bass_gain:.2}x)"
        );
    }

    #[test]
    fn test_night_mode_bounds_loud_explosion_peaks_under_098() {
        let sr = 48_000u32;
        let frames = 4800; // 100 ms
        let mut proc = NightModeProcessor::new(sr);

        // Loud 0 dBFS explosion burst (1.0 amplitude) plus extreme +6 dB overshoot transient (2.0)
        let mut explosion = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            let t = i as f32 / sr as f32;
            let amp = if i < 200 { 2.0 } else { 1.0 };
            let s = amp * (2.0 * std::f32::consts::PI * 1000.0 * t).sin();
            explosion.push(s);
            explosion.push(s);
        }

        proc.process(&mut explosion);

        // Every single sample (including initial transient) must stay strictly <= 0.98
        let overall_peak = calculate_peak(&explosion);
        assert!(
            overall_peak <= NIGHT_MODE_PEAK_CEILING,
            "explosion peak {overall_peak} exceeded ceiling {}",
            NIGHT_MODE_PEAK_CEILING
        );

        // Steady-state loud signal should be compressed well below 0 dBFS
        let steady_peak = calculate_peak(&explosion[frames..]);
        assert!(
            steady_peak < 0.75,
            "steady-state loud explosion should be compressed well below 0.75, got {steady_peak}"
        );
    }

    #[test]
    fn test_night_mode_compressor_preset_and_bypass_and_nan_safety() {
        let sr = 48_000u32;
        let mut comp = AudioDynamicsCompressor::night_mode(sr);
        assert!((comp.threshold_db - NIGHT_MODE_THRESHOLD_DB).abs() < 1e-6);
        assert!((comp.ratio - NIGHT_MODE_RATIO).abs() < 1e-6);

        // Quiet mono sample below -18 dB should get +6 dB (~1.995x) makeup gain
        let mut quiet = vec![0.02f32; 256];
        comp.process_mono(&mut quiet);
        assert!(
            quiet[200] > 0.038 && quiet[200] < 0.042,
            "expected ~2x makeup gain on quiet mono signal, got {}",
            quiet[200]
        );

        // Bypass when disabled
        let mut proc = NightModeProcessor::new(sr);
        proc.set_enabled(false);
        assert!(!proc.is_enabled());
        let original = vec![0.05, -0.05, 0.99, -0.99];
        let mut buf = original.clone();
        proc.process(&mut buf);
        assert_eq!(buf, original);

        // Adversarial NaN / Inf handling must not poison filter state
        proc.set_enabled(true);
        let mut bad = vec![f32::NAN, f32::INFINITY, -f32::INFINITY, 5.0, -5.0, 0.05];
        proc.process(&mut bad);
        for &s in &bad {
            assert!(s.is_finite(), "output sample must be finite, got {s}");
            assert!(
                s.abs() <= NIGHT_MODE_PEAK_CEILING,
                "output sample {s} exceeded ceiling"
            );
        }

        // Mono processing also bounds peaks <= 0.98
        proc.reset();
        let mut mono_loud = vec![3.0f32; 512];
        proc.process_mono(&mut mono_loud);
        assert!(calculate_peak(&mono_loud) <= NIGHT_MODE_PEAK_CEILING);
    }
}
