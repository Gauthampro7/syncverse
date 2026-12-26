//! Integration tests for Syncverse v1.7.0 zero-allocation 512-point radix-2 FFT
//! [`AudioSpectrumAnalyzer`]:
//! - Zero-allocation proof via a thread-local `CountingAllocator`
//! - Frequency accuracy across bass (200 Hz), mid (1 kHz), and treble (8 kHz) pure sine waves
//! - Silence output, monotonic `decay_silence()`, `reset()`, and `NaN`/`Inf` resilience
//! - Multi-rate support across 44.1 kHz, 48 kHz, and 96 kHz (plus boundary rates)

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicUsize, Ordering};

use syncverse_codecs::{
    AudioSpectrumAnalyzer, SpectrumSnapshot, SPECTRUM_BAR_COUNT, SPECTRUM_FFT_SIZE,
};

struct CountingAllocator;

/// Fast global count of active tracking scopes so non-tracked threads never touch TLS in `alloc`.
static ACTIVE_TRACKERS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static TRACKING_THIS_THREAD: Cell<bool> = const { Cell::new(false) };
    static THREAD_ALLOC_CALLS: Cell<usize> = const { Cell::new(0) };
}

#[inline]
fn record_if_tracked() {
    if ACTIVE_TRACKERS.load(Ordering::Relaxed) != 0 {
        let _ = TRACKING_THIS_THREAD.try_with(|flag| {
            if flag.get() {
                let _ = THREAD_ALLOC_CALLS.try_with(|c| c.set(c.get() + 1));
            }
        });
    }
}

// SAFETY: Delegates directly to `std::alloc::System` while counting allocation calls exclusively
// on the thread currently inside `assert_zero_allocs` (immune to parallel `#[test]` threads).
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_if_tracked();
        // SAFETY: Forwards exact layout to System allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwards exact pointer and layout to System allocator.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_if_tracked();
        // SAFETY: Forwards exact arguments to System allocator.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn assert_zero_allocs<F: FnOnce()>(label: &str, f: F) {
    // Warm up thread-local storage before enabling allocation tracking.
    THREAD_ALLOC_CALLS.with(|c| c.set(0));
    TRACKING_THIS_THREAD.with(|flag| flag.set(true));
    ACTIVE_TRACKERS.fetch_add(1, Ordering::SeqCst);
    f();
    ACTIVE_TRACKERS.fetch_sub(1, Ordering::SeqCst);
    TRACKING_THIS_THREAD.with(|flag| flag.set(false));
    let count = THREAD_ALLOC_CALLS.with(|c| c.get());
    assert_eq!(
        count, 0,
        "hot path `{label}` performed {count} heap allocation(s); expected 0"
    );
}

fn generate_interleaved_sine(
    freq_hz: f32,
    sample_rate: u32,
    frames: usize,
    channels: u16,
    amplitude: f32,
) -> Vec<f32> {
    let ch = channels as usize;
    let mut out = Vec::with_capacity(frames * ch);
    for i in 0..frames {
        let s = amplitude * (2.0 * PI * freq_hz * (i as f32) / (sample_rate as f32)).sin();
        for _ in 0..ch {
            out.push(s);
        }
    }
    out
}

fn dominant_bar(snap: &SpectrumSnapshot) -> (usize, f32) {
    snap.bars
        .iter()
        .copied()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .expect("SPECTRUM_BAR_COUNT > 0")
}

#[test]
fn test_spectrum_analyzer_zero_heap_allocations() {
    assert_eq!(SPECTRUM_FFT_SIZE, 512);
    assert_eq!(SPECTRUM_BAR_COUNT, 32);

    // Pre-allocate test stimulus outside the zero-allocation tracking window.
    let stereo_chunk = generate_interleaved_sine(1_000.0, 48_000, 512, 2, 0.8);

    assert_zero_allocs(
        "AudioSpectrumAnalyzer::new+set_sample_rate+128x_push_samples+decay+reset",
        || {
            let mut analyzer = AudioSpectrumAnalyzer::new(48_000);
            analyzer.set_sample_rate(44_100);
            analyzer.set_sample_rate(96_000);
            analyzer.set_sample_rate(48_000);

            let mut updates = 0usize;
            for _ in 0..128 {
                if analyzer.push_samples(&stereo_chunk, 2) {
                    updates += 1;
                }
                let snap = analyzer.snapshot();
                assert!(snap.rms_level.is_finite());
            }
            assert_eq!(updates, 128);

            for _ in 0..16 {
                analyzer.decay_silence();
            }
            analyzer.reset();
        },
    );
}

