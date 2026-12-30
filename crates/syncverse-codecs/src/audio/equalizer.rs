//! Zero-allocation 10-band graphic equalizer with classic VLC presets, biquad peaking filters, and pre-amp gain.

use crate::audio::dsp::{db_to_linear, MAX_DSP_CHANNELS};
use crate::audio::true_peak_limit_sample;

/// Standard ISO/VLC 10-band center frequencies in Hertz.
pub const BAND_FREQUENCIES: [f32; 10] = [
    60.0, 170.0, 310.0, 600.0, 1000.0, 3000.0, 6000.0, 12000.0, 14000.0, 16000.0,
];

/// Second-order IIR biquad filter in Direct Form II Transposed (`f64` precision) for up to
/// [`MAX_DSP_CHANNELS`] interleaved channels (mono through 7.1 surround).
///
/// Using double-precision Direct Form II Transposed eliminates low-frequency coefficient quantization
/// noise (e.g. 60 Hz at 48–384 kHz) and supports click-free in-place coefficient updates while
/// preserving continuous inline delay state (`s1`, `s2`) with zero heap allocations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BiquadFilter {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    // Per-channel Direct Form II Transposed delay states (inline, zero heap allocations).
    s1: [f64; MAX_DSP_CHANNELS],
    s2: [f64; MAX_DSP_CHANNELS],
}

impl Default for BiquadFilter {
    fn default() -> Self {
        Self::identity()
    }
}

impl BiquadFilter {
    /// Constructs a bypass/identity biquad filter ($y[n] = x[n]$).
    pub fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            s1: [0.0; MAX_DSP_CHANNELS],
            s2: [0.0; MAX_DSP_CHANNELS],
        }
    }

    /// Computes peaking equalizer filter coefficients conforming to Robert Bristow-Johnson Audio EQ Cookbook.
    ///
    /// - `sample_rate`: Sampling rate in Hz (clamped to `8_000..=384_000`).
    /// - `freq`: Center frequency in Hz.
    /// - `q`: Filter quality factor (typically ~1.414 for ~1 octave bandwidth).
    /// - `gain_db`: Boost or cut in decibels [-20.0, 20.0].
    pub fn peaking_eq(sample_rate: f32, freq: f32, q: f32, gain_db: f32) -> Self {
        let mut filter = Self::identity();
        filter.set_peaking_eq(sample_rate, freq, q, gain_db);
        filter
    }

    /// Updates coefficients in-place to unity passthrough without resetting internal delay state.
    pub fn set_identity(&mut self) {
        self.b0 = 1.0;
        self.b1 = 0.0;
        self.b2 = 0.0;
        self.a1 = 0.0;
        self.a2 = 0.0;
    }

    /// Updates peaking equalizer coefficients in-place using `f64` arithmetic without resetting
    /// the filter delay lines (`s1`, `s2`), eliminating audible clicks when moving EQ sliders.
    pub fn set_peaking_eq(&mut self, sample_rate: f32, freq: f32, q: f32, gain_db: f32) {
        if !gain_db.is_finite() || gain_db.abs() < 0.02 {
            self.set_identity();
            return;
        }

        let sr = (sample_rate as f64).clamp(8_000.0, 384_000.0);
        let nyquist = sr * 0.495;
        let f0 = (freq as f64).clamp(20.0, nyquist);
        let q = (q as f64).max(0.1);

        let a = 10.0_f64.powf((gain_db as f64) / 40.0);
        let omega = 2.0 * std::f64::consts::PI * f0 / sr;
        let sin_omega = omega.sin();
        let cos_omega = omega.cos();
        let alpha = sin_omega / (2.0 * q);

        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_omega;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_omega;
        let a2 = 1.0 - alpha / a;

        let inv_a0 = 1.0 / a0;
        self.b0 = b0 * inv_a0;
        self.b1 = b1 * inv_a0;
        self.b2 = b2 * inv_a0;
        self.a1 = a1 * inv_a0;
        self.a2 = a2 * inv_a0;
    }

    /// Resets the internal delay state variables for all channels to silence (`0.0`).
    pub fn reset(&mut self) {
        self.s1 = [0.0; MAX_DSP_CHANNELS];
        self.s2 = [0.0; MAX_DSP_CHANNELS];
    }

    /// Processes a single sample on channel `ch` (`0..MAX_DSP_CHANNELS`) in Direct Form II
    /// Transposed (`f64`). Non-finite inputs or outputs safely clear that channel's delay state.
    #[inline(always)]
    pub fn process_channel(&mut self, sample: &mut f32, ch: usize) {
        if ch >= MAX_DSP_CHANNELS {
            if !sample.is_finite() {
                *sample = 0.0;
            }
            return;
        }
        let x = if sample.is_finite() { *sample as f64 } else { 0.0 };
        let y = self.b0 * x + self.s1[ch];
        if y.is_finite() {
            self.s1[ch] = self.b1 * x - self.a1 * y + self.s2[ch];
            self.s2[ch] = self.b2 * x - self.a2 * y;
            *sample = y as f32;
        } else {
            self.s1[ch] = 0.0;
            self.s2[ch] = 0.0;
            *sample = 0.0;
        }
    }

    /// Processes a single stereo sample pair in Direct Form II Transposed (`f64`).
    #[inline(always)]
    pub fn process_stereo(&mut self, left: &mut f32, right: &mut f32) {
        self.process_channel(left, 0);
        self.process_channel(right, 1);
    }
}

