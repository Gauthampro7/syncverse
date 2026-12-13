//! Pure-Rust WSOLA (Waveform Similarity Overlap-Add) pitch-preserving audio time-stretcher
//! and ReplayGain / EBU R128 loudness normalization helpers.
//!
//! Designed for playback speed control across `0.25x..=4.0x` so dialogue and music keep
//! their original pitch without external DSP libraries, while ReplayGain 2.0 and Opus/EBU R128
//! tags normalize track/album loudness with optional true-peak clipping protection.

use std::collections::VecDeque;

use crate::audio::dsp::db_to_linear;
use crate::audio::true_peak_limit_sample;

/// Minimum supported WSOLA playback speed multiplier (`0.25x`).
pub const WSOLA_MIN_SPEED: f64 = 0.25;

/// Maximum supported WSOLA playback speed multiplier (`4.0x`).
pub const WSOLA_MAX_SPEED: f64 = 4.0;

/// Speed tolerance around `1.0x` within which WSOLA bypasses windowing for transparent passthrough.
const UNITY_SPEED_EPSILON: f64 = 1e-4;

/// Pure-Rust Waveform Similarity Overlap-Add (WSOLA) time-stretcher for interleaved `f32` PCM.
///
/// Uses a periodic Hann window with 50% synthesis overlap (exact COLA unity gain) and
/// normalized cross-correlation template matching against the natural waveform continuation
/// of the previous synthesis frame.
#[derive(Debug, Clone)]
pub struct WsolaTimeStretcher {
    sample_rate: u32,
    channels: usize,
    speed: f64,
    /// Full analysis/synthesis window length in frames (always even).
    window_frames: usize,
    /// Synthesis hop length in frames (`window_frames / 2`, exact 50% COLA overlap).
    hop_s: usize,
    /// Maximum search tolerance (`+/- delta_max` frames) around nominal analysis position.
    delta_max: usize,
    /// Periodic Hann window of length `window_frames`.
    window: Vec<f32>,
    /// Unprocessed interleaved input sample ring buffer.
    input_buf: VecDeque<f32>,
    /// Total frames already discarded from the front of `input_buf` (monotonic stream cursor).
    discarded_frames: usize,
    /// Second half of the previously synthesized frame (length `hop_s * channels`), unwindowed.
    prev_tail: Vec<f32>,
    /// Natural continuation template (mono downmix of length `hop_s`) immediately following
    /// the previously placed analysis frame.
    prev_template_mono: Vec<f32>,
    /// Whether at least one synthesis frame has been emitted since construction/reset.
    primed: bool,
    /// Next nominal analysis start position in absolute stream frames (fractional for exact rate).
    nominal_analysis_pos: f64,
}

impl WsolaTimeStretcher {
    /// Constructs a new WSOLA time-stretcher for the given `sample_rate` (Hz) and `channels`.
    ///
    /// Window length defaults to ~32 ms (even frame count) with 50% overlap (~16 ms hop) and
    /// ~8 ms search tolerance, balancing crisp speech transients and low-frequency pitch continuity.
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        let sr = sample_rate.max(8_000);
        let ch = (channels as usize).max(1);

        // ~24 ms window rounded to an even number of frames (1152 frames at 48 kHz -> 12 ms hop/latency).
        let raw_win = ((sr as u64 * 24) / 1000).clamp(256, 4096) as usize;
        let window_frames = (raw_win + 1) & !1;
        let hop_s = window_frames / 2;
        let delta_max = (window_frames / 4).max(32);

        // Periodic Hann window: w[n] + w[n + hop_s] == 1.0 identically for all 0 <= n < hop_s.
        let mut window = Vec::with_capacity(window_frames);
        let denom = window_frames as f64;
        for n in 0..window_frames {
            let phase = (2.0 * std::f64::consts::PI * (n as f64)) / denom;
            window.push((0.5 * (1.0 - phase.cos())) as f32);
        }