#[test]
fn test_spectrum_frequency_accuracy_bass_mid_treble() {
    let sr = 48_000u32;
    let frames = 4096usize; // ~85 ms -> 16 FFT hops, full ballistic convergence

    let mut analyzer = AudioSpectrumAnalyzer::new(sr);

    // 1. Bass: 200 Hz pure sine
    let bass = generate_interleaved_sine(200.0, sr, frames, 2, 0.9);
    assert!(analyzer.push_samples(&bass, 2));
    let snap_bass = analyzer.snapshot();
    let (bass_idx, bass_val) = dominant_bar(&snap_bass);
    assert!(
        bass_val > 0.6,
        "200 Hz dominant bar {bass_idx} expected > 0.6, got {bass_val}"
    );
    assert!(
        snap_bass.rms_level > 0.5 && snap_bass.rms_level <= 1.0,
        "expected valid mono RMS for 0.9 amp sine, got {}",
        snap_bass.rms_level
    );

    // 2. Mid: 1 kHz pure sine
    analyzer.reset();
    let mid = generate_interleaved_sine(1_000.0, sr, frames, 2, 0.9);
    assert!(analyzer.push_samples(&mid, 2));
    let snap_mid = analyzer.snapshot();
    let (mid_idx, mid_val) = dominant_bar(&snap_mid);
    assert!(
        mid_val > 0.6,
        "1 kHz dominant bar {mid_idx} expected > 0.6, got {mid_val}"
    );

    // 3. Treble: 8 kHz pure sine
    analyzer.reset();
    let treble = generate_interleaved_sine(8_000.0, sr, frames, 2, 0.9);
    assert!(analyzer.push_samples(&treble, 2));
    let snap_treble = analyzer.snapshot();
    let (treble_idx, treble_val) = dominant_bar(&snap_treble);
    assert!(
        treble_val > 0.6,
        "8 kHz dominant bar {treble_idx} expected > 0.6, got {treble_val}"
    );

    assert!(
        bass_idx < mid_idx && mid_idx < treble_idx,
        "expected strictly increasing dominant bars (bass < mid < treble), got bass={bass_idx}, mid={mid_idx}, treble={treble_idx}"
    );

    // Peaks must track at least the bar heights
    for (bar, peak) in snap_treble.bars.iter().zip(snap_treble.peaks.iter()) {
        assert!(
            *peak >= *bar,
            "peak ({peak}) must be >= bar ({bar})"
        );
    }
}

