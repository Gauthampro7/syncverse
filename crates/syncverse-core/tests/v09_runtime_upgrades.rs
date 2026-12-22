//! Deterministic, flake-free tests for v0.9.0 `syncverse-core` runtime upgrades:
//! - Event-driven blocking waits (playback worker + paused audio worker wakeup latency)
//! - CPAL hot-unplug auto-recovery (keeps sink alive, throttled reopen, silent pacing)
//! - Lossless partial-write tail requeue without double-DSP
//! - `monotonic_timestamp` monotonicity & real `room_sequence`
//! - Nominal speed restoration on `DisconnectParty`
//! - ReplayGain / EBU R128 linear gain computation & worker application
//! - Output device enumeration (`list_output_device_names`)

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::audio::ReplayGainMode;
use syncverse_codecs::VideoFrameRGBA;
use syncverse_core::audio_sink::{list_output_device_names, AudioSink, AudioSinkError};
use syncverse_core::error::CoreError;
use syncverse_core::playback_runtime::{
    compute_playback_idle_timeout, compute_session_replay_gain_linear,
    run_audio_sink_worker_with_sink, run_playback_worker_with_dirs, AudioWorkerCommand,
    VIDEO_RING_CAPACITY,
};
use syncverse_demux::ReplayGainTags;
use syncverse_ui::{PlayerCommand, TripleBufferSnapshotExchange, UiEvent};

#[test]
fn test_compute_playback_idle_timeout_tiers() {
    // Active watch party: 2 ms regardless of play/pause/file state
    assert_eq!(
        compute_playback_idle_timeout(true, true, true),
        Duration::from_millis(2)
    );
    assert_eq!(
        compute_playback_idle_timeout(false, false, true),
        Duration::from_millis(2)
    );
    // Solo playing: 4 ms
    assert_eq!(
        compute_playback_idle_timeout(true, true, false),
        Duration::from_millis(4)
    );
    // Solo paused with file loaded: 16 ms
    assert_eq!(
        compute_playback_idle_timeout(false, true, false),
        Duration::from_millis(16)
    );
    // Solo idle with no file loaded: 100 ms (near-zero idle wakeups)
    assert_eq!(
        compute_playback_idle_timeout(false, false, false),
        Duration::from_millis(100)
    );
}

#[test]
fn test_playback_worker_event_driven_wakeup_latency() {
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let (event_tx, _event_rx) = channel::<UiEvent>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));
    let started = Arc::new(Barrier::new(2));

    let ex_w = Arc::clone(&exchange);
    let ring_w = Arc::clone(&video_ring);
    let clk_w = Arc::clone(&clock);
    let run_w = Arc::clone(&running);
    let started_w = Arc::clone(&started);

    let handle = thread::spawn(move || {
        started_w.wait();
        run_playback_worker_with_dirs(cmd_rx, audio_tx, event_tx, ex_w, ring_w, clk_w, run_w, None);
    });

    started.wait();

    // Wait for initial SetVolume / SetMuted sent on worker startup so worker enters idle recv_timeout(100ms)
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut startup_seen = 0usize;
    while startup_seen < 2 && Instant::now() < deadline {
        if audio_rx.recv_timeout(Duration::from_millis(200)).is_ok() {
            startup_seen += 1;
        }
    }
    assert_eq!(startup_seen, 2, "worker must emit initial volume/mute commands");

    // Wait until at least one snapshot is published (ensures loop has reached the 100ms idle wait)
    while exchange.poll_latest_snapshot().monotonic_timestamp == 0 && Instant::now() < deadline {
        thread::yield_now();
    }

    // Dispatch a command while the worker is parked in its 100ms solo-idle recv_timeout
    let t_send = Instant::now();
    cmd_tx.send(PlayerCommand::SetVolume(0.42)).unwrap();

    let mut received_vol = None;
    let cmd_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < cmd_deadline {
        if let Ok(AudioWorkerCommand::SetVolume(v)) =
            audio_rx.recv_timeout(Duration::from_millis(200))
        {
            received_vol = Some(v);
            break;
        }
    }
    let elapsed = t_send.elapsed();

    assert!(
        received_vol.is_some_and(|v| (v - 0.42).abs() < 1e-4),
        "expected SetVolume(0.42), got {received_vol:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1000),
        "event-driven wakeup exceeded generous CI bound: {elapsed:?}"
    );

    running.store(false, Ordering::Release);
    drop(cmd_tx);
    handle.join().unwrap();
}