/// Classic VLC audio equalizer preset profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EqualizerPreset {
    /// Completely flat (0 dB across all bands).
    #[default]
    Flat,
    /// Classical acoustic profile.
    Classical,
    /// Club profile.
    Club,
    /// Dance profile with boosted lows.
    Dance,
    /// Full Bass boost.
    FullBass,
    /// Full Bass and Treble boost.
    FullBassTreble,
    /// Full Treble boost.
    FullTreble,
    /// Headphone acoustic compensation.
    Headphone,
    /// Live performance atmosphere.
    Live,
    /// Party loud profile.
    Party,
    /// Pop music curve.
    Pop,
    /// Reggae curve.
    Reggae,
    /// Rock music curve.
    Rock,
    /// Techno electronic curve.
    Techno,
    /// Dialogue / vocal clarity enhancer.
    Vocal,
}

impl EqualizerPreset {
    /// Returns the human-readable display name of the preset.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Flat => "Flat",
            Self::Classical => "Classical",
            Self::Club => "Club",
            Self::Dance => "Dance",
            Self::FullBass => "Full Bass",
            Self::FullBassTreble => "Full Bass & Treble",
            Self::FullTreble => "Full Treble",
            Self::Headphone => "Headphones",
            Self::Live => "Live",
            Self::Party => "Party",
            Self::Pop => "Pop",
            Self::Reggae => "Reggae",
            Self::Rock => "Rock",
            Self::Techno => "Techno",
            Self::Vocal => "Vocal / Dialogue",
        }
    }

    /// Returns the decibel gains for the 10 bands corresponding to this preset.
    pub fn band_gains(&self) -> [f32; 10] {
        match self {
            Self::Flat => [0.0; 10],
            Self::Classical => [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -2.0, -4.0, -4.0, -6.0],
            Self::Club => [0.0, 0.0, 2.0, 3.0, 3.0, 3.0, 2.0, 0.0, 0.0, 0.0],
            Self::Dance => [6.0, 4.0, 2.0, 0.0, 0.0, -3.0, -4.0, -4.0, 0.0, 0.0],
            Self::FullBass => [7.0, 6.0, 5.0, 3.0, 1.0, -2.0, -5.0, -7.0, -8.0, -9.0],
            Self::FullBassTreble => [6.0, 4.0, 0.0, -4.0, -3.0, 1.0, 6.0, 7.0, 8.0, 8.0],
            Self::FullTreble => [-7.0, -7.0, -7.0, -3.0, 1.0, 6.0, 9.0, 10.0, 10.0, 10.0],
            Self::Headphone => [3.0, 6.0, 3.0, -2.0, -1.0, 1.0, 3.0, 6.0, 8.0, 9.0],
            Self::Live => [-3.0, 0.0, 2.0, 3.0, 4.0, 4.0, 3.0, 2.0, 2.0, 2.0],
            Self::Party => [4.0, 4.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 4.0, 4.0],
            Self::Pop => [-1.0, 1.0, 3.0, 4.0, 3.0, -1.0, -2.0, -2.0, -1.0, -1.0],
            Self::Reggae => [0.0, 0.0, -1.0, -4.0, 0.0, 4.0, 4.0, 2.0, 0.0, 0.0],
            Self::Rock => [5.0, 3.0, -3.0, -5.0, -2.0, 2.0, 5.0, 7.0, 7.0, 7.0],
            Self::Techno => [5.0, 4.0, 0.0, -3.0, -3.0, 0.0, 5.0, 6.0, 6.0, 5.0],
            Self::Vocal => [-4.0, -3.0, -1.0, 2.0, 5.0, 5.0, 4.0, 2.0, 0.0, -2.0],
        }
    }

    /// Slice of all available preset variants for dropdowns and iteration.
    pub const ALL: &'static [EqualizerPreset] = &[
        EqualizerPreset::Flat,
        EqualizerPreset::Classical,
        EqualizerPreset::Club,
        EqualizerPreset::Dance,
        EqualizerPreset::FullBass,
        EqualizerPreset::FullBassTreble,
        EqualizerPreset::FullTreble,
        EqualizerPreset::Headphone,
        EqualizerPreset::Live,
        EqualizerPreset::Party,
        EqualizerPreset::Pop,
        EqualizerPreset::Reggae,
        EqualizerPreset::Rock,
        EqualizerPreset::Techno,
        EqualizerPreset::Vocal,
    ];
}

