//! Integration tests for Syncverse v2.0.0 codecs, audio DSP, and clip export hardening:
//! - Zero heap allocations on `set_sample_rate(96_000)` and multichannel `1ch` / `6ch` processing
//!   for [`AudioEqualizer10Band`], [`AudioDynamicsCompressor`], and [`NightModeProcessor`]
//! - 96 kHz Hi-Res EQ filter retuning (1 kHz boost centered at 1 kHz, not shifted to 2 kHz)
//! - 5.1 surround `AudioDynamicsCompressor` frame-linked imaging preservation
//! - 5.1 surround `NightModeProcessor` speech-presence boost on non-LFE channels while skipping LFE
//! - `clip_export` `.wav` audio-only frame-accurate export, out-of-range lossless rejection, and
//!   Unix hardlink / same-inode rejection

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::f32::consts::PI;
use std::sync::atomic::{AtomicUsize, Ordering};

use ffmpeg_next as ffmpeg;
use syncverse_codecs::audio::dsp::{
    NightModeProcessor, NIGHT_MODE_MAKEUP_GAIN_DB, NIGHT_MODE_PEAK_CEILING,
};
use syncverse_codecs::{
    calculate_peak, calculate_rms, db_to_linear, export_lossless_clip, export_smart_clip,
    AudioDynamicsCompressor, AudioEqualizer10Band, AudioEqualizerConfig, ClipExportError,
    ClipExportMode, ClipExportOptions, EqualizerPreset,
};

struct CountingAllocator;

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

// SAFETY: Delegates directly to `std::alloc::System` while counting allocations exclusively on
// the thread currently inside `assert_zero_allocs`.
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
    let count = THREAD_ALLOC_CALLS.with(Cell::get);
    assert_eq!(
        count, 0,
        "hot path `{label}` performed {count} heap allocation(s); expected 0"
    );
}

#[test]
fn test_dsp_hires_and_multichannel_zero_allocations() {
    let mut surround_buf = vec![0.0f32; 512 * 6];
    let mut mono_buf = vec![0.0f32; 512];
    for (i, s) in surround_buf.iter_mut().enumerate() {
        *s = (i as f32 * 0.03).sin() * 0.25;
    }
    for (i, s) in mono_buf.iter_mut().enumerate() {
        *s = (i as f32 * 0.03).sin() * 0.25;
    }

    let mut eq =
        AudioEqualizer10Band::new(48_000, AudioEqualizerConfig::from_preset(EqualizerPreset::Rock));
    assert_zero_allocs("AudioEqualizer10Band::set_sample_rate+6ch+1ch", || {
        eq.set_sample_rate(96_000);
        eq.process_interleaved_channels(&mut surround_buf, 6);
        eq.process_interleaved_channels(&mut mono_buf, 1);
        eq.set_sample_rate(192_000);
        eq.process_interleaved_channels(&mut surround_buf, 6);
    });

    let mut comp = AudioDynamicsCompressor::night_mode(48_000);
    assert_zero_allocs("AudioDynamicsCompressor::set_sample_rate+6ch+1ch", || {
        comp.set_sample_rate(96_000);
        comp.process_interleaved(&mut surround_buf, 6);
        comp.process_interleaved(&mut mono_buf, 1);
        comp.set_sample_rate(192_000);
        comp.process_interleaved(&mut surround_buf, 6);
    });

    let mut night = NightModeProcessor::new(48_000);
    assert_zero_allocs("NightModeProcessor::set_sample_rate+6ch+1ch", || {
        night.set_sample_rate(96_000);
        night.process_interleaved(&mut surround_buf, 6);
        night.process_interleaved(&mut mono_buf, 1);
        night.set_sample_rate(192_000);
        night.process_interleaved(&mut surround_buf, 6);
    });
}

