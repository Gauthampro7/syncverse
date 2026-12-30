//! Pure-Rust audio packet demuxing and payload unpacking (PCM, Opus, Vorbis).

pub mod decoder;
pub mod dsp;
pub mod equalizer;
pub mod leveler;
pub mod opus;
pub mod pcm;
pub mod resampler;
pub mod spectrum;
pub mod universal;
pub mod vorbis;
pub mod wsola;

pub use decoder::{AudioCodec, AudioDecoder};
pub use dsp::{
    apply_gain, calculate_peak, calculate_rms, db_to_linear, linear_to_db, AudioDynamicsCompressor,
    AudioStereoPan, MomentaryLoudnessMeter, StereoSpatializer, DB_FLOOR, LINEAR_FLOOR,
    LOUDNESS_MAX_SAMPLE_RATE, LOUDNESS_MIN_SAMPLE_RATE, LUFS_CEILING, LUFS_FLOOR,
    MAX_DSP_CHANNELS, SPATIALIZER_DEFAULT_WIDTH, SPATIALIZER_MAX_WIDTH, SPATIALIZER_MIN_WIDTH,
};
pub use equalizer::{
    AudioEqualizer10Band, AudioEqualizerConfig, EqualizerPreset, BAND_FREQUENCIES,
};
pub use leveler::{
    DynamicLoudnessLeveler, LoudnessTarget, MAX_BOOST_DB, MAX_CUT_DB, NOISE_GATE_LUFS,
};
pub use opus::{unpack_opus_packet, OpusBandwidth, OpusMode, OpusToc};
pub use pcm::{unpack_pcm, PcmFormat};
pub use resampler::LinearResampler;
pub use spectrum::{
    AudioSpectrumAnalyzer, SpectrumSnapshot, SPECTRUM_BAR_COUNT, SPECTRUM_FFT_SIZE,
};
pub use universal::{AudioOutputMode, UniversalAudioDecoder, UniversalAudioError};
pub use vorbis::{unpack_vorbis_audio_packet, VorbisIdentificationHeader};
pub use wsola::{
    apply_replay_gain, compute_replay_gain_linear, parse_r128_q78_gain_db, parse_replay_gain_db,
    parse_replay_gain_peak, LoudnessNormalizerConfig, ReplayGainMetadata, ReplayGainMode,
    WsolaTimeStretcher, WSOLA_MAX_SPEED, WSOLA_MIN_SPEED,
};

/// Smooth, zero-allocation soft-knee saturation curve for audio samples exceeding +/-0.85.
///
/// Samples within `[-0.85, 0.85]` undergo zero modification (linear pass-through).
/// Samples exceeding `+/-0.85` are smoothly compressed using hyperbolic tangent (`tanh`)
/// towards `+/-1.0`, eliminating harsh digital clipping buzz on loud or multichannel downmixed audio.
/// Any `NaN` inputs are cleanly silenced to `0.0` to guard against floating-point corruption.
#[inline(always)]
pub fn soft_clip_sample(s: f32) -> f32 {
    if s.is_nan() {
        return 0.0;
    }
    if s.abs() <= 0.85 {
        s
    } else if s > 0.85 {
        0.85 + 0.15 * ((s - 0.85) / 0.15).tanh()
    } else {
        -0.85 - 0.15 * ((-s - 0.85) / 0.15).tanh()
    }
}

/// Transparent true-peak soft limiter with knee at `+/-0.98` (`-0.175 dBFS`).
///
/// Passes normal mastered audio (including `-1 dBFS` / `0.891` peaks) bit-exact with zero
/// harmonic distortion while smoothly limiting overshoots above `0.98` into `[-1.0, 1.0]`
/// with $C^1$ derivative continuity. Any `NaN` inputs are silenced to `0.0`.
#[inline(always)]
pub fn true_peak_limit_sample(s: f32) -> f32 {
    const KNEE: f32 = 0.98;
    const HEADROOM: f32 = 1.0 - KNEE;
    if s.is_nan() {
        return 0.0;
    }
    if s.abs() <= KNEE {
        s
    } else if s > KNEE {
        KNEE + HEADROOM * ((s - KNEE) / HEADROOM).tanh()
    } else {
        -KNEE - HEADROOM * ((-s - KNEE) / HEADROOM).tanh()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_soft_clip_linear_region() {
        // Exact passthrough for |s| <= 0.85
        assert_eq!(soft_clip_sample(0.0), 0.0);
        assert_eq!(soft_clip_sample(0.5), 0.5);
        assert_eq!(soft_clip_sample(-0.5), -0.5);
        assert_eq!(soft_clip_sample(0.85), 0.85);
        assert_eq!(soft_clip_sample(-0.85), -0.85);
    }

    #[test]
    fn test_soft_clip_saturation_and_bounds() {
        let val_pos = soft_clip_sample(1.0);
        assert!(val_pos > 0.85 && val_pos < 1.0);

        let val_neg = soft_clip_sample(-1.0);
        assert!(val_neg < -0.85 && val_neg > -1.0);

        // Extreme peaks must remain bounded within [-1.0, 1.0]
        let extreme_pos = soft_clip_sample(10.0);
        assert!((0.99..=1.0).contains(&extreme_pos));

        let extreme_neg = soft_clip_sample(-10.0);
        assert!((-1.0..=-0.99).contains(&extreme_neg));
    }

    #[test]
    fn test_soft_clip_symmetry_and_monotonicity() {
        for i in 0..200 {
            let s = (i as f32) * 0.02 - 2.0; // [-2.0, 2.0]
            let clipped = soft_clip_sample(s);
            let clipped_neg = soft_clip_sample(-s);
            assert!((clipped + clipped_neg).abs() < 1e-6);

            let s_next = s + 0.01;
            assert!(soft_clip_sample(s_next) >= clipped);
        }
    }

    #[test]
    fn test_soft_clip_nan_silencing() {
        assert_eq!(soft_clip_sample(f32::NAN), 0.0);
    }

    #[test]
    fn test_true_peak_limit_transparent_up_to_098_and_bounded() {
        // Normal -1 dBFS (~0.891) through 0.98 must pass bit-exact with zero distortion
        for &s in &[0.0f32, 0.5, -0.5, 0.85, -0.85, 0.89125, -0.89125, 0.98, -0.98] {
            assert_eq!(true_peak_limit_sample(s), s);
        }

        // Above 0.98 compresses smoothly into (0.98, 1.0]
        let pos_one = true_peak_limit_sample(1.0);
        assert!(pos_one > 0.98 && pos_one < 1.0);
        let neg_one = true_peak_limit_sample(-1.0);
        assert!(neg_one < -0.98 && neg_one > -1.0);
        assert!((pos_one + neg_one).abs() < 1e-6);

        // Extremes & NaN
        assert_eq!(true_peak_limit_sample(f32::NAN), 0.0);
        assert!((0.9999..=1.0).contains(&true_peak_limit_sample(10.0)));
        assert!((-1.0..=-0.9999).contains(&true_peak_limit_sample(-10.0)));
    }
}



