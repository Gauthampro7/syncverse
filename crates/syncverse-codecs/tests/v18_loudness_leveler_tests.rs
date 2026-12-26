//! Integration tests for Syncverse v1.8.0 zero-allocation ITU-R BS.1770
//! [`DynamicLoudnessLeveler`]:
//! - Zero-allocation proof via a thread-local `CountingAllocator`
//! - Bit-exact bypass when [`LoudnessTarget::Off`]
//! - Smooth quiet signal boost (`-28 LUFS` -> `-14 LUFS`) and loud signal cut (`-4 LUFS` -> `-14 LUFS`) with zero clipping
//! - Asymmetric attack/release ballistics and boost/cut clamp invariants
//! - Noise gate anti-pumping on `-65 dBFS` near-silence (both cold start and after active boost)
//! - `NaN`/`Inf` resilience, degenerate inputs, and multi-rate (`44.1 / 48 / 96 kHz`) stability

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicUsize, Ordering};

use syncverse_codecs::audio::leveler::{MAX_BOOST_DB, MAX_CUT_DB, NOISE_GATE_LUFS};
use syncverse_codecs::{
    db_to_linear, DynamicLoudnessLeveler, LoudnessTarget, MomentaryLoudnessMeter,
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

/// Generates an interleaved multi-channel 1 kHz sine wave with the requested peak amplitude.
///
/// For stereo 1 kHz sine, ITU-R BS.1770 K-weighting yields `momentary_lufs ~= 20 * log10(amp)`
/// within ~0.05 LU because the +0.68 dB K-weighting gain at 1 kHz offsets the `-0.691` constant.
fn generate_stereo_1khz_sine(sample_rate: u32, frames: usize, amplitude: f32) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let s = amplitude * (2.0 * PI * 1_000.0 * (i as f32) / (sample_rate as f32)).sin();
        out.push(s);
        out.push(s);
    }
    out
}

/// Measures steady-state momentary LUFS over the tail of an interleaved stereo signal.
fn measure_tail_lufs(sample_rate: u32, stereo: &[f32], tail_frames: usize) -> f32 {
    let mut meter = MomentaryLoudnessMeter::new(sample_rate);
    let tail_samples = (tail_frames * 2).min(stereo.len());
    let start = stereo.len() - tail_samples;
    meter.process(&stereo[start..], 2);
    meter.momentary_lufs()
}

#[test]
fn test_loudness_leveler_zero_heap_allocations() {
    assert_eq!(LoudnessTarget::default(), LoudnessTarget::Off);
    assert_eq!(LoudnessTarget::ALL.len(), 4);
    assert_eq!(LoudnessTarget::Off.target_lufs(), None);
    assert_eq!(LoudnessTarget::Web.target_lufs(), Some(-14.0));
    assert_eq!(LoudnessTarget::Cinema.target_lufs(), Some(-16.0));
    assert_eq!(LoudnessTarget::Broadcast.target_lufs(), Some(-23.0));
    for target in LoudnessTarget::ALL {
        assert!(!target.label().is_empty());
    }
    assert_eq!(NOISE_GATE_LUFS, -55.0);
    assert_eq!(MAX_BOOST_DB, 15.0);
    assert_eq!(MAX_CUT_DB, -12.0);
    assert_eq!(DynamicLoudnessLeveler::NOISE_GATE_LUFS, -55.0);
    assert_eq!(DynamicLoudnessLeveler::MAX_BOOST_DB, 15.0);
    assert_eq!(DynamicLoudnessLeveler::MAX_CUT_DB, -12.0);

    // Pre-allocate stimulus buffer outside the zero-allocation tracking scope.
    let template = generate_stereo_1khz_sine(48_000, 480, db_to_linear(-24.0));
    let mut work = template.clone();

    assert_zero_allocs(
        "DynamicLoudnessLeveler::new+set_target+set_sample_rate+128x_process+reset",
        || {
            let mut leveler = DynamicLoudnessLeveler::new(48_000, LoudnessTarget::Web);
            leveler.set_sample_rate(44_100);
            leveler.set_sample_rate(96_000);
            leveler.set_sample_rate(48_000);

            for i in 0..128 {
                work.copy_from_slice(&template);
                if i == 64 {
                    leveler.set_target(LoudnessTarget::Cinema);
                } else if i == 96 {
                    leveler.set_target(LoudnessTarget::Broadcast);
                }
                leveler.process(&mut work, 2);
                assert!(leveler.current_gain_db().is_finite());
                assert!(leveler.momentary_lufs().is_finite());
            }

            leveler.set_target(LoudnessTarget::Off);
            leveler.process(&mut work, 2);
            leveler.reset();
        },
    );
}

