//! Syncverse v2.1.0 Wave-2 Integration & Regression Verification Suite.
//!
//! Covers all Wave-2 wired features and bug fixes:
//! - `[P0-2]` Audio worker true DAC playout error: negative `SetAudioDelay(-200)` convergence
//!   + `speed = 4.0` 80ms wall-clock buffering.
//! - `[P1-1]` Counting-allocator verification confirming 0 reallocations in `resampled_buf`
//!   across 200 chunks at `0.96x` (PLL linear resampling) and `0.5x` (WSOLA slow-motion).
//! - `[P0-3]` Forward frame-step (`StepFrame { forward: true }`) + resume embedded audio
//!   re-alignment (`|audio_pts - landed_pts| <= 40ms`).
//! - `[P0-8]` Per-track 32 MiB RGBA bitmap subtitle cap (200x1 MiB inserts) + simultaneous
//!   multi-rect `current_active_bitmap_subtitles`.
//! - `[P1-7 & P1-9]` Minimized idle repaint backoff (`>= 1s`) + `SpeedUp`/`SpeedDown`/`SpeedReset`
//!   syncing `controls_state.video_dialog.speed`.
//! - `[P1-11]` `syncverse probe --timeout 1` against a stalled local TCP listener exits in ~1-3s.
//! - `[U6]` `syncverse completions bash|zsh|fish|powershell` CLI exit 0 & subcommands present.
//! - `[U2]` Gapless solo EOF transition (`UiEvent::GaplessTrackTransitioned`, 0 `flush()` calls
//!   across matching-format track swap).

#![deny(warnings)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::audio::{LinearResampler, WsolaTimeStretcher};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_common::userdata::UserDirs;
use syncverse_core::audio_sink::{AudioSink, AudioSinkError};
use syncverse_core::playback_runtime::{
    audio_formats_match_for_gapless, run_audio_sink_worker_with_sink,
    run_playback_worker_with_dirs, AudioWorkerCommand, VIDEO_RING_CAPACITY,
};
use syncverse_ui::egui::{self, Event, Key, Modifiers, RawInput, Rect, ViewportId, ViewportInfo};
use syncverse_ui::event::{SubtitleBitmapCue, TrackSubtitleEvent, UiEvent};
use syncverse_ui::gui::app::SyncverseApp;
use syncverse_ui::{
    PlayerCommand, PlayerUiSnapshot, TripleBufferSnapshotExchange, PLAYBACK_STATE_PAUSED,
    PLAYBACK_STATE_PLAYING,
};

// ============================================================================
// Thread-Local Counting Global Allocator (for P1-1 0-realloc proof)
// ============================================================================

struct CountingAlloc;

thread_local! {
    static TLS_COUNTING: Cell<bool> = const { Cell::new(false) };
    static TLS_ALLOC_COUNT: Cell<usize> = const { Cell::new(0) };
    static TLS_ALLOC_BYTES: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: Delegates directly to `std::alloc::System` and updates only `const`-initialized
// thread-local `Cell<usize>` counters (never allocates inside `alloc`/`dealloc`/`realloc`).
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = TLS_COUNTING.try_with(|active| {
            if active.get() {
                let _ = TLS_ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
                let _ = TLS_ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(layout.size())));
            }
        });
        // SAFETY: Forwards unchanged `layout` to `System::alloc`.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwards unchanged `ptr` and `layout` to `System::dealloc`.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let _ = TLS_COUNTING.try_with(|active| {
            if active.get() {
                let _ = TLS_ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
                let _ = TLS_ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(layout.size())));
            }
        });
        // SAFETY: Forwards unchanged `layout` to `System::alloc_zeroed`.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = TLS_COUNTING.try_with(|active| {
            if active.get() {
                let _ = TLS_ALLOC_COUNT.try_with(|c| c.set(c.get().saturating_add(1)));
                let _ = TLS_ALLOC_BYTES.try_with(|b| b.set(b.get().saturating_add(new_size)));
            }
        });
        // SAFETY: Forwards unchanged `ptr`, `layout`, and `new_size` to `System::realloc`.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