        Self {
            sample_rate: sr,
            channels: ch,
            speed: 1.0,
            window_frames,
            hop_s,
            delta_max,
            window,
            // Preallocate 6x window frames so even 4.0x speed + full chunk ingestion never reallocates.
            input_buf: VecDeque::with_capacity(window_frames * ch * 6),
            discarded_frames: 0,
            prev_tail: vec![0.0; hop_s * ch],
            prev_template_mono: vec![0.0; hop_s],
            primed: false,
            nominal_analysis_pos: 0.0,
        }
    }

    /// Updates the time-stretch speed multiplier, clamped to `[0.25, 4.0]`.
    ///
    /// Non-finite inputs are ignored and fall back to `1.0`.
    pub fn set_speed(&mut self, speed: f64) {
        let clamped = if speed.is_finite() {
            speed.clamp(WSOLA_MIN_SPEED, WSOLA_MAX_SPEED)
        } else {
            1.0
        };
        self.speed = clamped;
    }

    /// Returns the active playback speed multiplier in `[0.25, 4.0]`.
    #[inline]
    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// Returns the configured sample rate in Hz.
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the configured channel count.
    #[inline]
    pub fn channels(&self) -> u16 {
        self.channels as u16
    }

    /// Returns the algorithmic buffering latency in frames (`window_frames / 2`).
    #[inline]
    pub fn latency_frames(&self) -> usize {
        self.hop_s
    }

    /// Clears internal input buffers and overlap state (call after random-access seeks).
    pub fn reset(&mut self) {
        self.input_buf.clear();
        self.discarded_frames = 0;
        self.prev_tail.fill(0.0);
        self.prev_template_mono.fill(0.0);
        self.primed = false;
        self.nominal_analysis_pos = 0.0;
    }

    /// Feeds interleaved `input` samples and appends pitch-preserved time-stretched samples to `output`.
    ///
    /// Any non-finite (`NaN`/`Inf`) input samples are cleanly silenced to `0.0`.
    pub fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        let ch = self.channels;
        let complete_samples = (input.len() / ch) * ch;
        if complete_samples == 0 {
            return;
        }

        // Transparent low-latency passthrough at 1.0x when no WSOLA overlap state is pending.
        if (self.speed - 1.0).abs() < UNITY_SPEED_EPSILON && !self.primed && self.input_buf.is_empty()
        {
            output.reserve(complete_samples);
            for &s in &input[..complete_samples] {
                output.push(if s.is_finite() { s } else { 0.0 });
            }
            return;
        }

        // Ingest in bounded window-sized chunks and synthesize immediately so `input_buf` stays
        // strictly within its preallocated capacity (zero steady-state heap allocations even for
        // arbitrarily large input slices or 4.0x speed).
        let chunk_samples = self.window_frames * ch;
        for chunk in input[..complete_samples].chunks(chunk_samples) {
            for &s in chunk {
                self.input_buf.push_back(if s.is_finite() { s } else { 0.0 });
            }
            self.synthesize_available(output);
        }
    }

    /// Drains any remaining buffered audio tail at end-of-stream into `output` and resets state.
    pub fn flush(&mut self, output: &mut Vec<f32>) {
        // Synthesize as many complete frames as possible first.
        self.synthesize_available(output);

        let ch = self.channels;
        if self.primed {
            // Emit the remaining windowed fade-out tail of the last synthesized frame.
            output.reserve(self.hop_s * ch);
            for n in 0..self.hop_s {
                let w = self.window[self.hop_s + n];
                let base = n * ch;
                for c in 0..ch {
                    output.push(true_peak_limit_sample(self.prev_tail[base + c] * w));
                }
            }
        } else if !self.input_buf.is_empty() {
            // Short stream shorter than one full WSOLA window: pass through sanitized samples.
            output.reserve(self.input_buf.len());
            while let Some(s) = self.input_buf.pop_front() {
                output.push(true_peak_limit_sample(s));
            }
        }

        self.reset();
    }

    /// Number of complete frames currently resident in `input_buf`.
    #[inline]
    fn buffered_frames(&self) -> usize {
        self.input_buf.len() / self.channels
    }

    /// Reads the mono downmix `(1/ch) * sum_c sample[frame, c]` at a buffer-relative frame index.
    #[inline]
    fn sample_mono(&self, rel_frame: usize) -> f32 {
        let ch = self.channels;
        let base = rel_frame * ch;
        if ch == 2 {
            0.5 * (self.input_buf[base] + self.input_buf[base + 1])
        } else if ch == 1 {
            self.input_buf[base]
        } else {
            let mut sum = 0.0f32;
            for c in 0..ch {
                sum += self.input_buf[base + c];
            }
            sum / (ch as f32)
        }
    }

    /// Runs the core WSOLA synthesis loop while sufficient input frames are buffered.
    fn synthesize_available(&mut self, output: &mut Vec<f32>) {
        let ch = self.channels;
        let win = self.window_frames;
        let hop_s = self.hop_s;

        // First frame: prime overlap state from frame 0 without searching.
        if !self.primed {
            // Need enough frames for initial window + natural continuation template (win + hop_s).
            if self.buffered_frames() < win + hop_s {
                return;
            }
            // Emit first half directly (smooth startup with full amplitude, zero fade-in loss).
            output.reserve(hop_s * ch);
            for n in 0..hop_s {
                let base = n * ch;
                for c in 0..ch {
                    output.push(true_peak_limit_sample(self.input_buf[base + c]));
                }
            }
            // Store second half [hop_s .. win] as `prev_tail` for overlap-add with frame 1.
            for n in 0..hop_s {
                let src_base = (hop_s + n) * ch;
                let dst_base = n * ch;
                for c in 0..ch {
                    self.prev_tail[dst_base + c] = self.input_buf[src_base + c];
                }
                self.prev_template_mono[n] = self.sample_mono(hop_s + n);
            }
            self.primed = true;
            self.nominal_analysis_pos = (hop_s as f64) * self.speed;
        }

        loop {
            let buffered = self.buffered_frames();
            let nominal_abs = self.nominal_analysis_pos.round().max(0.0) as usize;
            let rel_nominal = nominal_abs.saturating_sub(self.discarded_frames);

            // Ensure search window `[rel_nominal - delta_max .. rel_nominal + delta_max + win]`
            // (plus `hop_s` for capturing the next template when needed) fits in `input_buf`.
            let search_hi_needed = rel_nominal + self.delta_max + win;
            if buffered < search_hi_needed {
                break;
            }

            let search_lo = rel_nominal.saturating_sub(self.delta_max);
            let search_hi = (rel_nominal + self.delta_max).min(buffered - win);

            let best_rel = self.find_best_offset(search_lo, search_hi);

            // Overlap-add `prev_tail` (second half of Hann window) with `candidate[0..hop_s]`
            // (first half of Hann window) to emit `hop_s` phase-aligned stereo frames.
            output.reserve(hop_s * ch);
            for n in 0..hop_s {
                let w_prev = self.window[hop_s + n];
                let w_curr = self.window[n];
                let prev_base = n * ch;
                let curr_base = (best_rel + n) * ch;
                for c in 0..ch {
                    let mixed = self.prev_tail[prev_base + c] * w_prev
                        + self.input_buf[curr_base + c] * w_curr;
                    output.push(true_peak_limit_sample(mixed));
                }
            }

            // Capture second half of candidate `[best_rel + hop_s .. best_rel + win]` as next `prev_tail`
            // and its mono waveform as the natural continuation template for the next iteration.
            for n in 0..hop_s {
                let src_base = (best_rel + hop_s + n) * ch;
                let dst_base = n * ch;
                for c in 0..ch {
                    self.prev_tail[dst_base + c] = self.input_buf[src_base + c];
                }
                self.prev_template_mono[n] = self.sample_mono(best_rel + hop_s + n);
            }

            self.nominal_analysis_pos += (hop_s as f64) * self.speed;

            // Safely discard input frames strictly behind the next earliest possible search start.
            let next_nominal_abs = self.nominal_analysis_pos.round().max(0.0) as usize;
            let keep_from_abs = next_nominal_abs.saturating_sub(self.delta_max);
            if keep_from_abs > self.discarded_frames {
                let drop_frames = (keep_from_abs - self.discarded_frames).min(self.buffered_frames());
                if drop_frames > 0 {
                    self.input_buf.drain(..drop_frames * ch);
                    self.discarded_frames += drop_frames;
                }
            }
        }
    }

    /// Finds the buffer-relative offset in `[search_lo..=search_hi]` maximizing normalized
    /// cross-correlation between `self.prev_template_mono` and `input[offset..offset + hop_s]`.
    ///
    /// Uses a coarse stride-4 search followed by exact +/-4 single-frame refinement so it runs
    /// comfortably faster than real time even at 48 kHz.
    fn find_best_offset(&self, search_lo: usize, search_hi: usize) -> usize {
        if search_lo >= search_hi {
            return search_lo;
        }

        let len = self.hop_s;
        let mut template_energy = 0.0f64;
        for &t in &self.prev_template_mono {
            template_energy += (t as f64) * (t as f64);
        }
        // If template is silence, keep the exact nominal offset to avoid random jitter.
        if template_energy < 1e-9 {
            return (search_lo + search_hi) / 2;
        }

        // Stage 1: coarse search (decimated by 4 in both lag and inner dot product).
        let mut best_coarse = search_lo;
        let mut best_score = f64::NEG_INFINITY;
        let mut offset = search_lo;
        while offset <= search_hi {
            let score = self.ncc_score(offset, len, 4);
            if score > best_score {
                best_score = score;
                best_coarse = offset;
            }
            offset += 4;
        }

        // Stage 2: exact single-frame refinement around `best_coarse` with full inner product (stride 2).
        let fine_lo = best_coarse.saturating_sub(4).max(search_lo);
        let fine_hi = (best_coarse + 4).min(search_hi);
        let mut best_offset = best_coarse;
        let mut best_fine_score = f64::NEG_INFINITY;
        for cand in fine_lo..=fine_hi {
            let score = self.ncc_score(cand, len, 2);
            if score > best_fine_score {
                best_fine_score = score;
                best_offset = cand;
            }
        }
        best_offset
    }

    /// Computes normalized cross-correlation `dot(template, cand) / sqrt(energy(cand) + eps)`.
    #[inline]
    fn ncc_score(&self, offset: usize, len: usize, step: usize) -> f64 {
        let mut dot = 0.0f64;
        let mut cand_energy = 0.0f64;
        let mut i = 0usize;
        while i < len {
            let t = self.prev_template_mono[i] as f64;
            let c = self.sample_mono(offset + i) as f64;
            dot += t * c;
            cand_energy += c * c;
            i += step;
        }
        dot / (cand_energy + 1e-12).sqrt()
    }
}