#[test]
fn test_equalizer_96khz_retuning_boosts_1khz_not_2khz() {
    let mut cfg = AudioEqualizerConfig::flat();
    cfg.enabled = true;
    cfg.bands[4] = 9.0; // +9 dB at 1000 Hz

    // Start at 48 kHz, then retune live to 96 kHz.
    let mut eq = AudioEqualizer10Band::new(48_000, cfg);
    assert_eq!(eq.sample_rate(), 48_000);
    eq.set_sample_rate(96_000);
    assert_eq!(eq.sample_rate(), 96_000);

    let frames = 9_600usize; // 100 ms @ 96 kHz
    let make_mono = |freq_hz: f32| -> Vec<f32> {
        (0..frames)
            .map(|i| 0.15 * (2.0 * PI * freq_hz * i as f32 / 96_000.0).sin())
            .collect()
    };

    let mut tone_1k = make_mono(1_000.0);
    let in_rms_1k = calculate_rms(&tone_1k);
    eq.reset();
    eq.process_interleaved_channels(&mut tone_1k, 1);
    let out_rms_1k = calculate_rms(&tone_1k[frames / 2..]);
    let gain_1k = out_rms_1k / in_rms_1k;

    let mut tone_2k = make_mono(2_000.0);
    let in_rms_2k = calculate_rms(&tone_2k);
    eq.reset();
    eq.process_interleaved_channels(&mut tone_2k, 1);
    let out_rms_2k = calculate_rms(&tone_2k[frames / 2..]);
    let gain_2k = out_rms_2k / in_rms_2k;

    assert!(
        gain_1k > 2.4,
        "96 kHz +9 dB 1 kHz peaking filter should boost 1 kHz ~2.82x, got {gain_1k:.3}x"
    );
    assert!(
        gain_1k > gain_2k * 1.35,
        "96 kHz retuned EQ must peak at 1 kHz ({gain_1k:.3}x), not drift to 2 kHz ({gain_2k:.3}x)"
    );
}

#[test]
fn test_compressor_set_sample_rate_and_surround_linking() {
    let mut retuned = AudioDynamicsCompressor::new(-12.0, 4.0, 8.0, 80.0, 0.0, 48_000);
    retuned.set_sample_rate(96_000);
    assert_eq!(retuned.sample_rate(), 96_000);
    let mut fresh = AudioDynamicsCompressor::new(-12.0, 4.0, 8.0, 80.0, 0.0, 96_000);

    let frames = 960usize;
    let mut buf_a = Vec::with_capacity(frames * 6);
    for _ in 0..frames {
        buf_a.extend_from_slice(&[0.8, 0.4, 0.6, 0.2, 0.1, 0.05]);
    }
    let mut buf_b = buf_a.clone();

    retuned.process_interleaved(&mut buf_a, 6);
    fresh.process_interleaved(&mut buf_b, 6);

    for (a, b) in buf_a.iter().zip(buf_b.iter()) {
        assert!((a - b).abs() < 1e-6, "retuned mismatch: {a} vs {b}");
    }

    // Linked detection must preserve exact inter-channel ratios across 5.1 frames.
    for frame in (frames / 2)..frames {
        let base = frame * 6;
        let fl = buf_a[base];
        let fr = buf_a[base + 1];
        let sl = buf_a[base + 4];
        assert!(fl < 0.7, "expected compression on loud FL, got {fl}");
        assert!((fl / fr - 2.0).abs() < 1e-4, "FL/FR ratio drifted: {}", fl / fr);
        assert!((fl / sl - 8.0).abs() < 1e-4, "FL/SL ratio drifted: {}", fl / sl);
    }
}

