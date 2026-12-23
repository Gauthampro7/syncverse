//! Deterministic, flake-free integration tests for Syncverse v0.10.0 Wave 2 core wiring:
//! - Planar GPU video ring (`run_playback_worker_planar_with_hw_and_dirs` + `PlanarFramePool`)
//!   and on-demand `VideoViewport::take_screenshot_rgba()` from decoded planar frames
//! - `UiEvent::AudioOutputDevicesDiscovered` emitted on worker startup
//! - `PlayerCommand::SetAudioOutputDevice` -> `AudioWorkerCommand::SwitchDevice` -> `AudioSink::switch_device`
//!   with OSD confirmation on both success and failure
//! - `PlayerCommand::SetReplayGainMode` persistence via `Settings::set_replay_gain_mode` and immediate
//!   `AudioWorkerCommand::SetReplayGain` update

#![deny(warnings)]

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFramePlanar;
use syncverse_common::userdata::{Settings, UserDirs};
use syncverse_core::audio_sink::{AudioSink, AudioSinkError};
use syncverse_core::playback_runtime::{
    run_audio_sink_worker_with_sink_and_events, run_playback_worker_planar_with_hw_and_dirs,
    AudioWorkerCommand, VIDEO_RING_CAPACITY,
};
use syncverse_ui::{PlayerCommand, TripleBufferSnapshotExchange, UiEvent, VideoViewport};

fn has_ffmpeg_cli() -> bool {
    Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn generate_test_mp4(path: &Path) -> bool {
    if !has_ffmpeg_cli() {
        return false;
    }
    Command::new("ffmpeg")
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=25:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=1",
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
            "-ar",
            "48000",
            "-ac",
            "2",
            path.to_str().unwrap(),
        ])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Deterministic mock sink verifying `switch_device` calls and simulating both success and errors.
struct MockSwitchableAudioSink {
    switched_devices: Arc<Mutex<Vec<Option<String>>>>,
    fail_device: Option<String>,
    volume: f32,
    muted: bool,
    paused: bool,
}

impl MockSwitchableAudioSink {
    fn new(
        switched_devices: Arc<Mutex<Vec<Option<String>>>>,
        fail_device: Option<&str>,
    ) -> Self {
        Self {
            switched_devices,
            fail_device: fail_device.map(ToString::to_string),
            volume: 1.0,
            muted: false,
            paused: false,
        }
    }
}

impl AudioSink for MockSwitchableAudioSink {
    fn write_samples(&mut self, samples: &[f32]) -> Result<usize, AudioSinkError> {
        Ok(samples.len())
    }
    fn pause(&mut self) -> Result<(), AudioSinkError> {
        self.paused = true;
        Ok(())
    }
    fn resume(&mut self) -> Result<(), AudioSinkError> {
        self.paused = false;
        Ok(())
    }
    fn flush(&mut self) -> Result<(), AudioSinkError> {
        Ok(())
    }
    fn latency_ms(&self) -> u64 {
        0
    }
    fn sample_rate(&self) -> u32 {
        48_000
    }
    fn channels(&self) -> u16 {
        2
    }
    fn set_volume(&mut self, volume: f32) {
        self.volume = volume;
    }
    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }
    fn switch_device(&mut self, device_name: Option<&str>) -> Result<bool, AudioSinkError> {
        self.switched_devices
            .lock()
            .unwrap()
            .push(device_name.map(ToString::to_string));
        if self.fail_device.as_deref() == device_name && device_name.is_some() {
            return Err(AudioSinkError::Runtime(
                "simulated missing output device".to_string(),
            ));
        }
        Ok(true)
    }
}