fn measure_thread_allocs<R>(f: impl FnOnce() -> R) -> (R, usize, usize) {
    TLS_ALLOC_COUNT.with(|c| c.set(0));
    TLS_ALLOC_BYTES.with(|b| b.set(0));
    TLS_COUNTING.with(|a| a.set(true));
    let res = f();
    TLS_COUNTING.with(|a| a.set(false));
    (
        res,
        TLS_ALLOC_COUNT.with(Cell::get),
        TLS_ALLOC_BYTES.with(Cell::get),
    )
}

// ============================================================================
// Shared Instrumented Mock Audio Sink
// ============================================================================

struct MockSinkState {
    sample_rate: u32,
    channels: u16,
    flush_count: AtomicUsize,
    chunks_written: AtomicUsize,
    samples_written: AtomicUsize,
    queued_ms_override: AtomicU64,
    track_wall_queued_ms: AtomicBool,
    recorded_chunks: Mutex<Vec<Vec<f32>>>,
}

impl MockSinkState {
    fn new(sample_rate: u32, channels: u16, track_wall_queued_ms: bool) -> Arc<Self> {
        Arc::new(Self {
            sample_rate,
            channels,
            flush_count: AtomicUsize::new(0),
            chunks_written: AtomicUsize::new(0),
            samples_written: AtomicUsize::new(0),
            queued_ms_override: AtomicU64::new(0),
            track_wall_queued_ms: AtomicBool::new(track_wall_queued_ms),
            recorded_chunks: Mutex::new(Vec::new()),
        })
    }

    fn flush_count(&self) -> usize {
        self.flush_count.load(Ordering::Acquire)
    }

    fn chunks_written(&self) -> usize {
        self.chunks_written.load(Ordering::Acquire)
    }

    fn queued_ms(&self) -> u64 {
        if self.track_wall_queued_ms.load(Ordering::Acquire) {
            let frames =
                self.samples_written.load(Ordering::Acquire) as u64 / (self.channels as u64).max(1);
            frames.saturating_mul(1000) / (self.sample_rate as u64).max(1)
        } else {
            self.queued_ms_override.load(Ordering::Acquire)
        }
    }
}

struct SharedMockSink {
    state: Arc<MockSinkState>,
}

impl AudioSink for SharedMockSink {
    fn write_samples(&mut self, samples: &[f32]) -> Result<usize, AudioSinkError> {
        self.state
            .samples_written
            .fetch_add(samples.len(), Ordering::AcqRel);
        self.state.chunks_written.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut guard) = self.state.recorded_chunks.lock() {
            guard.push(samples.to_vec());
        }
        Ok(samples.len())
    }

    fn flush(&mut self) -> Result<(), AudioSinkError> {
        self.state.flush_count.fetch_add(1, Ordering::AcqRel);
        self.state.samples_written.store(0, Ordering::Release);
        Ok(())
    }

    fn sample_rate(&self) -> u32 {
        self.state.sample_rate
    }

    fn channels(&self) -> u16 {
        self.state.channels
    }

    fn queued_ms(&self) -> u64 {
        self.state.queued_ms()
    }

    fn latency_ms(&self) -> u64 {
        self.state.queued_ms()
    }
}

// ============================================================================
// Fixture Helpers
// ============================================================================

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        static NONCE: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let n = NONCE.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "syncverse_v21_int_{prefix}_{}_{}_{}",
            std::process::id(),
            nanos,
            n
        ));
        let _ = std::fs::create_dir_all(&dir);
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn has_ffmpeg_cli() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn generate_av_clip(path: &Path, duration_secs: f32, fps: u32, freq_hz: u32) -> bool {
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
            &format!("sine=frequency={freq_hz}:sample_rate=48000:duration={duration_secs}"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-g",
            "25",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-ar",
            "48000",
            "-movflags",
            "+faststart",
        ])
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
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

// ============================================================================
// 1. [P0-2] Audio Worker Negative Delay Convergence & 4.0x Speed Buffering
// ============================================================================

