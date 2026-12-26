//! Deterministic 12,500+ iteration adversarial fuzz suite for Syncverse `v1.6.0`
//! UI modules ([`CubeLut3D`] and [`SyncTelemetryHistory`]).
//!
//! Uses a fast, zero-dependency seeded `XorShift64` PRNG to verify zero panics,
//! bounded memory, and finite/clamped outputs across extreme and malformed inputs.

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use syncverse_ui::gui::cube_lut::{CubeLut3D, CubeLutPreset, MAX_LUT_3D_SIZE};
use syncverse_ui::sync_graph::{SyncTelemetryHistory, SyncTelemetrySample, SYNC_HISTORY_LEN};

/// Deterministic 64-bit XorShift PRNG for reproducible fuzzing.
struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed },
        }
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    #[inline]
    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }

    #[inline]
    fn next_f32_unit(&mut self) -> f32 {
        (self.next_u64() as f32) / (u64::MAX as f32)
    }

    /// Generates an adversarial `f32` covering NaN, +/-Inf, +/-0.0, MAX/MIN,
    /// subnormals, out-of-range values, and normal unit values.
    #[inline]
    fn next_adversarial_f32(&mut self) -> f32 {
        match self.next_usize(16) {
            0 => f32::NAN,
            1 => f32::INFINITY,
            2 => f32::NEG_INFINITY,
            3 => f32::MAX,
            4 => f32::MIN,
            5 => -0.0_f32,
            6 => 0.0_f32,
            7 => 1.0_f32,
            8 => f32::MIN_POSITIVE,
            9 => -f32::MIN_POSITIVE,
            10 => f32::from_bits(1), // subnormal
            11 => -1e12_f32,
            12 => 1e12_f32,
            13 => (self.next_f32_unit() - 0.5) * 10.0,
            14 => f32::from_bits(self.next_u64() as u32),
            _ => self.next_f32_unit(),
        }
    }

    /// Generates an adversarial `f64` covering NaN, +/-Inf, MAX/MIN, and normal values.
    #[inline]
    fn next_adversarial_f64(&mut self) -> f64 {
        match self.next_usize(12) {
            0 => f64::NAN,
            1 => f64::INFINITY,
            2 => f64::NEG_INFINITY,
            3 => f64::MAX,
            4 => f64::MIN,
            5 => -0.0_f64,
            6 => 0.0_f64,
            7 => 1.0_f64,
            8 => 0.96_f64 + (self.next_f32_unit() as f64) * 0.08,
            9 => -1000.0_f64,
            10 => 1000.0_f64,
            _ => f64::from_bits(self.next_u64()),
        }
    }
}