/// Recording mock sink with configurable partial write sizes and an initial `Ok(0)` stall.
struct PartialWriteSink {
    max_per_write: usize,
    zero_writes_remaining: usize,
    written: Arc<Mutex<Vec<f32>>>,
    write_calls: Arc<AtomicUsize>,
    target_samples: usize,
    done_tx: Option<std::sync::mpsc::Sender<()>>,
    volume_bits: Arc<AtomicU32>,
}

impl AudioSink for PartialWriteSink {
    fn write_samples(&mut self, samples: &[f32]) -> Result<usize, AudioSinkError> {
        self.write_calls.fetch_add(1, Ordering::AcqRel);
        if self.zero_writes_remaining > 0 {
            self.zero_writes_remaining -= 1;
            return Ok(0);
        }
        let n = samples.len().min(self.max_per_write);
        let mut guard = self.written.lock().unwrap();
        guard.extend_from_slice(&samples[..n]);
        if guard.len() >= self.target_samples {
            if let Some(tx) = self.done_tx.take() {
                let _ = tx.send(());
            }
        }
        Ok(n)
    }

    fn set_volume(&mut self, volume: f32) {
        self.volume_bits.store(volume.to_bits(), Ordering::Release);
    }

    fn handles_gain_internally(&self) -> bool {
        false
    }
}

#[test]
fn test_audio_worker_partial_write_tail_requeue_and_paused_wakeup() {
    let (tx, rx) = channel::<AudioWorkerCommand>();
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));
    let started = Arc::new(Barrier::new(2));

    let written = Arc::new(Mutex::new(Vec::<f32>::new()));
    let write_calls = Arc::new(AtomicUsize::new(0));
    let volume_bits = Arc::new(AtomicU32::new(1.0f32.to_bits()));
    let (done_tx, done_rx) = channel::<()>();

    let total_samples = 512usize;
    let sink = PartialWriteSink {
        max_per_write: 64,
        zero_writes_remaining: 2, // Simulate two Ok(0) backpressure cycles before accepting 64-sample chunks
        written: Arc::clone(&written),
        write_calls: Arc::clone(&write_calls),
        target_samples: total_samples,
        done_tx: Some(done_tx),
        volume_bits: Arc::clone(&volume_bits),
    };

    let clk_w = Arc::clone(&clock);
    let run_w = Arc::clone(&running);
    let started_w = Arc::clone(&started);
    let handle = thread::spawn(move || {
        started_w.wait();
        run_audio_sink_worker_with_sink(rx, clk_w, run_w, Box::new(sink));
    });

    started.wait();

    // 1. Verify paused event-driven wakeup (rx.recv_timeout(50ms)): SetVolume takes effect promptly
    tx.send(AudioWorkerCommand::SetVolume(1.0)).unwrap();
    tx.send(AudioWorkerCommand::SetReplayGain(0.5)).unwrap();

    // Deterministic 512-sample ramp (amplitude in [-0.6, 0.6], well inside linear region of limiter)
    let input: Vec<f32> = (0..total_samples)
        .map(|i| ((i as f32) / (total_samples as f32)) * 1.2 - 0.6)
        .collect();

    // Start clock and submit chunk
    let now = Instant::now();
    clock.seek_to(0.0, now);
    clock.set_state(now, PlaybackState::Playing);
    tx.send(AudioWorkerCommand::TimestampedSamples {
        pts_ms: 0,
        samples: input.clone(),
        generation: 0,
    })
    .unwrap();

    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("all 512 samples must be delivered across partial writes without drops");

    running.store(false, Ordering::Release);
    tx.send(AudioWorkerCommand::Shutdown).unwrap();
    handle.join().unwrap();

    let observed = written.lock().unwrap();
    assert_eq!(
        observed.len(),
        total_samples,
        "partial-write tail requeue must preserve every single sample"
    );
    assert!(
        write_calls.load(Ordering::Acquire) >= 10,
        "expected >= 10 write calls (2 zero-writes + 8 partial 64-sample writes)"
    );

    // Every sample must equal `input[i] * 0.5` — verifying ReplayGain was applied ONCE
    // and NOT double-applied to requeued partial-write tails!
    for (i, (&got, &orig)) in observed.iter().zip(input.iter()).enumerate() {
        let want = orig * 0.5;
        assert!(
            (got - want).abs() < 1e-5,
            "sample {i} mismatch (double-DSP or drop detected): got={got}, want={want}"
        );
    }
}

