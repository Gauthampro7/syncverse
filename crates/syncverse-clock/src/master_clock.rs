//! Master monotonic clock, continuous PTS re-anchoring via SeqLock, and presentation scheduling.

#![deny(unsafe_code)]

use std::sync::atomic::{fence, AtomicI64, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Operational playback state of the media player.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    /// Actively presenting media at the current speed rate.
    Playing,
    /// Playback paused at the current presentation time.
    Paused,
    /// Discontinuous hard seek in progress.
    Seeking,
    /// Pre-roll decode or network buffer fill in progress.
    Buffering,
}

impl PlaybackState {
    #[inline]
    const fn to_u8(self) -> u8 {
        match self {
            PlaybackState::Playing => 0,
            PlaybackState::Paused => 1,
            PlaybackState::Seeking => 2,
            PlaybackState::Buffering => 3,
        }
    }

    #[inline]
    const fn from_u8(val: u8) -> Self {
        match val {
            0 => PlaybackState::Playing,
            1 => PlaybackState::Paused,
            2 => PlaybackState::Seeking,
            _ => PlaybackState::Buffering,
        }
    }
}

/// Operational playback state of the clock (alias for `PlaybackState`).
pub type ClockState = PlaybackState;

/// Action to be taken by the presentation scheduler for a candidate video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationAction {
    /// Frame is early (delta > +10ms); wait for the specified duration before displaying.
    Wait(Duration),
    /// Frame is on-time (-15ms <= delta <= +10ms); submit immediately to the compositor.
    PresentNow,
    /// Frame is slightly late (-100ms < delta < -15ms); render immediately and record metric.
    PresentNowLate,
    /// Frame is severely late (delta <= -100ms); drop immediately without rendering.
    DropLateFrame,
}

/// Master Monotonic Clock providing lock-free optimistic snapshot reads via SeqLock.
///
/// Guarantees continuous $C^0$ presentation timestamp progression during rate shifts:
/// `lim_{e -> 0} |CurrentPTS(t + e) - CurrentPTS(t - e)| = 0`.
///
/// All snapshot payload fields are atomic (`AtomicU64`, `AtomicI64`, `AtomicU8`) paired with
/// explicit `Acquire`/`Release` memory fences per the Boehm SeqLock memory-model protocol,
/// ensuring zero data-race undefined behavior on weak memory models.
pub struct MasterClock {
    epoch: Instant,
    seq: AtomicUsize,
    writer_lock: Mutex<()>,
    anchor_pts_bits: AtomicU64,
    anchor_wall_ns: AtomicI64,
    speed_bits: AtomicU64,
    state: AtomicU8,
    seek_generation: AtomicU64,
    audio_latency_ns: AtomicU64,
}

impl MasterClock {
    /// Creates a new `MasterClock` anchored at the specified initial PTS and instant.
    pub fn new(initial_pts_ms: f64, initial_speed: f64, initial_state: PlaybackState) -> Self {
        let epoch = Instant::now();
        Self {
            epoch,
            seq: AtomicUsize::new(0),
            writer_lock: Mutex::new(()),
            anchor_pts_bits: AtomicU64::new(initial_pts_ms.to_bits()),
            anchor_wall_ns: AtomicI64::new(0),
            speed_bits: AtomicU64::new(initial_speed.to_bits()),
            state: AtomicU8::new(initial_state.to_u8()),
            seek_generation: AtomicU64::new(0),
            audio_latency_ns: AtomicU64::new(0),
        }
    }

    /// Converts an `Instant` into signed nanoseconds relative to `self.epoch`.
    #[inline]
    fn instant_to_rel_ns(&self, t: Instant) -> i64 {
        if t >= self.epoch {
            let ns = t.duration_since(self.epoch).as_nanos();
            ns.min(i64::MAX as u128) as i64
        } else {
            let ns = self.epoch.duration_since(t).as_nanos();
            -(ns.min(i64::MAX as u128) as i64)
        }
    }