#[test]
fn test_set_audio_output_device_dispatches_switch_device_and_osd_feedback() {
    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let audio_shutdown_tx = audio_tx.clone();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let audio_event_tx = event_tx.clone();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFramePlanar, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));
    let started = Arc::new(Barrier::new(3));

    let switched = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let sink = Box::new(MockSwitchableAudioSink::new(
        Arc::clone(&switched),
        Some("Broken DAC"),
    ));

    let audio_clk = Arc::clone(&clock);
    let audio_run = Arc::clone(&running);
    let audio_started = Arc::clone(&started);
    let audio_handle = thread::spawn(move || {
        audio_started.wait();
        run_audio_sink_worker_with_sink_and_events(
            audio_rx,
            audio_clk,
            audio_run,
            sink,
            Some(audio_event_tx),
        );
    });

    let ex_w = Arc::clone(&exchange);
    let ring_w = Arc::clone(&video_ring);
    let clk_w = Arc::clone(&clock);
    let run_w = Arc::clone(&running);
    let worker_started = Arc::clone(&started);
    let worker_handle = thread::spawn(move || {
        worker_started.wait();
        run_playback_worker_planar_with_hw_and_dirs(
            cmd_rx, audio_tx, event_tx, ex_w, ring_w, clk_w, run_w, None, None,
        );
    });
    started.wait();

    // 1. Worker startup must emit UiEvent::AudioOutputDevicesDiscovered.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_devices_discovered = false;
    while Instant::now() < deadline {
        if let Ok(UiEvent::AudioOutputDevicesDiscovered(_)) =
            event_rx.recv_timeout(Duration::from_millis(100))
        {
            saw_devices_discovered = true;
            break;
        }
    }
    assert!(
        saw_devices_discovered,
        "expected AudioOutputDevicesDiscovered on playback worker startup"
    );

    // 2. Switch to valid device, then System Default, then failing device.
    cmd_tx
        .send(PlayerCommand::SetAudioOutputDevice(Some(
            "USB Studio DAC".to_string(),
        )))
        .unwrap();
    cmd_tx
        .send(PlayerCommand::SetAudioOutputDevice(None))
        .unwrap();
    cmd_tx
        .send(PlayerCommand::SetAudioOutputDevice(Some(
            "Broken DAC".to_string(),
        )))
        .unwrap();

    let mut saw_usb_ok = false;
    let mut saw_default_ok = false;
    let mut saw_broken_err = false;
    let switch_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < switch_deadline && !(saw_usb_ok && saw_default_ok && saw_broken_err) {
        if let Ok(UiEvent::HudNotification { text, .. }) =
            event_rx.recv_timeout(Duration::from_millis(100))
        {
            if text.contains("Audio Output: USB Studio DAC") {
                saw_usb_ok = true;
            } else if text.contains("Audio Output: System Default") {
                saw_default_ok = true;
            } else if text.contains("Audio Output error (Broken DAC)") {
                saw_broken_err = true;
            }
        }
    }

    running.store(false, Ordering::Release);
    let _ = audio_shutdown_tx.send(AudioWorkerCommand::Shutdown);
    drop(cmd_tx);
    worker_handle.join().unwrap();
    audio_handle.join().unwrap();

    assert!(saw_usb_ok, "expected OSD confirmation for USB Studio DAC");
    assert!(
        saw_default_ok,
        "expected OSD confirmation for System Default"
    );
    assert!(saw_broken_err, "expected OSD error banner for Broken DAC");

    let calls = switched.lock().unwrap().clone();
    assert_eq!(
        calls,
        vec![
            Some("USB Studio DAC".to_string()),
            None,
            Some("Broken DAC".to_string()),
        ]
    );
}