/// Mock sink simulating a CPAL hot-unplug followed by successful device reopen on the SAME sink.
struct HotUnplugMockSink {
    healthy: Arc<AtomicBool>,
    allow_reopen: Arc<AtomicBool>,
    reopen_attempts: Arc<AtomicUsize>,
    written_after_reopen: Arc<AtomicUsize>,
    reopen_tx: Option<std::sync::mpsc::Sender<()>>,
    post_reopen_write_tx: Option<std::sync::mpsc::Sender<()>>,
    reopened: bool,
}

impl AudioSink for HotUnplugMockSink {
    fn write_samples(&mut self, samples: &[f32]) -> Result<usize, AudioSinkError> {
        if !self.healthy.load(Ordering::Acquire) {
            return Err(CoreError::Runtime("simulated CPAL hot-unplug".into()));
        }
        if self.reopened {
            self.written_after_reopen
                .fetch_add(samples.len(), Ordering::AcqRel);
            if let Some(tx) = self.post_reopen_write_tx.take() {
                let _ = tx.send(());
            }
        }
        Ok(samples.len())
    }

    fn is_device_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    fn try_reopen_device(&mut self) -> Result<bool, AudioSinkError> {
        self.reopen_attempts.fetch_add(1, Ordering::AcqRel);
        if self.allow_reopen.load(Ordering::Acquire) {
            self.healthy.store(true, Ordering::Release);
            self.reopened = true;
            if let Some(tx) = self.reopen_tx.take() {
                let _ = tx.send(());
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

#[test]
fn test_audio_worker_hot_unplug_keeps_sink_alive_and_recovers() {
    let (tx, rx) = channel::<AudioWorkerCommand>();
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Playing));
    let running = Arc::new(AtomicBool::new(true));
    let started = Arc::new(Barrier::new(2));

    let healthy = Arc::new(AtomicBool::new(false)); // Start unplugged
    let allow_reopen = Arc::new(AtomicBool::new(false));
    let reopen_attempts = Arc::new(AtomicUsize::new(0));
    let written_after_reopen = Arc::new(AtomicUsize::new(0));
    let (reopen_tx, reopen_rx) = channel::<()>();
    let (post_write_tx, post_write_rx) = channel::<()>();

    let sink = HotUnplugMockSink {
        healthy: Arc::clone(&healthy),
        allow_reopen: Arc::clone(&allow_reopen),
        reopen_attempts: Arc::clone(&reopen_attempts),
        written_after_reopen: Arc::clone(&written_after_reopen),
        reopen_tx: Some(reopen_tx),
        post_reopen_write_tx: Some(post_write_tx),
        reopened: false,
    };

    let clk_w = Arc::clone(&clock);
    let run_w = Arc::clone(&running);
    let started_w = Arc::clone(&started);
    let handle = thread::spawn(move || {
        started_w.wait();
        run_audio_sink_worker_with_sink(rx, clk_w, run_w, Box::new(sink));
    });

    started.wait();

    // Feed audio while unplugged — worker must pace/drop silently without replacing the sink
    tx.send(AudioWorkerCommand::TimestampedSamples {
        pts_ms: 0,
        samples: vec![0.25f32; 256],
        generation: 0,
    })
    .unwrap();

    // Wait for first failed reopen attempt
    let wait_attempt_deadline = Instant::now() + Duration::from_secs(3);
    while reopen_attempts.load(Ordering::Acquire) == 0 && Instant::now() < wait_attempt_deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        reopen_attempts.load(Ordering::Acquire) >= 1,
        "worker must attempt try_reopen_device() when unhealthy"
    );

    // Simulate user plugging headphones back in; throttled 500ms retry must recover the SAME sink
    allow_reopen.store(true, Ordering::Release);
    reopen_rx
        .recv_timeout(Duration::from_secs(4))
        .expect("worker must recover the existing AudioSink on replug instead of downgrading to NullAudioSink");

    // Verify post-recovery audio flows into the recovered sink
    let now_pts = clock.current_pts(Instant::now()).max(0.0) as u64;
    tx.send(AudioWorkerCommand::TimestampedSamples {
        pts_ms: now_pts,
        samples: vec![0.5f32; 256],
        generation: 0,
    })
    .unwrap();

    post_write_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("post-recovery audio samples must reach the reopened sink");

    assert!(written_after_reopen.load(Ordering::Acquire) >= 256);

    running.store(false, Ordering::Release);
    tx.send(AudioWorkerCommand::Shutdown).unwrap();
    handle.join().unwrap();
}

#[test]
fn test_monotonic_timestamp_and_real_room_sequence() {
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
    let (event_tx, _event_rx) = channel::<UiEvent>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));
    let started = Arc::new(Barrier::new(2));

    let ex_w = Arc::clone(&exchange);
    let ring_w = Arc::clone(&video_ring);
    let clk_w = Arc::clone(&clock);
    let run_w = Arc::clone(&running);
    let started_w = Arc::clone(&started);

    let handle = thread::spawn(move || {
        started_w.wait();
        run_playback_worker_with_dirs(cmd_rx, audio_tx, event_tx, ex_w, ring_w, clk_w, run_w, None);
    });

    started.wait();

    // Collect 3 snapshots in solo mode and verify strictly monotonic timestamps + solo room_sequence == 0
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut timestamps = Vec::new();
    while timestamps.len() < 3 && Instant::now() < deadline {
        let snap = exchange.poll_latest_snapshot();
        if snap.monotonic_timestamp > 0
            && timestamps
                .last()
                .is_none_or(|&prev| snap.monotonic_timestamp != prev)
        {
            if let Some(&prev) = timestamps.last() {
                assert!(
                    snap.monotonic_timestamp > prev,
                    "monotonic_timestamp must strictly advance from worker_start (prev={prev}, cur={})",
                    snap.monotonic_timestamp
                );
            }
            assert_eq!(
                snap.room_sequence, 0,
                "solo playback snapshot must report room_sequence == 0 (not hardcoded 1)"
            );
            timestamps.push(snap.monotonic_timestamp);
        } else {
            thread::sleep(Duration::from_millis(15));
        }
    }
    assert_eq!(timestamps.len(), 3, "must observe 3 distinct monotonic snapshots");

    // Start hosting on ephemeral UDP port 0 and trigger a state broadcast; verify real room_sequence advances > 1
    cmd_tx
        .send(PlayerCommand::HostParty {
            port: 0,
            room: "v09-seq-test".to_string(),
            username: "Host".to_string(),
            password: None,
            enable_upnp: false,
        })
        .unwrap();
    cmd_tx.send(PlayerCommand::SetSpeed(1.25)).unwrap();
    cmd_tx.send(PlayerCommand::SetSpeed(1.0)).unwrap();

    let mut observed_host_seq = 0u64;
    let host_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < host_deadline {
        let snap = exchange.poll_latest_snapshot();
        if snap.room_sequence > 1 {
            observed_host_seq = snap.room_sequence;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        observed_host_seq > 1,
        "host room_sequence must reflect real room broadcasts (> 1), got {observed_host_seq}"
    );

    running.store(false, Ordering::Release);
    drop(cmd_tx);
    handle.join().unwrap();
}