    /// Performs a lock-free optimistic SeqLock read of the coherent clock snapshot.
    #[inline]
    fn read_snapshot(&self) -> (f64, i64, f64, PlaybackState) {
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                // Writer in progress, spin and retry
                std::hint::spin_loop();
                continue;
            }

            let anchor_pts = f64::from_bits(self.anchor_pts_bits.load(Ordering::Relaxed));
            let anchor_wall_ns = self.anchor_wall_ns.load(Ordering::Relaxed);
            let speed = f64::from_bits(self.speed_bits.load(Ordering::Relaxed));
            let state = PlaybackState::from_u8(self.state.load(Ordering::Relaxed));

            // Acquire fence pairs with writer's Release fence after storing odd `seq`,
            // preventing any payload load from being reordered past `s2`.
            fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Relaxed);
            if s1 == s2 {
                return (anchor_pts, anchor_wall_ns, speed, state);
            }
            std::hint::spin_loop();
        }
    }

    /// Computes media PTS in milliseconds from a consistent snapshot and wall instant `now`.
    #[inline]
    fn pts_from_snapshot(
        &self,
        anchor_pts: f64,
        anchor_wall_ns: i64,
        speed: f64,
        state: PlaybackState,
        now: Instant,
    ) -> f64 {
        match state {
            PlaybackState::Playing => {
                let now_ns = self.instant_to_rel_ns(now);
                let elapsed_secs = if now_ns >= anchor_wall_ns {
                    ((now_ns as i128 - anchor_wall_ns as i128) as f64) / 1_000_000_000.0
                } else {
                    0.0
                };
                anchor_pts + elapsed_secs * speed * 1000.0
            }
            _ => anchor_pts,
        }
    }

    /// Returns a consistent `(current_pts_ms, speed)` pair sampled from the same SeqLock epoch.
    #[inline]
    pub(crate) fn current_pts_and_speed(&self, now: Instant) -> (f64, f64) {
        let (anchor_pts, anchor_wall_ns, speed, state) = self.read_snapshot();
        let pts = self.pts_from_snapshot(anchor_pts, anchor_wall_ns, speed, state, now);
        (pts, speed)
    }

    /// Returns the monotonically increasing seek/epoch generation counter.
    ///
    /// Video and audio consumers compare frame generations against this epoch to
    /// discard stale pre-seek frames immediately without lock contention.
    #[inline]
    pub fn seek_generation(&self) -> u64 {
        self.seek_generation.load(Ordering::Acquire)
    }

    /// Atomically increments the seek generation epoch and returns the new value.
    #[inline]
    pub fn bump_seek_generation(&self) -> u64 {
        self.seek_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Updates the reported hardware audio output latency in milliseconds.
    ///
    /// Video presentation pacing subtracts this latency so visual frames align
    /// with when audio samples actually reach the physical output device.
    #[inline]
    pub fn set_audio_latency_ms(&self, latency_ms: u64) {
        self.audio_latency_ns
            .store(latency_ms.saturating_mul(1_000_000), Ordering::Release);
    }

    /// Returns the currently configured hardware audio output latency in milliseconds.
    #[inline]
    pub fn audio_latency_ms(&self) -> u64 {
        self.audio_latency_ns.load(Ordering::Acquire) / 1_000_000
    }

    /// Returns the current media presentation timestamp in whole milliseconds at `now`.
    #[inline]
    pub fn current_pts_ms(&self, now: Instant) -> u64 {
        self.current_pts(now).max(0.0).round() as u64
    }

    /// Returns the latency-compensated video presentation target timestamp in milliseconds at `now`.
    ///
    /// Subtracts the active hardware audio output buffer latency from `current_pts_ms(now)`
    /// so video frames wait for queued audio to drain to the speaker.
    #[inline]
    pub fn effective_video_pts_ms(&self, now: Instant) -> u64 {
        self.current_pts_ms(now)
            .saturating_sub(self.audio_latency_ms())
    }

    /// Returns the current media presentation timestamp in milliseconds at wall instant `now`.
    pub fn current_pts(&self, now: Instant) -> f64 {
        let (anchor_pts, anchor_wall_ns, speed, state) = self.read_snapshot();
        self.pts_from_snapshot(anchor_pts, anchor_wall_ns, speed, state, now)
    }

    /// Returns the current playback state of the clock.
    pub fn state(&self) -> ClockState {
        self.read_snapshot().3
    }

    /// Returns whether the clock is currently in the `PlaybackState::Playing` state.
    pub fn is_playing(&self) -> bool {
        self.state() == PlaybackState::Playing
    }

    /// Returns the current playback speed ratio.
    pub fn speed(&self) -> f64 {
        self.read_snapshot().2
    }

    /// Re-anchors the timeline to a new playback speed at wall instant `now`.
    ///
    /// Preserves mathematical $C^0$ continuity with zero discontinuous jumps.
    pub fn reanchor(&self, now: Instant, new_speed: f64) {
        let _guard = self.writer_lock.lock().unwrap_or_else(|e| e.into_inner());

        // 1. Compute exact current PTS at transition instant
        let curr_pts = self.current_pts(now);
        let now_ns = self.instant_to_rel_ns(now);

        // 2. Begin atomic SeqLock publication (odd sequence + Release fence)
        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);

        self.anchor_pts_bits
            .store(curr_pts.to_bits(), Ordering::Relaxed);
        self.anchor_wall_ns.store(now_ns, Ordering::Relaxed);
        self.speed_bits
            .store(new_speed.to_bits(), Ordering::Relaxed);

        // 3. Complete atomic publication (even sequence with Release ordering)
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// Updates playback state (e.g. Pause, Play, Seek).
    pub fn set_state(&self, now: Instant, new_state: PlaybackState) {
        let _guard = self.writer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let curr_pts = self.current_pts(now);
        let now_ns = self.instant_to_rel_ns(now);

        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);

        self.anchor_pts_bits
            .store(curr_pts.to_bits(), Ordering::Relaxed);
        self.anchor_wall_ns.store(now_ns, Ordering::Relaxed);
        self.state.store(new_state.to_u8(), Ordering::Relaxed);

        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// Hard seeks presentation to a target timestamp and increments the seek generation epoch.
    pub fn seek_to(&self, target_pts_ms: f64, now: Instant) {
        let _guard = self.writer_lock.lock().unwrap_or_else(|e| e.into_inner());
        let now_ns = self.instant_to_rel_ns(now);

        let s = self.seq.load(Ordering::Relaxed);
        self.seq.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);

        self.anchor_pts_bits
            .store(target_pts_ms.to_bits(), Ordering::Relaxed);
        self.anchor_wall_ns.store(now_ns, Ordering::Relaxed);

        self.seek_generation.fetch_add(1, Ordering::AcqRel);
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// Evaluates the presentation scheduling action for a frame with timestamp `frame_pts_ms`.
    ///
    /// Accounts for the configured hardware audio output latency (`audio_latency_ms`) so
    /// visual frame presentation tracks when audio actually emerges from the output device.
    /// Wait durations are converted from media time to wall time by dividing by `speed.max(0.05)`.
    ///
    /// Decision Window:
    /// - Early (Delta > +10ms): Wait((delta - 10ms) / speed.max(0.05))
    /// - On-Time (-15ms <= Delta <= +10ms): PresentNow
    /// - Slightly Late (-100ms < Delta < -15ms): PresentNowLate
    /// - Severely Late (Delta <= -100ms): DropLateFrame
    pub fn evaluate_presentation_timing(
        &self,
        frame_pts_ms: u64,
        now: Instant,
    ) -> PresentationAction {
        let audio_latency_ms = (self.audio_latency_ns.load(Ordering::Acquire) as f64) / 1_000_000.0;
        let (pts, speed) = self.current_pts_and_speed(now);
        let master_pts = pts - audio_latency_ms;
        let delta_ms = (frame_pts_ms as f64) - master_pts;

        if delta_ms > 10.0 {
            let effective_speed = if speed.is_finite() {
                speed.max(0.05)
            } else {
                1.0
            };
            let wait_ms = (delta_ms - 10.0).max(0.0) / effective_speed;
            PresentationAction::Wait(Duration::from_secs_f64(wait_ms / 1000.0))
        } else if delta_ms >= -15.0 {
            PresentationAction::PresentNow
        } else if delta_ms > -100.0 {
            PresentationAction::PresentNowLate
        } else {
            PresentationAction::DropLateFrame
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_master_clock_c0_continuity() {
        let clock = MasterClock::new(10000.0, 1.0, PlaybackState::Playing);
        let t0 = Instant::now();

        let pts_before = clock.current_pts(t0);
        assert!((pts_before - 10000.0).abs() < 1e-3);

        // Reanchor speed to 1.04x
        clock.reanchor(t0, 1.04);
        let pts_after = clock.current_pts(t0);
        // C0 continuity: zero discontinuous jump at t0
        assert!(
            (pts_after - pts_before).abs() < 1e-4,
            "Reanchoring must maintain C0 continuity"
        );
    }

    #[test]
    fn test_presentation_decision_window() {
        let clock = MasterClock::new(20000.0, 1.0, PlaybackState::Paused);
        let now = Instant::now();

        // Frame A: PTS = 20,050ms (Delta = +50ms -> Wait(40ms))
        match clock.evaluate_presentation_timing(20050, now) {
            PresentationAction::Wait(d) => {
                let wait_ms = d.as_secs_f64() * 1000.0;
                assert!((wait_ms - 40.0).abs() < 1e-2);
            }
            other => panic!("Expected Wait, got {:?}", other),
        }

        // Frame B: PTS = 19,995ms (Delta = -5ms -> PresentNow)
        assert_eq!(
            clock.evaluate_presentation_timing(19995, now),
            PresentationAction::PresentNow
        );

        // Frame C: PTS = 19,950ms (Delta = -50ms -> PresentNowLate)
        assert_eq!(
            clock.evaluate_presentation_timing(19950, now),
            PresentationAction::PresentNowLate
        );

        // Frame D: PTS = 19,850ms (Delta = -150ms -> DropLateFrame)
        assert_eq!(
            clock.evaluate_presentation_timing(19850, now),
            PresentationAction::DropLateFrame
        );
    }

    #[test]
    fn test_master_clock_state_and_speed_getters() {
        let clock = MasterClock::new(0.0, 1.0, PlaybackState::Paused);
        assert_eq!(clock.state(), PlaybackState::Paused);
        assert!(!clock.is_playing());
        assert!((clock.speed() - 1.0).abs() < 1e-6);

        let now = Instant::now();
        clock.set_state(now, PlaybackState::Playing);
        assert_eq!(clock.state(), PlaybackState::Playing);
        assert!(clock.is_playing());

        clock.reanchor(now, 1.04);
        assert!((clock.speed() - 1.04).abs() < 1e-6);
    }

    #[test]
    fn test_seek_generation_and_audio_latency_compensation() {
        let clock = MasterClock::new(1000.0, 1.0, PlaybackState::Paused);
        let now = Instant::now();

        assert_eq!(clock.seek_generation(), 0);
        assert_eq!(clock.audio_latency_ms(), 0);
        assert_eq!(clock.current_pts_ms(now), 1000);
        assert_eq!(clock.effective_video_pts_ms(now), 1000);

        // Explicit bump
        assert_eq!(clock.bump_seek_generation(), 1);
        assert_eq!(clock.seek_generation(), 1);

        // seek_to also increments seek_generation
        clock.seek_to(5000.0, now);
        assert_eq!(clock.seek_generation(), 2);
        assert_eq!(clock.current_pts_ms(now), 5000);

        // Set 45ms hardware audio latency -> effective video PTS lags master by 45ms
        clock.set_audio_latency_ms(45);
        assert_eq!(clock.audio_latency_ms(), 45);
        assert_eq!(clock.effective_video_pts_ms(now), 4955);

        // Frame at 5000ms is 45ms ahead of latency-compensated video clock (4955ms) -> Wait(35ms)
        match clock.evaluate_presentation_timing(5000, now) {
            PresentationAction::Wait(d) => {
                let wait_ms = d.as_secs_f64() * 1000.0;
                assert!((wait_ms - 35.0).abs() < 1e-2);
            }
            other => panic!("Expected Wait(35ms), got {:?}", other),
        }

        // Saturating sub when current_pts < audio_latency_ms
        clock.seek_to(20.0, now);
        assert_eq!(clock.effective_video_pts_ms(now), 0);
    }

    #[test]
    fn test_presentation_timing_speed_scaled_waits() {
        let now = Instant::now();

        // 2.0x speed: media delta = +50ms -> raw excess 40ms -> wall wait 20ms
        let fast_clock = MasterClock::new(1000.0, 2.0, PlaybackState::Playing);
        fast_clock.seek_to(1000.0, now);
        match fast_clock.evaluate_presentation_timing(1050, now) {
            PresentationAction::Wait(d) => {
                let wait_ms = d.as_secs_f64() * 1000.0;
                assert!((wait_ms - 20.0).abs() < 1e-2, "expected 20ms, got {wait_ms}");
            }
            other => panic!("Expected Wait(20ms) at 2.0x, got {:?}", other),
        }

        // 0.5x speed: media delta = +50ms -> raw excess 40ms -> wall wait 80ms
        fast_clock.reanchor(now, 0.5);
        match fast_clock.evaluate_presentation_timing(1050, now) {
            PresentationAction::Wait(d) => {
                let wait_ms = d.as_secs_f64() * 1000.0;
                assert!((wait_ms - 80.0).abs() < 1e-2, "expected 80ms, got {wait_ms}");
            }
            other => panic!("Expected Wait(80ms) at 0.5x, got {:?}", other),
        }

        // Near-zero speed clamps at 0.05x floor (40ms / 0.05 = 800ms) without div-by-zero panic
        fast_clock.reanchor(now, 0.0);
        match fast_clock.evaluate_presentation_timing(1050, now) {
            PresentationAction::Wait(d) => {
                let wait_ms = d.as_secs_f64() * 1000.0;
                assert!(
                    (wait_ms - 800.0).abs() < 1e-2,
                    "expected 800ms at 0.05x floor, got {wait_ms}"
                );
            }
            other => panic!("Expected Wait(800ms) at 0.05x floor, got {:?}", other),
        }
    }

    #[test]
    fn test_seqlock_concurrent_readers_and_writers() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        use std::thread;

        let clock = Arc::new(MasterClock::new(1000.0, 1.0, PlaybackState::Playing));
        let done = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();

        for _ in 0..4 {
            let c = Arc::clone(&clock);
            let d = Arc::clone(&done);
            readers.push(thread::spawn(move || {
                let mut reads = 0usize;
                while !d.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    let (pts, spd) = c.current_pts_and_speed(now);
                    assert!(pts.is_finite() && pts >= 0.0, "invalid pts: {pts}");
                    assert!(
                        spd.is_finite() && (0.25..=4.0).contains(&spd),
                        "invalid torn speed: {spd}"
                    );
                    let _ = c.evaluate_presentation_timing(pts as u64 + 40, now);
                    reads += 1;
                }
                reads
            }));
        }

        let speeds = [0.5, 0.96, 1.0, 1.04, 1.5, 2.0, 4.0];
        for i in 0..5_000usize {
            let now = Instant::now();
            clock.reanchor(now, speeds[i % speeds.len()]);
            if i % 500 == 0 {
                clock.set_state(now, PlaybackState::Paused);
                clock.set_state(now, PlaybackState::Playing);
            }
        }

        done.store(true, Ordering::Relaxed);
        for handle in readers {
            let count = handle.join().unwrap();
            assert!(count > 0);
        }
    }
}
