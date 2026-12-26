//! Zero-allocation real-time dynamic loudness leveler (ITU-R BS.1770 AGC).
//!
//! Uses an inline [`MomentaryLoudnessMeter`] (400 ms K-weighted sliding window) to steer
//! playback loudness smoothly toward a target LUFS reference (`Web`, `Cinema`, `Broadcast`)
//! with asymmetric attack/release ballistics, a noise gate preventing silent-pause floor
//! amplification, per-frame linear gain interpolation, and a brickwall
//! [`true_peak_limit_sample`] safety clamp.
//!
//! All state is stack/inline-allocated: neither construction nor real-time processing
//! performs any heap allocation.

use crate::audio::dsp::{
    db_to_linear, MomentaryLoudnessMeter, LOUDNESS_MAX_SAMPLE_RATE, LOUDNESS_MIN_SAMPLE_RATE,
};
use crate::audio::true_peak_limit_sample;

/// Minimum momentary loudness in LUFS required for active gain adjustment (`-55.0 LUFS`).
///
/// Signals quieter than this threshold are treated as silence or room tone so quiet pauses
/// never pump or amplify the background noise floor.
pub const NOISE_GATE_LUFS: f32 = -55.0;

/// Maximum positive gain boost permitted by [`DynamicLoudnessLeveler`] (`+15.0 dB`).
pub const MAX_BOOST_DB: f32 = 15.0;

/// Maximum gain attenuation (cut) permitted by [`DynamicLoudnessLeveler`] (`-12.0 dB`).
pub const MAX_CUT_DB: f32 = -12.0;

/// Fast exponential attenuation attack time constant in seconds (`150 ms`).
///
/// Catches sudden loud transients and explosions cleanly without harsh clipping.
const ATTACK_TIME_SEC: f64 = 0.150;

/// Smooth exponential boost release time constant in seconds (`1200 ms`).
///
/// Lifts quiet dialogue naturally without audible breathing or pumping artifacts.
const RELEASE_TIME_SEC: f64 = 1.200;

/// Gentle gain-return time constant in seconds (`4000 ms`) when signal falls below
/// [`NOISE_GATE_LUFS`], letting gain relax toward unity (`0.0 dB`) without ever boosting
/// the noise floor.
const GATE_RETURN_TIME_SEC: f64 = 4.000;

/// Target loudness normalization preset for [`DynamicLoudnessLeveler`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LoudnessTarget {
    /// Disabled: zero-overhead, bit-exact pass-through.
    #[default]
    Off,
    /// Streaming / YouTube loudness parity (`-14.0 LUFS`).
    Web,
    /// Home cinema / headphone balanced dynamics (`-16.0 LUFS`).
    Cinema,
    /// EBU R128 broadcast loudness reference (`-23.0 LUFS`).
    Broadcast,
}

impl LoudnessTarget {
    /// All supported [`LoudnessTarget`] variants in UI display order.
    pub const ALL: [Self; 4] = [Self::Off, Self::Web, Self::Cinema, Self::Broadcast];

    /// Returns a human-readable display label suitable for HUD and EffectsDialog selectors.
    #[inline]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Web => "Web (-14 LUFS)",
            Self::Cinema => "Cinema (-16 LUFS)",
            Self::Broadcast => "Broadcast (-23 LUFS)",
        }
    }

    /// Returns the target loudness in LUFS, or `None` when [`Self::Off`].
    #[inline]
    pub const fn target_lufs(&self) -> Option<f32> {
        match self {
            Self::Off => None,
            Self::Web => Some(-14.0),
            Self::Cinema => Some(-16.0),
            Self::Broadcast => Some(-23.0),
        }
    }
}