/// ReplayGain / EBU R128 loudness normalization selection mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReplayGainMode {
    /// Disable ReplayGain / R128 loudness normalization (unity gain `1.0`).
    #[default]
    Off,
    /// Normalize using track-level gain tags (falls back to album gain if track tag is absent).
    Track,
    /// Normalize using album-level gain tags (falls back to track gain if album tag is absent).
    Album,
}

/// Container/stream loudness tags supporting both ReplayGain 2.0 and Opus / EBU R128 metadata.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ReplayGainMetadata {
    /// ReplayGain track gain adjustment in dB (relative to ReplayGain reference, e.g. `-6.5` dB).
    pub track_gain_db: Option<f32>,
    /// ReplayGain track linear peak amplitude (e.g. `0.985`).
    pub track_peak: Option<f32>,
    /// ReplayGain album gain adjustment in dB.
    pub album_gain_db: Option<f32>,
    /// ReplayGain album linear peak amplitude.
    pub album_peak: Option<f32>,
    /// EBU R128 / Opus `R128_TRACK_GAIN` in dB (relative to `-23.0` LUFS).
    pub r128_track_gain_db: Option<f32>,
    /// EBU R128 / Opus `R128_ALBUM_GAIN` in dB (relative to `-23.0` LUFS).
    pub r128_album_gain_db: Option<f32>,
}