/// Configuration settings for the 10-band audio equalizer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioEqualizerConfig {
    /// Whether equalizer filtering is enabled.
    pub enabled: bool,
    /// Pre-amp gain in decibels [-20.0, 20.0]. Default 0.0 dB.
    pub pre_amp_db: f32,
    /// Decibel gain per frequency band [-20.0, 20.0]. Default 0.0 dB.
    pub bands: [f32; 10],
}

impl Default for AudioEqualizerConfig {
    fn default() -> Self {
        Self::flat()
    }
}

impl AudioEqualizerConfig {
    /// Constructs a flat (0 dB) equalizer configuration.
    pub fn flat() -> Self {
        Self {
            enabled: false,
            pre_amp_db: 0.0,
            bands: [0.0; 10],
        }
    }

    /// Constructs an equalizer configuration loaded from a preset.
    pub fn from_preset(preset: EqualizerPreset) -> Self {
        Self {
            enabled: true,
            pre_amp_db: 0.0,
            bands: preset.band_gains(),
        }
    }

    /// Returns `true` if all band gains and pre-amp are within 0.05 dB of 0.0.
    pub fn is_flat(&self) -> bool {
        if self.pre_amp_db.abs() >= 0.05 {
            return false;
        }
        for &b in &self.bands {
            if b.abs() >= 0.05 {
                return false;
            }
        }
        true
    }
}

/// 10-band IIR biquad graphic equalizer processing interleaved 32-bit float stereo audio.
///
/// Entirely stack-allocated (fixed `[usize; 10]` active band table) with zero heap allocations
/// during construction, configuration updates, cloning, or steady-state sample processing.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioEqualizer10Band {
    sample_rate: u32,
    config: AudioEqualizerConfig,
    filters: [BiquadFilter; 10],
    pre_amp_linear: f32,
    active_band_indices: [usize; 10],
    active_band_count: usize,
}

impl Default for AudioEqualizer10Band {
    fn default() -> Self {
        Self::new(48000, AudioEqualizerConfig::default())
    }
}

impl AudioEqualizer10Band {
    /// Constructs a new `AudioEqualizer10Band` for the specified sample rate and configuration.
    pub fn new(sample_rate: u32, config: AudioEqualizerConfig) -> Self {
        let mut eq = Self {
            sample_rate: sample_rate.clamp(8_000, 384_000),
            config,
            filters: [BiquadFilter::identity(); 10],
            pre_amp_linear: 1.0,
            active_band_indices: [0; 10],
            active_band_count: 0,
        };
        eq.recalculate();
        eq
    }

