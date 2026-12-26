//! Integration tests for Syncverse v1.6.0 Smart Chapter Skip & Sleep Timer.

use std::time::{Duration, Instant};

use syncverse_common::{
    classify_chapter_title, find_skippable_chapter, ChapterCategory, ChapterSkipDecision,
    ChapterSkipPolicy, ChapterSkipTracker, SleepTimer, SleepTimerEvent, SleepTimerMode,
    DEFAULT_MAX_SKIPPABLE_CHAPTER_MS, SLEEP_TIMER_FADE_MS, SLEEP_TIMER_PRESET_MINUTES,
};

#[test]
fn chapter_classifier_positive_matches_english_anime_and_japanese() {
    // Intro matches
    let intro_titles = [
        "OP",
        "op",
        "OP1",
        "op2",
        "01. OP1",
        "Opening",
        "Opening 1",
        "01 - Opening",
        "Opening: Cruel Angel's Thesis",
        "Intro",
        "Intro Sequence",
        "Title Sequence",
        "Theme Song",
        "Opening Credits",
        "Opening Theme",
        "オープニング",
        "主題歌",
    ];
    for title in intro_titles {
        assert_eq!(
            classify_chapter_title(title),
            ChapterCategory::Intro,
            "expected Intro for '{title}'"
        );
    }

    // Recap matches
    let recap_titles = [
        "Recap",
        "Episode Recap",
        "Previously on Syncverse",
        "Previously On...",
        "Last Time on the Show",
        "Summary",
        "あらすじ",
        "前回までのあらすじ",
    ];
    for title in recap_titles {
        assert_eq!(
            classify_chapter_title(title),
            ChapterCategory::Recap,
            "expected Recap for '{title}'"
        );
    }

    // Outro matches
    let outro_titles = [
        "ED",
        "ed1",
        "ED2",
        "Ending",
        "Ending 2",
        "Ending: Fly Me to the Moon",
        "Outro",
        "Credits",
        "End Credits",
        "Closing",
        "Closing Credits",
        "Staff Roll",
        "エンディング",
    ];
    for title in outro_titles {
        assert_eq!(
            classify_chapter_title(title),
            ChapterCategory::Outro,
            "expected Outro for '{title}'"
        );
    }

    // Preview matches
    let preview_titles = [
        "Preview",
        "Next Episode",
        "Next Time",
        "Epilogue Preview",
        "次回予告",
    ];
    for title in preview_titles {
        assert_eq!(
            classify_chapter_title(title),
            ChapterCategory::Preview,
            "expected Preview for '{title}'"
        );
    }
}

#[test]
fn chapter_classifier_rejects_false_positives() {
    let regular_titles = [
        "",
        "   ",
        "Chapter 1",
        "Stop the Train",
        "Shopkeeper",
        "Shop",
        "Hope",
        "Co-op Battle",
        "Opening Scene",
        "Opening the Vault",
        "Open Door",
        "Red Sky",
        "Bed of Roses",
        "Edited Version",
        "Credit Card Fraud",
        "Closing the Portal",
        "Ending the War",
        "Recapture the Flag",
        "Introduction to Physics",
    ];
    for title in regular_titles {
        assert_eq!(
            classify_chapter_title(title),
            ChapterCategory::Regular,
            "expected Regular for '{title}'"
        );
    }
}

#[test]
fn chapter_category_skip_labels() {
    assert_eq!(ChapterCategory::Regular.skip_button_label(), None);
    assert_eq!(
        ChapterCategory::Intro.skip_button_label(),
        Some("⏭ Skip Intro")
    );
    assert_eq!(
        ChapterCategory::Recap.skip_button_label(),
        Some("⏭ Skip Recap")
    );
    assert_eq!(
        ChapterCategory::Outro.skip_button_label(),
        Some("⏭ Skip Outro")
    );
    assert_eq!(
        ChapterCategory::Preview.skip_button_label(),
        Some("⏭ Skip Preview")
    );
}

#[test]
fn find_skippable_chapter_enforces_duration_sanity_cap() {
    let chapters = [
        (0, 90_000, "OP1"),
        // Mislabeled 20-minute main chapter titled "Opening"
        (90_000, 1_290_000, "Opening"),
        (1_290_000, 1_380_000, "ED1"),
    ];

    // Valid 90s intro matches
    let hit = find_skippable_chapter(&chapters, 30_000, DEFAULT_MAX_SKIPPABLE_CHAPTER_MS)
        .expect("90s OP1 should be skippable");
    assert_eq!(hit.chapter_index, 0);
    assert_eq!(hit.category, ChapterCategory::Intro);
    assert_eq!(hit.start_ms, 0);
    assert_eq!(hit.end_ms, 90_000);
    assert_eq!(hit.label, "⏭ Skip Intro");

    // 20-minute chapter exceeds 4-minute cap -> rejected!
    assert_eq!(
        find_skippable_chapter(&chapters, 500_000, DEFAULT_MAX_SKIPPABLE_CHAPTER_MS),
        None
    );

    // Valid 90s outro matches
    let outro = find_skippable_chapter(&chapters, 1_300_000, DEFAULT_MAX_SKIPPABLE_CHAPTER_MS)
        .expect("90s ED1 should be skippable");
    assert_eq!(outro.chapter_index, 2);
    assert_eq!(outro.category, ChapterCategory::Outro);
    assert_eq!(outro.label, "⏭ Skip Outro");

    // Exact boundary: end_ms is exclusive
    assert_eq!(
        find_skippable_chapter(&chapters, 1_380_000, DEFAULT_MAX_SKIPPABLE_CHAPTER_MS),
        None
    );
}

