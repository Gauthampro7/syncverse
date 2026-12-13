//! Wave 2 core runtime upgrade verification suite.
//!
//! Covers all 9 `syncverse-core` Wave 2 upgrades:
//! 1. 8-frame SPSC video ring (`VIDEO_RING_CAPACITY == 8`).
//! 2. `PLAYBACK_STATE_SEEKING` (`2`) during seek and `PLAYBACK_STATE_BUFFERING` (`3`) on starvation.
//! 3. `DisconnectParty` emits `RoomMembersUpdated` with `is_host: false`.
//! 4. Fast forward frame-step (`PresentNextDecoded`) without flushing or re-seeking.
//! 5. Interruptible seek preroll preserving non-seek commands across rapid scrub storms.
//! 6. WSOLA pitch-preserving time-stretcher activation boundary vs. +/-4% PLL linear resampling.
//! 7. Persistent `ChatStore` (`syncplay_chat.bin`) + `InvertedIndexFts` `/search` + `/vote` deduplication + history reload.
//! 8. Background `mpsc` disk I/O worker for `ResumeStore::save` (coalescing + flush-on-drop).
//! 9. Single demuxer open, real `bit_depth`/`pixel_format` from `TrackInfo`, and single `AudioWorkerCommand::Reset` on `OpenFile`.

#![deny(warnings)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use syncverse_chat::ChatStore;
use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_common::userdata::{FileKey, ResumeStore, UserDirs};
use syncverse_core::playback_runtime::{
    resolve_snapshot_playback_state, run_playback_worker_with_dirs, should_use_wsola,
    AudioWorkerCommand, VIDEO_RING_CAPACITY,
};
use syncverse_core::resume::{FileMemory, ResumePolicy, ResumeTracker};
use syncverse_ui::{
    PlayerCommand, TripleBufferSnapshotExchange, UiEvent, PLAYBACK_STATE_BUFFERING,
    PLAYBACK_STATE_PAUSED, PLAYBACK_STATE_PLAYING, PLAYBACK_STATE_SEEKING,
};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("{}_{}_{}", prefix, std::process::id(), nanos));
        let _ = std::fs::create_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn record_text(r: &syncverse_chat::ChatRecord) -> String {
    String::from_utf8_lossy(&r.payload).into_owned()
}

fn has_ffmpeg_cli() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn generate_h264_clip(path: &Path, pix_fmt: &str, duration_secs: u32, fps: u32) -> bool {
    if !has_ffmpeg_cli() {
        return false;
    }
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc=size=160x120:rate={fps}:duration={duration_secs}"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=440:sample_rate=48000:duration={duration_secs}"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "48",
            "-pix_fmt",
            pix_fmt,
            "-c:a",
            "aac",
        ])
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    matches!(status, Ok(s) if s.success()) && path.exists()
}

fn wait_for_event<F>(rx: &Receiver<UiEvent>, timeout: Duration, mut pred: F) -> Option<UiEvent>
where
    F: FnMut(&UiEvent) -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(20)) {
            if pred(&ev) {
                return Some(ev);
            }
        }
    }
    None
}

#[test]
fn task1_video_ring_capacity_is_8_frames() {
    assert_eq!(VIDEO_RING_CAPACITY, 8);
    let ring = SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new();
    for i in 0..8u64 {
        let frame = VideoFrameRGBA::new(16, 16, i * 40);
        assert!(ring.try_push(frame).is_ok(), "push {i} must succeed");
    }
    let extra = VideoFrameRGBA::new(16, 16, 320);
    assert!(ring.try_push(extra).is_err(), "9th push must fail when ring is full");
}

#[test]
fn task2_and_task6_state_and_wsola_helpers() {
    assert_eq!(
        resolve_snapshot_playback_state(PlaybackState::Seeking, false),
        PLAYBACK_STATE_SEEKING
    );
    assert_eq!(
        resolve_snapshot_playback_state(PlaybackState::Playing, true),
        PLAYBACK_STATE_BUFFERING
    );
    assert_eq!(
        resolve_snapshot_playback_state(PlaybackState::Playing, false),
        PLAYBACK_STATE_PLAYING
    );
    assert_eq!(
        resolve_snapshot_playback_state(PlaybackState::Paused, true),
        PLAYBACK_STATE_PAUSED
    );

    // Subtle +/-4% PLL steering stays on low-latency linear resampling
    assert!(!should_use_wsola(0.96));
    assert!(!should_use_wsola(1.0));
    assert!(!should_use_wsola(1.04));
    // User speed selections engage pitch-preserving WSOLA
    assert!(should_use_wsola(0.5));
    assert!(should_use_wsola(1.25));
    assert!(should_use_wsola(1.5));
    assert!(should_use_wsola(2.0));
}

