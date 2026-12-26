//! Zero-dependency pure-Rust microbenchmark harness for `syncverse-codecs`.
//!
//! Measures:
//! - [`Bt709Converter`] YUV420p -> RGBA conversion for a 1080p (1920x1080) frame
//! - [`AudioEqualizer10Band::process_interleaved`] (1024 stereo frames)
//! - [`NightModeProcessor::process`] (1024 stereo frames)
//! - [`StereoSpatializer::process`] (1024 stereo frames)
//! - [`MomentaryLoudnessMeter::process`] (1024 stereo frames)
//! - [`AudioSpectrumAnalyzer::push_samples`] (512-pt FFT, 1024 stereo frames)
//! - [`DynamicLoudnessLeveler::process`] (`LoudnessTarget::Web`, 1024 stereo frames)

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::hint::black_box;
use std::time::Instant;

use syncverse_codecs::audio::dsp::NightModeProcessor;
use syncverse_codecs::{
    AudioEqualizer10Band, AudioEqualizerConfig, AudioSpectrumAnalyzer, Bt709Converter,
    ColorSpaceConverter, DynamicLoudnessLeveler, EqualizerPreset, LoudnessTarget,
    MomentaryLoudnessMeter, StereoSpatializer, VideoFrameRGBA, VideoFrameYUV420p,
};

const COLOR_ITERS: u64 = 50;
const DSP_FRAMES: usize = 1024;
const DSP_STEREO_SAMPLES: usize = DSP_FRAMES * 2;
const DSP_ITERS: u64 = 5_000;
const SAMPLE_RATE: u32 = 48_000;

fn make_stereo_sine_buffer() -> Vec<f32> {
    let mut buf = Vec::with_capacity(DSP_STEREO_SAMPLES);
    for i in 0..DSP_FRAMES {
        let t = i as f32 / SAMPLE_RATE as f32;
        let l = 0.45 * (2.0 * std::f32::consts::PI * 440.0 * t).sin();
        let r = 0.45 * (2.0 * std::f32::consts::PI * 660.0 * t).cos();
        buf.push(l);
        buf.push(r);
    }
    buf
}

fn bench_bt709_1080p() {
    let width = 1920u32;
    let height = 1080u32;
    let mut src = VideoFrameYUV420p::new(width, height, 0);
    for (i, b) in src.y_plane.as_mut_slice().iter_mut().enumerate() {
        *b = 16 + ((i as u8) % 219);
    }
    for (i, b) in src.u_plane.as_mut_slice().iter_mut().enumerate() {
        *b = 16 + ((i.wrapping_mul(3) as u8) % 224);
    }
    for (i, b) in src.v_plane.as_mut_slice().iter_mut().enumerate() {
        *b = 16 + ((i.wrapping_mul(5) as u8) % 224);
    }
    let mut dst = VideoFrameRGBA::new(width, height, 0);
    let converter = Bt709Converter::new();

    // Warmup
    for _ in 0..5 {
        converter
            .convert_frame(black_box(&src), &mut dst)
            .expect("1080p BT.709 conversion must succeed");
        black_box(dst.data.as_slice()[0]);
    }

    let start = Instant::now();
    for _ in 0..COLOR_ITERS {
        converter
            .convert_frame(black_box(&src), &mut dst)
            .expect("1080p BT.709 conversion must succeed");
        black_box(dst.data.as_slice()[0]);
    }
    let elapsed = start.elapsed();
    let secs = elapsed.as_secs_f64();
    let ns_per_op = elapsed.as_nanos() as f64 / COLOR_ITERS as f64;
    let fps = COLOR_ITERS as f64 / secs;
    let mpix_per_s = (COLOR_ITERS as f64 * (width as f64 * height as f64)) / secs / 1_000_000.0;

    println!(
        "Bt709Converter (1920x1080)     : {:>10.1} ns/op | {:>7.1} fps | {:>7.1} Mpix/s ({} iters, {:?})",
        ns_per_op, fps, mpix_per_s, COLOR_ITERS, elapsed
    );
}

fn bench_audio_equalizer_10band() {
    let config = AudioEqualizerConfig::from_preset(EqualizerPreset::FullBass);
    let mut eq = AudioEqualizer10Band::new(SAMPLE_RATE, config);
    let template = make_stereo_sine_buffer();
    let mut buf = template.clone();

    // Warmup
    for _ in 0..200 {
        buf.copy_from_slice(&template);
        eq.process_interleaved(black_box(&mut buf));
        black_box(buf[0]);
    }

    let start = Instant::now();
    for _ in 0..DSP_ITERS {
        buf.copy_from_slice(&template);
        eq.process_interleaved(black_box(&mut buf));
        black_box(buf[0]);
    }
    let elapsed = start.elapsed();
    let secs = elapsed.as_secs_f64();
    let ns_per_op = elapsed.as_nanos() as f64 / DSP_ITERS as f64;
    let msamples_per_s = (DSP_ITERS as f64 * DSP_STEREO_SAMPLES as f64) / secs / 1_000_000.0;

    println!(
        "AudioEqualizer10Band (1024 st) : {:>10.1} ns/op | {:>7.2} Msamples/s ({} iters, {:?})",
        ns_per_op, msamples_per_s, DSP_ITERS, elapsed
    );
}

