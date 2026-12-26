//! Zero-allocation pure-Rust 512-point radix-2 FFT audio spectrum analyzer.
//!
//! Computes a 32-band logarithmically spaced (30 Hz – 16 kHz) magnitude spectrum with
//! smooth attack/release ballistics, gravity peak-hold markers, and instantaneous mono RMS
//! metering. All working buffers (ring buffer, complex FFT scratch planes, Hann window,
//! frequency bin tables, and smoothed output state) are stored inline on
//! [`AudioSpectrumAnalyzer`], guaranteeing **zero heap allocations** during both
//! construction and real-time audio processing.

use std::f32::consts::PI;

/// Number of time-domain samples per FFT analysis window (must be a power of two).
pub const SPECTRUM_FFT_SIZE: usize = 512;

/// Number of logarithmically spaced frequency bands exposed in [`SpectrumSnapshot`].
pub const SPECTRUM_BAR_COUNT: usize = 32;

/// Number of mono samples between consecutive FFT evaluations (50% overlap).
const SPECTRUM_HOP_SIZE: usize = SPECTRUM_FFT_SIZE / 2;

/// Minimum supported sample rate in Hertz.
const MIN_SAMPLE_RATE: u32 = 8_000;

/// Maximum supported sample rate in Hertz.
const MAX_SAMPLE_RATE: u32 = 384_000;

/// Lower frequency bound of the logarithmic spectrum in Hertz.
const MIN_FREQ_HZ: f32 = 30.0;

/// Upper frequency bound of the logarithmic spectrum in Hertz (clamped to Nyquist).
const MAX_FREQ_HZ: f32 = 16_000.0;

/// Decibel floor mapped to normalized bar height `0.0`.
const MIN_DB: f32 = -60.0;

/// Decibel ceiling mapped to normalized bar height `1.0`.
const MAX_DB: f32 = 0.0;

/// Linear magnitude floor below which energy maps directly to `0.0`.
const MAG_FLOOR: f32 = 1.0e-6;

/// Exponential attack time constant in seconds for rising spectrum bars.
const ATTACK_TAU_SEC: f32 = 0.008;

/// Exponential release time constant in seconds for falling spectrum bars.
const RELEASE_TAU_SEC: f32 = 0.100;

/// Hold duration in seconds before peak-hold markers begin accelerating downward.
const PEAK_HOLD_SEC: f32 = 0.25;

/// Downward gravitational acceleration (normalized units per second squared) for peak markers.
const PEAK_GRAVITY: f32 = 1.8;

/// Threshold below which silence decay snaps tiny residuals to exact `0.0`.
const SILENCE_SNAP_EPSILON: f32 = 1.0e-4;

/// Immutable snapshot of the 32-band audio spectrum and instantaneous mono RMS level.
///
/// All values are finite and clamped to `[0.0, 1.0]`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SpectrumSnapshot {
    /// Smoothed normalized bar heights in `[0.0, 1.0]` spanning log-spaced 30 Hz – 16 kHz.
    pub bars: [f32; SPECTRUM_BAR_COUNT],
    /// Slow-falling peak-hold markers in `[0.0, 1.0]` for each frequency band.
    pub peaks: [f32; SPECTRUM_BAR_COUNT],
    /// Instantaneous mono RMS level in `[0.0, 1.0]` over the active analysis window.
    pub rms_level: f32,
}

/// Zero-allocation inline 512-point radix-2 Cooley-Tukey FFT audio spectrum analyzer.
///
/// Ingests arbitrary interleaved PCM slices via [`AudioSpectrumAnalyzer::push_samples`],
/// downmixes to mono with `NaN`/`Inf` sanitization, slides a 512-sample Hann-windowed ring
/// buffer with a 256-sample hop (50% overlap), executes an in-place bit-reversed radix-2
/// FFT, maps `-60 dB .. 0 dB` magnitudes into 32 logarithmically spaced bands (30 Hz –
/// min(16 kHz, Nyquist)), and applies sample-rate-aware attack/release smoothing plus
/// gravity peak-hold ballistics.
#[derive(Debug, Clone)]
pub struct AudioSpectrumAnalyzer {
    sample_rate: u32,
    ring: [f32; SPECTRUM_FFT_SIZE],
    write_pos: usize,
    samples_since_fft: usize,
    re: [f32; SPECTRUM_FFT_SIZE],
    im: [f32; SPECTRUM_FFT_SIZE],
    hann: [f32; SPECTRUM_FFT_SIZE],
    bars: [f32; SPECTRUM_BAR_COUNT],
    peaks: [f32; SPECTRUM_BAR_COUNT],
    peak_hold_timers: [f32; SPECTRUM_BAR_COUNT],
    peak_velocities: [f32; SPECTRUM_BAR_COUNT],
    rms_level: f32,
    bin_edges: [usize; SPECTRUM_BAR_COUNT + 1],
    band_center_bins: [f32; SPECTRUM_BAR_COUNT],
    hop_dt_sec: f32,
    attack_alpha: f32,
    release_alpha: f32,
}