/// Builds a mutated/adversarial `.cube` text payload using the seeded PRNG.
fn generate_adversarial_cube_text(rng: &mut XorShift64, iter: usize) -> String {
    let mut out = String::with_capacity(256);

    // Optional UTF-8 BOM
    if rng.next_usize(8) == 0 {
        out.push('\u{feff}');
    }

    match iter % 10 {
        0 => {
            // Huge / invalid / negative / overflow LUT_3D_SIZE
            let sizes = [
                "0",
                "1",
                "-5",
                "66",
                "1024",
                "999999999999999999999999999",
                "NaN",
                "inf",
                "2 3",
                "",
            ];
            let s = sizes[rng.next_usize(sizes.len())];
            out.push_str(&format!("TITLE \"FuzzHugeSize\"\nLUT_3D_SIZE {s}\n"));
            out.push_str("0.0 0.0 0.0\n1.0 1.0 1.0\n");
        }
        1 => {
            // Inverted, degenerate, or non-finite DOMAIN_MIN / DOMAIN_MAX
            let domains = [
                ("DOMAIN_MIN 1.0 1.0 1.0", "DOMAIN_MAX 0.0 0.0 0.0"),
                ("DOMAIN_MIN 0.5 0.5 0.5", "DOMAIN_MAX 0.5 0.5 0.5"),
                ("DOMAIN_MIN NaN 0.0 0.0", "DOMAIN_MAX 1.0 1.0 1.0"),
                ("DOMAIN_MIN -inf 0.0 0.0", "DOMAIN_MAX inf 1.0 1.0"),
                ("DOMAIN_MIN 0.0 0.0", "DOMAIN_MAX 1.0 1.0 1.0 1.0"),
                ("DOMAIN_MIN -3.4e38 -3.4e38 -3.4e38", "DOMAIN_MAX 3.4e38 3.4e38 3.4e38"),
            ];
            let (dmin, dmax) = domains[rng.next_usize(domains.len())];
            out.push_str(&format!("LUT_3D_SIZE 2\n{dmin}\n{dmax}\n"));
            for _ in 0..8 {
                out.push_str("0.5 0.5 0.5\n");
            }
        }
        2 => {
            // Valid 2x2x2 LUT with occasional NaN/Inf/truncated lines
            out.push_str("TITLE \"Mutated2x2x2\"\nLUT_3D_SIZE 2\n");
            let count = rng.next_usize(12);
            let bad_tokens = ["NaN", "inf", "-inf", "1e999", "abc", "", "0.5"];
            for i in 0..count {
                if i == rng.next_usize(10) {
                    let tok = bad_tokens[rng.next_usize(bad_tokens.len())];
                    out.push_str(&format!("{tok} 0.5 0.5\n"));
                } else {
                    let r = rng.next_f32_unit();
                    let g = rng.next_f32_unit();
                    let b = rng.next_f32_unit();
                    out.push_str(&format!("{r:.4} {g:.4} {b:.4}\n"));
                }
            }
        }
        3 => {
            // Duplicate headers and unknown keywords
            out.push_str("LUT_3D_SIZE 2\nLUT_3D_SIZE 2\nUNKNOWN_KEY 1 2 3\n");
            out.push_str("0.0 0.0 0.0\n");
        }
        4 => {
            // UTF-8 edge cases: CJK, emoji, RTL, combining marks, control chars
            let utf8_chunks = [
                "TITLE \"日本語テスト 🎬\"\n",
                "TITLE \"العربية\"\n",
                "# コメント 🔥\n",
                "LUT_3D_SIZE\t2\r\n",
                "\0\x01\x02\x1b[31m",
                "é\u{0301} 0.1 0.2\n",
                "TITLE \"unterminated quote\n",
            ];
            let lines = 1 + rng.next_usize(8);
            for _ in 0..lines {
                out.push_str(utf8_chunks[rng.next_usize(utf8_chunks.len())]);
            }
        }
        _ => {
            // Random token soup with numbers, delimiters, comments, and keywords
            let alphabet = [
                "LUT_3D_SIZE ",
                "DOMAIN_MIN ",
                "DOMAIN_MAX ",
                "TITLE ",
                "# ",
                "0.0 ",
                "1.0 ",
                "-1.5 ",
                "2 ",
                "65 ",
                "NaN ",
                "Inf ",
                "\n",
                "\r\n",
                "\t",
                "\"",
                "🔥",
                "中",
                "999999 ",
            ];
            let len = rng.next_usize(24);
            for _ in 0..len {
                out.push_str(alphabet[rng.next_usize(alphabet.len())]);
            }
        }
    }

    out
}

#[test]
fn fuzz_cube_lut_parse_6000_iterations() {
    let mut rng = XorShift64::new(0xC0BE_1070_F022_0001);
    let max_entries = MAX_LUT_3D_SIZE * MAX_LUT_3D_SIZE * MAX_LUT_3D_SIZE;
    let mut parsed_ok = 0usize;
    let mut parsed_err = 0usize;

    for iter in 0..6_000 {
        let input = generate_adversarial_cube_text(&mut rng, iter);
        match CubeLut3D::parse(&input) {
            Ok(lut) => {
                parsed_ok += 1;
                assert!(
                    (2..=MAX_LUT_3D_SIZE).contains(&lut.size),
                    "parsed LUT size {} out of bounds",
                    lut.size
                );
                assert!(
                    lut.data.len() <= max_entries,
                    "parsed LUT data len {} exceeded max_entries {}",
                    lut.data.len(),
                    max_entries
                );
                assert_eq!(lut.data.len(), lut.size * lut.size * lut.size);
                for c in 0..3 {
                    assert!(lut.domain_min[c].is_finite());
                    assert!(lut.domain_max[c].is_finite());
                    assert!(lut.domain_min[c] < lut.domain_max[c]);
                }
            }
            Err(_) => {
                parsed_err += 1;
            }
        }
    }

    assert!(parsed_err > 0, "expected malformed fuzz inputs to fail parsing");
    assert_eq!(parsed_ok + parsed_err, 6_000);
}