#[test]
fn test_p0_2_audio_worker_negative_delay_convergence_and_4x_speed_buffering() {
    // --- Part A: SetAudioDelay(-200) drops late chunks (< -40ms) until >= -20ms with fade-in ---
    {
        let sink_state = MockSinkState::new(48_000, 2, false);
        sink_state.queued_ms_override.store(0, Ordering::Release);
        let sink = Box::new(SharedMockSink {
            state: Arc::clone(&sink_state),
        });
        let clock = Arc::new(MasterClock::new(1_000.0, 1.0, PlaybackState::Playing));
        let running = Arc::new(AtomicBool::new(true));
        let (tx, rx) = channel();
        let barrier = Arc::new(Barrier::new(2));

        let b_worker = Arc::clone(&barrier);
        let r_worker = Arc::clone(&running);
        let c_worker = Arc::clone(&clock);
        let handle = thread::spawn(move || {
            b_worker.wait();
            run_audio_sink_worker_with_sink(rx, c_worker, r_worker, sink);
        });
        barrier.wait();

        tx.send(AudioWorkerCommand::SetAudioDelay(-200)).unwrap();
        // Send 20ms chunks from pts = 1000ms to 1220ms.
        // With delay = -200ms and master_pts ~ 1000ms:
        //   pts=1000 -> effective=800 -> err = -200 (< -40 => drop)
        //   pts=1160 -> effective=960 -> err = -40 (still dropping until >= -20)
        //   pts=1180..1220 -> effective=980..1020 -> err >= -20 (converged & played!)
        for idx in 0..=11u64 {
            let pts_ms = 1_000 + idx * 20;
            // Distinct constant amplitude per chunk so we can verify early late chunks were dropped.
            let marker = 0.20 + (idx as f32) * 0.05;
            let samples = vec![marker; 1920];
            tx.send(AudioWorkerCommand::TimestampedSamples {
                pts_ms,
                samples,
                generation: 0,
            })
            .unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        while sink_state.chunks_written() == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }

        running.store(false, Ordering::Release);
        let _ = tx.send(AudioWorkerCommand::Shutdown);
        handle.join().expect("audio worker join");

        let chunks = sink_state.recorded_chunks.lock().unwrap();
        assert!(
            !chunks.is_empty(),
            "converged audio chunks must be written after negative delay drop"
        );
        assert!(
            chunks.len() < 12,
            "late chunks (< -40ms) must be dropped instead of all 12 playing (got {})",
            chunks.len()
        );
        // First sample of first written chunk must be faded in from 0.0 (needs_fade_in armed).
        assert!(
            chunks[0][0].abs() < 1e-6,
            "expected click-free fade-in starting at 0.0 after late-frame drop, got {}",
            chunks[0][0]
        );
        // Unfaded body of first written chunk must be from a converged chunk (idx >= 8, marker >= 0.60).
        let body_amp = chunks[0][400];
        assert!(
            body_amp >= 0.59,
            "first played chunk after -200ms delay should be converged (>= 0.60), got {body_amp}"
        );
    }

    // --- Part B: speed = 4.0 buffers full 80ms of wall-clock audio (320ms media time) ---
    {
        let sink_state = MockSinkState::new(48_000, 2, true);
        let sink = Box::new(SharedMockSink {
            state: Arc::clone(&sink_state),
        });
        let clock = Arc::new(MasterClock::new(0.0, 4.0, PlaybackState::Playing));
        let running = Arc::new(AtomicBool::new(true));
        let (tx, rx) = channel();
        let barrier = Arc::new(Barrier::new(2));

        let b_worker = Arc::clone(&barrier);
        let r_worker = Arc::clone(&running);
        let c_worker = Arc::clone(&clock);
        let handle = thread::spawn(move || {
            b_worker.wait();
            run_audio_sink_worker_with_sink(rx, c_worker, r_worker, sink);
        });
        barrier.wait();

        tx.send(AudioWorkerCommand::SetSpeed(4.0)).unwrap();
        // Feed 20ms media chunks covering 0..500ms media time. At 4.0x WSOLA, each 20ms media
        // chunk compresses to ~5ms wall-clock audio, so reaching 80ms wall-clock queued requires
        // accepting ~320ms+ of media time (previously stalled at 80ms media = 20ms wall-clock!).
        for idx in 0..25u64 {
            let pts_ms = idx * 20;
            let samples = vec![0.25f32; 1920];
            tx.send(AudioWorkerCommand::TimestampedSamples {
                pts_ms,
                samples,
                generation: 0,
            })
            .unwrap();
        }

        let deadline = Instant::now() + Duration::from_secs(3);
        while sink_state.queued_ms() < 75 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let observed_queued_ms = sink_state.queued_ms();

        running.store(false, Ordering::Release);
        let _ = tx.send(AudioWorkerCommand::Shutdown);
        handle.join().expect("4x audio worker join");

        assert!(
            observed_queued_ms >= 75,
            "at 4.0x speed, audio worker must buffer ~80ms wall-clock audio (got {observed_queued_ms}ms)"
        );
    }
}

