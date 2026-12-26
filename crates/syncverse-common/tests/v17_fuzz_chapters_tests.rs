//! Deterministic 11,500+ iteration adversarial fuzz suite for Syncverse `v1.6.0`
//! chapter skip classification, anti-loop tracking, and sleep timer modules.
//!
//! Uses a fast, zero-dependency seeded `XorShift64` PRNG and explicit anchored
//! `Instant` timestamps (zero wall-clock sleeps).

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::time::{Duration, Instant};

use syncverse_common::chapters::{
    classify_chapter_title, find_skippable_chapter, ChapterSkipDecision, ChapterSkipPolicy,
    ChapterSkipTracker, SleepTimer, SleepTimerEvent, SleepTimerMode,
    DEFAULT_MAX_SKIPPABLE_CHAPTER_MS,
};

/// Deterministic 64-bit XorShift PRNG for reproducible fuzzing.
struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    const fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0xD1B5_4A32_D192_ED03 } else { seed },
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
}

#[test]
fn fuzz_classify_chapter_title_5500_iterations() {
    let mut rng = XorShift64::new(0xC4A9_7E45_F022_0001);
    let fragments = [
        "Opening",
        "Ending",
        "Intro",
        "Outro",
        "Recap",
        "Preview",
        "OP",
        "OP1",
        "ED2",
        "NCOP",
        "NCED",
        "Co-Op",
        "Shopkeeper",
        "Opening the Vault",
        "Credit Card",
        "Credits",
        "Next Episode",
        "Previously On",
        "オープニング",
        "エンディング",
        "次回予告",
        "前回までのあらすじ",
        "主題歌",
        "日本語",
        "한국어",
        "🎬",
        " - ",
        " : ",
        " — ",
        " | ",
        "/",
        "(",
        ")",
        "[",
        "]",
        "\0",
        "\t",
        "\r\n",
        "\x1b",
        "01",
        "Chapter",
        "99999999999999999999",
    ];

    let mut title = String::with_capacity(512);

    for iter in 0..5_500 {
        title.clear();
        if iter % 50 == 0 {
            // Long adversarial string (~2 KB)
            for _ in 0..128 {
                title.push_str(fragments[rng.next_usize(fragments.len())]);
                title.push(' ');
            }
        } else {
            let parts = rng.next_usize(10);
            for _ in 0..parts {
                if rng.next_usize(4) == 0 {
                    // Random ASCII / control / punctuation char
                    let b = (rng.next_u64() & 0x7F) as u8;
                    title.push(b as char);
                } else {
                    title.push_str(fragments[rng.next_usize(fragments.len())]);
                }
            }
        }

        // Must never panic regardless of UTF-8 boundaries, delimiters, or length.
        let category = classify_chapter_title(&title);
        let _ = category.skip_button_label();
    }
}