#[test]
fn tracker_manual_prompt_and_dismiss() {
    let chapters = [
        (0, 60_000, "Recap"),
        (60_000, 150_000, "OP"),
        (150_000, 1_200_000, "Main Episode"),
    ];
    let mut tracker = ChapterSkipTracker::new();

    // Disabled returns None
    assert_eq!(
        tracker.evaluate(&chapters, 10_000, ChapterSkipPolicy::Disabled, false),
        ChapterSkipDecision::None
    );

    // Manual prompt fires for Recap
    match tracker.evaluate(&chapters, 10_000, ChapterSkipPolicy::ManualPrompt, false) {
        ChapterSkipDecision::Prompt(hit) => {
            assert_eq!(hit.chapter_index, 0);
            assert_eq!(hit.category, ChapterCategory::Recap);
            assert_eq!(hit.label, "⏭ Skip Recap");
        }
        other => panic!("expected Prompt, got {other:?}"),
    }

    // Dismissing suppresses further prompts for chapter 0
    tracker.dismiss(0);
    assert!(tracker.is_dismissed(0));
    assert_eq!(
        tracker.evaluate(&chapters, 25_000, ChapterSkipPolicy::ManualPrompt, false),
        ChapterSkipDecision::None
    );

    // Chapter 1 (OP) still prompts
    assert!(matches!(
        tracker.evaluate(&chapters, 70_000, ChapterSkipPolicy::ManualPrompt, false),
        ChapterSkipDecision::Prompt(_)
    ));

    // Reset clears dismissed state (e.g. when loading next episode)
    tracker.reset();
    assert!(!tracker.is_dismissed(0));
    assert!(matches!(
        tracker.evaluate(&chapters, 10_000, ChapterSkipPolicy::ManualPrompt, false),
        ChapterSkipDecision::Prompt(_)
    ));
}

#[test]
fn tracker_solo_auto_skip_is_one_shot_and_suppressed_in_watch_party() {
    let chapters = [
        (0, 90_000, "OP"),
        (90_000, 1_200_000, "Act 1"),
        (1_200_000, 1_290_000, "End Credits"),
        (1_290_000, 1_320_000, "Next Episode Preview"),
    ];
    let mut tracker = ChapterSkipTracker::new();

    // In Watch Party: AutoSkipSolo MUST downgrade to Prompt so group sync is never disrupted!
    match tracker.evaluate(&chapters, 15_000, ChapterSkipPolicy::AutoSkipSolo, true) {
        ChapterSkipDecision::Prompt(hit) => {
            assert_eq!(hit.chapter_index, 0);
            assert_eq!(hit.category, ChapterCategory::Intro);
        }
        other => panic!("expected Prompt in watch party, got {other:?}"),
    }
    assert!(!tracker.is_auto_skipped(0));

    // In Solo playback: first entry triggers AutoSeek to end_ms
    match tracker.evaluate(&chapters, 15_000, ChapterSkipPolicy::AutoSkipSolo, false) {
        ChapterSkipDecision::AutoSeek(target_ms, hit) => {
            assert_eq!(target_ms, 90_000);
            assert_eq!(hit.chapter_index, 0);
            assert_eq!(hit.category, ChapterCategory::Intro);
        }
        other => panic!("expected AutoSeek in solo mode, got {other:?}"),
    }
    assert!(tracker.is_auto_skipped(0));

    // Seeking back manually into chapter 0 MUST NOT auto-skip again (no infinite skip loop!)
    match tracker.evaluate(&chapters, 5_000, ChapterSkipPolicy::AutoSkipSolo, false) {
        ChapterSkipDecision::Prompt(hit) => {
            assert_eq!(hit.chapter_index, 0);
        }
        other => panic!("expected Prompt after rewind into auto-skipped chapter, got {other:?}"),
    }

    // Outro also auto-skips once when solo
    assert!(matches!(
        tracker.evaluate(&chapters, 1_210_000, ChapterSkipPolicy::AutoSkipSolo, false),
        ChapterSkipDecision::AutoSeek(1_290_000, _)
    ));

    // Preview prompts rather than auto-seeking
    assert!(matches!(
        tracker.evaluate(&chapters, 1_295_000, ChapterSkipPolicy::AutoSkipSolo, false),
        ChapterSkipDecision::Prompt(_)
    ));
}