// ============================================================================
// 2. [P1-1] Zero Steady-State Reallocs in Audio Resampled Buffer (0.96x & 0.5x)
// ============================================================================

#[test]
fn test_p1_1_resampled_buf_zero_reallocs_across_200_chunks_at_096x_and_05x() {
    let chunk: Vec<f32> = (0..1920)
        .map(|i| ((i as f32) * 0.03).sin() * 0.4)
        .collect();
    let resampler = LinearResampler::new(48_000, 48_000, 2).expect("resampler init");
    let mut wsola = WsolaTimeStretcher::new(48_000, 2);
    // Start with a persistent high-water buffer (never swapped with `chunk`!).
    let mut resampled_buf: Vec<f32> = Vec::with_capacity(8192);

    // Warm up capacity on 2 initial chunks for both modes so high-water mark is reached.
    resampler.set_speed_ratio(0.96).expect("set_speed_ratio 0.96");
    for _ in 0..2 {
        resampler
            .resample_into(&chunk, &mut resampled_buf)
            .expect("warmup 0.96x");
    }
    wsola.set_speed(0.5);
    for _ in 0..2 {
        resampled_buf.clear();
        wsola.process(&chunk, &mut resampled_buf);
    }
    let cap_before = resampled_buf.capacity();

    // Measure 200 steady-state chunks at 0.96x PLL slowdown.
    resampler.set_speed_ratio(0.96).expect("set_speed_ratio 0.96");
    let ((), allocs_096, bytes_096) = measure_thread_allocs(|| {
        for _ in 0..200 {
            resampler
                .resample_into(&chunk, &mut resampled_buf)
                .expect("0.96x resample");
            assert!(!resampled_buf.is_empty());
        }
    });
    assert_eq!(
        allocs_096, 0,
        "0.96x steady-state resampling must perform 0 heap allocs/reallocs (got {allocs_096}, {bytes_096}B)"
    );
    assert_eq!(resampled_buf.capacity(), cap_before);

    // Measure 200 steady-state chunks at 0.5x slow-motion WSOLA.
    wsola.set_speed(0.5);
    let ((), allocs_05, bytes_05) = measure_thread_allocs(|| {
        for _ in 0..200 {
            resampled_buf.clear();
            wsola.process(&chunk, &mut resampled_buf);
        }
    });
    assert_eq!(
        allocs_05, 0,
        "0.5x steady-state WSOLA must perform 0 heap allocs/reallocs (got {allocs_05}, {bytes_05}B)"
    );
    assert_eq!(resampled_buf.capacity(), cap_before);
}

// ============================================================================
// 3. [P0-3] Forward Frame-Step + Resume Embedded Audio Re-Alignment
// ============================================================================