#[test]
fn fuzz_chapter_skip_tracker_3500_iterations() {
    let mut rng = XorShift64::new(0xC4A9_7E45_F022_0002);
    let sample_titles = [
        "Opening Theme",
        "OP1",
        "Recap",
        "Ending Credits",
        "Next Episode Preview",
        "Chapter 1: The Journey",
        "オープニング",
        "エンディング",
        "",
    ];

    let mut tracker = ChapterSkipTracker::new();

    for iter in 0..3_500 {
        if iter % 25 == 0 {
            tracker.reset();
        }

        // Build 0..=8 unsorted, overlapping, inverted, zero-duration, or u64::MAX chapters.
        let chapter_count = rng.next_usize(9);
        let mut chapters: Vec<(u64, u64, &str)> = Vec::with_capacity(chapter_count);
        for _ in 0..chapter_count {
            let start = match rng.next_usize(6) {
                0 => 0,
                1 => u64::MAX,
                2 => u64::MAX.saturating_sub(rng.next_u64() % 120_000),
                _ => rng.next_u64() % 1_000_000,
            };
            let end = match rng.next_usize(7) {
                0 => start,                                       // zero-duration
                1 => start.saturating_sub(rng.next_u64() % 5000), // inverted (start > end)
                2 => u64::MAX,                                    // extreme upper bound
                3 => start.saturating_add(rng.next_u64() % DEFAULT_MAX_SKIPPABLE_CHAPTER_MS),
                _ => rng.next_u64() % 1_000_000,
            };
            let title = sample_titles[rng.next_usize(sample_titles.len())];
            chapters.push((start, end, title));
        }

        let current_ms = match rng.next_usize(5) {
            0 => 0,
            1 => u64::MAX,
            2 if !chapters.is_empty() => chapters[rng.next_usize(chapters.len())].0,
            _ => rng.next_u64() % 1_000_000,
        };

        let max_dur = match rng.next_usize(4) {
            0 => 0,
            1 => u64::MAX,
            _ => DEFAULT_MAX_SKIPPABLE_CHAPTER_MS,
        };

        if let Some(hit) = find_skippable_chapter(&chapters, current_ms, max_dur) {
            assert!(hit.end_ms > hit.start_ms);
            assert!(current_ms >= hit.start_ms && current_ms < hit.end_ms);
            assert!(hit.end_ms - hit.start_ms <= max_dur);
        }

        let policy = match rng.next_usize(3) {
            0 => ChapterSkipPolicy::ManualPrompt,
            1 => ChapterSkipPolicy::AutoSkipSolo,
            _ => ChapterSkipPolicy::Disabled,
        };
        let in_watch_party = rng.next_usize(2) == 0;

        let decision = tracker.evaluate(&chapters, current_ms, policy, in_watch_party);
        if let ChapterSkipDecision::AutoSeek(target_ms, hit) = decision {
            assert!(!in_watch_party, "AutoSeek must never fire in Watch Party");
            assert_eq!(target_ms, hit.end_ms);
            assert!(target_ms > hit.start_ms);

            // Anti-loop invariant: immediately re-evaluating at the exact same position
            // must NEVER return AutoSeek again for the same chapter.
            let second = tracker.evaluate(&chapters, current_ms, policy, in_watch_party);
            assert!(
                !matches!(second, ChapterSkipDecision::AutoSeek(_, ref h) if h.chapter_index == hit.chapter_index),
                "iter {iter}: infinite AutoSeek loop detected on chapter {}",
                hit.chapter_index
            );
        }

        if rng.next_usize(10) == 0 && !chapters.is_empty() {
            tracker.dismiss(rng.next_usize(chapters.len()));
        }
    }
}

#[test]
fn fuzz_sleep_timer_2500_iterations() {
    let mut rng = XorShift64::new(0x51EE_971E_F022_0003);
    let base_now = Instant::now();
    let mut timer = SleepTimer::new();

    for iter in 0..2_500 {
        let now = base_now + Duration::from_millis(rng.next_u64() % 10_000_000);

        match rng.next_usize(6) {
            0 => {
                // Extreme durations: 0, 1ms, fade boundary, huge clamped u64::MAX
                let dur = match rng.next_usize(7) {
                    0 => Duration::ZERO,
                    1 => Duration::from_millis(1),
                    2 => Duration::from_millis(4_999),
                    3 => Duration::from_millis(5_000),
                    4 => Duration::from_millis(5_001),
                    5 => Duration::from_secs(u64::MAX),
                    _ => Duration::from_millis(rng.next_u64() % 7_200_000),
                };
                timer.set_countdown(dur, now);
            }
            1 => timer.set_end_of_file(),
            2 => timer.cancel(),
            3 => {
                let ev = timer.on_eof();
                if ev == SleepTimerEvent::PauseNow {
                    assert_eq!(timer.mode(), SleepTimerMode::Off);
                }
            }
            _ => {}
        }

        // Probe fade_volume_multiplier across multiple offsets around `now`.
        for offset_ms in [0u64, 1, 2_500, 5_000, 10_000] {
            let probe = now + Duration::from_millis(offset_ms);
            let vol = timer.fade_volume_multiplier(probe);
            assert!(
                vol.is_finite() && (0.0..=1.0).contains(&vol),
                "iter {iter}: fade_volume_multiplier returned invalid {vol}"
            );
            let _ = timer.remaining(probe);
            let _ = timer.format_remaining(probe);
        }

        // Advance tick at a future timestamp and verify one-shot PauseNow behavior.
        let tick_time = now + Duration::from_millis(rng.next_u64() % 60_000);
        let ev = timer.tick(tick_time);
        if ev == SleepTimerEvent::PauseNow {
            assert_eq!(timer.mode(), SleepTimerMode::Off);
            assert_eq!(timer.tick(tick_time), SleepTimerEvent::None);
            assert_eq!(timer.fade_volume_multiplier(tick_time), 1.0);
        }
    }
}