    /// Returns the currently configured sample rate in Hertz (`8_000..=384_000`).
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Updates the sample rate (`clamped to 8_000..=384_000`) and recalculates all 10 peaking
    /// biquad coefficients in-place with zero heap allocations.
    ///
    /// Preserves filter delay lines across moderate rate changes (e.g. `44.1 <-> 48 kHz` or
    /// `48 <-> 96 kHz`) and clears state only on drastic jumps (`> 2x`).
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = sample_rate.clamp(8_000, 384_000);
        if sr == self.sample_rate {
            return;
        }
        let drastic_change = sr.max(self.sample_rate) > sr.min(self.sample_rate).saturating_mul(2);
        self.sample_rate = sr;
        if drastic_change {
            self.reset();
        }
        self.recalculate();
    }

    /// Returns the active equalizer configuration.
    pub fn config(&self) -> &AudioEqualizerConfig {
        &self.config
    }

    /// Returns `true` if the equalizer is enabled and actively modifying audio.
    pub fn is_active(&self) -> bool {
        self.config.enabled
            && (self.active_band_count > 0 || (self.pre_amp_linear - 1.0).abs() >= 0.005)
    }

    /// Updates the equalizer configuration and recalculates filter coefficients.
    pub fn set_config(&mut self, config: AudioEqualizerConfig) {
        self.config = config;
        self.recalculate();
    }

    /// Resets the internal state of all biquad filters to silence.
    pub fn reset(&mut self) {
        for f in &mut self.filters {
            f.reset();
        }
    }

    /// Recalculates filter coefficients in-place based on current configuration and sample rate,
    /// preserving biquad delay states (`s1`, `s2`) to prevent audible clicks when moving EQ sliders.
    fn recalculate(&mut self) {
        self.pre_amp_linear = db_to_linear(self.config.pre_amp_db.clamp(-20.0, 20.0));
        self.active_band_count = 0;
        self.active_band_indices = [0; 10];

        let sr = self.sample_rate as f32;
        for (i, &freq) in BAND_FREQUENCIES.iter().enumerate() {
            let gain = self.config.bands[i].clamp(-20.0, 20.0);
            if gain.abs() >= 0.05 {
                self.filters[i].set_peaking_eq(sr, freq, 1.414, gain);
                self.active_band_indices[self.active_band_count] = i;
                self.active_band_count += 1;
            } else {
                self.filters[i].set_identity();
            }
        }
    }

    /// Processes interleaved stereo audio samples (`[L, R, L, R, ...]`) in-place.
    ///
    /// Multiplies by pre-amp gain, chains active biquad filters, and applies `true_peak_limit_sample`
    /// to eliminate digital clipping distortion without distorting mastered audio up to `-0.175 dBFS`.
    pub fn process_interleaved(&mut self, samples: &mut [f32]) {
        self.process_interleaved_channels(samples, 2);
    }

    /// Processes interleaved audio samples for `1..=8` channels (mono through 7.1 surround)
    /// in-place with zero heap allocations.
    ///
    /// Any extra channels beyond [`MAX_DSP_CHANNELS`] are still pre-amped and true-peak limited
    /// without invoking per-channel biquad delay lines.
    pub fn process_interleaved_channels(&mut self, samples: &mut [f32], channels: usize) {
        if !self.is_active() || samples.is_empty() || channels == 0 {
            return;
        }

        let pre_amp = self.pre_amp_linear;
        let active_count = self.active_band_count;

        if channels == 2 {
            let (chunks, remainder) = samples.as_chunks_mut::<2>();
            for [left, right] in chunks {
                *left *= pre_amp;
                *right *= pre_amp;

                for slot in 0..active_count {
                    let idx = self.active_band_indices[slot];
                    self.filters[idx].process_stereo(left, right);
                }

                *left = true_peak_limit_sample(*left);
                *right = true_peak_limit_sample(*right);
            }
            for rem in remainder {
                *rem = true_peak_limit_sample(*rem * pre_amp);
            }
            return;
        }

        let active_ch = channels.min(MAX_DSP_CHANNELS);
        let frames = samples.len() / channels;
        for frame_idx in 0..frames {
            let base = frame_idx * channels;
            for ch in 0..active_ch {
                let s = &mut samples[base + ch];
                *s *= pre_amp;

                for slot in 0..active_count {
                    let idx = self.active_band_indices[slot];
                    self.filters[idx].process_channel(s, ch);
                }

                *s = true_peak_limit_sample(*s);
            }
            for s in &mut samples[(base + active_ch)..(base + channels)] {
                *s = true_peak_limit_sample(*s * pre_amp);
            }
        }

        for rem in &mut samples[(frames * channels)..] {
            *rem = true_peak_limit_sample(*rem * pre_amp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_biquad_identity_and_reset() {
        let mut biquad = BiquadFilter::identity();
        let mut l = 0.5;
        let mut r = -0.5;
        biquad.process_stereo(&mut l, &mut r);
        assert!((l - 0.5).abs() < 1e-6);
        assert!((r - (-0.5)).abs() < 1e-6);

        biquad.reset();
        assert_eq!(biquad.s1, [0.0; MAX_DSP_CHANNELS]);
        assert_eq!(biquad.s2, [0.0; MAX_DSP_CHANNELS]);
    }

    #[test]
    fn test_equalizer_in_place_coeff_update_preserves_state_without_click() {
        let mut cfg = AudioEqualizerConfig::flat();
        cfg.enabled = true;
        cfg.bands[0] = 6.0; // 60 Hz bass boost (tests f64 stability at low freq / 48 kHz)
        let mut eq = AudioEqualizer10Band::new(48_000, cfg);

        // Warm up filter on a continuous 60 Hz sine wave
        let mut block1 = Vec::with_capacity(4800 * 2);
        for n in 0..4800 {
            let phase = 2.0 * std::f32::consts::PI * 60.0 * (n as f32) / 48_000.0;
            let s = phase.sin() * 0.25;
            block1.push(s);
            block1.push(s);
        }
        eq.process_interleaved(&mut block1);
        let prev_l = block1[block1.len() - 2];
        let state_before = (eq.filters[0].s1[0], eq.filters[0].s2[0]);
        assert!(
            state_before.0.abs() > 1e-5 || state_before.1.abs() > 1e-5,
            "filter delay state should be populated during sine processing"
        );

        // Move the 60 Hz slider slightly (+6.0 -> +6.5 dB): delay state MUST NOT be zeroed!
        cfg.bands[0] = 6.5;
        eq.set_config(cfg);
        assert_eq!(
            (eq.filters[0].s1[0], eq.filters[0].s2[0]),
            state_before,
            "set_config must update biquad coefficients in-place without clearing delay lines"
        );

        let mut block2 = Vec::with_capacity(64 * 2);
        for n in 4800..4864 {
            let phase = 2.0 * std::f32::consts::PI * 60.0 * (n as f32) / 48_000.0;
            let s = phase.sin() * 0.25;
            block2.push(s);
            block2.push(s);
        }
        eq.process_interleaved(&mut block2);
        let jump = (block2[0] - prev_l).abs();
        assert!(
            jump < 0.05,
            "slider adjustment should remain smooth with no click spike, got jump={jump}"
        );
    }

    #[test]
    fn test_equalizer_flat_bypass() {
        let mut eq = AudioEqualizer10Band::default();
        assert!(!eq.is_active());

        let mut samples = vec![0.5, -0.5, 0.25, -0.25];
        let original = samples.clone();
        eq.process_interleaved(&mut samples);
        assert_eq!(samples, original);
    }

    #[test]
    fn test_equalizer_boost_and_cut() {
        let mut cfg = AudioEqualizerConfig::flat();
        cfg.enabled = true;
        cfg.bands[4] = 6.0; // Boost 1000 Hz by 6 dB
        let mut eq = AudioEqualizer10Band::new(48000, cfg);
        assert!(eq.is_active());

        // Generate 1000 Hz sine wave (4800 samples = 100ms)
        let mut sine_1khz = Vec::new();
        for n in 0..4800 {
            let t = n as f32 / 48000.0;
            let val = (2.0 * std::f32::consts::PI * 1000.0 * t).sin() * 0.2;
            sine_1khz.push(val);
            sine_1khz.push(val);
        }

        let input_peak = crate::audio::calculate_peak(&sine_1khz);
        eq.process_interleaved(&mut sine_1khz);
        // Measure steady state peak (second half of signal)
        let output_peak = crate::audio::calculate_peak(&sine_1khz[2400..]);

        // Output peak should be noticeably larger than input due to +6 dB boost (~2x)
        assert!(output_peak > input_peak * 1.5, "Expected boost: input {}, output {}", input_peak, output_peak);
    }

    #[test]
    fn test_equalizer_presets_and_names() {
        for preset in EqualizerPreset::ALL {
            assert!(!preset.name().is_empty());
            let cfg = AudioEqualizerConfig::from_preset(*preset);
            assert!(cfg.enabled);
            assert_eq!(cfg.bands, preset.band_gains());
        }
    }

    #[test]
    fn test_equalizer_nan_resilience() {
        let mut cfg = AudioEqualizerConfig::flat();
        cfg.enabled = true;
        cfg.bands[4] = 6.0; // 1kHz boost
        let mut eq = AudioEqualizer10Band::new(48000, cfg);

        let mut samples = vec![f32::NAN, 1.0, f32::INFINITY, -1.0];
        eq.process_interleaved(&mut samples);

        assert!(samples[0].is_finite());
        assert!(samples[1].is_finite());
        assert!(samples[2].is_finite());
        assert!(samples[3].is_finite());
    }
}