#[test]
fn test_night_mode_51_boosts_speech_channels_and_skips_lfe_biquad() {
    let sr = 48_000u32;
    let frames = 4_800usize; // 100 ms
    let amp = 0.05f32; // Quiet dialogue (-26 dBFS, well below -18 dB threshold)

    let mut buf_51 = Vec::with_capacity(frames * 6);
    for i in 0..frames {
        let t = i as f32 / sr as f32;
        let s = amp * (2.0 * PI * 1_000.0 * t).sin();
        // SMPTE 5.1: FL, FR, FC, LFE, SL, SR
        buf_51.extend_from_slice(&[s, s, s, s, s, s]);
    }

    let mut night = NightModeProcessor::new(sr);
    night.process_interleaved(&mut buf_51, 6);

    let channel_rms = |ch: usize| -> f32 {
        let ch_samples: Vec<f32> = ((frames / 2)..frames)
            .map(|f| buf_51[f * 6 + ch])
            .collect();
        calculate_rms(&ch_samples)
    };
    let in_rms = amp / 2.0_f32.sqrt();
    let expected_makeup_gain = db_to_linear(NIGHT_MODE_MAKEUP_GAIN_DB);

    let fl_gain = channel_rms(0) / in_rms;
    let fr_gain = channel_rms(1) / in_rms;
    let fc_gain = channel_rms(2) / in_rms;
    let lfe_gain = channel_rms(3) / in_rms;

    for (name, gain) in [("FL", fl_gain), ("FR", fr_gain), ("FC", fc_gain)] {
        assert!(
            gain > 2.6,
            "expected speech-presence + makeup boost (>2.6x) on {name}, got {gain:.3}x"
        );
    }
    assert!(
        (lfe_gain - expected_makeup_gain).abs() < 0.08,
        "LFE channel 3 must skip speech-presence boost (expected makeup-only ~{expected_makeup_gain:.3}x), got {lfe_gain:.3}x"
    );
    assert!(
        fc_gain > lfe_gain * 1.35,
        "FC speech gain ({fc_gain:.3}x) must substantially exceed LFE gain ({lfe_gain:.3}x)"
    );

    // Ensure extreme 5.1 transient stays strictly bounded within ceiling.
    let mut loud_51 = vec![3.0f32; 512 * 6];
    night.reset();
    night.process_interleaved(&mut loud_51, 6);
    assert!(calculate_peak(&loud_51) <= NIGHT_MODE_PEAK_CEILING);
}

#[test]
fn test_clip_export_hardlink_out_of_range_and_wav_frame_accurate() {
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v20_clip_hardening_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");

    let src_mp4 = dir.join("source.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=4:size=160x120:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=4:sample_rate=48000",
            "-c:v",
            "libx264",
            "-g",
            "25",
            "-keyint_min",
            "25",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            src_mp4.to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();

    if !matches!(status, Ok(s) if s.success()) {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }

    // 1. Unix hardlink pointing to the exact same inode as input must be rejected.
    #[cfg(unix)]
    {
        let hardlink_out = dir.join("hardlink_alias.mp4");
        std::fs::hard_link(&src_mp4, &hardlink_out).expect("create hardlink");
        let original_size = std::fs::metadata(&src_mp4).unwrap().len();
        let err = export_lossless_clip(&src_mp4, &hardlink_out, 500, 1500).unwrap_err();
        assert!(
            matches!(err, ClipExportError::SameInputAndOutput),
            "expected SameInputAndOutput for hardlink, got {err:?}"
        );
        assert_eq!(
            std::fs::metadata(&src_mp4).unwrap().len(),
            original_size,
            "input file must never be truncated via hardlink"
        );
    }

    // 2. Lossless export starting past EOF (start_ms > duration_ms) must return NoPacketsInRange.
    let past_eof_out = dir.join("past_eof.mp4");
    let err = export_lossless_clip(&src_mp4, &past_eof_out, 5_000, 7_000).unwrap_err();
    assert!(
        matches!(err, ClipExportError::NoPacketsInRange { .. }),
        "expected NoPacketsInRange for start_ms > duration_ms, got {err:?}"
    );
    assert!(!past_eof_out.exists(), "empty out-of-range output must be cleaned up");

    // 3. Frame-accurate `.wav` audio-only export from MP4 source succeeds and writes valid PCM.
    let wav_out = dir.join("clip_audio.wav");
    let opts = ClipExportOptions {
        mode: ClipExportMode::FrameAccurate,
        ..Default::default()
    };
    let wav_res = export_smart_clip(&src_mp4, &wav_out, 1_000, 2_500, &opts)
        .expect("frame-accurate .wav export should succeed");
    assert_eq!(wav_res.video_packets, 0);
    assert!(wav_res.audio_packets > 0);
    assert!(wav_res.bytes_written > 44, "WAV file should contain PCM payload");
    assert!(
        (1_300..=1_700).contains(&wav_res.actual_duration_ms),
        "expected ~1500ms WAV clip duration, got {}ms",
        wav_res.actual_duration_ms
    );

    let probed = ffmpeg::format::input(&wav_out).expect("re-open exported WAV");
    assert_eq!(probed.nb_streams(), 1);
    let stream = probed.stream(0).expect("audio stream");
    assert_eq!(stream.parameters().medium(), ffmpeg::media::Type::Audio);
    assert_eq!(stream.parameters().id(), ffmpeg::codec::Id::PCM_S16LE);

    let _ = std::fs::remove_dir_all(&dir);
}