impl ReplayGainMetadata {
    /// Returns `true` if at least one gain tag is present.
    #[inline]
    pub fn has_any_gain(&self) -> bool {
        self.track_gain_db.is_some()
            || self.album_gain_db.is_some()
            || self.r128_track_gain_db.is_some()
            || self.r128_album_gain_db.is_some()
    }
}

/// Configuration parameters for ReplayGain / EBU R128 loudness normalization.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoudnessNormalizerConfig {
    /// Active normalization mode (`Off`, `Track`, or `Album`).
    pub mode: ReplayGainMode,
    /// User pre-amplification offset in dB applied when ReplayGain tags are present (default `0.0`).
    pub preamp_db: f32,
    /// Fallback gain in dB applied when no loudness tags are present on the media (default `0.0`).
    pub fallback_gain_db: f32,
    /// When `true`, caps linear gain so `gain * peak <= 1.0` when peak metadata is available.
    pub prevent_clipping: bool,
    /// Target loudness in LUFS for EBU R128 tags (standard ReplayGain 2.0 target is `-18.0` LUFS,
    /// which adds `+5.0` dB relative to EBU R128's `-23.0` LUFS reference).
    pub r128_target_lufs: f32,
}

impl Default for LoudnessNormalizerConfig {
    fn default() -> Self {
        Self {
            mode: ReplayGainMode::Track,
            preamp_db: 0.0,
            fallback_gain_db: 0.0,
            prevent_clipping: true,
            r128_target_lufs: -18.0,
        }
    }
}