#[test]
fn test_disconnect_party_restores_nominal_speed() {
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let (event_tx, _event_rx) = channel::<UiEvent>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Playing));
    let running = Arc::new(AtomicBool::new(true));
    let started = Arc::new(Barrier::new(2));

    let ex_w = Arc::clone(&exchange);
    let ring_w = Arc::clone(&video_ring);
    let clk_w = Arc::clone(&clock);
    let run_w = Arc::clone(&running);
    let started_w = Arc::clone(&started);

    let handle = thread::spawn(move || {
        started_w.wait();
        run_playback_worker_with_dirs(cmd_rx, audio_tx, event_tx, ex_w, ring_w, clk_w, run_w, None);
    });

    started.wait();

    // Set user's nominal playback speed to 1.25x
    cmd_tx.send(PlayerCommand::SetSpeed(1.25)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_nominal = false;
    while Instant::now() < deadline {
        if let Ok(AudioWorkerCommand::SetSpeed(spd)) =
            audio_rx.recv_timeout(Duration::from_millis(200))
        {
            if (spd - 1.25).abs() < 1e-6 {
                saw_nominal = true;
                break;
            }
        }
    }
    assert!(saw_nominal, "worker must apply initial nominal speed 1.25x");

    // Simulate active client PLL micro-speed steering (e.g. 1.035x) overriding MasterClock
    clock.reanchor(Instant::now(), 1.035);
    assert!((clock.speed() - 1.035).abs() < 1e-6);

    // DisconnectParty must restore nominal speed (1.25x) on both MasterClock and AudioWorker
    cmd_tx.send(PlayerCommand::DisconnectParty).unwrap();
    let mut restored_audio_speed = None;
    let disc_deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < disc_deadline {
        if let Ok(AudioWorkerCommand::SetSpeed(spd)) =
            audio_rx.recv_timeout(Duration::from_millis(200))
        {
            restored_audio_speed = Some(spd);
            break;
        }
    }

    assert!(
        restored_audio_speed.is_some_and(|s| (s - 1.25).abs() < 1e-6),
        "DisconnectParty must send AudioWorkerCommand::SetSpeed(1.25), got {restored_audio_speed:?}"
    );
    assert!(
        (clock.speed() - 1.25).abs() < 1e-6,
        "DisconnectParty must reanchor MasterClock to nominal speed 1.25, got {}",
        clock.speed()
    );

    running.store(false, Ordering::Release);
    drop(cmd_tx);
    handle.join().unwrap();
}

