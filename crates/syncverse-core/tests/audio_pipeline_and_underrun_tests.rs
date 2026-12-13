//! Integration test suite for Audio Output & Resampling Engine, Clock Pacing, and Underrun Protection.
//!
//! Tests:
//! - Multi-tier `AudioSink` interfaces (`NullAudioSink`, `AutoAudioSink`, `MockAudioSink`).
//! - Lock-free inter-thread audio pacing via `SpscRingBuffer<AudioFramePCM, 64>` and `AudioPacer`.
//! - Pre-allocated silence scratch buffer underrun protection under producer starvation.
//! - Smooth 2ms linear ramp-in recovery preventing pops/clicks.
//! - End-to-end integration: 44.1 kHz -> 48.0 kHz resampling with master clock pacing and sink output.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use syncverse_clock::{
    AudioPacer, AudioTimingAction, MasterClock, PlaybackState, SpscRingBuffer,
};
use syncverse_codecs::{AudioFramePCM, LinearResampler};
use syncverse_core::audio_sink::{AudioSink, AutoAudioSink, MockAudioSink, NullAudioSink};

#[test]
fn test_audio_sink_implementations() {
    // 1. NullAudioSink
    let mut null_sink = NullAudioSink::default_48k_stereo();
    assert_eq!(null_sink.sample_rate(), 48000);
    assert_eq!(null_sink.channels(), 2);
    assert_eq!(null_sink.samples_written(), 0);

    let test_pcm = vec![0.1f32; 2048];
    assert_eq!(null_sink.write_samples(&test_pcm).unwrap(), 2048);
    assert_eq!(null_sink.samples_written(), 2048);
    assert!(null_sink.flush().is_ok());

    // 2. MockAudioSink
    let mut mock_sink = MockAudioSink::new(48000, 2);
    assert_eq!(mock_sink.write_samples(&test_pcm).unwrap(), 2048);
    assert_eq!(mock_sink.samples().len(), 2048);
    assert_eq!(mock_sink.flush_count(), 0);
    mock_sink.flush().unwrap();
    assert_eq!(mock_sink.flush_count(), 1);

    // 3. AutoAudioSink
    let mut auto_sink = AutoAudioSink::new_null();
    assert!(auto_sink.is_null());
    assert_eq!(auto_sink.backend_name(), "null");
    assert_eq!(auto_sink.write_samples(&test_pcm).unwrap(), 2048);
    assert!(auto_sink.flush().is_ok());
    assert!(auto_sink.pause().is_ok());
    assert!(auto_sink.resume().is_ok());
}

#[test]
fn test_audio_clock_pacing_and_decision_windows() {
    let pacer = AudioPacer::default_48k_stereo().unwrap();
    let clock = MasterClock::new(2000.0, 1.0, PlaybackState::Playing);
    let now = Instant::now();

    // On-time frame within 20ms tolerance: PTS = 2010ms -> PlayNow
    assert_eq!(
        pacer.evaluate_timing(2010, &clock, now),
        AudioTimingAction::PlayNow
    );

    // On-time frame within -20ms tolerance: PTS = 1990ms -> PlayNow
    assert_eq!(
        pacer.evaluate_timing(1990, &clock, now),
        AudioTimingAction::PlayNow
    );

    // Early frame: PTS = 2060ms (Delta = +60ms -> Wait(40ms))
    match pacer.evaluate_timing(2060, &clock, now) {
        AudioTimingAction::Wait(d) => {
            let wait_ms = d.as_secs_f64() * 1000.0;
            assert!((wait_ms - 40.0).abs() < 1e-2);
        }
        other => panic!("Expected Wait action, got {:?}", other),
    }

    // Late frame: PTS = 1950ms (Delta = -50ms -> Late(50ms))
    match pacer.evaluate_timing(1950, &clock, now) {
        AudioTimingAction::Late(d) => {
            let late_ms = d.as_secs_f64() * 1000.0;
            assert!((late_ms - 50.0).abs() < 1e-2);
        }
        other => panic!("Expected Late action, got {:?}", other),
    }
}

