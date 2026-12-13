//! Integration test verifying zero steady-state heap allocations on audio DSP hot paths:
//! - [`AudioDynamicsCompressor`]
//! - [`NightModeProcessor`]
//! - [`AudioEqualizer10Band`]
//! - [`WsolaTimeStretcher`]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use syncverse_codecs::audio::dsp::NightModeProcessor;
use syncverse_codecs::{
    AudioDynamicsCompressor, AudioEqualizer10Band, AudioEqualizerConfig, EqualizerPreset,
    WsolaTimeStretcher,
};

struct CountingAllocator;

static TRACKING_ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOC_CALLS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: Delegates directly to `std::alloc::System` while incrementing an atomic counter when
// allocation tracking is enabled on the single-threaded test section.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if TRACKING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: Forwards exact layout to System allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: Forwards exact pointer and layout to System allocator.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if TRACKING_ENABLED.load(Ordering::Relaxed) {
            ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: Forwards exact arguments to System allocator.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn assert_zero_allocs<F: FnOnce()>(label: &str, f: F) {
    ALLOC_CALLS.store(0, Ordering::SeqCst);
    TRACKING_ENABLED.store(true, Ordering::SeqCst);
    f();
    TRACKING_ENABLED.store(false, Ordering::SeqCst);
    let count = ALLOC_CALLS.load(Ordering::SeqCst);
    assert_eq!(
        count, 0,
        "hot path `{label}` performed {count} heap allocation(s); expected 0"
    );
}

#[test]
fn test_dsp_and_wsola_zero_steady_state_heap_allocations() {
    let sr = 48_000u32;
    let mut stereo_buf = vec![0.0f32; 2048];
    let mut mono_buf = vec![0.0f32; 1024];
    for (i, s) in stereo_buf.iter_mut().enumerate() {
        *s = ((i as f32) * 0.05).sin() * 0.4;
    }
    for (i, s) in mono_buf.iter_mut().enumerate() {
        *s = ((i as f32) * 0.05).sin() * 0.4;
    }

    // 1. AudioDynamicsCompressor
    let mut comp = AudioDynamicsCompressor::night_mode(sr);
    assert_zero_allocs("AudioDynamicsCompressor::process", || {
        for _ in 0..64 {
            comp.process(&mut stereo_buf);
        }
    });
    assert_zero_allocs("AudioDynamicsCompressor::process_mono", || {
        for _ in 0..64 {
            comp.process_mono(&mut mono_buf);
        }
    });

    // 2. NightModeProcessor
    let mut night = NightModeProcessor::new(sr);
    assert_zero_allocs("NightModeProcessor::process", || {
        for _ in 0..64 {
            night.process(&mut stereo_buf);
        }
    });
    assert_zero_allocs("NightModeProcessor::process_mono", || {
        for _ in 0..64 {
            night.process_mono(&mut mono_buf);
        }
    });

    // 3. AudioEqualizer10Band (even construction & preset updates are stack-only!)
    assert_zero_allocs("AudioEqualizer10Band::new+set_config+process_interleaved", || {
        let mut eq = AudioEqualizer10Band::new(sr, AudioEqualizerConfig::from_preset(EqualizerPreset::Rock));
        for preset in [EqualizerPreset::Vocal, EqualizerPreset::FullBass, EqualizerPreset::Club] {
            eq.set_config(AudioEqualizerConfig::from_preset(preset));
            for _ in 0..32 {
                eq.process_interleaved(&mut stereo_buf);
            }
        }
    });

    // 4. WsolaTimeStretcher across all speeds including 4.0x and multi-window chunks
    let input_large = vec![0.25f32; 16_384];
    let mut out = Vec::with_capacity(65_536);
    for &speed in &[0.5, 1.0, 1.25, 2.0, 4.0] {
        let mut wsola = WsolaTimeStretcher::new(sr, 2);
        wsola.set_speed(speed);
        assert_zero_allocs(&format!("WsolaTimeStretcher::process@{speed}x"), || {
            for _ in 0..8 {
                out.clear();
                wsola.process(&stereo_buf, &mut out);
            }
            out.clear();
            wsola.process(&input_large, &mut out);
        });
        assert!(!out.is_empty());
    }
}