/// Computes the effective linear gain factor from [`ReplayGainMetadata`] and [`LoudnessNormalizerConfig`].
///
/// - Returns `1.0` when `cfg.mode == ReplayGainMode::Off`.
/// - Prefers ReplayGain track/album tags according to `cfg.mode`, falling back to EBU R128 tags
///   adjusted by `cfg.r128_target_lufs - (-23.0)`.
/// - When `cfg.prevent_clipping` is enabled and a valid positive peak is known, caps the linear
///   gain to `1.0 / peak` so positive ReplayGain boosts never clip peaks above `0 dBFS`.
pub fn compute_replay_gain_linear(
    meta: &ReplayGainMetadata,
    cfg: &LoudnessNormalizerConfig,
) -> f32 {
    if cfg.mode == ReplayGainMode::Off {
        return 1.0;
    }

    let r128_offset_db = if cfg.r128_target_lufs.is_finite() {
        (cfg.r128_target_lufs - (-23.0)).clamp(-12.0, 12.0)
    } else {
        0.0
    };

    let (selected_gain_db, selected_peak) = match cfg.mode {
        ReplayGainMode::Off => return 1.0,
        ReplayGainMode::Track => {
            if let Some(g) = meta.track_gain_db.filter(|v| v.is_finite()) {
                (Some(g), meta.track_peak.or(meta.album_peak))
            } else if let Some(g) = meta.r128_track_gain_db.filter(|v| v.is_finite()) {
                (Some(g + r128_offset_db), meta.track_peak.or(meta.album_peak))
            } else if let Some(g) = meta.album_gain_db.filter(|v| v.is_finite()) {
                (Some(g), meta.album_peak.or(meta.track_peak))
            } else if let Some(g) = meta.r128_album_gain_db.filter(|v| v.is_finite()) {
                (Some(g + r128_offset_db), meta.album_peak.or(meta.track_peak))
            } else {
                (None, None)
            }
        }
        ReplayGainMode::Album => {
            if let Some(g) = meta.album_gain_db.filter(|v| v.is_finite()) {
                (Some(g), meta.album_peak.or(meta.track_peak))
            } else if let Some(g) = meta.r128_album_gain_db.filter(|v| v.is_finite()) {
                (Some(g + r128_offset_db), meta.album_peak.or(meta.track_peak))
            } else if let Some(g) = meta.track_gain_db.filter(|v| v.is_finite()) {
                (Some(g), meta.track_peak.or(meta.album_peak))
            } else if let Some(g) = meta.r128_track_gain_db.filter(|v| v.is_finite()) {
                (Some(g + r128_offset_db), meta.track_peak.or(meta.album_peak))
            } else {
                (None, None)
            }
        }
    };

    let total_db = match selected_gain_db {
        Some(g) => {
            let preamp = if cfg.preamp_db.is_finite() {
                cfg.preamp_db
            } else {
                0.0
            };
            (g + preamp).clamp(-48.0, 24.0)
        }
        None => {
            let fallback = if cfg.fallback_gain_db.is_finite() {
                cfg.fallback_gain_db
            } else {
                0.0
            };
            fallback.clamp(-48.0, 24.0)
        }
    };

    let mut gain_linear = db_to_linear(total_db);
    if cfg.prevent_clipping {
        if let Some(peak) = selected_peak.filter(|p| p.is_finite() && *p > 0.0) {
            let max_safe = 1.0 / peak;
            if gain_linear > max_safe {
                gain_linear = max_safe;
            }
        }
    }
    gain_linear
}

