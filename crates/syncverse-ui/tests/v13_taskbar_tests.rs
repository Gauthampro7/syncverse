//! Deterministic unit and integration tests for cross-platform taskbar progress (`v1.3.0`).

use std::time::{Duration, Instant};
use syncverse_ui::gui::{
    quantize_progress, sanitize_progress, TaskbarProgressController, TaskbarProgressSnapshot,
    TaskbarProgressState, TASKBAR_DESKTOP_ENTRY, TASKBAR_PROGRESS_INTERFACE,
    TASKBAR_PROGRESS_OBJECT_PATH, TASKBAR_PROGRESS_SCALE, TASKBAR_THROTTLE_INTERVAL,
};

#[test]
fn constants_match_freedesktop_launcher_entry_spec() {
    assert_eq!(TASKBAR_DESKTOP_ENTRY, "application://syncverse.desktop");
    assert_eq!(TASKBAR_PROGRESS_OBJECT_PATH, "/com/syncverse/Syncverse");
    assert_eq!(
        TASKBAR_PROGRESS_INTERFACE,
        "com.canonical.Unity.LauncherEntry"
    );
    assert_eq!(TASKBAR_PROGRESS_SCALE, 1000);
    assert_eq!(TASKBAR_THROTTLE_INTERVAL, Duration::from_millis(100));
}

#[test]
fn sanitize_and_quantize_handle_bounds_and_non_finite_values() {
    assert_eq!(sanitize_progress(f32::NAN), 0.0);
    assert_eq!(sanitize_progress(f32::NEG_INFINITY), 0.0);
    assert_eq!(sanitize_progress(f32::INFINITY), 1.0);
    assert_eq!(sanitize_progress(-0.25), 0.0);
    assert_eq!(sanitize_progress(1.75), 1.0);
    assert_eq!(sanitize_progress(0.42), 0.42);

    assert_eq!(quantize_progress(f32::NAN), 0);
    assert_eq!(quantize_progress(f32::NEG_INFINITY), 0);
    assert_eq!(quantize_progress(f32::INFINITY), 1000);
    assert_eq!(quantize_progress(-1.0), 0);
    assert_eq!(quantize_progress(0.0), 0);
    assert_eq!(quantize_progress(0.0004), 0);
    assert_eq!(quantize_progress(0.0006), 1);
    assert_eq!(quantize_progress(0.5), 500);
    assert_eq!(quantize_progress(0.9999), 1000);
    assert_eq!(quantize_progress(2.5), 1000);
}

#[test]
fn snapshot_normalizes_hidden_and_buffering_progress() {
    let hidden = TaskbarProgressSnapshot::new(TaskbarProgressState::Hidden, 0.75);
    assert!(!hidden.is_visible());
    assert_eq!(hidden.progress, 0.0);
    assert_eq!(hidden.permille(), 0);

    let buffering = TaskbarProgressSnapshot::new(TaskbarProgressState::Buffering, 0.45);
    assert!(buffering.is_visible());
    assert_eq!(buffering.progress, 0.0);
    assert_eq!(buffering.permille(), 0);

    let playing = TaskbarProgressSnapshot::new(TaskbarProgressState::Playing, 0.3336);
    assert!(playing.is_visible());
    assert_eq!(playing.permille(), 334);

    let paused = TaskbarProgressSnapshot::new(TaskbarProgressState::Paused, f32::NAN);
    assert!(paused.is_visible());
    assert_eq!(paused.permille(), 0);

    let error = TaskbarProgressSnapshot::new(TaskbarProgressState::Error, 1.5);
    assert!(error.is_visible());
    assert_eq!(error.permille(), 1000);
}

