//! Deterministic adversarial fuzzing suite for [`AudioSpectrumAnalyzer`] (6,500+ iterations).
//!
//! Verifies zero panics and strict finiteness / `[0.0, 1.0]` bounds across arbitrary
//! sample rates (`0..=1_000_000`), channel counts (`0..=16`), odd/truncated slices,
//! `NaN`/`Inf`/`-Inf`/`f32::MAX`/`f32::MIN`/subnormals, and `decay_silence()`.

#![deny(warnings)]
#![deny(unsafe_code)]

use syncverse_codecs::audio::spectrum::{
    AudioSpectrumAnalyzer, SpectrumSnapshot, SPECTRUM_BAR_COUNT,
};

/// Deterministic 64-bit XorShift PRNG for reproducible adversarial fuzzing.
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        (self.next_u64() as usize) % bound
    }

    fn next_u32(&mut self, bound: u32) -> u32 {
        if bound == 0 {
            return 0;
        }
        (self.next_u64() as u32) % bound
    }

    fn next_f32_unit(&mut self) -> f32 {
        let bits = (self.next_u64() >> 40) as u32;
        let norm = (bits as f32) / ((1u32 << 24) as f32);
        norm * 2.0 - 1.0
    }
}

fn assert_snapshot_valid(snap: &SpectrumSnapshot, iter: usize) {
    assert!(
        snap.rms_level.is_finite() && (0.0..=1.0).contains(&snap.rms_level),
        "rms_level out of bounds at iter {iter}: {}",
        snap.rms_level
    );
    for idx in 0..SPECTRUM_BAR_COUNT {
        let bar = snap.bars[idx];
        let peak = snap.peaks[idx];
        assert!(
            bar.is_finite() && (0.0..=1.0).contains(&bar),
            "bars[{idx}] out of bounds at iter {iter}: {bar}"
        );
        assert!(
            peak.is_finite() && (0.0..=1.0).contains(&peak),
            "peaks[{idx}] out of bounds at iter {iter}: {peak}"
        );
    }
}

#[test]
fn fuzz_audio_spectrum_analyzer_6500_iterations() {
    let mut rng = XorShift64::new(0x59EC_7801_1800_0003);
    let mut analyzer = AudioSpectrumAnalyzer::new(0);
    let mut buf = Vec::<f32>::with_capacity(1024);

    let adversarial_samples: &[f32] = &[
        0.0,
        -0.0,
        1.0,
        -1.0,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::MAX,
        f32::MIN,
        f32::MIN_POSITIVE,
        f32::from_bits(1), // smallest positive subnormal
        f32::from_bits(0x8000_0001), // smallest negative subnormal
        1e20,
        -1e20,
    ];

    for iter in 0..6_500 {
        // Periodically reconstruct or retune sample rate across 0..=1_000_000 Hz.
        match iter % 64 {
            0 => {
                let sr = match iter % 256 {
                    0 => 0,
                    64 => 1,
                    128 => 1_000_000,
                    _ => rng.next_u32(1_000_001),
                };
                analyzer = AudioSpectrumAnalyzer::new(sr);
                assert!((8_000..=384_000).contains(&analyzer.sample_rate()));
            }
            17 | 41 => {
                let sr = rng.next_u32(1_000_001);
                analyzer.set_sample_rate(sr);
                assert!((8_000..=384_000).contains(&analyzer.sample_rate()));
            }
            _ => {}
        }

        let channels = rng.next_u32(17) as u16; // 0..=16
        let slice_len = match iter % 15 {
            0 => 0,
            1 => 1,
            2 => 3, // odd/truncated
            3 => 513, // forces FFT hop + remainder
            _ => rng.next_usize(128),
        };

        buf.clear();
        for i in 0..slice_len {
            let s = if (i + iter) % 5 == 0 {
                adversarial_samples[rng.next_usize(adversarial_samples.len())]
            } else {
                rng.next_f32_unit()
            };
            buf.push(s);
        }

        let _ = analyzer.push_samples(&buf, channels);

        if iter % 7 == 0 {
            analyzer.decay_silence();
        }

        let snap = analyzer.snapshot();
        assert_snapshot_valid(&snap, iter);
    }
}