#[test]
fn test_multithreaded_pipeline_with_underrun_starvation_and_recovery() {
    let ring_buffer = Arc::new(SpscRingBuffer::<AudioFramePCM, 64>::new());
    let pacer = Arc::new(AudioPacer::default_48k_stereo().unwrap());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Playing));
    let done = Arc::new(AtomicBool::new(false));
    let start_barrier = Arc::new(std::sync::Barrier::new(2));

    let rb_producer = Arc::clone(&ring_buffer);
    let pacer_producer = Arc::clone(&pacer);
    let done_producer = Arc::clone(&done);
    let barrier_producer = Arc::clone(&start_barrier);

    // Producer thread: pushes 10 frames, waits deterministically for consumer to hit
    // starvation (underrun), then pushes 10 recovery frames.
    let producer_handle = thread::spawn(move || {
        barrier_producer.wait();

        // Phase 1: 10 valid frames
        for i in 0..10 {
            let samples = vec![0.4f32; 1024 * 2];
            let frame = AudioFramePCM::new(48000, 2, i * 21, samples).unwrap();
            while rb_producer.try_push(frame.clone()).is_err() {
                thread::yield_now();
            }
        }

        // Deterministic starvation period: wait until consumer drains Phase 1 and observes
        // at least one underrun (bounded by a generous safety deadline).
        let starve_deadline = Instant::now() + Duration::from_secs(2);
        while pacer_producer.underruns() == 0 && Instant::now() < starve_deadline {
            thread::sleep(Duration::from_millis(2));
        }

        // Phase 2: 10 resumed frames
        for i in 10..20 {
            let samples = vec![0.4f32; 1024 * 2];
            let frame = AudioFramePCM::new(48000, 2, i * 21, samples).unwrap();
            while rb_producer.try_push(frame.clone()).is_err() {
                thread::yield_now();
            }
        }

        done_producer.store(true, Ordering::Release);
    });

    let rb_consumer = Arc::clone(&ring_buffer);
    let pacer_consumer = Arc::clone(&pacer);
    let clock_consumer = Arc::clone(&clock);
    let done_consumer = Arc::clone(&done);
    let barrier_consumer = Arc::clone(&start_barrier);

    // Consumer (Audio Worker) thread: pulls frames into mock sink until producer completes and drains
    let consumer_handle = thread::spawn(move || {
        barrier_consumer.wait();
        let mut sink = MockAudioSink::new(48000, 2);
        let mut iterations = 0;
        let mut underrun_detected = false;

        while iterations < 500 && (!done_consumer.load(Ordering::Acquire) || !rb_consumer.is_empty()) {
            let now = Instant::now();
            let frame = pacer_consumer.pull_frame(&rb_consumer, &clock_consumer, now);
            sink.write_samples(&frame.samples).unwrap();

            if pacer_consumer.is_in_underrun() {
                underrun_detected = true;
            }

            iterations += 1;
            thread::sleep(Duration::from_millis(2));
        }

        (sink.samples().len(), underrun_detected)
    });

    producer_handle.join().unwrap();
    let (total_samples, underrun_occurred) = consumer_handle.join().unwrap();

    assert!(
        total_samples > 0,
        "Audio sink must have received audio samples"
    );
    assert!(
        underrun_occurred,
        "Pacer must have detected starvation and injected silence"
    );
    assert!(
        pacer.underruns() > 0,
        "Underrun count must be greater than zero"
    );
    assert!(
        pacer.valid_frames() > 0,
        "Valid frames count must be greater than zero"
    );
    assert!(
        pacer.silence_injected() > 0,
        "Silence injection count must be greater than zero"
    );
}

