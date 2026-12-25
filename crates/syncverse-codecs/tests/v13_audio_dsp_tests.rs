//! Integration tests for Syncverse v1.3.0 audio enhancements:
//! - [`StereoSpatializer`] Mid/Side width control (mono collapse, unity bypass, widening, NaN safety)
//! - [`MomentaryLoudnessMeter`] ITU-R BS.1770-4 calibration, high-pass weighting, peak accuracy,
//!   and explicit zero-allocation verification
//! - [`UniversalAudioDecoder`] output mode switching (`Stereo`, `StereoDialogueBoost`,
//!   `SurroundPassthrough`, `Mono`) and native Hi-Res sample-rate preservation (e.g., 96 kHz)

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicUsize, Ordering};

use ffmpeg_next::codec::Id;
use ffmpeg_next::format::sample::Type;
use ffmpeg_next::format::Sample;
use syncverse_codecs::audio::universal::TARGET_AUDIO_SAMPLE_RATE;
use syncverse_codecs::audio::LUFS_FLOOR;
use syncverse_codecs::{
    AudioOutputMode, MomentaryLoudnessMeter, StereoSpatializer, UniversalAudioDecoder,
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

#[test]
fn test_stereo_spatializer_mono_unity_widening_and_nan_safety() {
    // 1. width == 0.0 -> pure mono sum (L + R) * 0.5 on both channels
    let mut mono = StereoSpatializer::new(0.0);
    assert_eq!(mono.width(), 0.0);
    let mut buf = [0.8f32, 0.2, -0.6, 0.6, 1.0, -0.2];
    mono.process(&mut buf);
    assert!((buf[0] - 0.5).abs() < 1e-6 && (buf[1] - 0.5).abs() < 1e-6);
    assert!(buf[2].abs() < 1e-6 && buf[3].abs() < 1e-6);
    assert!((buf[4] - 0.4).abs() < 1e-6 && (buf[5] - 0.4).abs() < 1e-6);

    // 2. width == 1.0 -> bit-exact unity bypass (zero float drift)
    let mut unity = StereoSpatializer::default();
    assert_eq!(unity.width(), 1.0);
    let original = [0.1234567_f32, -0.7654321, 0.0, -0.0, 0.9999999, -0.5432109];
    let mut bypass = original;
    unity.process(&mut bypass);
    for (out, orig) in bypass.iter().zip(original.iter()) {
        assert_eq!(out.to_bits(), orig.to_bits(), "unity bypass must be bit-exact");
    }

    // 3. width == 1.8 -> expanded side energy with soft limiter protection
    let mut wide = StereoSpatializer::new(1.8);
    let mut stereo = [0.6f32, 0.2];
    wide.process(&mut stereo);
    // Mid = 0.4, Side = 0.2 * 1.8 = 0.36 -> L = 0.76, R = 0.04
    assert!((stereo[0] - 0.76).abs() < 1e-5, "got {}", stereo[0]);
    assert!((stereo[1] - 0.04).abs() < 1e-5, "got {}", stereo[1]);

    // Extreme opposite-phase signal must stay smoothly bounded within [-1.0, 1.0]
    let mut hot = [0.95f32, -0.95];
    wide.process(&mut hot);
    assert!(hot[0] <= 1.0 && hot[0] > 0.98, "soft limiter expected on hot L: {}", hot[0]);
    assert!(hot[1] >= -1.0 && hot[1] < -0.98, "soft limiter expected on hot R: {}", hot[1]);

    // 4. Clamping and NaN/Inf resilience (both parameter and audio samples)
    let clamped_hi = StereoSpatializer::new(5.0);
    assert_eq!(clamped_hi.width(), 2.0);
    let clamped_lo = StereoSpatializer::new(-3.0);
    assert_eq!(clamped_lo.width(), 0.0);
    let nan_param = StereoSpatializer::new(f32::NAN);
    assert_eq!(nan_param.width(), 1.0);

    let mut bad = [f32::NAN, 0.4, f32::INFINITY, -f32::INFINITY, f32::NAN];
    wide.process(&mut bad);
    assert!(bad.iter().all(|s| s.is_finite()));
    assert_eq!(bad[4], 0.0);

    let mut bad_unity = [f32::NAN, 0.5, f32::INFINITY, -0.5];
    unity.process(&mut bad_unity);
    assert_eq!(bad_unity[0], 0.0);
    assert_eq!(bad_unity[1], 0.5);
    assert_eq!(bad_unity[2], 0.0);
    assert_eq!(bad_unity[3], -0.5);
}

#[test]
fn test_momentary_loudness_meter_bs1770_calibration_and_weighting() {
    let sr = 48_000u32;
    let frames = sr as usize; // 1.0 s (> 400 ms momentary window)

    // 1. Silence -> -70.0 LUFS
    let mut meter = MomentaryLoudnessMeter::new(sr);
    assert_eq!(meter.momentary_lufs(), LUFS_FLOOR);
    let silence = vec![0.0f32; frames * 2];
    meter.process(&silence, 2);
    assert_eq!(meter.momentary_lufs(), LUFS_FLOOR);

    // 2. 1 kHz 0 dBFS mono sine -> ~-3.01 LUFS per ITU-R BS.1770-4
    let mono_1k: Vec<f32> = (0..frames)
        .map(|i| (2.0 * PI * 1000.0 * (i as f32) / (sr as f32)).sin())
        .collect();
    meter.reset();
    meter.process(&mono_1k, 1);
    let mono_lufs = meter.momentary_lufs();
    assert!(
        (mono_lufs - (-3.01)).abs() < 0.15,
        "1 kHz 0 dBFS mono sine expected ~-3.01 LUFS, got {mono_lufs}"
    );
    assert!(
        meter.sample_peak_dbfs().abs() < 0.05,
        "0 dBFS peak expected ~0.0 dBFS, got {}",
        meter.sample_peak_dbfs()
    );

    // 3. 1 kHz 0 dBFS stereo sine -> ~0.0 LUFS per ITU-R BS.1770-4
    let mut stereo_1k = Vec::with_capacity(frames * 2);
    for &s in &mono_1k {
        stereo_1k.push(s);
        stereo_1k.push(s);
    }
    meter.reset();
    meter.process(&stereo_1k, 2);
    let stereo_lufs = meter.momentary_lufs();
    assert!(
        (-0.15..=0.0).contains(&stereo_lufs),
        "1 kHz 0 dBFS stereo sine expected ~0.0 LUFS, got {stereo_lufs}"
    );

    // 4. RLB high-pass attenuation at 20 Hz (> 12 dB quieter than 1 kHz)
    let mono_20hz: Vec<f32> = (0..frames)
        .map(|i| (2.0 * PI * 20.0 * (i as f32) / (sr as f32)).sin())
        .collect();
    meter.reset();
    meter.process(&mono_20hz, 1);
    let bass_lufs = meter.momentary_lufs();
    assert!(
        mono_lufs - bass_lufs > 12.0,
        "20 Hz should be attenuated >12 dB vs 1 kHz: 1kHz={mono_lufs}, 20Hz={bass_lufs}"
    );

    // 5. Peak accuracy for -6.02 dBFS (amplitude 0.5)
    let half_amp: Vec<f32> = (0..2400).map(|i| 0.5 * (i as f32 * 0.1).sin()).collect();
    meter.reset();
    meter.process(&half_amp, 1);
    assert!(
        (meter.sample_peak_dbfs() - (-6.02)).abs() < 0.1,
        "expected ~-6.02 dBFS peak, got {}",
        meter.sample_peak_dbfs()
    );

    // 6. Hi-res 96 kHz calibration sanity check
    let sr96 = 96_000u32;
    let mut meter96 = MomentaryLoudnessMeter::new(sr96);
    let mono_1k_96: Vec<f32> = (0..sr96 as usize)
        .map(|i| (2.0 * PI * 1000.0 * (i as f32) / (sr96 as f32)).sin())
        .collect();
    meter96.process(&mono_1k_96, 1);
    let lufs96 = meter96.momentary_lufs();
    assert!(
        (lufs96 - (-3.01)).abs() < 0.15,
        "96 kHz 1 kHz 0 dBFS mono sine expected ~-3.01 LUFS, got {lufs96}"
    );

    // 7. Reset clears state & NaN safety
    meter.reset();
    assert_eq!(meter.momentary_lufs(), LUFS_FLOOR);
    let bad = vec![f32::NAN, f32::INFINITY, -f32::INFINITY, 0.25];
    meter.process(&bad, 2);
    assert!(meter.momentary_lufs().is_finite());
    assert!(meter.sample_peak_dbfs().is_finite());
}

#[test]
fn test_v13_dsp_zero_heap_allocations() {
    let mut stereo_buf = vec![0.0f32; 2048];
    for (i, s) in stereo_buf.iter_mut().enumerate() {
        *s = (i as f32 * 0.05).sin() * 0.5;
    }

    assert_zero_allocs("StereoSpatializer::new+process", || {
        for width in [0.0f32, 0.5, 1.0, 1.5, 2.0] {
            let mut spatial = StereoSpatializer::new(width);
            for _ in 0..16 {
                spatial.process(&mut stereo_buf);
            }
        }
    });

    assert_zero_allocs("MomentaryLoudnessMeter::new+process+read+reset", || {
        let mut meter = MomentaryLoudnessMeter::new(96_000);
        for _ in 0..32 {
            meter.process(&stereo_buf, 2);
        }
        let _ = meter.momentary_lufs();
        let _ = meter.sample_peak_dbfs();
        meter.reset();
    });
}

fn encode_f32_le_bytes(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 4);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[test]
fn test_universal_audio_decoder_modes_and_native_hires_96k() {
    let _ = ffmpeg_next::init();

    // 1. Default backwards compatibility: Stereo + Some(48_000)
    let mut dec = UniversalAudioDecoder::from_codec_id(Id::PCM_F32LE, Some((1, 48_000)), None)
        .expect("pcm f32 decoder");
    assert_eq!(dec.output_mode(), AudioOutputMode::Stereo);
    assert_eq!(dec.target_sample_rate(), Some(TARGET_AUDIO_SAMPLE_RATE));

    // 2. Native Hi-Res 96 kHz 5.1 F32 PCM roundtrip
    let mut dec_ctx = ffmpeg_next::codec::Context::new_with_codec(
        ffmpeg_next::codec::decoder::find(Id::PCM_F32LE).expect("pcm_f32le decoder"),
    );
    // SAFETY: Configuring valid initialized AVCodecContext with 96 kHz 5.1 PCM parameters.
    unsafe {
        let raw = dec_ctx.as_mut_ptr();
        (*raw).sample_rate = 96_000;
        (*raw).sample_fmt = Sample::F32(Type::Packed).into();
        ffmpeg_next::ffi::av_channel_layout_default(&mut (*raw).ch_layout, 6);
    }
    let opened = dec_ctx
        .decoder()
        .open_as(ffmpeg_next::codec::decoder::find(Id::PCM_F32LE).unwrap())
        .expect("open 96k 5.1 decoder");
    let params = ffmpeg_next::codec::Parameters::from(opened);

    let mut dec_51 = UniversalAudioDecoder::from_parameters(params, Some((1, 96_000)))
        .expect("universal 96k 5.1 decoder");
    dec_51.set_target_sample_rate(None);
    assert_eq!(dec_51.target_sample_rate(), None);

    // Build 5.1 interleaved F32 frame: FL=0.2, FR=0.2, FC=0.5 (dialogue), LFE=0, SL=0.1, SR=0.1
    let frame_count = 256usize;
    let mut interleaved_51 = Vec::with_capacity(frame_count * 6);
    for _ in 0..frame_count {
        interleaved_51.extend_from_slice(&[0.2f32, 0.2, 0.5, 0.0, 0.1, 0.1]);
    }
    let pkt_bytes = encode_f32_le_bytes(&interleaved_51);

    // A) Stereo downmix at native 96 kHz
    dec_51.set_output_mode(AudioOutputMode::Stereo);
    let stereo_frames = dec_51.decode_packet_us(&pkt_bytes, 0).expect("stereo 96k");
    assert!(!stereo_frames.is_empty());
    let f_stereo = &stereo_frames[0];
    assert_eq!(f_stereo.sample_rate, 96_000, "native 96 kHz must be preserved");
    assert_eq!(f_stereo.channels, 2);
    assert_eq!(dec_51.source_sample_rate(), 96_000);
    assert_eq!(dec_51.source_channels(), 6);
    let stereo_peak = f_stereo.samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max);

    // B) StereoDialogueBoost (+3 dB center boost) -> louder center dialogue than plain Stereo
    dec_51.set_output_mode(AudioOutputMode::StereoDialogueBoost);
    assert_eq!(dec_51.output_mode(), AudioOutputMode::StereoDialogueBoost);
    let boost_frames = dec_51
        .decode_packet_us(&pkt_bytes, 10_000)
        .expect("dialogue boost 96k");
    assert!(!boost_frames.is_empty());
    let f_boost = &boost_frames[0];
    assert_eq!(f_boost.sample_rate, 96_000);
    assert_eq!(f_boost.channels, 2);
    let boost_peak = f_boost.samples.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
    assert!(
        boost_peak > stereo_peak,
        "StereoDialogueBoost peak ({boost_peak}) must exceed Stereo peak ({stereo_peak})"
    );
    assert!(boost_peak <= 1.0);

    // C) SurroundPassthrough -> preserves all 6 channels (5.1) at native 96 kHz!
    dec_51.set_output_mode(AudioOutputMode::SurroundPassthrough);
    let surr_frames = dec_51
        .decode_packet_us(&pkt_bytes, 20_000)
        .expect("surround passthrough 96k");
    assert!(!surr_frames.is_empty());
    let f_surr = &surr_frames[0];
    assert_eq!(f_surr.sample_rate, 96_000);
    assert_eq!(f_surr.channels, 6);
    assert_eq!(f_surr.samples.len(), frame_count * 6);
    // Verify center channel (idx 2) preserved faithfully
    assert!((f_surr.samples[2] - 0.5).abs() < 1e-5);

    // D) Mono downmix -> 1 channel at native 96 kHz
    dec_51.set_output_mode(AudioOutputMode::Mono);
    let mono_frames = dec_51.decode_packet_us(&pkt_bytes, 30_000).expect("mono 96k");
    assert!(!mono_frames.is_empty());
    let f_mono = &mono_frames[0];
    assert_eq!(f_mono.sample_rate, 96_000);
    assert_eq!(f_mono.channels, 1);

    // E) Switching back to explicit target rate 48 kHz resamples cleanly
    dec_51.set_target_sample_rate(Some(48_000));
    dec_51.set_output_mode(AudioOutputMode::Stereo);
    let resampled_frames = dec_51
        .decode_packet_us(&pkt_bytes, 40_000)
        .expect("resample back to 48k");
    assert!(!resampled_frames.is_empty());
    assert_eq!(resampled_frames[0].sample_rate, 48_000);
    assert_eq!(resampled_frames[0].channels, 2);

    // F) Target sample rate clamping (out-of-range values clamped to 8_000..=384_000)
    dec.set_target_sample_rate(Some(1_000));
    assert_eq!(dec.target_sample_rate(), Some(8_000));
    dec.set_target_sample_rate(Some(1_000_000));
    assert_eq!(dec.target_sample_rate(), Some(384_000));
}