#[test]
fn test_off_target_bit_exact_bypass() {
    let mut leveler = DynamicLoudnessLeveler::new(48_000, LoudnessTarget::Off);
    assert_eq!(leveler.target(), LoudnessTarget::Off);
    assert_eq!(leveler.current_gain_db(), 0.0);

    // Include negative zero, subnormal, out-of-range peak, and arbitrary fractional samples
    // to prove bit-for-bit identity when bypassed.
    let original: Vec<f32> = vec![
        0.0,
        -0.0,
        1e-40,
        0.123_456_7,
        -0.987_654_3,
        1.75,
        -2.25,
        0.5,
        -0.5,
        0.999_999,
    ];
    let mut buf = original.clone();

    leveler.process(&mut buf, 2);

    assert_eq!(buf.len(), original.len());
    for (idx, (&actual, &expected)) in buf.iter().zip(original.iter()).enumerate() {
        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "Off bypass modified sample {idx}: got {actual} (0x{:08x}), expected {expected} (0x{:08x})",
            actual.to_bits(),
            expected.to_bits()
        );
    }
    assert_eq!(leveler.current_gain_db(), 0.0);
}

#[test]
fn test_quiet_signal_boost_and_loud_signal_cut() {
    let sr = 48_000u32;

    // 1. Quiet -28 LUFS stereo 1 kHz sine -> Web target (-14 LUFS)
    // Run for 5 seconds (~4.17 release time constants) in 10 ms chunks to verify smooth convergence.
    let quiet_amp = db_to_linear(-28.0);
    let mut quiet_signal = generate_stereo_1khz_sine(sr, (sr as usize) * 5, quiet_amp);
    let mut boost_leveler = DynamicLoudnessLeveler::new(sr, LoudnessTarget::Web);

    let chunk_samples = 480 * 2; // 10 ms stereo
    let mut prev_gain = boost_leveler.current_gain_db();
    for chunk in quiet_signal.chunks_mut(chunk_samples) {
        boost_leveler.process(chunk, 2);
        let g = boost_leveler.current_gain_db();
        assert!(
            (MAX_CUT_DB - 1e-5..=MAX_BOOST_DB + 1e-5).contains(&g),
            "gain {g} dB out of bounds [{MAX_CUT_DB}, {MAX_BOOST_DB}]"
        );
        // Smooth per-10ms boost step must not jump abruptly (< 0.5 dB per 10 ms)
        assert!(
            (g - prev_gain).abs() < 0.5,
            "boost gain jumped too abruptly: {prev_gain} -> {g} dB"
        );
        prev_gain = g;
    }

    let boosted_lufs = measure_tail_lufs(sr, &quiet_signal, sr as usize);
    assert!(
        (boosted_lufs - (-14.0)).abs() <= 2.0,
        "quiet -28 LUFS signal should converge within 2 dB of -14 LUFS, got {boosted_lufs:.2} LUFS (gain={:.2} dB)",
        boost_leveler.current_gain_db()
    );
    assert!(
        boost_leveler.current_gain_db() > 11.0 && boost_leveler.current_gain_db() <= MAX_BOOST_DB,
        "expected strong positive boost near +14 dB, got {:.2} dB",
        boost_leveler.current_gain_db()
    );

    // 2. Loud -4 LUFS stereo 1 kHz sine with initial +3 dBFS explosion transient -> Web (-14 LUFS)
    let loud_amp = db_to_linear(-4.0);
    let mut loud_signal = generate_stereo_1khz_sine(sr, (sr as usize) * 2, loud_amp);
    // Inject loud overshoot transient at the very start before AGC has had time to attenuate
    for s in loud_signal.iter_mut().take(400) {
        *s *= 2.2;
    }

    let mut cut_leveler = DynamicLoudnessLeveler::new(sr, LoudnessTarget::Web);
    for chunk in loud_signal.chunks_mut(chunk_samples) {
        cut_leveler.process(chunk, 2);
    }

    // Brickwall safety guarantee: zero clipping across every single sample including transient
    for (idx, &s) in loud_signal.iter().enumerate() {
        assert!(
            s.is_finite() && s.abs() <= 1.0,
            "sample {idx} clipped or became non-finite: {s}"
        );
    }

    let cut_lufs = measure_tail_lufs(sr, &loud_signal, sr as usize);
    assert!(
        (cut_lufs - (-14.0)).abs() <= 1.5,
        "loud -4 LUFS signal should converge within 1.5 dB of -14 LUFS, got {cut_lufs:.2} LUFS (gain={:.2} dB)",
        cut_leveler.current_gain_db()
    );
    assert!(
        cut_leveler.current_gain_db() < -8.5 && cut_leveler.current_gain_db() >= MAX_CUT_DB,
        "expected attenuation near -10 dB, got {:.2} dB",
        cut_leveler.current_gain_db()
    );

    // 3. Asymmetric ballistics: attenuation attack (150 ms) is substantially faster than boost release (1200 ms).
    let mut fast_attack = DynamicLoudnessLeveler::new(sr, LoudnessTarget::Web);
    let mut slow_release = DynamicLoudnessLeveler::new(sr, LoudnessTarget::Web);
    let mut burst_300ms = generate_stereo_1khz_sine(sr, (sr as usize) * 3 / 10, db_to_linear(-4.0));
    let mut quiet_300ms = generate_stereo_1khz_sine(sr, (sr as usize) * 3 / 10, db_to_linear(-24.0));
    fast_attack.process(&mut burst_300ms, 2);
    slow_release.process(&mut quiet_300ms, 2);

    // Both have 10 dB raw error; after 300 ms, attack (~86% of -10 dB) must move much farther than release (~22% of +10 dB).
    assert!(
        fast_attack.current_gain_db().abs() > slow_release.current_gain_db().abs() * 2.5,
        "attack ({:.2} dB) must react much faster than release ({:.2} dB) over 300 ms",
        fast_attack.current_gain_db(),
        slow_release.current_gain_db()
    );

    // 4. Gain clamping: extreme quiet (-45 LUFS) caps at +15 dB; extreme loud (0 LUFS -> Broadcast -23) caps at -12 dB.
    let mut max_boost_lvl = DynamicLoudnessLeveler::new(sr, LoudnessTarget::Web);
    let mut very_quiet = generate_stereo_1khz_sine(sr, (sr as usize) * 6, db_to_linear(-45.0));
    max_boost_lvl.process(&mut very_quiet, 2);
    assert!(
        max_boost_lvl.current_gain_db() <= MAX_BOOST_DB + 1e-4
            && max_boost_lvl.current_gain_db() > 14.0,
        "expected boost clamped near +{MAX_BOOST_DB} dB, got {:.2} dB",
        max_boost_lvl.current_gain_db()
    );

    let mut max_cut_lvl = DynamicLoudnessLeveler::new(sr, LoudnessTarget::Broadcast);
    let mut very_loud = generate_stereo_1khz_sine(sr, (sr as usize) * 2, 1.0);
    max_cut_lvl.process(&mut very_loud, 2);
    assert!(
        max_cut_lvl.current_gain_db() >= MAX_CUT_DB - 1e-4
            && max_cut_lvl.current_gain_db() < -11.5,
        "expected cut clamped near {MAX_CUT_DB} dB, got {:.2} dB",
        max_cut_lvl.current_gain_db()
    );
}