#[test]
fn test_p0_3_forward_frame_step_and_resume_realigns_embedded_audio() {
    let dir = TempDirGuard::new("p0_3_step_audio");
    let clip_path = dir.0.join("step_test.mp4");
    if !generate_av_clip(&clip_path, 3.0, 25, 440) {
        return;
    }

    let dirs = UserDirs::under(dir.0.join("userdata"));
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel();
    let (event_tx, event_rx) = channel();
    let (audio_tx, audio_rx) = channel();
    let running = Arc::new(AtomicBool::new(true));
    let barrier = Arc::new(Barrier::new(2));

    let b_w = Arc::clone(&barrier);
    let e_w = Arc::clone(&exchange);
    let v_w = Arc::clone(&video_ring);
    let c_w = Arc::clone(&clock);
    let r_w = Arc::clone(&running);
    let worker = thread::spawn(move || {
        b_w.wait();
        run_playback_worker_with_dirs(cmd_rx, audio_tx, event_tx, e_w, v_w, c_w, r_w, Some(dirs));
    });
    barrier.wait();

    // Open file and wait for video metadata discovery (OpenFile starts Playing).
    cmd_tx.send(PlayerCommand::OpenFile(clip_path)).unwrap();
    let discovered = wait_for_event(&event_rx, Duration::from_secs(5), |ev| {
        matches!(ev, UiEvent::VideoMetadataDiscovered(_))
    });
    assert!(
        discovered.is_some(),
        "expected VideoMetadataDiscovered after OpenFile"
    );

    // Wait for initial OpenFile startup to reach Playing, then pause & seek cleanly to 500ms
    // so steady-state decode does not race to EOF before stepping.
    let play_deadline = Instant::now() + Duration::from_secs(3);
    while !clock.is_playing() && Instant::now() < play_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    cmd_tx.send(PlayerCommand::TogglePause).unwrap();
    cmd_tx.send(PlayerCommand::Seek(500)).unwrap();
    let seek_deadline = Instant::now() + Duration::from_secs(3);
    while (clock.is_playing() || clock.current_pts(Instant::now()) < 450.0)
        && Instant::now() < seek_deadline
    {
        while video_ring.try_pop().is_some() {}
        thread::sleep(Duration::from_millis(10));
    }
    while video_ring.try_pop().is_some() {}
    while event_rx.try_recv().is_ok() {}
    assert!(!clock.is_playing(), "clock must be paused before frame-stepping");

    // Perform 4 forward frame steps (fast path: sets `embedded_audio_needs_resync = true`).
    let mut landed_pts = 0u64;
    for _ in 0..4 {
        // Drain video ring so fast path has room.
        while video_ring.try_pop().is_some() {}
        cmd_tx
            .send(PlayerCommand::StepFrame { forward: true })
            .unwrap();
        let ev = wait_for_event(&event_rx, Duration::from_secs(3), |e| {
            matches!(e, UiEvent::HudNotification { text, .. } if text.starts_with("Frame @ "))
        });
        assert!(ev.is_some(), "expected Frame @ HUD notification after forward step");
        landed_pts = clock.current_pts(Instant::now()).max(0.0) as u64;
    }
    assert!(
        landed_pts > 500,
        "forward frame stepping should advance past 500ms (got {landed_pts}ms)"
    );

    // Drain any pre-resume audio commands so we observe strictly the post-resume audio stream.
    while audio_rx.try_recv().is_ok() {}

    // Resume playback — must flush audio_decoder & run switch_audio_track_preroll at landed_pts!
    cmd_tx.send(PlayerCommand::TogglePause).unwrap();

    let mut first_audio_pts: Option<u64> = None;
    let audio_deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < audio_deadline {
        while video_ring.try_pop().is_some() {}
        match audio_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(AudioWorkerCommand::TimestampedSamples { pts_ms, .. }) => {
                first_audio_pts = Some(pts_ms);
                break;
            }
            Ok(_) => continue,
            Err(_) => continue,
        }
    }

    running.store(false, Ordering::Release);
    worker.join().expect("playback worker join");

    let audio_pts = first_audio_pts.expect("expected embedded audio samples after resume");
    let delta = audio_pts.abs_diff(landed_pts);
    assert!(
        delta <= 40,
        "resumed embedded audio pts_ms ({audio_pts}ms) must align within 40ms of landed_pts ({landed_pts}ms), delta={delta}ms"
    );
}

// ============================================================================
// 4. [P0-8] Bitmap Subtitle 32 MiB Cap & Simultaneous Multi-Rect Active Lookup
// ============================================================================

