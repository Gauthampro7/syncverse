//! Deterministic adversarial fuzzing suite for v1.7.0 UI modules:
//! - [`syncverse_ui::command_palette::fuzzy_score`] & [`CommandPalette::filtered_entries`] (6,500 iterations)
//! - [`syncverse_ui::gui::contact_sheet::compute_sample_timestamps_ms`] & [`render_contact_sheet_rgba`] (3,200 iterations)

#![deny(warnings)]
#![deny(unsafe_code)]

use syncverse_ui::command_palette::{fuzzy_score, CommandPalette};
use syncverse_ui::gui::contact_sheet::{
    compute_sample_timestamps_ms, render_contact_sheet_rgba, ContactSheetConfig,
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
}

/// Curated adversarial alphabet covering ASCII, control chars, separators,
/// Turkish dotted I (case-folding expansion), combining marks, CJK, and emoji.
const FUZZ_CHARS: &[char] = &[
    'a', 'Z', '0', '9', ' ', '\t', '\n', '\0', '\x1B', '/', '-', '_', ':', '.', 'İ', 'ı', 'ß',
    'é', '\u{0301}', '\u{0308}', '\u{200D}', '中', '文', '日', '本', '語', '한', '글', '🎬', '🔥',
    '🔒', '🎵', '🚀', '✨',
];

fn random_adversarial_string(rng: &mut XorShift64, max_chars: usize) -> String {
    let len = rng.next_usize(max_chars + 1);
    let mut s = String::with_capacity(len * 2);
    for _ in 0..len {
        let ch = FUZZ_CHARS[rng.next_usize(FUZZ_CHARS.len())];
        s.push(ch);
    }
    s
}

#[test]
fn fuzz_command_palette_6500_iterations() {
    let mut rng = XorShift64::new(0x5A17_BEEF_1800_0001);
    let mut palette = CommandPalette::default();

    for iter in 0..6_500 {
        // Mix short, medium, and long strings to exercise both DP and greedy fallback paths.
        let (q_max, c_max) = match iter % 10 {
            0 => (0, 16),
            1 => (24, 0),
            2 => (180, 180), // triggers greedy fallback (> 16_384 DP cells)
            _ => (20, 48),
        };
        let query = random_adversarial_string(&mut rng, q_max);
        let candidate = random_adversarial_string(&mut rng, c_max);

        // 1. fuzzy_score must never panic and must be strictly deterministic.
        let score_a = fuzzy_score(&query, &candidate);
        let score_b = fuzzy_score(&query, &candidate);
        assert_eq!(
            score_a, score_b,
            "fuzzy_score non-deterministic at iter {iter}"
        );

        // 2. CommandPalette::filtered_entries must never panic and must return deterministic ordering.
        // Run on every 5th iteration (1,300 full palette scans) to keep debug runtime fast (< 1s).
        if iter % 5 == 0 {
            palette.set_query(query.clone());
            let entries_a = palette.filtered_entries();
            let entries_b = palette.filtered_entries();
            assert_eq!(
                entries_a.len(),
                entries_b.len(),
                "filtered_entries length mismatch at iter {iter}"
            );
            for (a, b) in entries_a.iter().zip(entries_b.iter()) {
                assert_eq!(a.0.action, b.0.action);
                assert_eq!(a.1, b.1);
            }
            // Scores must be sorted in non-increasing order.
            for win in entries_a.windows(2) {
                assert!(
                    win[0].1 >= win[1].1,
                    "filtered_entries not sorted descending at iter {iter}: {} < {}",
                    win[0].1,
                    win[1].1
                );
            }
        }
    }
}