#[test]
fn task3_disconnect_party_emits_is_host_false() {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let running = Arc::new(AtomicBool::new(true));

    let handle = {
        let ex = Arc::clone(&exchange);
        let ring = Arc::clone(&video_ring);
        let clk = Arc::clone(&clock);
        let run = Arc::clone(&running);
        thread::spawn(move || {
            run_playback_worker_with_dirs(cmd_rx, audio_tx, event_tx, ex, ring, clk, run, None);
        })
    };

    cmd_tx
        .send(PlayerCommand::HostParty {
            port: 0,
            room: "wave2-room".to_string(),
            username: "HostAlice".to_string(),
            password: None,
            enable_upnp: false,
        })
        .unwrap();

    let hosted = wait_for_event(&event_rx, Duration::from_secs(2), |ev| {
        matches!(ev, UiEvent::RoomMembersUpdated(m) if m.iter().any(|u| u.is_local && u.is_host))
    });
    assert!(hosted.is_some(), "Expected RoomMembersUpdated with is_host: true after HostParty");

    cmd_tx.send(PlayerCommand::DisconnectParty).unwrap();

    let disconnected = wait_for_event(&event_rx, Duration::from_secs(2), |ev| {
        matches!(ev, UiEvent::RoomMembersUpdated(m) if m.len() == 1 && m[0].is_local && !m[0].is_host)
    });
    assert!(
        disconnected.is_some(),
        "DisconnectParty MUST emit RoomMembersUpdated with is_host: false so sidebar exits Host mode"
    );

    running.store(false, Ordering::Relaxed);
    let _ = cmd_tx.send(PlayerCommand::Stop);
    let _ = handle.join();
}

#[test]
fn task7_chat_store_persistence_fts_search_vote_and_history_reload() {
    let tmp = TempDirGuard::new("syncverse_w2_chat");
    let dirs = UserDirs::under(&tmp.0);

    // Session 1: send messages, create /poll, cast /vote (with dedup + change), run /search
    {
        let exchange = Arc::new(TripleBufferSnapshotExchange::new());
        let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
        let clock = Arc::new(MasterClock::new(12_000.0, 1.0, PlaybackState::Paused));
        let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
        let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
        let (event_tx, event_rx) = channel::<UiEvent>();
        let running = Arc::new(AtomicBool::new(true));

        let worker_dirs = dirs.clone();
        let handle = {
            let ex = Arc::clone(&exchange);
            let ring = Arc::clone(&video_ring);
            let clk = Arc::clone(&clock);
            let run = Arc::clone(&running);
            thread::spawn(move || {
                run_playback_worker_with_dirs(
                    cmd_rx,
                    audio_tx,
                    event_tx,
                    ex,
                    ring,
                    clk,
                    run,
                    Some(worker_dirs),
                );
            })
        };

        cmd_tx
            .send(PlayerCommand::SendChatMessage(
                "Fedora native sync 电影 #syncverse".to_string(),
            ))
            .unwrap();
        let echoed = wait_for_event(&event_rx, Duration::from_secs(2), |ev| {
            matches!(ev, UiEvent::NewChatRecord(r) if record_text(r).contains("电影"))
        });
        assert!(echoed.is_some(), "Expected sent chat message event");

        // Create a poll
        cmd_tx
            .send(PlayerCommand::ExecuteSlashCommand(
                "/poll Watch next? | Interstellar | Arrival".to_string(),
            ))
            .unwrap();
        let poll_tally = wait_for_event(&event_rx, Duration::from_secs(2), |ev| {
            matches!(ev, UiEvent::NewChatRecord(r) if record_text(r).contains("Poll: Watch next?"))
        });
        assert!(poll_tally.is_some(), "Expected poll creation tally");

        // Vote for option 2
        cmd_tx
            .send(PlayerCommand::ExecuteSlashCommand("/vote 2".to_string()))
            .unwrap();
        let vote1 = wait_for_event(&event_rx, Duration::from_secs(2), |ev| {
            matches!(ev, UiEvent::NewChatRecord(r) if record_text(r).contains("2. Arrival (1)"))
        });
        assert!(vote1.is_some(), "Expected /vote 2 to increment Arrival to 1");

        // Re-vote for option 2 -> deduplicated (still 1, not 2)
        cmd_tx
            .send(PlayerCommand::ExecuteSlashCommand("/vote 2".to_string()))
            .unwrap();
        let vote_dup = wait_for_event(&event_rx, Duration::from_secs(2), |ev| {
            matches!(ev, UiEvent::NewChatRecord(r) if record_text(r).contains("2. Arrival (1)") && record_text(r).contains("[1 total]"))
        });
        assert!(vote_dup.is_some(), "Duplicate /vote 2 must remain 1 total");

        // Change vote to option 1 -> transfers cleanly
        cmd_tx
            .send(PlayerCommand::ExecuteSlashCommand("/vote 1".to_string()))
            .unwrap();
        let vote_move = wait_for_event(&event_rx, Duration::from_secs(2), |ev| {
            matches!(ev, UiEvent::NewChatRecord(r) if record_text(r).contains("1. Interstellar (1)") && record_text(r).contains("2. Arrival (0)"))
        });
        assert!(vote_move.is_some(), "Changing vote to /vote 1 must transfer vote");

        // Full-text CJK search via ChatStore InvertedIndexFts
        cmd_tx
            .send(PlayerCommand::ExecuteSlashCommand("/search 电影".to_string()))
            .unwrap();
        let search_hit = wait_for_event(&event_rx, Duration::from_secs(2), |ev| {
            matches!(ev, UiEvent::NewChatRecord(r) if record_text(r).contains("Found 1 match") && record_text(r).contains("Fedora native sync"))
        });
        assert!(search_hit.is_some(), "Expected /search CJK FTS match");

        running.store(false, Ordering::Relaxed);
        let _ = cmd_tx.send(PlayerCommand::Stop);
        let _ = handle.join();
    }

    // Verify syncplay_chat.bin exists on disk and recovers cleanly via ChatStore::open
    let chat_bin = dirs.state.join("syncplay_chat.bin");
    assert!(chat_bin.exists(), "syncplay_chat.bin must be persisted in state dir");
    let reopened = ChatStore::open(&chat_bin).expect("reopen syncplay_chat.bin");
    assert!(!reopened.search("电影").is_empty(), "FTS must recover persisted CJK records");

    // Session 2: new worker pointing at same UserDirs replays recent chat history on startup
    {
        let exchange = Arc::new(TripleBufferSnapshotExchange::new());
        let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
        let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
        let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
        let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
        let (event_tx, event_rx) = channel::<UiEvent>();
        let running = Arc::new(AtomicBool::new(true));

        let worker_dirs = dirs.clone();
        let handle = {
            let ex = Arc::clone(&exchange);
            let ring = Arc::clone(&video_ring);
            let clk = Arc::clone(&clock);
            let run = Arc::clone(&running);
            thread::spawn(move || {
                run_playback_worker_with_dirs(
                    cmd_rx,
                    audio_tx,
                    event_tx,
                    ex,
                    ring,
                    clk,
                    run,
                    Some(worker_dirs),
                );
            })
        };

        let restored = wait_for_event(&event_rx, Duration::from_secs(2), |ev| {
            matches!(ev, UiEvent::NewChatRecord(r) if record_text(r).contains("Fedora native sync"))
        });
        assert!(restored.is_some(), "New desktop runtime session must restore recent persisted chat history");

        running.store(false, Ordering::Relaxed);
        let _ = cmd_tx.send(PlayerCommand::Stop);
        let _ = handle.join();
    }
}