#[test]
fn test_p0_8_bitmap_subtitle_32mib_cap_and_simultaneous_multi_rect() {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 32>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, _cmd_rx) = channel();
    let (_ev_tx, ev_rx) = channel();
    let mut app = SyncverseApp::with_headless_subsystems(
        exchange,
        video_ring,
        clock,
        cmd_tx,
        ev_rx,
    );

    let now = Instant::now();
    app.apply_track_subtitle_event(
        TrackSubtitleEvent::AutoSelectTrack {
            track_index: Some(0),
        },
        now,
    );

    // Insert 200 x 1 MiB bitmap cues (512 x 512 x 4 = 1,048,576 bytes each).
    let one_mib: Arc<[u8]> = Arc::from(vec![0xAAu8; 512 * 512 * 4]);
    for i in 0..200u64 {
        app.apply_track_subtitle_event(
            TrackSubtitleEvent::BitmapCue {
                track_index: 0,
                cue: SubtitleBitmapCue {
                    start_ms: i * 1_000,
                    end_ms: i * 1_000 + 800,
                    x: 10,
                    y: 20,
                    width: 512,
                    height: 512,
                    canvas_width: 1920,
                    canvas_height: 1080,
                    rgba: Arc::clone(&one_mib),
                },
            },
            now,
        );
    }

    const CAP_32_MIB: usize = 32 * 1024 * 1024;
    let total_bytes = app.bitmap_subtitle_track_bytes(0);
    assert!(
        total_bytes <= CAP_32_MIB,
        "bitmap subtitle track RGBA bytes ({total_bytes}) exceeded 32 MiB cap ({CAP_32_MIB})"
    );
    assert!(total_bytes > 0, "most recent bitmap cues must remain retained");

    // Insert 2 simultaneous bitmap rects at the same timestamp (top & bottom Blu-ray PGS rects).
    let small_rgba: Arc<[u8]> = Arc::from(vec![255u8; 64 * 32 * 4]);
    app.apply_track_subtitle_event(
        TrackSubtitleEvent::BitmapCue {
            track_index: 0,
            cue: SubtitleBitmapCue {
                start_ms: 500_000,
                end_ms: 505_000,
                x: 100,
                y: 40,
                width: 64,
                height: 32,
                canvas_width: 1920,
                canvas_height: 1080,
                rgba: Arc::clone(&small_rgba),
            },
        },
        now,
    );
    app.apply_track_subtitle_event(
        TrackSubtitleEvent::BitmapCue {
            track_index: 0,
            cue: SubtitleBitmapCue {
                start_ms: 500_000,
                end_ms: 505_000,
                x: 100,
                y: 960,
                width: 64,
                height: 32,
                canvas_width: 1920,
                canvas_height: 1080,
                rgba: small_rgba,
            },
        },
        now,
    );

    let active = app.current_active_bitmap_subtitles(501_000);
    assert_eq!(
        active.len(),
        2,
        "expected 2 simultaneous active bitmap rects at 501_000ms, got {}",
        active.len()
    );
    assert_eq!(active[0].1.y, 40);
    assert_eq!(active[1].1.y, 960);
    assert_eq!(
        app.current_active_bitmap_subtitle(501_000).map(|(k, _)| k),
        Some(active[1].0),
        "single-cue accessor must remain backward-compatible returning last active cue"
    );
}

// ============================================================================
// 5. [P1-7 & P1-9] Minimized Idle Repaint & SpeedUp Video Dialog Sync
// ============================================================================

#[test]
fn test_p1_7_minimized_idle_repaint_and_p1_9_speed_up_dialog_sync() {
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, 32>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, _cmd_rx) = channel();
    let (_ev_tx, ev_rx) = channel();
    let mut app = SyncverseApp::with_headless_subsystems(
        Arc::clone(&exchange),
        video_ring,
        clock,
        cmd_tx,
        ev_rx,
    );

    let ctx = egui::Context::default();

    // Warm up 1 normal frame so one-time theme/style application settles before testing minimized backoff.
    exchange.publish(PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PAUSED,
        ..Default::default()
    });
    let warmup_input = RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
        ..Default::default()
    };
    let mut out_warmup = ctx.run_ui(warmup_input, |ui| {
        app.render_ui(ui);
    });
    out_warmup.textures_delta.clear();

    // --- P1-7: Minimized while idle requests repaint >= 1s (2s) ---
    let mut minimized_input = RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
        ..Default::default()
    };
    minimized_input.viewports.insert(
        ViewportId::ROOT,
        ViewportInfo {
            minimized: Some(true),
            ..Default::default()
        },
    );
    // Run 2 minimized frames so the transition from visible -> minimized settles.
    let mut out_min_first = ctx.run_ui(minimized_input.clone(), |ui| {
        app.render_ui(ui);
    });
    out_min_first.textures_delta.clear();
    let mut out_min_idle = ctx.run_ui(minimized_input.clone(), |ui| {
        app.render_ui(ui);
    });
    let idle_delay = out_min_idle
        .viewport_output
        .values()
        .next()
        .map(|v| v.repaint_delay)
        .unwrap_or(Duration::ZERO);
    out_min_idle.textures_delta.clear();
    assert!(
        idle_delay >= Duration::from_secs(1),
        "minimized idle repaint delay must be >= 1s (got {idle_delay:?})"
    );

    // --- P1-7: Minimized while actively playing stays responsive (~250ms) ---
    exchange.publish(PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PLAYING,
        ..Default::default()
    });
    let mut out_min_play = ctx.run_ui(minimized_input, |ui| {
        app.render_ui(ui);
    });
    let play_delay = out_min_play
        .viewport_output
        .values()
        .next()
        .map(|v| v.repaint_delay)
        .unwrap_or(Duration::MAX);
    out_min_play.textures_delta.clear();
    assert!(
        play_delay <= Duration::from_millis(300),
        "minimized playing repaint delay must stay responsive <= 300ms (got {play_delay:?})"
    );

    // --- P1-9: SpeedUp (']') mirrors into controls_state.video_dialog.speed ---
    exchange.publish(PlayerUiSnapshot {
        playback_state: PLAYBACK_STATE_PAUSED,
        ..Default::default()
    });
    let normal_input = RawInput {
        screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 720.0))),
        events: vec![Event::Key {
            key: Key::CloseBracket,
            physical_key: Some(Key::CloseBracket),
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
        ..Default::default()
    };
    let mut out_speed = ctx.run_ui(normal_input, |ui| {
        app.render_ui(ui);
    });
    out_speed.textures_delta.clear();

    assert!(
        (app.controls_state().speed - 1.1).abs() < 1e-4,
        "expected speed 1.1 after SpeedUp, got {}",
        app.controls_state().speed
    );
    assert!(
        (app.controls_state().video_dialog.speed - 1.1).abs() < 1e-4,
        "expected controls_state.video_dialog.speed == 1.1 after SpeedUp, got {}",
        app.controls_state().video_dialog.speed
    );
}