#[test]
fn test_noise_gate_anti_pumping_on_near_silence() {
    let sr = 48_000u32;
    let noise_floor_amp = db_to_linear(-65.0);

    // 1. Cold-start near-silence (-65 dBFS) for 5 seconds must NEVER boost toward +15 dB.
    let mut leveler = DynamicLoudnessLeveler::new(sr, LoudnessTarget::Web);
    let mut near_silence = generate_stereo_1khz_sine(sr, (sr as usize) * 5, noise_floor_amp);
    leveler.process(&mut near_silence, 2);

    assert!(
        leveler.momentary_lufs() < NOISE_GATE_LUFS,
        "expected -65 dBFS stimulus below noise gate ({NOISE_GATE_LUFS} LUFS), got {:.2} LUFS",
        leveler.momentary_lufs()
    );
    assert!(
        leveler.current_gain_db().abs() < 0.01,
        "near-silence must NOT boost gain, got {:.3} dB",
        leveler.current_gain_db()
    );

    // 2. Active quiet speech (-28 LUFS) followed by a silent pause (-65 dBFS):
    // during the pause, gain must NOT climb further (no noise-floor pumping) and should gently relax toward 0 dB.
    let mut speech = generate_stereo_1khz_sine(sr, (sr as usize) * 3, db_to_linear(-28.0));
    leveler.process(&mut speech, 2);
    let gain_after_speech = leveler.current_gain_db();
    assert!(
        gain_after_speech > 8.0,
        "expected significant speech boost before pause, got {gain_after_speech:.2} dB"
    );

    // First 0.5 s drains the 400 ms momentary window below NOISE_GATE_LUFS; then check 4 s of pause.
    let mut drain = generate_stereo_1khz_sine(sr, (sr as usize) / 2, noise_floor_amp);
    leveler.process(&mut drain, 2);
    let gain_at_gate_entry = leveler.current_gain_db();

    let mut pause = generate_stereo_1khz_sine(sr, (sr as usize) * 4, noise_floor_amp);
    for chunk in pause.chunks_mut(480 * 2) {
        leveler.process(chunk, 2);
        assert!(
            leveler.current_gain_db() <= gain_at_gate_entry + 1e-4,
            "gain pumped upward during silent pause: entry={gain_at_gate_entry:.2} dB, now={:.2} dB",
            leveler.current_gain_db()
        );
    }

    assert!(
        leveler.current_gain_db() < gain_at_gate_entry - 2.0 && leveler.current_gain_db() >= 0.0,
        "gain should gently relax toward 0 dB during extended silence: entry={gain_at_gate_entry:.2} dB, after={:.2} dB",
        leveler.current_gain_db()
    );
}