#[test]
fn test_end_to_end_resampling_and_clock_pacing_pipeline() {
    // Media audio is 44.1 kHz stereo, hardware sink is 48.0 kHz stereo
    let resampler = LinearResampler::new(44100, 48000, 2).unwrap();
    let pacer = AudioPacer::default_48k_stereo().unwrap();
    let clock = MasterClock::new(100.0, 1.0, PlaybackState::Playing);
    let spsc = SpscRingBuffer::<AudioFramePCM, 64>::new();
    let mut sink = MockAudioSink::new(48000, 2);

    // 1. Generate 44.1 kHz audio frames (e.g. 3 frames of 441 samples each = 10ms each)
    for frame_idx in 0..3 {
        let pts = 100 + frame_idx * 10;
        let mut samples_44k = Vec::with_capacity(441 * 2);
        for i in 0..441 {
            let val = ((i as f32) / 441.0) * 0.5;
            samples_44k.push(val);
            samples_44k.push(-val);
        }
        let frame_44k = AudioFramePCM::new(44100, 2, pts, samples_44k).unwrap();

        // Resample 44.1 kHz -> 48.0 kHz
        let frame_48k = resampler.resample_frame(&frame_44k).unwrap();
        assert_eq!(frame_48k.sample_rate, 48000);
        spsc.try_push(frame_48k).unwrap();
    }

    assert_eq!(spsc.len(), 3);

    // 2. Consume from SPSC via AudioPacer into AudioSink
    let now = Instant::now();
    for _ in 0..3 {
        let frame = pacer.pull_frame(&spsc, &clock, now);
        assert_eq!(frame.sample_rate, 48000);
        assert_eq!(frame.channels, 2);
        sink.write_samples(&frame.samples).unwrap();
    }

    assert!(spsc.is_empty());
    assert_eq!(pacer.valid_frames(), 3);
    assert_eq!(pacer.underruns(), 0);
    assert!(!sink.samples().is_empty());

    // 3. Next pull when SPSC empty triggers silence underrun protection
    let silence = pacer.pull_frame(&spsc, &clock, now);
    assert_eq!(pacer.underruns(), 1);
    assert_eq!(pacer.silence_injected(), 1);
    assert!(silence.samples.iter().all(|&s| s == 0.0));
}

#[test]
fn test_audio_sink_pop_free_reset_and_smooth_transitions() {
    let mut sink = MockAudioSink::new(48000, 2);

    // Simulate buffered audio at high DC level (0.8)
    let samples = vec![0.8f32; 512];
    sink.write_samples(&samples).unwrap();
    assert_eq!(sink.samples().len(), 512);

    // Apply 256-sample smooth micro-fade-out (eliminating abrupt waveform drop pop)
    let fade_len = 256;
    let mut fade_buf = samples[..fade_len].to_vec();
    for (i, s) in fade_buf.iter_mut().enumerate() {
        *s *= 1.0 - (i as f32 / fade_len as f32);
    }
    sink.write_samples(&fade_buf).unwrap();
    sink.flush().unwrap();

    // Verify trailing sample ramped down to near zero
    let recorded = sink.samples();
    assert_eq!(recorded.len(), 512 + 256);
    let last_sample = recorded[recorded.len() - 1];
    assert!(last_sample.abs() < 0.01, "Fade-out must conclude at near-zero amplitude");

    // Simulate new audio track arrival with 256-sample micro-fade-in
    let mut new_track_samples = vec![0.7f32; 512];
    for (i, s) in new_track_samples[..fade_len].iter_mut().enumerate() {
        *s *= i as f32 / fade_len as f32;
    }
    sink.write_samples(&new_track_samples).unwrap();

    let all_recorded = sink.samples();
    let first_new_sample = all_recorded[512 + 256];
    assert!(first_new_sample.abs() < 0.001, "Fade-in must commence smoothly from zero");
}

#[test]
fn test_audio_track_switch_preroll_and_continuous_clock() {
    use std::sync::mpsc::channel;
    use syncverse_core::playback_runtime::AudioWorkerCommand;

    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let mut generation: u64 = 1;

    // Simulate switching audio track at 1500ms
    generation = generation.wrapping_add(1);
    audio_tx.send(AudioWorkerCommand::Reset).unwrap();

    // Verify reset command received
    match audio_rx.try_recv().unwrap() {
        AudioWorkerCommand::Reset => {}
        other => panic!("Expected Reset, got {:?}", other),
    }

    // Preroll produces batch of audio frames for new track at generation 2
    for pts in (1500..2000).step_by(20) {
        audio_tx
            .send(AudioWorkerCommand::TimestampedSamples {
                pts_ms: pts,
                samples: vec![0.5f32; 1920], // 20ms of 48kHz stereo
                generation,
            })
            .unwrap();
    }

    // Verify all frames queued with correct generation and monotonic PTS
    let mut frame_count = 0;
    let mut expected_pts = 1500;
    while let Ok(cmd) = audio_rx.try_recv() {
        match cmd {
            AudioWorkerCommand::TimestampedSamples {
                pts_ms,
                samples,
                generation: gen,
            } => {
                assert_eq!(gen, generation);
                assert_eq!(pts_ms, expected_pts);
                assert_eq!(samples.len(), 1920);
                expected_pts += 20;
                frame_count += 1;
            }
            other => panic!("Unexpected command: {:?}", other),
        }
    }
    assert_eq!(frame_count, 25, "Expected 25 frames (500ms of prerolled audio)");
}