#[test]
fn fuzz_cube_lut_sample_and_apply_3000_iterations() {
    let mut rng = XorShift64::new(0xC0BE_1070_F022_0002);

    // Collect all built-in presets (17x17x17) so every lattice entry is in [0.0, 1.0].
    let luts: Vec<CubeLut3D> = CubeLutPreset::ALL
        .iter()
        .filter_map(CubeLutPreset::generate_lut)
        .collect();
    assert!(!luts.is_empty());

    let mut rgba_buf = [0u8; 16]; // 4 pixels

    for iter in 0..3_000 {
        let lut = &luts[iter % luts.len()];
        let rgb = [
            rng.next_adversarial_f32(),
            rng.next_adversarial_f32(),
            rng.next_adversarial_f32(),
        ];

        let out = lut.sample_trilinear(rgb);
        for (ch, &val) in out.iter().enumerate() {
            assert!(
                val.is_finite() && (0.0..=1.0).contains(&val),
                "iter {iter} ch {ch}: sample_trilinear({rgb:?}) produced invalid {val}"
            );
        }

        // Fill RGBA buffer with random bytes and remember alpha bytes.
        let mut alphas = [0u8; 4];
        for px_idx in 0..4 {
            let word = rng.next_u64();
            rgba_buf[px_idx * 4] = (word & 0xFF) as u8;
            rgba_buf[px_idx * 4 + 1] = ((word >> 8) & 0xFF) as u8;
            rgba_buf[px_idx * 4 + 2] = ((word >> 16) & 0xFF) as u8;
            rgba_buf[px_idx * 4 + 3] = ((word >> 24) & 0xFF) as u8;
            alphas[px_idx] = rgba_buf[px_idx * 4 + 3];
        }

        let intensity = rng.next_adversarial_f32();
        lut.apply_to_rgba_in_place(&mut rgba_buf, intensity);

        // Alpha channel must never be modified.
        for (px_idx, &expected_alpha) in alphas.iter().enumerate() {
            assert_eq!(
                rgba_buf[px_idx * 4 + 3],
                expected_alpha,
                "iter {iter}: alpha channel mutated at pixel {px_idx}"
            );
        }
    }
}

#[test]
fn fuzz_sync_telemetry_history_3500_iterations() {
    let mut rng = XorShift64::new(0x57AC_7E1E_F022_0003);
    let mut history = SyncTelemetryHistory::new();

    for iter in 0..3_500 {
        if iter % 250 == 0 {
            history.clear();
            let empty_summary = history.summary();
            assert_eq!(empty_summary.sample_count, 0);
            assert!(empty_summary.avg_rtt_ms.is_finite());
            assert!(empty_summary.p95_rtt_ms.is_finite());
            assert!(empty_summary.jitter_ms.is_finite());
            assert!(empty_summary.max_abs_drift_ms.is_finite());
            assert!(empty_summary.stability_score_pct <= 100);
        }

        let sample = SyncTelemetrySample {
            rtt_ms: rng.next_adversarial_f32(),
            drift_ms: rng.next_adversarial_f32(),
            pll_rate: rng.next_adversarial_f64(),
            dispersion_ms: rng.next_adversarial_f32(),
        };
        history.push(sample);

        let summary = history.summary();
        assert!(
            summary.sample_count >= 1 && summary.sample_count <= SYNC_HISTORY_LEN,
            "iter {iter}: invalid sample_count {}",
            summary.sample_count
        );
        assert!(
            summary.avg_rtt_ms.is_finite() && (0.0..=60_000.0).contains(&summary.avg_rtt_ms),
            "iter {iter}: invalid avg_rtt_ms {}",
            summary.avg_rtt_ms
        );
        assert!(
            summary.p95_rtt_ms.is_finite() && (0.0..=60_000.0).contains(&summary.p95_rtt_ms),
            "iter {iter}: invalid p95_rtt_ms {}",
            summary.p95_rtt_ms
        );
        assert!(
            summary.jitter_ms.is_finite() && (0.0..=60_000.0).contains(&summary.jitter_ms),
            "iter {iter}: invalid jitter_ms {}",
            summary.jitter_ms
        );
        assert!(
            summary.max_abs_drift_ms.is_finite()
                && (0.0..=5_000.0).contains(&summary.max_abs_drift_ms),
            "iter {iter}: invalid max_abs_drift_ms {}",
            summary.max_abs_drift_ms
        );
        assert!(
            summary.last_drift_ms.is_finite()
                && (-5_000.0..=5_000.0).contains(&summary.last_drift_ms),
            "iter {iter}: invalid last_drift_ms {}",
            summary.last_drift_ms
        );
        assert!(
            summary.last_pll_rate.is_finite() && (0.5..=2.0).contains(&summary.last_pll_rate),
            "iter {iter}: invalid last_pll_rate {}",
            summary.last_pll_rate
        );
        assert!(
            summary.stability_score_pct <= 100,
            "iter {iter}: stability_score_pct {} > 100",
            summary.stability_score_pct
        );
    }
}