/// Applies ReplayGain / EBU R128 loudness normalization in-place with true-peak protection,
/// returning the linear gain factor applied.
pub fn apply_replay_gain(
    samples: &mut [f32],
    meta: &ReplayGainMetadata,
    cfg: &LoudnessNormalizerConfig,
) -> f32 {
    let gain = compute_replay_gain_linear(meta, cfg);
    if (gain - 1.0).abs() < 1e-6 {
        return 1.0;
    }
    for s in samples.iter_mut() {
        *s = true_peak_limit_sample(*s * gain);
    }
    gain
}

/// Parses a ReplayGain decibel tag string such as `"-6.42 dB"`, `"+1.5 dB"`, or `"-3.2"`.
pub fn parse_replay_gain_db(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    let numeric = trimmed
        .strip_suffix("dB")
        .or_else(|| trimmed.strip_suffix("db"))
        .or_else(|| trimmed.strip_suffix("DB"))
        .unwrap_or(trimmed)
        .trim();
    let val = numeric.parse::<f32>().ok()?;
    if val.is_finite() {
        Some(val)
    } else {
        None
    }
}

/// Parses a ReplayGain peak amplitude string such as `"0.988541"`.
pub fn parse_replay_gain_peak(raw: &str) -> Option<f32> {
    let val = raw.trim().parse::<f32>().ok()?;
    if val.is_finite() && val > 0.0 {
        Some(val)
    } else {
        None
    }
}