#[test]
fn fuzz_contact_sheet_timestamps_and_rgba_3200_iterations() {
    let mut rng = XorShift64::new(0xC047_AC75_1800_0002);

    // 1. 3,000 iterations pounding compute_sample_timestamps_ms with extreme & random inputs.
    let extreme_durations: &[u64] = &[0, 1, 2, 10, 999, 1_000, 60_000, 3_600_000, u64::MAX / 2, u64::MAX];
    for iter in 0..3_000 {
        let duration_ms = if iter < extreme_durations.len() * 8 {
            extreme_durations[iter % extreme_durations.len()]
        } else {
            rng.next_u64()
        };
        let count = match iter % 12 {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 64,
            4 => 256,
            _ => rng.next_usize(40),
        };

        let ts = compute_sample_timestamps_ms(duration_ms, count);
        assert_eq!(
            ts.len(),
            count,
            "timestamp count mismatch at iter {iter} (duration={duration_ms}, count={count})"
        );
        for &t in &ts {
            assert!(
                t <= duration_ms,
                "timestamp {t} exceeded duration_ms {duration_ms} at iter {iter}"
            );
        }
        for win in ts.windows(2) {
            assert!(
                win[0] <= win[1],
                "timestamps not monotonic at iter {iter}: {} > {}",
                win[0],
                win[1]
            );
        }
    }

    // 2. 200+ iterations pounding render_contact_sheet_rgba with adversarial configs,
    //    tiny/odd/oversized tile buffers, out-of-range dimensions, and non-ASCII titles.
    //    (Kept compact in pixel area per call so all 200+ iterations finish in < 300ms debug.)
    let mut scratch_buf = vec![0xA5u8; 4096];
    for iter in 0..220 {
        // Out-of-range grid/tile dimensions (0, 1, 2, 99, u32::MAX) are clamped by sanitized().
        let columns = match iter % 5 {
            0 => 0,
            1 => 1,
            2 => 2,
            3 => 3,
            _ => 1,
        };
        let rows = match (iter / 5) % 4 {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 1,
        };
        let tile_width = match iter % 6 {
            0 => 0,
            1 => 17, // below MIN_TILE_WIDTH -> clamped to 64
            2 => 64,
            3 => 73, // odd width
            4 => 96,
            _ => 64,
        };
        let tile_height = match iter % 5 {
            0 => 0,
            1 => 11, // below MIN_TILE_HEIGHT -> clamped to 36
            2 => 36,
            3 => 41, // odd height
            _ => 36,
        };
        let config = ContactSheetConfig {
            columns,
            rows,
            tile_width,
            tile_height,
            padding: rng.next_u32(12),
            header_height: match iter % 4 {
                0 => 0,
                1 => 20,
                2 => 48,
                _ => 56,
            },
        };

        let title = random_adversarial_string(&mut rng, 32);
        let duration_ms = rng.next_u64();
        let video_dims = (rng.next_u32(4096), rng.next_u32(2160));

        // Build 0..=4 adversarial tiles (empty, truncated, odd-sized, exact, or oversized buffers).
        let tile_count = rng.next_usize(5);
        let mut tile_specs: Vec<(u64, u32, u32, usize)> = Vec::with_capacity(tile_count);
        for _ in 0..tile_count {
            let ts = rng.next_u64();
            let sw = rng.next_u32(32);
            let sh = rng.next_u32(32);
            let buf_len = match rng.next_usize(5) {
                0 => 0,
                1 => 3, // truncated < 1 pixel
                2 => (sw as usize).saturating_mul(sh as usize).saturating_mul(4).min(scratch_buf.len()),
                3 => rng.next_usize(64),
                _ => scratch_buf.len(),
            };
            tile_specs.push((ts, sw, sh, buf_len));
        }

        // Mutate a few bytes deterministically
        let idx = rng.next_usize(scratch_buf.len());
        scratch_buf[idx] = (rng.next_u64() & 0xFF) as u8;

        let tiles: Vec<(u64, u32, u32, &[u8])> = tile_specs
            .iter()
            .map(|&(ts, sw, sh, len)| (ts, sw, sh, &scratch_buf[..len]))
            .collect();

        let (out_w, out_h, rgba) =
            render_contact_sheet_rgba(&title, duration_ms, video_dims, &tiles, &config);
        let (expected_w, expected_h) = config.canvas_dimensions();
        assert_eq!(out_w, expected_w, "canvas width mismatch at iter {iter}");
        assert_eq!(out_h, expected_h, "canvas height mismatch at iter {iter}");
        assert_eq!(
            rgba.len(),
            (out_w as usize) * (out_h as usize) * 4,
            "RGBA byte length mismatch at iter {iter}"
        );
    }
}
