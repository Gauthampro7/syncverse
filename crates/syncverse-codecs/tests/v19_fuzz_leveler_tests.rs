//! Deterministic adversarial fuzz tests (5,000+ iterations) for `DynamicLoudnessLeveler`.

#![deny(warnings)]
#![deny(unsafe_code)]

use syncverse_codecs::{DynamicLoudnessLeveler, LoudnessTarget};

/// Deterministic 64-bit XorShift PRNG for reproducible fuzzing.
struct XorShift64(u64);

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    #[inline]
    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

fn adversarial_sample(rng: &mut XorShift64) -> f32 {
    match rng.next_usize(12) {
        0 => f32::NAN,
        1 => f32::INFINITY,
        2 => f32::NEG_INFINITY,
        3 => f32::MAX,
        4 => f32::MIN,
        5 => f32::MIN_POSITIVE * 0.5, // subnormal
        6 => -f32::MIN_POSITIVE * 0.5,
        7 => 0.0,
        8 => -0.0,
        _ => {
            let u = (rng.next_u64() as u32) as f32 / (u32::MAX as f32);
            (u * 2.0 - 1.0) * 4.0
        }
    }
}

fn random_sample_rate(rng: &mut XorShift64) -> u32 {
    match rng.next_usize(10) {
        0 => 0,
        1 => 1,
        2 => 7_999,
        3 => 8_000,
        4 => 44_100,
        5 => 48_000,
        6 => 192_000,
        7 => 384_000,
        8 => 1_000_000,
        _ => (rng.next_u64() % 1_000_001) as u32,
    }
}

#[test]
fn fuzz_dynamic_loudness_leveler_5200_iterations() {
    let mut rng = XorShift64::new(0x1E7E_1E12_2026_0004);
    let mut leveler = DynamicLoudnessLeveler::new(48_000, LoudnessTarget::Web);
    let mut buf = Vec::with_capacity(64);

    for iter in 0..5_200usize {
        // Periodically reconstruct or reconfigure with extreme sample rates & targets.
        match iter % 11 {
            0 => {
                let sr = random_sample_rate(&mut rng);
                let target = LoudnessTarget::ALL[rng.next_usize(LoudnessTarget::ALL.len())];
                leveler = DynamicLoudnessLeveler::new(sr, target);
            }
            1 => {
                let target = LoudnessTarget::ALL[rng.next_usize(LoudnessTarget::ALL.len())];
                leveler.set_target(target);
            }
            2 => {
                let sr = random_sample_rate(&mut rng);
                leveler.set_sample_rate(sr);
            }
            _ => {}
        }

        let channels = (rng.next_u64() % 17) as u16; // 0..=16
        let len = rng.next_usize(49); // 0..=48 (includes empty & odd/unaligned lengths)
        buf.clear();
        for _ in 0..len {
            buf.push(adversarial_sample(&mut rng));
        }

        leveler.process(&mut buf, channels);

        assert!(
            leveler.current_gain_db().is_finite(),
            "current_gain_db became non-finite at iter={iter}"
        );
        assert!(
            leveler.momentary_lufs().is_finite(),
            "momentary_lufs became non-finite at iter={iter}"
        );

        // When active (target != Off) and channels > 0, every sample must be sanitized & bounded.
        if leveler.target() != LoudnessTarget::Off && channels > 0 {
            for (idx, &s) in buf.iter().enumerate() {
                assert!(
                    s.is_finite() && (-1.0..=1.0).contains(&s),
                    "non-finite or out-of-bounds sample {s} at iter={iter}, idx={idx}, ch={channels}"
                );
            }
        }
    }
}