#[test]
fn task8_resume_tracker_background_io_coalesces_and_flushes_on_drop() {
    let tmp = TempDirGuard::new("syncverse_w2_resume_io");
    let path = tmp.0.join("resume.tsv");
    let key = FileKey {
        size: 123_456,
        head_crc: 0xAABB_CCDD,
        tail_crc: 0x1122_3344,
    };
    let mem = FileMemory {
        audio: 1,
        sub: 0,
        audio_delay_ms: 50,
        sub_delay_ms: -25,
        aspect: "16:9".to_string(),
    };

    {
        let mut tracker = ResumeTracker::load(Some(&path), ResumePolicy::Ask);
        tracker.on_open(key, 600_000, false, 0);
        // Burst 20 forced saves back-to-back without stalling caller
        for i in 1..=20u64 {
            tracker.on_pause(30_000 + i * 1_000, &mem, i * 10);
        }
        tracker.flush_pending_io();
        assert!(tracker.take_error().is_none());
        // Final save before drop
        tracker.on_stop(120_000, &mem, false, 1_000);
    }

    // Immediately after Drop, background worker has joined and persisted final position
    let loaded = ResumeStore::load(&path);
    let entry = loaded.get(&key).expect("entry must be flushed durably on drop");
    assert_eq!(entry.pos_ms, 120_000);
    assert_eq!(entry.audio, 1);
    assert_eq!(entry.aspect, "16:9");
}