/// Zero-allocation real-time ITU-R BS.1770 dynamic loudness leveler (Automatic Gain Control).
///
/// Measures incoming audio with an inline 400 ms [`MomentaryLoudnessMeter`] and applies a
/// smoothly interpolated linear gain envelope followed by [`true_peak_limit_sample`] soft
/// brickwall limiting:
/// - **Bypass (`LoudnessTarget::Off`)**: Immediate bit-exact pass-through with zero DSP work.
/// - **Fast attack (~150 ms)**: Quickly attenuates loud bursts and explosions (down to `-12 dB`).
/// - **Slow release (~1200 ms)**: Gradually boosts quiet speech (up to `+15 dB`) without pumping.
/// - **Noise gate (`-55 LUFS`)**: Prevents silent pauses from amplifying background noise by
///   gently relaxing gain back toward `0.0 dB` instead of boosting.
/// - **Per-frame gain ramp & true-peak ceiling**: Eliminates zipper noise across sub-blocks and
///   guarantees every finite output sample stays bounded within `[-1.0, 1.0]`.
#[derive(Debug, Clone, PartialEq)]
pub struct DynamicLoudnessLeveler {
    sample_rate: u32,
    sub_block_frames: usize,
    target: LoudnessTarget,
    meter: MomentaryLoudnessMeter,
    current_gain_db: f32,
}

impl DynamicLoudnessLeveler {
    /// Minimum momentary loudness in LUFS required for active gain adjustment (`-55.0 LUFS`).
    pub const NOISE_GATE_LUFS: f32 = NOISE_GATE_LUFS;

    /// Maximum positive gain boost in decibels (`+15.0 dB`).
    pub const MAX_BOOST_DB: f32 = MAX_BOOST_DB;

    /// Maximum gain cut in decibels (`-12.0 dB`).
    pub const MAX_CUT_DB: f32 = MAX_CUT_DB;

    /// Constructs a new [`DynamicLoudnessLeveler`] for `sample_rate` Hz (clamped to
    /// `8_000..=384_000` Hz) and `target` preset with zero heap allocations.
    pub fn new(sample_rate: u32, target: LoudnessTarget) -> Self {
        let sr = sample_rate.clamp(LOUDNESS_MIN_SAMPLE_RATE, LOUDNESS_MAX_SAMPLE_RATE);
        let sub_block_frames = ((sr / 100) as usize).max(1);
        Self {
            sample_rate: sr,
            sub_block_frames,
            target,
            meter: MomentaryLoudnessMeter::new(sr),
            current_gain_db: 0.0,
        }
    }

    /// Returns the configured sample rate in Hertz (clamped to `8_000..=384_000`).
    #[inline]
    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Returns the currently selected [`LoudnessTarget`] preset.
    #[inline]
    pub fn target(&self) -> LoudnessTarget {
        self.target
    }

    /// Updates the active [`LoudnessTarget`] preset.
    ///
    /// Switching to [`LoudnessTarget::Off`] resets the applied gain and loudness meter state so
    /// re-enabling starts cleanly from unity (`0.0 dB`). Switching between active presets keeps
    /// the current gain envelope intact so transitions glide smoothly without audible clicks.
    pub fn set_target(&mut self, target: LoudnessTarget) {
        if self.target == target {
            return;
        }
        self.target = target;
        if target == LoudnessTarget::Off {
            self.reset();
        }
    }