impl Default for AudioSpectrumAnalyzer {
    fn default() -> Self {
        Self::new(48_000)
    }
}

impl AudioSpectrumAnalyzer {
    /// Creates a new zero-allocation spectrum analyzer configured for `sample_rate` Hz.
    ///
    /// Sample rates outside `8_000..=384_000` Hz are clamped into that valid range.
    /// Precomputes the 512-point Hann window, logarithmic 30 Hz – min(16 kHz, Nyquist)
    /// FFT bin boundaries, and sample-rate-compensated ballistic coefficients inline.
    pub fn new(sample_rate: u32) -> Self {
        let mut hann = [0.0_f32; SPECTRUM_FFT_SIZE];
        let n_f32 = SPECTRUM_FFT_SIZE as f32;
        for (i, w) in hann.iter_mut().enumerate() {
            *w = 0.5 * (1.0 - (2.0 * PI * (i as f32) / n_f32).cos());
        }

        let mut analyzer = Self {
            sample_rate: 48_000,
            ring: [0.0; SPECTRUM_FFT_SIZE],
            write_pos: 0,
            samples_since_fft: 0,
            re: [0.0; SPECTRUM_FFT_SIZE],
            im: [0.0; SPECTRUM_FFT_SIZE],
            hann,
            bars: [0.0; SPECTRUM_BAR_COUNT],
            peaks: [0.0; SPECTRUM_BAR_COUNT],
            peak_hold_timers: [0.0; SPECTRUM_BAR_COUNT],
            peak_velocities: [0.0; SPECTRUM_BAR_COUNT],
            rms_level: 0.0,
            bin_edges: [1; SPECTRUM_BAR_COUNT + 1],
            band_center_bins: [1.0; SPECTRUM_BAR_COUNT],
            hop_dt_sec: 0.0,
            attack_alpha: 0.0,
            release_alpha: 0.0,
        };
        analyzer.set_sample_rate(sample_rate);
        analyzer
    }

    /// Returns the active clamped sample rate in Hertz (`8_000..=384_000`).
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Recomputes logarithmic frequency band bin edges and ballistic coefficients for a new
    /// sample rate (`8_000..=384_000` Hz) without allocating heap memory.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let clamped_sr = sample_rate.clamp(MIN_SAMPLE_RATE, MAX_SAMPLE_RATE);
        self.sample_rate = clamped_sr;

        let sr_f = clamped_sr as f32;
        let nyquist = sr_f * 0.5;
        let f_min = MIN_FREQ_HZ;
        let f_max = MAX_FREQ_HZ.min(nyquist).max(f_min * 2.0);
        let ratio = f_max / f_min;
        let fft_f = SPECTRUM_FFT_SIZE as f32;
        let nyquist_bin = SPECTRUM_FFT_SIZE / 2;
        let bar_count_f = SPECTRUM_BAR_COUNT as f32;

        // Assign integer bin k to band [f_lo, f_hi) iff f_lo <= k * df < f_hi,
        // i.e. k in [ceil(f_lo / df), ceil(f_hi / df)). This prevents adjacent bands
        // from double-counting the same bin center while preserving exact log mapping.
        for (i, edge) in self.bin_edges.iter_mut().enumerate() {
            let t = (i as f32) / bar_count_f;
            let freq = f_min * ratio.powf(t);
            let bin = ((freq * fft_f) / sr_f).ceil() as usize;
            *edge = bin.clamp(1, nyquist_bin);
        }