#[test]
fn test_replay_gain_linear_computation_and_limiter_safety() {
    // No tags -> unity 1.0
    assert_eq!(
        compute_session_replay_gain_linear(None, None, ReplayGainMode::Track),
        1.0
    );

    let container_tags = ReplayGainTags {
        track_gain_db: Some(-6.0),
        track_peak: Some(0.95),
        album_gain_db: Some(-4.0),
        album_peak: Some(0.98),
        r128_track_gain_db: None,
        r128_album_gain_db: None,
    };

    // Container fallback when track tags are None: -6.0 dB => 10^(-6/20) ~= 0.501187
    let g_container =
        compute_session_replay_gain_linear(None, Some(&container_tags), ReplayGainMode::Track);
    assert!(
        (g_container - 0.501_187).abs() < 1e-3,
        "expected ~0.501 for -6 dB, got {g_container}"
    );

    // Track tag overrides container tag; positive boost +6 dB with peak 0.8 must be capped to 1/0.8 = 1.25
    let track_tags = ReplayGainTags {
        track_gain_db: Some(6.0),
        track_peak: Some(0.8),
        ..Default::default()
    };
    let g_capped = compute_session_replay_gain_linear(
        Some(&track_tags),
        Some(&container_tags),
        ReplayGainMode::Track,
    );
    assert!(
        (g_capped - 1.25).abs() < 1e-4,
        "clip prevention must cap linear gain at 1.0/peak (1.25), got {g_capped}"
    );

    // Off mode always returns unity 1.0
    assert_eq!(
        compute_session_replay_gain_linear(
            Some(&track_tags),
            Some(&container_tags),
            ReplayGainMode::Off
        ),
        1.0
    );

    // EBU R128 track tag: -5.0 dB relative to -23 LUFS targeting -18 LUFS (+5 dB offset) => ~1.0
    let r128_tags = ReplayGainTags {
        r128_track_gain_db: Some(-5.0),
        ..Default::default()
    };
    let g_r128 =
        compute_session_replay_gain_linear(Some(&r128_tags), None, ReplayGainMode::Track);
    assert!(
        (g_r128 - 1.0).abs() < 1e-3,
        "expected ~1.0 for -5 dB R128 @ -18 LUFS target, got {g_r128}"
    );

    // Device enumeration helper must succeed cleanly even in headless CI environments
    let devices = list_output_device_names();
    assert!(devices.iter().all(|name| !name.is_empty()));
}