    /// Reconfigures the leveler for a new `sample_rate` Hz (clamped to `8_000..=384_000` Hz)
    /// with zero heap allocations.
    ///
    /// No-op if the clamped sample rate is unchanged.
    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = sample_rate.clamp(LOUDNESS_MIN_SAMPLE_RATE, LOUDNESS_MAX_SAMPLE_RATE);
        if sr == self.sample_rate {
            return;
        }
        self.sample_rate = sr;
        self.sub_block_frames = ((sr / 100) as usize).max(1);
        self.meter = MomentaryLoudnessMeter::new(sr);
        self.current_gain_db = 0.0;
    }

    /// Returns the currently applied gain adjustment in decibels (`[-12.0, +15.0]`),
    /// suitable for live HUD and EffectsDialog telemetry readout.
    #[inline]
    pub fn current_gain_db(&self) -> f32 {
        self.current_gain_db
    }

    /// Returns the latest ITU-R BS.1770 momentary loudness estimate in LUFS (`[-70.0, 0.0]`).
    #[inline]
    pub fn momentary_lufs(&self) -> f32 {
        self.meter.momentary_lufs()
    }

    /// Resets the internal loudness meter history and returns the gain envelope to `0.0 dB`.
    pub fn reset(&mut self) {
        self.meter.reset();
        self.current_gain_db = 0.0;
    }

    /// Processes an in-place interleaved PCM audio buffer with zero heap allocations.
    ///
    /// - When `target()` is [`LoudnessTarget::Off`], returns immediately for bit-exact bypass.
    /// - When `channels == 0` or `interleaved.is_empty()`, returns immediately as a safe no-op.
    /// - Non-finite samples (`NaN`, `+/-inf`) are sanitized to `0.0` so filter state and gain
    ///   ballistics are never poisoned.
    /// - Every output sample is bounded within `[-1.0, 1.0]` by [`true_peak_limit_sample`].
    pub fn process(&mut self, interleaved: &mut [f32], channels: u16) {
        let Some(target_lufs) = self.target.target_lufs() else {
            return;
        };

        let ch = channels as usize;
        if ch == 0 || interleaved.is_empty() {
            return;
        }

        let total_frames = interleaved.len() / ch;
        let aligned_len = total_frames * ch;
        let max_sub_samples = self.sub_block_frames.saturating_mul(ch).max(ch);
        let sr = self.sample_rate as f64;

        let mut offset = 0usize;
        while offset < aligned_len {
            let end = (offset + max_sub_samples).min(aligned_len);
            let sub_block = &mut interleaved[offset..end];
            let sub_frames = sub_block.len() / ch;

            // 1. Feed-forward BS.1770 loudness measurement over this 10 ms sub-block.
            self.meter.process(sub_block, channels);
            let lufs = self.meter.momentary_lufs();

            // 2. Compute target gain and asymmetric attack/release smoothing coefficient.
            let dt_sec = (sub_frames as f64) / sr;
            let (desired_gain_db, tau_sec) = if lufs < NOISE_GATE_LUFS {
                // Below noise gate: gently relax toward unity (0.0 dB), never boost noise floor.
                (0.0_f32, GATE_RETURN_TIME_SEC)
            } else {
                let desired = (target_lufs - lufs).clamp(MAX_CUT_DB, MAX_BOOST_DB);
                let tau = if desired < self.current_gain_db {
                    ATTACK_TIME_SEC
                } else {
                    RELEASE_TIME_SEC
                };
                (desired, tau)
            };

            let alpha = (1.0 - (-dt_sec / tau_sec).exp()) as f32;
            let raw_next_gain_db =
                self.current_gain_db + alpha * (desired_gain_db - self.current_gain_db);
            let next_gain_db = if raw_next_gain_db.is_finite() {
                raw_next_gain_db.clamp(MAX_CUT_DB, MAX_BOOST_DB)
            } else {
                0.0
            };

            // 3. Apply per-frame linearly interpolated gain + brickwall true-peak safety clamp.
            let start_linear = db_to_linear(self.current_gain_db);
            let end_linear = db_to_linear(next_gain_db);
            let delta_linear = end_linear - start_linear;
            let inv_frames = 1.0_f32 / (sub_frames as f32);

            for f in 0..sub_frames {
                let gain = start_linear + delta_linear * ((f + 1) as f32 * inv_frames);
                let base = f * ch;
                for s in &mut sub_block[base..(base + ch)] {
                    let clean = if s.is_finite() { *s } else { 0.0 };
                    *s = true_peak_limit_sample(clean * gain);
                }
            }

            self.current_gain_db = next_gain_db;
            offset = end;
        }

        // Sanitize and gain-match any trailing incomplete multichannel remainder safely.
        if aligned_len < interleaved.len() {
            let tail_linear = db_to_linear(self.current_gain_db);
            for s in &mut interleaved[aligned_len..] {
                let clean = if s.is_finite() { *s } else { 0.0 };
                *s = true_peak_limit_sample(clean * tail_linear);
            }
        }
    }
}