#[test]
fn deduplication_skips_identical_quantized_updates() {
    let mut ctrl = TaskbarProgressController::noop();
    assert!(!ctrl.has_worker());
    assert_eq!(ctrl.emitted_count(), 0);
    assert_eq!(ctrl.last_emitted(), None);

    let t0 = Instant::now();
    // Initial Playing update emits immediately.
    assert!(ctrl.update_at(TaskbarProgressState::Playing, 0.2500, t0));
    assert_eq!(ctrl.emitted_count(), 1);
    assert_eq!(
        ctrl.last_emitted(),
        Some((TaskbarProgressState::Playing, 250))
    );

    // Sub-permille jitter after throttle window is still deduplicated.
    let t1 = t0 + Duration::from_millis(250);
    assert!(!ctrl.update_at(TaskbarProgressState::Playing, 0.2504, t1));
    assert_eq!(ctrl.emitted_count(), 1);

    // Advancing past the next permille emits once.
    assert!(ctrl.update_at(TaskbarProgressState::Playing, 0.2512, t1));
    assert_eq!(ctrl.emitted_count(), 2);
    assert_eq!(
        ctrl.last_emitted(),
        Some((TaskbarProgressState::Playing, 251))
    );
}

#[test]
fn playing_updates_are_throttled_while_state_transitions_bypass_immediately() {
    let mut ctrl = TaskbarProgressController::noop();
    let t0 = Instant::now();

    assert!(ctrl.update_at(TaskbarProgressState::Playing, 0.10, t0));
    assert_eq!(ctrl.emitted_count(), 1);

    // Within 100 ms: Playing updates are throttled even when permille changes.
    assert!(!ctrl.update_at(
        TaskbarProgressState::Playing,
        0.15,
        t0 + Duration::from_millis(50)
    ));
    assert!(!ctrl.update_at(
        TaskbarProgressState::Playing,
        0.20,
        t0 + Duration::from_millis(99)
    ));
    assert_eq!(ctrl.emitted_count(), 1);

    // Exactly at 100 ms: Playing update is emitted.
    let t1 = t0 + TASKBAR_THROTTLE_INTERVAL;
    assert!(ctrl.update_at(TaskbarProgressState::Playing, 0.25, t1));
    assert_eq!(ctrl.emitted_count(), 2);

    // State transition Playing -> Paused bypasses the 100 ms throttle immediately.
    let t2 = t1 + Duration::from_millis(5);
    assert!(ctrl.update_at(TaskbarProgressState::Paused, 0.25, t2));
    assert_eq!(ctrl.emitted_count(), 3);
    assert_eq!(
        ctrl.last_emitted(),
        Some((TaskbarProgressState::Paused, 250))
    );

    // Paused -> Buffering bypasses throttle; repeated Buffering deduplicates.
    let t3 = t2 + Duration::from_millis(5);
    assert!(ctrl.update_at(TaskbarProgressState::Buffering, 0.30, t3));
    assert!(!ctrl.update_at(TaskbarProgressState::Buffering, 0.90, t3 + Duration::from_millis(1)));
    assert_eq!(ctrl.emitted_count(), 4);

    // Buffering -> Error bypasses throttle immediately.
    let t4 = t3 + Duration::from_millis(5);
    assert!(ctrl.update_at(TaskbarProgressState::Error, 0.30, t4));
    assert_eq!(ctrl.emitted_count(), 5);
    assert_eq!(ctrl.last_emitted(), Some((TaskbarProgressState::Error, 300)));

    // Error -> Hidden via clear_at bypasses throttle immediately; second clear deduplicates.
    let t5 = t4 + Duration::from_millis(5);
    assert!(ctrl.clear_at(t5));
    assert_eq!(ctrl.emitted_count(), 6);
    assert_eq!(ctrl.last_emitted(), Some((TaskbarProgressState::Hidden, 0)));
    assert!(!ctrl.clear_at(t5 + Duration::from_millis(500)));
    assert_eq!(ctrl.emitted_count(), 6);
}

#[test]
fn noop_controller_default_and_drop_are_clean() {
    let mut ctrl = TaskbarProgressController::default();
    assert!(!ctrl.has_worker());
    ctrl.update(TaskbarProgressState::Playing, 0.5);
    assert_eq!(
        ctrl.last_emitted(),
        Some((TaskbarProgressState::Playing, 500))
    );
    ctrl.clear();
    assert_eq!(ctrl.last_emitted(), Some((TaskbarProgressState::Hidden, 0)));
    drop(ctrl);
}