#[test]
fn test_set_replay_gain_mode_persists_settings_and_emits_audio_worker_update() {
    let tmp = std::env::temp_dir().join(format!(
        "syncverse_v10_core_rg_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    let dirs = UserDirs {
        config: tmp.join("config"),
        state: tmp.join("state"),
    };

    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, audio_rx) = channel::<AudioWorkerCommand>();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFramePlanar, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));
    let started = Arc::new(Barrier::new(2));

    let dirs_w = dirs.clone();
    let ex_w = Arc::clone(&exchange);
    let ring_w = Arc::clone(&video_ring);
    let clk_w = Arc::clone(&clock);
    let run_w = Arc::clone(&running);
    let started_w = Arc::clone(&started);
    let worker = thread::spawn(move || {
        started_w.wait();
        run_playback_worker_planar_with_hw_and_dirs(
            cmd_rx,
            audio_tx,
            event_tx,
            ex_w,
            ring_w,
            clk_w,
            run_w,
            Some(dirs_w),
            None,
        );
    });
    started.wait();

    // Switch ReplayGain mode to "album" and verify both Settings persistence and AudioWorkerCommand.
    cmd_tx
        .send(PlayerCommand::SetReplayGainMode("album".to_string()))
        .unwrap();

    let mut saw_rg_cmd = false;
    let mut saw_rg_osd = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(saw_rg_cmd && saw_rg_osd) {
        if let Ok(AudioWorkerCommand::SetReplayGain(gain)) =
            audio_rx.recv_timeout(Duration::from_millis(50))
        {
            assert!(gain.is_finite() && gain > 0.0);
            saw_rg_cmd = true;
        }
        while let Ok(ev) = event_rx.try_recv() {
            if let UiEvent::HudNotification { text, .. } = ev {
                if text == "ReplayGain: Album" {
                    saw_rg_osd = true;
                }
            }
        }
    }
    assert!(saw_rg_cmd, "expected AudioWorkerCommand::SetReplayGain");
    assert!(saw_rg_osd, "expected OSD 'ReplayGain: Album'");
    assert_eq!(
        Settings::load(&dirs.settings_path()).replay_gain_mode(),
        "album"
    );

    // Switch ReplayGain mode to "off" and verify unity 1.0 linear gain + Settings update.
    cmd_tx
        .send(PlayerCommand::SetReplayGainMode("off".to_string()))
        .unwrap();
    let mut saw_off_gain = false;
    let mut saw_off_osd = false;
    let deadline2 = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline2 && !(saw_off_gain && saw_off_osd) {
        if let Ok(AudioWorkerCommand::SetReplayGain(gain)) =
            audio_rx.recv_timeout(Duration::from_millis(50))
        {
            if (gain - 1.0).abs() < 1e-6 {
                saw_off_gain = true;
            }
        }
        while let Ok(ev) = event_rx.try_recv() {
            if let UiEvent::HudNotification { text, .. } = ev {
                if text == "ReplayGain: Off" {
                    saw_off_osd = true;
                }
            }
        }
    }
    assert!(saw_off_gain, "expected unity ReplayGain 1.0 when mode=off");
    assert!(saw_off_osd, "expected OSD 'ReplayGain: Off'");
    assert_eq!(
        Settings::load(&dirs.settings_path()).replay_gain_mode(),
        "off"
    );

    running.store(false, Ordering::Release);
    drop(cmd_tx);
    worker.join().unwrap();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn test_planar_worker_decodes_pooled_planar_frames_and_screenshots_cleanly() {
    let tmp = std::env::temp_dir().join(format!(
        "syncverse_v10_planar_decode_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let mp4_path = tmp.join("planar_test.mp4");
    if !generate_test_mp4(&mp4_path) {
        let _ = std::fs::remove_dir_all(&tmp);
        return;
    }

    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
    let (event_tx, _event_rx) = channel::<UiEvent>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFramePlanar, VIDEO_RING_CAPACITY>::new());
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));
    let started = Arc::new(Barrier::new(2));

    let ex_w = Arc::clone(&exchange);
    let ring_w = Arc::clone(&video_ring);
    let clk_w = Arc::clone(&clock);
    let run_w = Arc::clone(&running);
    let started_w = Arc::clone(&started);
    let worker = thread::spawn(move || {
        started_w.wait();
        run_playback_worker_planar_with_hw_and_dirs(
            cmd_rx, audio_tx, event_tx, ex_w, ring_w, clk_w, run_w, None, None,
        );
    });
    started.wait();

    cmd_tx
        .send(PlayerCommand::OpenFile(mp4_path.clone()))
        .unwrap();

    // Wait for the planar worker to decode and push a pooled VideoFramePlanar into the ring.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut decoded_frame: Option<VideoFramePlanar> = None;
    while Instant::now() < deadline {
        if let Some(frame) = video_ring.try_pop() {
            decoded_frame = Some(frame);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    running.store(false, Ordering::Release);
    drop(cmd_tx);
    worker.join().unwrap();
    let _ = std::fs::remove_dir_all(&tmp);

    let planar = decoded_frame.expect("planar worker must emit pooled VideoFramePlanar");
    assert_eq!(planar.width, 160);
    assert_eq!(planar.height, 120);
    assert!(
        planar.is_pooled(),
        "planar frames emitted by playback worker must come from PlanarFramePool"
    );

    // Feed decoded planar frame into VideoViewport and verify on-demand screenshot conversion.
    let mut viewport = VideoViewport::new();
    viewport.upload_planar_frame(planar);
    let shot = viewport
        .take_screenshot_rgba()
        .expect("take_screenshot_rgba must convert decoded planar frame to RGBA");
    assert_eq!(shot.width, 160);
    assert_eq!(shot.height, 120);
    assert!(shot.data.len() >= shot.stride * 120);
}