#[test]
fn test_spectrum_silence_decay_and_nan_resilience() {
    let sr = 48_000u32;
    let mut analyzer = AudioSpectrumAnalyzer::new(sr);

    // 1. Silence produces exact 0.0 across all bars, peaks, and RMS
    let silence = vec![0.0_f32; 4096 * 2];
    assert!(analyzer.push_samples(&silence, 2));
    let snap_silent = analyzer.snapshot();
    assert_eq!(snap_silent, SpectrumSnapshot::default());

    // 2. Excite with a 1 kHz tone, then verify decay_silence() reduces bars monotonically
    let tone = generate_interleaved_sine(1_000.0, sr, 4096, 2, 0.9);
    assert!(analyzer.push_samples(&tone, 2));
    let mut prev = analyzer.snapshot();
    let (peak_idx, initial_peak) = dominant_bar(&prev);
    assert!(initial_peak > 0.6);

    for step in 0..80 {
        analyzer.decay_silence();
        let next = analyzer.snapshot();
        for b in 0..SPECTRUM_BAR_COUNT {
            assert!(
                next.bars[b] <= prev.bars[b],
                "bar {b} increased during decay_silence step {step}: {} -> {}",
                prev.bars[b],
                next.bars[b]
            );
            assert!(
                next.peaks[b] <= prev.peaks[b],
                "peak {b} increased during decay_silence step {step}: {} -> {}",
                prev.peaks[b],
                next.peaks[b]
            );
            assert!(next.bars[b] >= 0.0 && next.bars[b] <= 1.0);
            assert!(next.peaks[b] >= next.bars[b] && next.peaks[b] <= 1.0);
        }
        assert!(next.rms_level <= prev.rms_level);
        prev = next;
    }
    assert!(
        prev.bars[peak_idx] < 0.01,
        "expected dominant bar to decay near zero, got {}",
        prev.bars[peak_idx]
    );

    // 3. NaN / +Inf / -Inf samples never produce non-finite bars, peaks, or RMS
    let mut poisoned = vec![0.0_f32; 2048 * 2];
    for (i, sample) in poisoned.iter_mut().enumerate() {
        *sample = match i % 5 {
            0 => f32::NAN,
            1 => f32::INFINITY,
            2 => f32::NEG_INFINITY,
            3 => 0.4,
            _ => -0.4,
        };
    }
    assert!(analyzer.push_samples(&poisoned, 2));
    let snap_poison = analyzer.snapshot();
    assert!(snap_poison.rms_level.is_finite() && (0.0..=1.0).contains(&snap_poison.rms_level));
    for (bar, peak) in snap_poison.bars.iter().zip(snap_poison.peaks.iter()) {
        assert!(bar.is_finite() && (0.0..=1.0).contains(bar));
        assert!(peak.is_finite() && (0.0..=1.0).contains(peak));
    }

    // 4. Reset clears all state back to default zeros
    analyzer.reset();
    assert_eq!(analyzer.snapshot(), SpectrumSnapshot::default());
}

#[test]
fn test_spectrum_multi_sample_rate_support() {
    for &sr in &[44_100u32, 48_000, 96_000] {
        let mut analyzer = AudioSpectrumAnalyzer::new(sr);
        assert_eq!(analyzer.sample_rate(), sr);

        let frames = (sr as usize) / 10; // 100 ms of audio at every sample rate
        let tone_low = generate_interleaved_sine(250.0, sr, frames, 2, 0.85);
        assert!(analyzer.push_samples(&tone_low, 2));
        let snap_low = analyzer.snapshot();
        let (low_idx, low_val) = dominant_bar(&snap_low);

        assert!(
            low_val > 0.6,
            "sr={sr} Hz: 250 Hz dominant bar {low_idx} expected > 0.6, got {low_val}"
        );
        for (bar, peak) in snap_low.bars.iter().zip(snap_low.peaks.iter()) {
            assert!(bar.is_finite() && (0.0..=1.0).contains(bar));
            assert!(peak.is_finite() && (0.0..=1.0).contains(peak));
        }

        analyzer.reset();
        let tone_high = generate_interleaved_sine(6_000.0, sr, frames, 2, 0.85);
        assert!(analyzer.push_samples(&tone_high, 2));
        let snap_high = analyzer.snapshot();
        let (high_idx, high_val) = dominant_bar(&snap_high);

        assert!(
            high_val > 0.6,
            "sr={sr} Hz: 6 kHz dominant bar {high_idx} expected > 0.6, got {high_val}"
        );
        assert!(
            low_idx < high_idx,
            "sr={sr} Hz: expected 250 Hz bar ({low_idx}) < 6 kHz bar ({high_idx})"
        );
    }

    // Also verify extreme clamped sample rates (8 kHz and 384 kHz) remain completely finite
    for &sr in &[8_000u32, 384_000] {
        let mut analyzer = AudioSpectrumAnalyzer::new(sr);
        let tone = generate_interleaved_sine(1_000.0, sr, 2048, 1, 0.8);
        assert!(analyzer.push_samples(&tone, 1));
        let snap = analyzer.snapshot();
        assert!(snap.rms_level.is_finite() && (0.0..=1.0).contains(&snap.rms_level));
        for (bar, peak) in snap.bars.iter().zip(snap.peaks.iter()) {
            assert!(bar.is_finite() && (0.0..=1.0).contains(bar));
            assert!(peak.is_finite() && (0.0..=1.0).contains(peak));
        }
    }
}