        // Precompute exact fractional FFT bin of each band's geometric center frequency
        // for smooth linear interpolation on sub-bin low-frequency bands.
        for (b, center_bin) in self.band_center_bins.iter_mut().enumerate() {
            let t = ((b as f32) + 0.5) / bar_count_f;
            let freq = f_min * ratio.powf(t);
            *center_bin = ((freq * fft_f) / sr_f).clamp(0.0, nyquist_bin as f32);
        }

        let dt = (SPECTRUM_HOP_SIZE as f32) / sr_f;
        self.hop_dt_sec = dt;
        self.attack_alpha = 1.0 - (-dt / ATTACK_TAU_SEC).exp();
        self.release_alpha = 1.0 - (-dt / RELEASE_TAU_SEC).exp();
    }

    /// Pushes interleaved PCM float samples into the analyzer ring buffer.
    ///
    /// Downmixes multi-channel frames to mono, replaces any `NaN` or infinite sample with
    /// `0.0`, and triggers an in-place 512-point radix-2 FFT every 256 mono samples
    /// (50% overlap). Returns `true` if at least one fresh FFT frame updated the snapshot.
    pub fn push_samples(&mut self, interleaved: &[f32], channels: u16) -> bool {
        let ch = channels as usize;
        if ch == 0 || interleaved.len() < ch {
            return false;
        }

        let inv_ch = 1.0_f64 / (ch as f64);
        let mask = SPECTRUM_FFT_SIZE - 1;
        let mut updated = false;

        for frame in interleaved.chunks_exact(ch) {
            let mut sum = 0.0_f64;
            for &sample in frame {
                if sample.is_finite() {
                    sum += sample as f64;
                }
            }
            let mono_f32 = (sum * inv_ch) as f32;
            let mono = if mono_f32.is_finite() {
                mono_f32
            } else {
                0.0
            };

            self.ring[self.write_pos] = mono;
            self.write_pos = (self.write_pos + 1) & mask;
            self.samples_since_fft += 1;

            if self.samples_since_fft >= SPECTRUM_HOP_SIZE {
                self.samples_since_fft = 0;
                self.compute_fft_and_update();
                updated = true;
            }
        }

        updated
    }

    /// Returns the latest immutable [`SpectrumSnapshot`] containing smoothed bars, peak-hold
    /// markers, and mono RMS level.
    #[inline]
    pub fn snapshot(&self) -> SpectrumSnapshot {
        SpectrumSnapshot {
            bars: self.bars,
            peaks: self.peaks,
            rms_level: self.rms_level,
        }
    }

    /// Gently decays bars, peak-hold markers, and RMS level monotonically toward `0.0`.
    ///
    /// Intended to be invoked periodically by the UI when playback is paused or idle.
    pub fn decay_silence(&mut self) {
        const BAR_DECAY: f32 = 0.85;
        const PEAK_DECAY: f32 = 0.92;

        for (((bar, peak), hold), vel) in self
            .bars
            .iter_mut()
            .zip(self.peaks.iter_mut())
            .zip(self.peak_hold_timers.iter_mut())
            .zip(self.peak_velocities.iter_mut())
        {
            *bar *= BAR_DECAY;
            if !bar.is_finite() || *bar < SILENCE_SNAP_EPSILON {
                *bar = 0.0;
            }

            *peak = (*peak * PEAK_DECAY).max(*bar);
            if !peak.is_finite() || *peak < SILENCE_SNAP_EPSILON {
                *peak = 0.0;
            }

            *hold = 0.0;
            *vel = 0.0;
        }

        self.rms_level *= BAR_DECAY;
        if !self.rms_level.is_finite() || self.rms_level < SILENCE_SNAP_EPSILON {
            self.rms_level = 0.0;
        }
    }

    /// Resets the sliding window ring buffer, FFT scratch planes, bars, peak markers, and
    /// RMS level to exact zero while preserving the configured sample rate and bin tables.
    pub fn reset(&mut self) {
        self.ring.fill(0.0);
        self.re.fill(0.0);
        self.im.fill(0.0);
        self.bars.fill(0.0);
        self.peaks.fill(0.0);
        self.peak_hold_timers.fill(0.0);
        self.peak_velocities.fill(0.0);
        self.rms_level = 0.0;
        self.write_pos = 0;
        self.samples_since_fft = 0;
    }

    /// Copies the chronological 512-sample ring window through the Hann window, computes RMS,
    /// executes the in-place radix-2 FFT, maps magnitudes to the 32 log bands, and updates
    /// attack/release bars and gravity peak-hold markers.
    fn compute_fft_and_update(&mut self) {
        let mask = SPECTRUM_FFT_SIZE - 1;
        let mut sum_sq = 0.0_f64;

        // Unroll oldest-to-newest from `write_pos`, applying the Hann window and computing RMS.
        for (i, ((re_slot, im_slot), &w)) in self
            .re
            .iter_mut()
            .zip(self.im.iter_mut())
            .zip(self.hann.iter())
            .enumerate()
        {
            let sample = self.ring[(self.write_pos + i) & mask];
            sum_sq += (sample as f64) * (sample as f64);
            *re_slot = sample * w;
            *im_slot = 0.0;
        }

        let rms = (sum_sq / (SPECTRUM_FFT_SIZE as f64)).sqrt() as f32;
        self.rms_level = if rms.is_finite() {
            rms.clamp(0.0, 1.0)
        } else {
            0.0
        };

        self.fft_in_place();

        // Coherent single-sided normalization for a Hann window:
        // sum(hann) = N / 2, single-sided sinusoid peak = A * sum(hann) / 2 = A * N / 4.
        let norm_scale = 4.0_f32 / (SPECTRUM_FFT_SIZE as f32);
        let nyquist_bin = SPECTRUM_FFT_SIZE / 2;
        let db_span = MAX_DB - MIN_DB;

        for b in 0..SPECTRUM_BAR_COUNT {
            let lo = self.bin_edges[b];
            let hi = self.bin_edges[b + 1];

            let mag = if hi > lo {
                let mut peak_mag = 0.0_f32;
                for k in lo..hi {
                    let m = self.re[k].hypot(self.im[k]) * norm_scale;
                    if m.is_finite() && m > peak_mag {
                        peak_mag = m;
                    }
                }
                peak_mag
            } else {
                // Sub-bin low-frequency band: linearly interpolate neighboring FFT bin magnitudes
                // at the band's exact geometric center frequency for smooth bass resolution.
                let frac_bin = self.band_center_bins[b];
                let k0 = (frac_bin.floor() as usize).min(nyquist_bin);
                let k1 = (k0 + 1).min(nyquist_bin);
                let frac = frac_bin - (k0 as f32);

                let m0 = self.re[k0].hypot(self.im[k0]) * norm_scale;
                let m1 = self.re[k1].hypot(self.im[k1]) * norm_scale;
                let interp = m0 + frac * (m1 - m0);
                if interp.is_finite() {
                    interp.max(0.0)
                } else {
                    0.0
                }
            };

            let target = if !mag.is_finite() || mag <= MAG_FLOOR {
                0.0
            } else {
                let db = 20.0 * mag.log10();
                ((db - MIN_DB) / db_span).clamp(0.0, 1.0)
            };

            // Attack/release exponential ballistics
            let prev_bar = self.bars[b];
            let alpha = if target >= prev_bar {
                self.attack_alpha
            } else {
                self.release_alpha
            };
            let next_bar = (prev_bar + alpha * (target - prev_bar)).clamp(0.0, 1.0);
            self.bars[b] = if next_bar.is_finite() { next_bar } else { 0.0 };

            // Peak-hold with timed hold + gravitational falloff
            let cur_bar = self.bars[b];
            if cur_bar >= self.peaks[b] {
                self.peaks[b] = cur_bar;
                self.peak_hold_timers[b] = PEAK_HOLD_SEC;
                self.peak_velocities[b] = 0.0;
            } else if self.peak_hold_timers[b] > 0.0 {
                self.peak_hold_timers[b] = (self.peak_hold_timers[b] - self.hop_dt_sec).max(0.0);
            } else {
                self.peak_velocities[b] += PEAK_GRAVITY * self.hop_dt_sec;
                let dropped = self.peaks[b] - self.peak_velocities[b] * self.hop_dt_sec;
                let next_peak = dropped.max(cur_bar).clamp(0.0, 1.0);
                self.peaks[b] = if next_peak.is_finite() {
                    next_peak
                } else {
                    cur_bar
                };
            }
        }
    }

    /// Executes an in-place iterative decimation-in-time radix-2 Cooley-Tukey FFT on
    /// `(self.re, self.im)` using double-precision twiddle recurrences for high phase accuracy.
    fn fft_in_place(&mut self) {
        // 1. Bit-reversal permutation
        let mut j = 0usize;
        for i in 1..SPECTRUM_FFT_SIZE {
            let mut bit = SPECTRUM_FFT_SIZE >> 1;
            while j & bit != 0 {
                j ^= bit;
                bit >>= 1;
            }
            j ^= bit;
            if i < j {
                self.re.swap(i, j);
                self.im.swap(i, j);
            }
        }

        // 2. Butterfly stages (len = 2, 4, 8, ..., 512)
        let mut len = 2usize;
        while len <= SPECTRUM_FFT_SIZE {
            let half = len >> 1;
            let angle = -2.0 * std::f64::consts::PI / (len as f64);
            let (w_len_im, w_len_re) = angle.sin_cos();

            let mut start = 0usize;
            while start < SPECTRUM_FFT_SIZE {
                let mut w_re = 1.0_f64;
                let mut w_im = 0.0_f64;

                for k in 0..half {
                    let u_idx = start + k;
                    let v_idx = u_idx + half;

                    let u_re = self.re[u_idx];
                    let u_im = self.im[u_idx];
                    let v_re = self.re[v_idx];
                    let v_im = self.im[v_idx];

                    let wf_re = w_re as f32;
                    let wf_im = w_im as f32;
                    let t_re = wf_re * v_re - wf_im * v_im;
                    let t_im = wf_re * v_im + wf_im * v_re;

                    self.re[u_idx] = u_re + t_re;
                    self.im[u_idx] = u_im + t_im;
                    self.re[v_idx] = u_re - t_re;
                    self.im[v_idx] = u_im - t_im;

                    let next_w_re = w_re * w_len_re - w_im * w_len_im;
                    let next_w_im = w_re * w_len_im + w_im * w_len_re;
                    w_re = next_w_re;
                    w_im = next_w_im;
                }

                start += len;
            }
            len <<= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fft_impulse_flat_magnitude() {
        let mut analyzer = AudioSpectrumAnalyzer::new(48_000);
        analyzer.re.fill(0.0);
        analyzer.im.fill(0.0);
        analyzer.re[0] = 1.0;
        analyzer.fft_in_place();

        for k in 0..SPECTRUM_FFT_SIZE {
            let mag = analyzer.re[k].hypot(analyzer.im[k]);
            assert!(
                (mag - 1.0).abs() < 1e-5,
                "unit impulse FFT bin {k} expected magnitude 1.0, got {mag}"
            );
        }
    }

    #[test]
    fn test_fft_single_bin_cosine_exact_peak() {
        let mut analyzer = AudioSpectrumAnalyzer::new(48_000);
        let target_bin = 16usize;
        for (n, (r, i)) in analyzer
            .re
            .iter_mut()
            .zip(analyzer.im.iter_mut())
            .enumerate()
        {
            *r = (2.0 * PI * (target_bin as f32) * (n as f32) / (SPECTRUM_FFT_SIZE as f32)).cos();
            *i = 0.0;
        }
        analyzer.fft_in_place();

        let expected_peak = (SPECTRUM_FFT_SIZE as f32) * 0.5;
        let peak_mag = analyzer.re[target_bin].hypot(analyzer.im[target_bin]);
        assert!(
            (peak_mag - expected_peak).abs() < 1e-3,
            "expected bin {target_bin} mag {expected_peak}, got {peak_mag}"
        );
        // Orthogonal bins must be near zero
        let off_mag = analyzer.re[target_bin + 1].hypot(analyzer.im[target_bin + 1]);
        assert!(off_mag < 1e-3, "expected orthogonal bin near 0, got {off_mag}");
    }

    #[test]
    fn test_sample_rate_clamping_and_empty_inputs() {
        let mut analyzer = AudioSpectrumAnalyzer::new(100);
        assert_eq!(analyzer.sample_rate(), MIN_SAMPLE_RATE);

        analyzer.set_sample_rate(999_999);
        assert_eq!(analyzer.sample_rate(), MAX_SAMPLE_RATE);

        assert!(!analyzer.push_samples(&[], 2));
        assert!(!analyzer.push_samples(&[0.5, 0.5], 0));
        assert!(!analyzer.push_samples(&[0.5], 2));
        assert_eq!(analyzer.snapshot(), SpectrumSnapshot::default());
    }
}