/// Parses an RFC 7845 / Matroska EBU R128 Q7.8 integer gain tag (e.g. `"-512"` -> `-2.0` dB).
pub fn parse_r128_q78_gain_db(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if let Ok(q78) = trimmed.parse::<i32>() {
        return Some((q78 as f32) / 256.0);
    }
    parse_replay_gain_db(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Estimates the dominant frequency of channel 0 in an interleaved stereo signal via
    /// fine DFT search around `expected_hz` and across the audible band.
    fn estimate_dominant_frequency(samples: &[f32], sample_rate: u32, channels: usize) -> f64 {
        let frames = samples.len() / channels;
        // Skip startup/tail transients for steady-state measurement
        let start = frames / 6;
        let end = frames - frames / 6;
        let slice_len = end.saturating_sub(start);
        assert!(slice_len > 256, "signal too short for frequency estimation");

        let mut best_freq = 0.0f64;
        let mut best_mag = -1.0f64;

        // Coarse sweep 100 Hz .. 2000 Hz in 10 Hz steps
        let mut freq = 100.0;
        while freq <= 2000.0 {
            let mag = dft_magnitude(samples, start, slice_len, channels, sample_rate, freq);
            if mag > best_mag {
                best_mag = mag;
                best_freq = freq;
            }
            freq += 10.0;
        }

        // Fine sweep +/-12 Hz in 1 Hz steps
        let coarse = best_freq;
        let mut f = (coarse - 12.0).max(20.0);
        while f <= coarse + 12.0 {
            let mag = dft_magnitude(samples, start, slice_len, channels, sample_rate, f);
            if mag > best_mag {
                best_mag = mag;
                best_freq = f;
            }
            f += 1.0;
        }
        best_freq
    }

    fn dft_magnitude(
        samples: &[f32],
        start: usize,
        len: usize,
        channels: usize,
        sample_rate: u32,
        freq_hz: f64,
    ) -> f64 {
        let omega = 2.0 * std::f64::consts::PI * freq_hz / (sample_rate as f64);
        let mut re = 0.0f64;
        let mut im = 0.0f64;
        for i in 0..len {
            let s = samples[(start + i) * channels] as f64;
            let angle = omega * (i as f64);
            re += s * angle.cos();
            im -= s * angle.sin();
        }
        (re * re + im * im).sqrt()
    }

    fn make_stereo_sine(freq_hz: f64, sample_rate: u32, duration_secs: f64, amp: f32) -> Vec<f32> {
        let frames = (sample_rate as f64 * duration_secs) as usize;
        let mut out = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let phase = 2.0 * std::f64::consts::PI * freq_hz * (n as f64) / (sample_rate as f64);
            let l = (phase.sin() as f32) * amp;
            let r = ((phase + 0.3).sin() as f32) * amp;
            out.push(l);
            out.push(r);
        }
        out
    }

    #[test]
    fn test_wsola_preserves_pitch_and_scales_duration_across_speeds() {
        let sr = 48_000u32;
        let input = make_stereo_sine(440.0, sr, 0.8, 0.5);
        let input_frames = input.len() / 2;

        for &speed in &[0.5, 1.25, 1.5, 2.0, 4.0] {
            let mut wsola = WsolaTimeStretcher::new(sr, 2);
            wsola.set_speed(speed);
            assert!((wsola.speed() - speed).abs() < 1e-9);

            let mut out = Vec::new();
            // Feed in realistic 1024-frame streaming chunks
            for chunk in input.chunks(2048) {
                wsola.process(chunk, &mut out);
            }
            wsola.flush(&mut out);

            let out_frames = out.len() / 2;
            let expected_frames = (input_frames as f64) / speed;
            let ratio_err = ((out_frames as f64) - expected_frames).abs() / expected_frames;
            assert!(
                ratio_err < 0.12,
                "speed {speed}x: expected ~{expected_frames:.0} frames, got {out_frames} (err={ratio_err:.3})"
            );

            let detected_hz = estimate_dominant_frequency(&out, sr, 2);
            assert!(
                (detected_hz - 440.0).abs() <= 10.0,
                "speed {speed}x: pitch must stay near 440 Hz, detected {detected_hz:.1} Hz"
            );

            // All output samples must be finite and within [-1.0, 1.0]
            assert!(out.iter().all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
        }
    }

    #[test]
    fn test_wsola_unity_passthrough_and_extreme_bounds() {
        let mut wsola = WsolaTimeStretcher::new(48_000, 2);
        let input = vec![0.1, -0.2, 0.3, -0.4, 0.5, -0.6];
        let mut out = Vec::new();
        wsola.process(&input, &mut out);
        assert_eq!(out, input);

        // Speed clamping & NaN resilience
        wsola.set_speed(0.01);
        assert_eq!(wsola.speed(), WSOLA_MIN_SPEED);
        wsola.set_speed(100.0);
        assert_eq!(wsola.speed(), WSOLA_MAX_SPEED);
        wsola.set_speed(f64::NAN);
        assert_eq!(wsola.speed(), 1.0);

        // Extreme 0.25x slowdown with NaN injection
        wsola.set_speed(0.25);
        let mut noisy = make_stereo_sine(330.0, 48_000, 0.2, 0.4);
        noisy[10] = f32::NAN;
        noisy[11] = f32::INFINITY;
        out.clear();
        wsola.process(&noisy, &mut out);
        wsola.flush(&mut out);
        assert!(out.len() > noisy.len() * 3);
        assert!(out.iter().all(|s| s.is_finite() && (-1.0..=1.0).contains(s)));
    }

    #[test]
    fn test_replay_gain_parsing_and_clip_prevention() {
        assert!((parse_replay_gain_db("-6.42 dB").unwrap() - (-6.42)).abs() < 1e-4);
        assert!((parse_replay_gain_db("+2.5 DB").unwrap() - 2.5).abs() < 1e-4);
        assert!((parse_replay_gain_peak("0.988541").unwrap() - 0.988541).abs() < 1e-6);
        assert!((parse_r128_q78_gain_db("-512").unwrap() - (-2.0)).abs() < 1e-5);

        let meta = ReplayGainMetadata {
            track_gain_db: Some(-6.0),
            track_peak: Some(0.95),
            album_gain_db: Some(-3.0),
            album_peak: Some(0.99),
            r128_track_gain_db: None,
            r128_album_gain_db: None,
        };

        // Track mode: -6 dB -> ~0.5012 linear
        let cfg_track = LoudnessNormalizerConfig::default();
        let g_track = compute_replay_gain_linear(&meta, &cfg_track);
        assert!((g_track - 0.501187).abs() < 0.002);

        // Album mode: -3 dB -> ~0.7079 linear
        let cfg_album = LoudnessNormalizerConfig {
            mode: ReplayGainMode::Album,
            ..Default::default()
        };
        let g_album = compute_replay_gain_linear(&meta, &cfg_album);
        assert!((g_album - 0.707946).abs() < 0.002);

        // Off mode: exact unity 1.0
        let cfg_off = LoudnessNormalizerConfig {
            mode: ReplayGainMode::Off,
            ..Default::default()
        };
        assert_eq!(compute_replay_gain_linear(&meta, &cfg_off), 1.0);

        // Positive boost with clip prevention: +12 dB (~3.98x) on peak 0.5 must cap at 1/0.5 = 2.0
        let quiet_meta = ReplayGainMetadata {
            track_gain_db: Some(12.0),
            track_peak: Some(0.5),
            ..Default::default()
        };
        let g_capped = compute_replay_gain_linear(&quiet_meta, &cfg_track);
        assert!((g_capped - 2.0).abs() < 1e-5);

        // EBU R128 fallback (-2 dB relative to -23 LUFS -> +3 dB at -18 LUFS target)
        let r128_meta = ReplayGainMetadata {
            r128_track_gain_db: Some(-2.0),
            ..Default::default()
        };
        let g_r128 = compute_replay_gain_linear(&r128_meta, &cfg_track);
        let expected_r128 = db_to_linear(3.0);
        assert!((g_r128 - expected_r128).abs() < 1e-4);

        // apply_replay_gain scales buffer in-place
        let mut samples = vec![0.4f32, -0.4, 0.2, -0.2];
        let applied = apply_replay_gain(&mut samples, &meta, &cfg_track);
        assert!((applied - g_track).abs() < 1e-6);
        assert!((samples[0] - 0.4 * g_track).abs() < 1e-5);
    }
}