#[test]
fn test_nan_inf_resilience_and_multi_rate_stability() {
    // 1. NaN / +Inf / -Inf / extreme spikes / odd slice / 0 channels never poison or panic
    let mut leveler = DynamicLoudnessLeveler::new(48_000, LoudnessTarget::Cinema);

    // Degenerate no-ops
    let mut empty: Vec<f32> = Vec::new();
    leveler.process(&mut empty, 2);
    let mut zero_ch = vec![0.5_f32; 8];
    leveler.process(&mut zero_ch, 0);
    assert_eq!(zero_ch, vec![0.5_f32; 8]);

    // Poisoned buffer with odd length (trailing incomplete stereo frame)
    let mut poisoned = vec![
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        1.0e6,
        -1.0e6,
        0.25,
        -0.25,
        f32::NAN,
        0.5,
    ];
    leveler.process(&mut poisoned, 2);
    for (idx, &s) in poisoned.iter().enumerate() {
        assert!(
            s.is_finite() && s.abs() <= 1.0,
            "poisoned sample {idx} produced invalid output {s}"
        );
    }
    assert!(leveler.current_gain_db().is_finite());
    assert!(leveler.momentary_lufs().is_finite());

    // Subsequent clean audio recovers normally after the 400 ms momentary window drains
    // the 1e6 impulse and the 1200 ms release envelope climbs back from -12 dB to +10 dB.
    let mut clean = generate_stereo_1khz_sine(48_000, 48_000 * 6, db_to_linear(-26.0));
    leveler.process(&mut clean, 2);
    let recovered_lufs = measure_tail_lufs(48_000, &clean, 48_000);
    assert!(
        (recovered_lufs - (-16.0)).abs() <= 2.0,
        "leveler failed to recover cleanly after NaN/Inf input: got {recovered_lufs:.2} LUFS"
    );

    // 2. Multi-rate stability across 44.1 kHz, 48 kHz, and 96 kHz
    for &sr in &[44_100u32, 48_000, 96_000] {
        let mut lvl = DynamicLoudnessLeveler::new(sr, LoudnessTarget::Web);
        assert_eq!(lvl.sample_rate(), sr);

        // Quiet boost convergence at `sr`
        let mut quiet = generate_stereo_1khz_sine(sr, (sr as usize) * 5, db_to_linear(-28.0));
        lvl.process(&mut quiet, 2);
        let out_lufs = measure_tail_lufs(sr, &quiet, sr as usize);
        assert!(
            (out_lufs - (-14.0)).abs() <= 2.0,
            "sr={sr} Hz quiet boost expected within 2 dB of -14 LUFS, got {out_lufs:.2} LUFS"
        );

        // Loud cut convergence at `sr` with zero clipping
        lvl.reset();
        let mut loud = generate_stereo_1khz_sine(sr, (sr as usize) * 2, db_to_linear(-4.0));
        lvl.process(&mut loud, 2);
        for &s in &loud {
            assert!(s.is_finite() && s.abs() <= 1.0);
        }
        let cut_lufs = measure_tail_lufs(sr, &loud, sr as usize);
        assert!(
            (cut_lufs - (-14.0)).abs() <= 1.5,
            "sr={sr} Hz loud cut expected within 1.5 dB of -14 LUFS, got {cut_lufs:.2} LUFS"
        );
    }

    // 3. Extreme clamped sample rates (8 kHz and 384 kHz) via set_sample_rate remain completely finite
    let mut dynamic_sr = DynamicLoudnessLeveler::new(48_000, LoudnessTarget::Broadcast);
    for &sr in &[4_000u32, 8_000, 384_000, 500_000] {
        dynamic_sr.set_sample_rate(sr);
        let eff_sr = dynamic_sr.sample_rate();
        assert!((8_000..=384_000).contains(&eff_sr));
        let mut buf = generate_stereo_1khz_sine(eff_sr, 2048, 0.5);
        dynamic_sr.process(&mut buf, 2);
        assert!(dynamic_sr.current_gain_db().is_finite());
        assert!(dynamic_sr.momentary_lufs().is_finite());
        assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
    }
}
