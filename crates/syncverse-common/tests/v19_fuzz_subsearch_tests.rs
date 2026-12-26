//! Deterministic adversarial fuzz tests (5,000+ iterations) for
//! `search_subtitle_cues` and `export_subtitles` across SRT, WebVTT, and PlainTranscript.

#![deny(warnings)]
#![deny(unsafe_code)]

use syncverse_common::{
    export_subtitles, search_subtitle_cues, MediaTime, SubtitleCue, SubtitleExportFormat,
};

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

const FRAGMENTS: &[&str] = &[
    "",
    "   ",
    "\r\n\t",
    "Hello, world!",
    "The quick brown fox",
    "日本語の字幕テスト",
    "中文测试字幕",
    "한국어 자막",
    "🎬🍿🔥✨",
    "Line 1\nLine 2\r\nLine 3",
    "İstanbul İİİ ß",
    "\x00\x07\x1b[31mred\x1b[0m",
    "WEBVTT\n-->\n00:00:00,000",
    "12345 67890",
];

fn random_text(rng: &mut XorShift64) -> String {
    let count = 1 + rng.next_usize(3);
    let mut s = String::new();
    for i in 0..count {
        if i > 0 {
            match rng.next_usize(4) {
                0 => s.push(' '),
                1 => s.push('\n'),
                2 => s.push_str("\r\n"),
                _ => s.push('\t'),
            }
        }
        s.push_str(FRAGMENTS[rng.next_usize(FRAGMENTS.len())]);
    }
    s
}

fn random_timestamp_ms(rng: &mut XorShift64) -> u64 {
    match rng.next_usize(8) {
        0 => 0,
        1 => 1,
        2 => u64::MAX,
        3 => u64::MAX - 1,
        4 => u32::MAX as u64,
        _ => rng.next_u64() % 36_000_000,
    }
}

#[test]
fn fuzz_subtitle_search_and_export_5200_iterations() {
    let mut rng = XorShift64::new(0x50B5_EA12_2026_0003);
    let mut cues = Vec::with_capacity(12);

    for iter in 0..5_200usize {
        cues.clear();
        let cue_count = rng.next_usize(10);
        for _ in 0..cue_count {
            let start_ms = random_timestamp_ms(&mut rng);
            // Intentionally allow inverted start > end as well as extreme u64::MAX.
            let end_ms = random_timestamp_ms(&mut rng);
            let text = random_text(&mut rng);
            cues.push(SubtitleCue::new(
                MediaTime::from_millis(start_ms),
                MediaTime::from_millis(end_ms),
                text,
            ));
        }

        // 1. Adversarial search_subtitle_cues
        let query = random_text(&mut rng);
        let max_results = match iter % 16 {
            0 => 0,
            1 => 1,
            2 => 200,
            _ => rng.next_usize(201),
        };
        let hits = search_subtitle_cues(&cues, &query, max_results);
        assert!(
            hits.len() <= max_results,
            "hits.len()={} exceeded max_results={max_results} at iter={iter}",
            hits.len()
        );
        for hit in &hits {
            assert!(hit.cue_index < cues.len());
            assert!(hit.end_ms >= hit.start_ms);
            assert!(!hit.text.is_empty());
        }

        // 2. Adversarial export_subtitles across all 3 formats
        let fmt = SubtitleExportFormat::ALL[iter % SubtitleExportFormat::ALL.len()];
        let exported = export_subtitles(&cues, fmt);
        if fmt == SubtitleExportFormat::WebVtt {
            assert!(
                exported.starts_with("WEBVTT\n"),
                "WebVTT export must start with WEBVTT header at iter={iter}"
            );
        }
    }
}