// ============================================================================
// 6. [P1-11] `syncverse probe --timeout 1` Against Stalled Local TCP Listener
// ============================================================================

#[test]
fn test_p1_11_probe_cli_timeout_against_stalled_tcp_listener() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stalled tcp listener");
    let port = listener.local_addr().expect("listener local addr").port();
    let stop_server = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop_server);
    let ready = Arc::new(Barrier::new(2));
    let ready_bg = Arc::clone(&ready);

    // Accept connection and intentionally hold it open without sending any HTTP response bytes.
    let server_thread = thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        ready_bg.wait();
        let mut held_streams = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => held_streams.push(stream),
                Err(_) => thread::sleep(Duration::from_millis(5)),
            }
        }
    });
    ready.wait();

    let url = format!("http://127.0.0.1:{port}/stalled_stream.mkv");
    let started = Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_syncverse"))
        .args(["probe", "--timeout", "1", &url])
        .output()
        .expect("execute syncverse probe");
    let elapsed = started.elapsed();

    stop_server.store(true, Ordering::Release);
    server_thread.join().expect("stalled server join");

    assert!(
        !output.status.success(),
        "stalled probe must exit non-zero on timeout"
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "probe --timeout 1 must abort promptly (~1-3s, not 15s), took {elapsed:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.to_ascii_lowercase().contains("timed out")
            || stderr.to_ascii_lowercase().contains("timeout")
            || stderr.to_ascii_lowercase().contains("error"),
        "expected timeout diagnostic on stderr, got: {stderr}"
    );
}

// ============================================================================
// 7. [U6] `syncverse completions <shell>` CLI Verification
// ============================================================================