fn bench_night_mode_processor() {
    let mut proc = NightModeProcessor::new(SAMPLE_RATE);
    proc.set_enabled(true);
    let template = make_stereo_sine_buffer();
    let mut buf = template.clone();

    // Warmup
    for _ in 0..200 {
        buf.copy_from_slice(&template);
        proc.process(black_box(&mut buf));
        black_box(buf[0]);
    }

    let start = Instant::now();
    for _ in 0..DSP_ITERS {
        buf.copy_from_slice(&template);
        proc.process(black_box(&mut buf));
        black_box(buf[0]);
    }
    let elapsed = start.elapsed();
    let secs = elapsed.as_secs_f64();
    let ns_per_op = elapsed.as_nanos() as f64 / DSP_ITERS as f64;
    let msamples_per_s = (DSP_ITERS as f64 * DSP_STEREO_SAMPLES as f64) / secs / 1_000_000.0;

    println!(
        "NightModeProcessor (1024 st)   : {:>10.1} ns/op | {:>7.2} Msamples/s ({} iters, {:?})",
        ns_per_op, msamples_per_s, DSP_ITERS, elapsed
    );
}

fn bench_stereo_spatializer() {
    let mut spatial = StereoSpatializer::new(1.35);
    let template = make_stereo_sine_buffer();
    let mut buf = template.clone();

    // Warmup
    for _ in 0..200 {
        buf.copy_from_slice(&template);
        spatial.process(black_box(&mut buf));
        black_box(buf[0]);
    }

    let start = Instant::now();
    for _ in 0..DSP_ITERS {
        buf.copy_from_slice(&template);
        spatial.process(black_box(&mut buf));
        black_box(buf[0]);
    }
    let elapsed = start.elapsed();
    let secs = elapsed.as_secs_f64();
    let ns_per_op = elapsed.as_nanos() as f64 / DSP_ITERS as f64;
    let msamples_per_s = (DSP_ITERS as f64 * DSP_STEREO_SAMPLES as f64) / secs / 1_000_000.0;

    println!(
        "StereoSpatializer (1024 st)    : {:>10.1} ns/op | {:>7.2} Msamples/s ({} iters, {:?})",
        ns_per_op, msamples_per_s, DSP_ITERS, elapsed
    );
}

fn bench_momentary_loudness_meter() {
    let mut meter = MomentaryLoudnessMeter::new(SAMPLE_RATE);
    let buf = make_stereo_sine_buffer();

    // Warmup
    for _ in 0..200 {
        meter.process(black_box(&buf), 2);
        black_box(meter.momentary_lufs());
    }

    let start = Instant::now();
    for _ in 0..DSP_ITERS {
        meter.process(black_box(&buf), 2);
        black_box(meter.momentary_lufs());
    }
    let elapsed = start.elapsed();
    let secs = elapsed.as_secs_f64();
    let ns_per_op = elapsed.as_nanos() as f64 / DSP_ITERS as f64;
    let msamples_per_s = (DSP_ITERS as f64 * DSP_STEREO_SAMPLES as f64) / secs / 1_000_000.0;

    println!(
        "MomentaryLoudnessMeter (1024)  : {:>10.1} ns/op | {:>7.2} Msamples/s ({} iters, {:?})",
        ns_per_op, msamples_per_s, DSP_ITERS, elapsed
    );
}

fn bench_audio_spectrum_analyzer() {
    let mut analyzer = AudioSpectrumAnalyzer::new(SAMPLE_RATE);
    let buf = make_stereo_sine_buffer();

    // Warmup
    for _ in 0..200 {
        black_box(analyzer.push_samples(black_box(&buf), 2));
        black_box(analyzer.snapshot().rms_level);
    }

    let start = Instant::now();
    for _ in 0..DSP_ITERS {
        black_box(analyzer.push_samples(black_box(&buf), 2));
        black_box(analyzer.snapshot().rms_level);
    }
    let elapsed = start.elapsed();
    let secs = elapsed.as_secs_f64();
    let ns_per_op = elapsed.as_nanos() as f64 / DSP_ITERS as f64;
    let msamples_per_s = (DSP_ITERS as f64 * DSP_STEREO_SAMPLES as f64) / secs / 1_000_000.0;

    println!(
        "AudioSpectrumAnalyzer (512 FFT): {:>10.1} ns/op | {:>7.2} Msamples/s ({} iters, {:?})",
        ns_per_op, msamples_per_s, DSP_ITERS, elapsed
    );
}

fn bench_dynamic_loudness_leveler() {
    let mut leveler = DynamicLoudnessLeveler::new(SAMPLE_RATE, LoudnessTarget::Web);
    let template = make_stereo_sine_buffer();
    let mut buf = template.clone();

    // Warmup
    for _ in 0..200 {
        buf.copy_from_slice(&template);
        leveler.process(black_box(&mut buf), 2);
        black_box(buf[0]);
    }

    let start = Instant::now();
    for _ in 0..DSP_ITERS {
        buf.copy_from_slice(&template);
        leveler.process(black_box(&mut buf), 2);
        black_box(buf[0]);
    }
    let elapsed = start.elapsed();
    let secs = elapsed.as_secs_f64();
    let ns_per_op = elapsed.as_nanos() as f64 / DSP_ITERS as f64;
    let msamples_per_s = (DSP_ITERS as f64 * DSP_STEREO_SAMPLES as f64) / secs / 1_000_000.0;

    println!(
        "DynamicLoudnessLeveler (Web)   : {:>10.1} ns/op | {:>7.2} Msamples/s ({} iters, {:?})",
        ns_per_op, msamples_per_s, DSP_ITERS, elapsed
    );
}

fn main() {
    println!("=== syncverse-codecs pure-Rust microbenchmarks ===");
    bench_bt709_1080p();
    bench_audio_equalizer_10band();
    bench_night_mode_processor();
    bench_stereo_spatializer();
    bench_momentary_loudness_meter();
    bench_audio_spectrum_analyzer();
    bench_dynamic_loudness_leveler();
}