#[test]
fn sleep_timer_countdown_fade_curve_and_one_shot_expiry() {
    assert_eq!(SLEEP_TIMER_FADE_MS, 5_000);
    assert_eq!(SLEEP_TIMER_PRESET_MINUTES, [15, 30, 45, 60, 90]);

    let t0 = Instant::now();
    let mut timer = SleepTimer::new();

    assert_eq!(timer.mode(), SleepTimerMode::Off);
    assert!(!timer.is_active());
    assert_eq!(timer.remaining(t0), None);
    assert_eq!(timer.format_remaining(t0), None);
    assert!((timer.fade_volume_multiplier(t0) - 1.0).abs() < f32::EPSILON);
    assert_eq!(timer.tick(t0), SleepTimerEvent::None);

    // Arm a 15-minute countdown (900 seconds)
    timer.set_countdown(Duration::from_secs(15 * 60), t0);
    assert_eq!(
        timer.mode(),
        SleepTimerMode::Countdown { duration_secs: 900 }
    );
    assert!(timer.is_active());

    // After 8 seconds: 14:52 remaining, full volume (1.0)
    let t_8s = t0 + Duration::from_secs(8);
    assert_eq!(timer.remaining(t_8s), Some(Duration::from_secs(892)));
    assert_eq!(timer.format_remaining(t_8s).as_deref(), Some("14:52"));
    assert!((timer.fade_volume_multiplier(t_8s) - 1.0).abs() < f32::EPSILON);
    assert_eq!(timer.tick(t_8s), SleepTimerEvent::None);

    // At exactly 5 seconds remaining: still 1.0
    let t_fade_start = t0 + Duration::from_secs(895);
    assert!((timer.fade_volume_multiplier(t_fade_start) - 1.0).abs() < 1e-6);

    // Verify smooth, strictly decreasing fade-out curve across the final 5 seconds
    let t_4s_left = t0 + Duration::from_secs(896);
    let t_2_5s_left = t0 + Duration::from_millis(897_500);
    let t_1s_left = t0 + Duration::from_secs(899);
    let t_end = t0 + Duration::from_secs(900);

    let v_4s = timer.fade_volume_multiplier(t_4s_left);
    let v_mid = timer.fade_volume_multiplier(t_2_5s_left);
    let v_1s = timer.fade_volume_multiplier(t_1s_left);
    let v_end = timer.fade_volume_multiplier(t_end);

    assert!(v_4s < 1.0 && v_4s > v_mid, "v_4s={v_4s}, v_mid={v_mid}");
    assert!((v_mid - 0.5).abs() < 1e-5, "midpoint should be 0.5, got {v_mid}");
    assert!(v_mid > v_1s && v_1s > 0.0, "v_mid={v_mid}, v_1s={v_1s}");
    assert!((v_end - 0.0).abs() < f32::EPSILON, "v_end={v_end}");

    // Tick just before expiry -> None
    assert_eq!(timer.tick(t_1s_left), SleepTimerEvent::None);

    // Tick at expiry -> PauseNow once, then resets to Off
    assert_eq!(timer.tick(t_end), SleepTimerEvent::PauseNow);
    assert_eq!(timer.mode(), SleepTimerMode::Off);
    assert!(!timer.is_active());

    // Subsequent ticks must not re-fire PauseNow
    assert_eq!(
        timer.tick(t_end + Duration::from_secs(1)),
        SleepTimerEvent::None
    );
}

#[test]
fn sleep_timer_end_of_file_and_cancel() {
    let t0 = Instant::now();
    let mut timer = SleepTimer::new();

    // 90-minute formatting check
    timer.set_countdown(Duration::from_secs(90 * 60), t0);
    assert_eq!(timer.format_remaining(t0).as_deref(), Some("1:30:00"));
    // on_eof does not fire during Countdown mode
    assert_eq!(timer.on_eof(), SleepTimerEvent::None);

    // Cancel returns to Off
    timer.cancel();
    assert_eq!(timer.mode(), SleepTimerMode::Off);
    assert!(!timer.is_active());

    // EndOfFile mode
    timer.set_end_of_file();
    assert_eq!(timer.mode(), SleepTimerMode::EndOfFile);
    assert!(timer.is_active());
    assert_eq!(timer.remaining(t0), None);
    assert_eq!(timer.format_remaining(t0).as_deref(), Some("End of file"));
    assert!((timer.fade_volume_multiplier(t0) - 1.0).abs() < f32::EPSILON);
    assert_eq!(timer.tick(t0 + Duration::from_secs(3600)), SleepTimerEvent::None);

    // on_eof fires PauseNow once and resets to Off
    assert_eq!(timer.on_eof(), SleepTimerEvent::PauseNow);
    assert_eq!(timer.mode(), SleepTimerMode::Off);
    assert!(!timer.is_active());
    assert_eq!(timer.on_eof(), SleepTimerEvent::None);
}