#[test]
fn task4_task5_task9_fast_frame_step_real_metadata_and_single_audio_reset() {
    let tmp = TempDirGuard::new("syncverse_w2_media");
    let clip_10bit = tmp.0.join("sample_10bit.mp4");
    if !generate_h264_clip(&clip_10bit, "yuv420p10le", 3, 24) {
        eprintln!("[SKIP] ffmpeg CLI with libx264 10-bit not available");
        return;
    }

    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let running = Arc::new(AtomicBool::new(true));

    let handle = {
        let ex = Arc::clone(&exchange);
        let ring = Arc::clone(&video_ring);
        let clk = Arc::clone(&clock);
        let run = Arc::clone(&running);
        thread::spawn(move || {
            run_playback_worker_with_dirs(cmd_rx, audio_tx, event_tx, ex, ring, clk, run, None);
        })
    };

    // Drain initial volume/mute setup commands
    thread::sleep(Duration::from_millis(30));
    while audio_rx.try_recv().is_ok() {}

    cmd_tx
        .send(PlayerCommand::OpenFile(clip_10bit))
        .unwrap();

    // Task 9: Verify real bit_depth (10) and pixel_format (yuv420p10le) from TrackInfo
    let meta_ev = wait_for_event(&event_rx, Duration::from_secs(3), |ev| {
        matches!(ev, UiEvent::VideoMetadataDiscovered(_))
    });
    match meta_ev {
        Some(UiEvent::VideoMetadataDiscovered(meta)) => {
            assert_eq!(
                meta.bit_depth,
                Some(10),
                "Expected real 10-bit depth from TrackInfo, not hardcoded 8"
            );
            assert_eq!(
                meta.pixel_format.as_deref(),
                Some("yuv420p10le"),
                "Expected real pixel_format from TrackInfo, not hardcoded yuv420p"
            );
        }
        other => panic!("Expected VideoMetadataDiscovered, got {other:?}"),
    }

    // Task 9: Verify OpenFile emits ONLY ONE AudioWorkerCommand::Reset (not 2)
    thread::sleep(Duration::from_millis(50));
    let mut reset_count = 0usize;
    while let Ok(acmd) = audio_rx.try_recv() {
        if matches!(acmd, AudioWorkerCommand::Reset) {
            reset_count += 1;
        }
    }
    assert_eq!(
        reset_count, 1,
        "OpenFile must send exactly 1 AudioWorkerCommand::Reset (got {reset_count})"
    );

    // Pause and seek to 500ms so decoder is aligned right at 500ms
    cmd_tx.send(PlayerCommand::TogglePause).unwrap();
    cmd_tx.send(PlayerCommand::Seek(500)).unwrap();
    thread::sleep(Duration::from_millis(150));
    while video_ring.try_pop().is_some() {}
    while event_rx.try_recv().is_ok() {}

    // Task 4: Fast forward frame-step (PresentNextDecoded) advances monotonically without re-seeking
    let mut prev_pts = clock.current_pts(Instant::now()).max(0.0) as u64;
    for step_idx in 0..4 {
        let t0 = Instant::now();
        cmd_tx
            .send(PlayerCommand::StepFrame { forward: true })
            .unwrap();
        let stepped = wait_for_event(&event_rx, Duration::from_secs(1), |ev| {
            matches!(ev, UiEvent::HudNotification { text, .. } if text.starts_with("Frame @ "))
        });
        let elapsed = t0.elapsed();
        assert!(stepped.is_some(), "Expected Frame @ HUD notification on step {step_idx}");
        let new_pts = clock.current_pts(Instant::now()).max(0.0) as u64;
        assert!(
            new_pts > prev_pts,
            "Forward step {step_idx} must advance PTS monotonically ({new_pts} > {prev_pts})"
        );
        assert!(
            new_pts - prev_pts <= 100,
            "Forward step {step_idx} jumped by {}ms (expected ~41ms single frame)",
            new_pts - prev_pts
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "Forward frame-step {step_idx} took {elapsed:?}, expected fast decode path"
        );
        while video_ring.try_pop().is_some() {}
        prev_pts = new_pts;
    }

    // Task 5: Rapid seek storm with interleaved SetVolume preserves non-seek command and lands on final target
    for target in [200u64, 1800, 400, 2200, 1000] {
        cmd_tx.send(PlayerCommand::Seek(target)).unwrap();
    }
    cmd_tx.send(PlayerCommand::SetVolume(0.65)).unwrap();
    let vol_hud = wait_for_event(&event_rx, Duration::from_secs(2), |ev| {
        matches!(ev, UiEvent::HudNotification { text, .. } if text.contains("65%"))
    });
    assert!(vol_hud.is_some(), "Non-seek command interleaved with seek storm must not be lost");
    let final_pts = clock.current_pts(Instant::now()).max(0.0) as u64;
    assert!(
        (900..=1200).contains(&final_pts),
        "Rapid seek storm must settle near final target 1000ms (got {final_pts}ms)"
    );

    running.store(false, Ordering::Relaxed);
    let _ = cmd_tx.send(PlayerCommand::Stop);
    let _ = handle.join();
}