#[test]
fn test_u6_completions_cli_outputs_valid_scripts_for_all_shells() {
    for (shell, expected_marker) in [
        ("bash", "_syncverse"),
        ("zsh", "#compdef syncverse"),
        ("fish", "complete -c syncverse"),
        ("powershell", "Register-ArgumentCompleter"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_syncverse"))
            .args(["completions", shell])
            .output()
            .expect("execute syncverse completions");
        assert!(
            output.status.success(),
            "syncverse completions {shell} exited with {:?}",
            output.status
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(expected_marker),
            "completions for {shell} missing expected marker '{expected_marker}'"
        );
        for subcmd in ["probe", "clip", "contact-sheet", "relay", "completions"] {
            assert!(
                stdout.contains(subcmd),
                "completions for {shell} missing subcommand '{subcmd}'"
            );
        }
    }
}

// ============================================================================
// 8. [U2] Gapless Solo Track Transition (0 Audio Sink Flushes Across Swap)
// ============================================================================

#[test]
fn test_u2_gapless_transition_zero_audio_sink_flushes_on_matching_format() {
    // Unit check for format compatibility predicate.
    assert!(audio_formats_match_for_gapless(Some((48_000, 2)), Some((48_000, 2))));
    assert!(audio_formats_match_for_gapless(None, None));
    assert!(!audio_formats_match_for_gapless(Some((48_000, 2)), Some((44_100, 2))));
    assert!(!audio_formats_match_for_gapless(Some((48_000, 2)), Some((48_000, 6))));

    let dir = TempDirGuard::new("u2_gapless");
    let track_a = dir.0.join("track_a.mp4");
    let track_b = dir.0.join("track_b.mp4");
    if !generate_av_clip(&track_a, 0.8, 25, 440) || !generate_av_clip(&track_b, 0.8, 25, 660) {
        return;
    }

    let dirs = UserDirs::under(dir.0.join("userdata"));
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let (cmd_tx, cmd_rx) = channel();
    let (event_tx, event_rx) = channel();
    let (audio_tx, audio_rx) = channel();
    let running = Arc::new(AtomicBool::new(true));

    let sink_state = MockSinkState::new(48_000, 2, false);
    let sink = Box::new(SharedMockSink {
        state: Arc::clone(&sink_state),
    });

    let barrier = Arc::new(Barrier::new(3));

    let b_audio = Arc::clone(&barrier);
    let r_audio = Arc::clone(&running);
    let c_audio = Arc::clone(&clock);
    let audio_handle = thread::spawn(move || {
        b_audio.wait();
        run_audio_sink_worker_with_sink(audio_rx, c_audio, r_audio, sink);
    });

    let b_play = Arc::clone(&barrier);
    let e_play = Arc::clone(&exchange);
    let v_play = Arc::clone(&video_ring);
    let c_play = Arc::clone(&clock);
    let r_play = Arc::clone(&running);
    let audio_tx_shutdown = audio_tx.clone();
    let play_handle = thread::spawn(move || {
        b_play.wait();
        run_playback_worker_with_dirs(cmd_rx, audio_tx, event_tx, e_play, v_play, c_play, r_play, Some(dirs));
    });

    barrier.wait();

    // Open Track A and wait for playback to start.
    cmd_tx.send(PlayerCommand::OpenFile(track_a)).unwrap();
    let opened = wait_for_event(&event_rx, Duration::from_secs(5), |ev| {
        matches!(ev, UiEvent::TracksDiscovered { .. })
    });
    assert!(opened.is_some(), "Track A must open cleanly");

    // Preload matching-format Track B while Track A plays.
    cmd_tx
        .send(PlayerCommand::PreloadNextTrack(Some(track_b.clone())))
        .unwrap();

    // Wait briefly for Track A's initial OpenFile Reset to be processed by the audio worker.
    let wait_open_flush = Instant::now() + Duration::from_secs(2);
    while sink_state.flush_count() == 0 && Instant::now() < wait_open_flush {
        while video_ring.try_pop().is_some() {}
        thread::sleep(Duration::from_millis(10));
    }
    let flushes_before_transition = sink_state.flush_count();

    // Drain video frames while Track A advances to EOF and swaps gaplessly into Track B.
    let mut transitioned_path: Option<PathBuf> = None;
    let eof_deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < eof_deadline {
        while video_ring.try_pop().is_some() {}
        if let Ok(UiEvent::GaplessTrackTransitioned { path, .. }) =
            event_rx.recv_timeout(Duration::from_millis(15))
        {
            transitioned_path = Some(path);
            break;
        }
    }

    let flushes_after_transition = sink_state.flush_count();
    let still_playing = clock.is_playing();

    running.store(false, Ordering::Release);
    let _ = audio_tx_shutdown.send(AudioWorkerCommand::Shutdown);
    play_handle.join().expect("playback worker join");
    audio_handle.join().expect("audio worker join");

    assert_eq!(
        transitioned_path.as_ref(),
        Some(&track_b),
        "expected UiEvent::GaplessTrackTransitioned to Track B at EOF"
    );
    assert_eq!(
        flushes_after_transition, flushes_before_transition,
        "gapless matching-format transition must invoke 0 audio sink flush() calls (before={flushes_before_transition}, after={flushes_after_transition})"
    );
    assert!(
        still_playing,
        "MasterClock must remain continuously Playing across gapless transition"
    );
}
