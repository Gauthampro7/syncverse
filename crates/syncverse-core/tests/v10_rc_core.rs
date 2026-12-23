//! Deterministic, flake-free integration tests for Syncverse v0.10.0 RC core runtime fixes:
//! - Pre-host STUN discovery spawns `NatMux::spawn_reader()` (no 15s timeout) and falls back cleanly
//! - `PlayerCommand::Stop` drops `session` and releases handles/state immediately
//! - Consecutive `OpenFile` coalescing and `current_file_path` cleanup on open error
//! - Host mid-party `OpenFile` resets remote peers' tracked readiness
//! - `duration_ms == 0` EOF detection waits for `video_ring` drain and guards Watch-Party Clients
//! - `run_audio_sink_worker` caps `pending_queue` at `MAX_PENDING_AUDIO_CHUNKS` and skips dead Reset fade
//! - Host migration binds `HostServer` reusing the departing client's local UDP port
//! - CLI `NO_COLOR` / non-TTY usage output, `chat export` documentation, and `verify` repo-root check

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};
use syncverse_codecs::VideoFrameRGBA;
use syncverse_core::audio_sink::{AudioSink, AudioSinkError};
use syncverse_core::playback_runtime::{
    bind_promoted_host_server, coalesce_command_batch, create_pre_host_stun_mux,
    is_host_peer_effectively_ready, is_playback_eof_reached, resolve_eof_action,
    run_audio_sink_worker_with_sink, run_playback_worker_with_dirs, AudioWorkerCommand, EofAction,
    MAX_PENDING_AUDIO_CHUNKS, VIDEO_RING_CAPACITY,
};
use syncverse_sync::{ClientNode, StunConfig, STUN_MAGIC_COOKIE};
use syncverse_ui::{
    PlayerCommand, TripleBufferSnapshotExchange, UiEvent, PLAYBACK_STATE_PAUSED,
    SNAPSHOT_FLAG_LOCAL_READY,
};

/// Writes a valid 48 kHz 16-bit stereo PCM WAV file with `duration_ms` of silence.
fn write_minimal_wav(path: &std::path::Path, duration_ms: u32) {
    let sample_rate: u32 = 48_000;
    let channels: u16 = 2;
    let bits_per_sample: u16 = 16;
    let bytes_per_sample: u32 = (channels as u32) * (bits_per_sample as u32 / 8);
    let num_frames: u32 = (sample_rate * duration_ms) / 1000;
    let data_bytes: u32 = num_frames * bytes_per_sample;
    let riff_size: u32 = 36 + data_bytes;
    let byte_rate: u32 = sample_rate * bytes_per_sample;
    let block_align: u16 = channels * (bits_per_sample / 8);

    let mut buf = Vec::with_capacity((44 + data_bytes) as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits_per_sample.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_bytes.to_le_bytes());
    buf.resize((44 + data_bytes) as usize, 0u8);

    std::fs::write(path, &buf).expect("write minimal WAV fixture");
}

/// Encodes a valid RFC 8489 STUN Binding Success response containing an IPv4 XOR-MAPPED-ADDRESS.
fn encode_stun_binding_response(tx_id: &[u8; 12], mapped: SocketAddrV4) -> [u8; 32] {
    let mut out = [0u8; 32];
    // Binding Success Response (0x0101), body len = 12 bytes
    out[0..2].copy_from_slice(&0x0101u16.to_be_bytes());
    out[2..4].copy_from_slice(&12u16.to_be_bytes());
    out[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    out[8..20].copy_from_slice(tx_id);
    // Attribute XOR-MAPPED-ADDRESS (0x0020), len = 8
    out[20..22].copy_from_slice(&0x0020u16.to_be_bytes());
    out[22..24].copy_from_slice(&8u16.to_be_bytes());
    out[24] = 0x00;
    out[25] = 0x01; // IPv4
    let xport = mapped.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    let xip = u32::from(*mapped.ip()) ^ STUN_MAGIC_COOKIE;
    out[26..28].copy_from_slice(&xport.to_be_bytes());
    out[28..32].copy_from_slice(&xip.to_be_bytes());
    out
}

#[test]
fn test_stop_releases_session_and_resets_snapshot() {
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v10_stop_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let wav_path = dir.join("sample.wav");
    write_minimal_wav(&wav_path, 1500);

    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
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
        run_playback_worker_with_dirs(cmd_rx, audio_tx, event_tx, ex_w, ring_w, clk_w, run_w, None);
    });
    started.wait();

    // Open valid WAV and wait until session duration & local_ready appear on snapshot.
    cmd_tx.send(PlayerCommand::OpenFile(wav_path.clone())).unwrap();
    let open_deadline = Instant::now() + Duration::from_secs(5);
    let mut opened = false;
    while Instant::now() < open_deadline {
        let snap = exchange.poll_latest_snapshot();
        if snap.media_duration_pts > 0 && (snap.playback_state & SNAPSHOT_FLAG_LOCAL_READY) != 0 {
            opened = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(opened, "expected opened WAV to populate snapshot duration and local_ready");

    // Stop must drop `session` immediately, clearing duration to 0, position to 0, and local_ready.
    cmd_tx.send(PlayerCommand::Stop).unwrap();
    let stop_deadline = Instant::now() + Duration::from_secs(5);
    let mut stopped_and_released = false;
    while Instant::now() < stop_deadline {
        let snap = exchange.poll_latest_snapshot();
        if snap.media_duration_pts == 0
            && snap.media_position_pts == 0
            && (snap.playback_state & SNAPSHOT_FLAG_LOCAL_READY) == 0
            && (snap.playback_state & 0xFF) == PLAYBACK_STATE_PAUSED
        {
            stopped_and_released = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        stopped_and_released,
        "Stop must drop session and publish media_duration_pts == 0, paused, not ready"
    );

    // `/clip` after Stop must reject because `current_file_path` and `session` were cleared.
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/clip 00:00 00:01".to_string(),
        ))
        .unwrap();
    let clip_deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_no_media_clip_err = false;
    while Instant::now() < clip_deadline {
        if let Ok(UiEvent::NewChatRecord(rec)) = event_rx.recv_timeout(Duration::from_millis(100)) {
            let body = String::from_utf8_lossy(&rec.payload);
            if body.contains("no media file loaded") {
                saw_no_media_clip_err = true;
                break;
            }
        }
    }
    assert!(
        saw_no_media_clip_err,
        "Stop must clear current_file_path so /clip reports 'no media file loaded'"
    );

    running.store(false, Ordering::Release);
    drop(cmd_tx);
    worker.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_open_file_error_clears_file_path_and_coalesces_consecutive_opens() {
    // 1. Pure coalescing check: multiple OpenFiles keep only the last, and stale Seeks before it drop.
    let batch = vec![
        PlayerCommand::SetVolume(0.8),
        PlayerCommand::OpenFile(PathBuf::from("first.mkv")),
        PlayerCommand::Seek(5_000),
        PlayerCommand::OpenFile(PathBuf::from("second.mkv")),
        PlayerCommand::OpenFile(PathBuf::from("third.mkv")),
        PlayerCommand::Seek(10_000),
        PlayerCommand::Seek(25_000),
    ];
    let coalesced = coalesce_command_batch(batch);
    assert_eq!(coalesced.len(), 3);
    assert!(matches!(coalesced[0], PlayerCommand::SetVolume(_)));
    assert!(matches!(&coalesced[1], PlayerCommand::OpenFile(p) if p == &PathBuf::from("third.mkv")));
    assert!(matches!(coalesced[2], PlayerCommand::Seek(25_000)));

    // 2. End-to-end OpenFile error cleanup: open a valid file, then fail opening a missing file;
    //    `current_file_path` must be cleared so `/clip` reports no active media file.
    let dir = std::env::temp_dir().join(format!(
        "syncverse_v10_open_err_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let valid_wav = dir.join("valid.wav");
    let missing_mkv = dir.join("does_not_exist.mkv");
    write_minimal_wav(&valid_wav, 1000);

    let (cmd_tx, cmd_rx) = channel::<PlayerCommand>();
    let (audio_tx, _audio_rx) = channel::<AudioWorkerCommand>();
    let (event_tx, event_rx) = channel::<UiEvent>();
    let exchange = Arc::new(TripleBufferSnapshotExchange::new());
    let video_ring = Arc::new(SpscRingBuffer::<VideoFrameRGBA, VIDEO_RING_CAPACITY>::new());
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
        run_playback_worker_with_dirs(cmd_rx, audio_tx, event_tx, ex_w, ring_w, clk_w, run_w, None);
    });
    started.wait();

    cmd_tx.send(PlayerCommand::OpenFile(valid_wav)).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if exchange.poll_latest_snapshot().media_duration_pts > 0 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(exchange.poll_latest_snapshot().media_duration_pts > 0);

    // Open nonexistent file -> must emit error notification, clear duration, and clear current_file_path.
    cmd_tx.send(PlayerCommand::OpenFile(missing_mkv)).unwrap();
    let err_deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_open_error = false;
    while Instant::now() < err_deadline {
        if let Ok(UiEvent::HudNotification { text, .. }) =
            event_rx.recv_timeout(Duration::from_millis(100))
        {
            if text.contains("Error opening") {
                saw_open_error = true;
                break;
            }
        }
    }
    assert!(saw_open_error, "expected Error opening HUD notification");
    let post_err_snap = exchange.poll_latest_snapshot();
    assert_eq!(post_err_snap.media_duration_pts, 0);
    assert_eq!(post_err_snap.playback_state & SNAPSHOT_FLAG_LOCAL_READY, 0);

    // Verify `current_file_path` was cleared (not stuck on `valid.wav`).
    cmd_tx
        .send(PlayerCommand::ExecuteSlashCommand(
            "/clip 00:00 00:01".to_string(),
        ))
        .unwrap();
    let clip_deadline = Instant::now() + Duration::from_secs(5);
    let mut clip_rejected_no_media = false;
    while Instant::now() < clip_deadline {
        if let Ok(UiEvent::NewChatRecord(rec)) = event_rx.recv_timeout(Duration::from_millis(100)) {
            let body = String::from_utf8_lossy(&rec.payload);
            if body.contains("no media file loaded") {
                clip_rejected_no_media = true;
                break;
            }
        }
    }
    assert!(
        clip_rejected_no_media,
        "OpenFile error must clear current_file_path so /clip reports 'no media file loaded'"
    );

    running.store(false, Ordering::Release);
    drop(cmd_tx);
    worker.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_host_open_file_resets_remote_peer_readiness() {
    let peer_addr: SocketAddr = "127.0.0.1:45123".parse().unwrap();
    let mut awaiting: HashSet<SocketAddr> = HashSet::new();

    // Before host loads a new file, a peer with media + is_user_ready=true passes the gate.
    assert!(is_host_peer_effectively_ready(&peer_addr, true, true, &awaiting));

    // Host opens a new file mid-party -> peer is added to awaiting set and gate blocks it
    // even while the cached ClientSession still reports old has_media/is_user_ready.
    awaiting.insert(peer_addr);
    assert!(!is_host_peer_effectively_ready(&peer_addr, true, true, &awaiting));

    // Once the peer loads the new file and sends a fresh PeerStatus(has_media=true, is_ready=true),
    // it is removed from `awaiting` and passes the gate again.
    awaiting.remove(&peer_addr);
    assert!(is_host_peer_effectively_ready(&peer_addr, true, true, &awaiting));
    assert!(!is_host_peer_effectively_ready(&peer_addr, false, true, &awaiting));
    assert!(!is_host_peer_effectively_ready(&peer_addr, true, false, &awaiting));
}

#[test]
fn test_eof_detection_duration_zero_and_watch_party_client_guard() {
    // 1. Unknown-duration streams (`duration_ms == 0`, e.g. MPEG-TS / unindexed MKV)
    //    must wait for demux EOF AND full drain of `video_ring` and `overflow_frame`.
    assert!(!is_playback_eof_reached(0, 5_000.0, false, true, true, false));
    assert!(!is_playback_eof_reached(0, 5_000.0, true, true, false, false));
    assert!(!is_playback_eof_reached(0, 5_000.0, true, true, true, true));
    assert!(is_playback_eof_reached(0, 5_000.0, true, true, true, false));
    // Audio-only stream with duration_ms == 0 triggers as soon as demux reaches EOF.
    assert!(is_playback_eof_reached(0, 5_000.0, true, false, false, false));

    // 2. Known-duration streams (`duration_ms > 0`) must not cut off while video frames remain buffered.
    assert!(!is_playback_eof_reached(10_000, 9_999.0, false, true, true, false));
    assert!(!is_playback_eof_reached(10_000, 10_050.0, false, true, false, false));
    assert!(!is_playback_eof_reached(10_000, 10_050.0, false, true, true, true));
    assert!(is_playback_eof_reached(10_000, 10_050.0, false, true, true, false));
    // Audio-only stream with known duration triggers at duration boundary.
    assert!(is_playback_eof_reached(10_000, 10_000.0, false, false, false, false));

    // 3. Watch-Party Client guard disables local loop and playlist auto-advance at EOF.
    assert_eq!(resolve_eof_action(true, true), EofAction::PauseOnlyForPartyClient);
    assert_eq!(resolve_eof_action(true, false), EofAction::PauseOnlyForPartyClient);
    assert_eq!(resolve_eof_action(false, true), EofAction::LoopToStart);
    assert_eq!(resolve_eof_action(false, false), EofAction::PauseAndNotifyUi);
}

/// Mock `AudioSink` that records every `write_samples` and `flush` call in order.
struct RecordingSink {
    writes_before_flush: Arc<AtomicUsize>,
    flush_count: Arc<AtomicUsize>,
    written_chunks: Arc<Mutex<Vec<f32>>>,
}

impl AudioSink for RecordingSink {
    fn write_samples(&mut self, samples: &[f32]) -> Result<usize, AudioSinkError> {
        if self.flush_count.load(Ordering::Acquire) == 0 {
            self.writes_before_flush.fetch_add(1, Ordering::AcqRel);
        }
        if let Some(&first) = samples.first() {
            self.written_chunks.lock().unwrap().push(first);
        }
        Ok(samples.len())
    }

    fn pause(&mut self) -> Result<(), AudioSinkError> {
        Ok(())
    }

    fn resume(&mut self) -> Result<(), AudioSinkError> {
        Ok(())
    }

    fn flush(&mut self) -> Result<(), AudioSinkError> {
        self.flush_count.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn latency_ms(&self) -> u64 {
        0
    }

    fn queued_ms(&self) -> u64 {
        0
    }

    fn sample_rate(&self) -> u32 {
        48_000
    }

    fn channels(&self) -> u16 {
        2
    }

    fn is_device_healthy(&self) -> bool {
        true
    }
}

#[test]
fn test_audio_worker_pending_queue_cap_and_reset_skips_dead_fade() {
    let (tx, rx) = channel::<AudioWorkerCommand>();
    let clock = Arc::new(MasterClock::new(0.0, 1.0, PlaybackState::Paused));
    let running = Arc::new(AtomicBool::new(true));
    let started = Arc::new(Barrier::new(2));

    let writes_before_flush = Arc::new(AtomicUsize::new(0));
    let flush_count = Arc::new(AtomicUsize::new(0));
    let written_chunks = Arc::new(Mutex::new(Vec::<f32>::new()));

    let sink = Box::new(RecordingSink {
        writes_before_flush: Arc::clone(&writes_before_flush),
        flush_count: Arc::clone(&flush_count),
        written_chunks: Arc::clone(&written_chunks),
    });

    let clk_w = Arc::clone(&clock);
    let run_w = Arc::clone(&running);
    let started_w = Arc::clone(&started);
    let worker = thread::spawn(move || {
        started_w.wait();
        run_audio_sink_worker_with_sink(rx, clk_w, run_w, sink);
    });
    started.wait();

    // 1. Queue chunks while paused and send Reset -> must flush WITHOUT writing dead fade-out samples.
    tx.send(AudioWorkerCommand::TimestampedSamples {
        pts_ms: 0,
        samples: vec![0.5; 512],
        generation: 0,
    })
    .unwrap();
    tx.send(AudioWorkerCommand::Reset).unwrap();

    let flush_deadline = Instant::now() + Duration::from_secs(3);
    while flush_count.load(Ordering::Acquire) == 0 && Instant::now() < flush_deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(flush_count.load(Ordering::Acquire), 1);
    assert_eq!(
        writes_before_flush.load(Ordering::Acquire),
        0,
        "Reset must not write dead fade-out samples immediately before flush()"
    );

    // 2. Overflow pending_queue while paused (send MAX_PENDING_AUDIO_CHUNKS + 30 chunks with generation=1).
    //    Oldest chunks must be dropped so at most MAX_PENDING_AUDIO_CHUNKS survive and the newest marker arrives.
    let total_sent = MAX_PENDING_AUDIO_CHUNKS + 30;
    for i in 0..total_sent {
        let marker = (i + 1) as f32 * 0.001;
        tx.send(AudioWorkerCommand::TimestampedSamples {
            pts_ms: 0,
            samples: vec![marker; 64],
            generation: 1,
        })
        .unwrap();
    }
    // Synchronize command drain before unpausing via a harmless volume command + slight settle,
    // wait until we can unpause cleanly: set speed (handled after all queued samples).
    tx.send(AudioWorkerCommand::SetVolume(1.0)).unwrap();
    thread::sleep(Duration::from_millis(40));

    // Now unpause clock so worker drains all retained chunks from `pending_queue`.
    clock.set_state(Instant::now(), PlaybackState::Playing);
    tx.send(AudioWorkerCommand::Resume).unwrap();

    let drain_deadline = Instant::now() + Duration::from_secs(3);
    while written_chunks.lock().unwrap().len() < MAX_PENDING_AUDIO_CHUNKS
        && Instant::now() < drain_deadline
    {
        thread::sleep(Duration::from_millis(5));
    }

    tx.send(AudioWorkerCommand::Shutdown).unwrap();
    running.store(false, Ordering::Release);
    worker.join().unwrap();

    let chunks = written_chunks.lock().unwrap();
    assert_eq!(
        chunks.len(),
        MAX_PENDING_AUDIO_CHUNKS,
        "pending_queue must be capped at MAX_PENDING_AUDIO_CHUNKS (64)"
    );
    let expected_newest = (total_sent as f32) * 0.001;
    let last_written = *chunks.last().unwrap();
    assert!(
        (last_written - expected_newest).abs() < 1e-4,
        "oldest chunks should drop on overflow while newest ({expected_newest}) is preserved; got {last_written}"
    );
}

#[test]
fn test_pre_host_stun_mux_spawns_reader_and_falls_back_on_busy_port() {
    // 1. Spin up a deterministic loopback mock STUN server.
    let server_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    server_sock
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let server_addr = server_sock.local_addr().unwrap();
    let expected_mapped = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 42), 54321);

    let stop_server = Arc::new(AtomicBool::new(false));
    let stop_clone = Arc::clone(&stop_server);
    let ready = Arc::new(Barrier::new(2));
    let ready_clone = Arc::clone(&ready);

    let server_handle = thread::spawn(move || {
        ready_clone.wait();
        let mut buf = [0u8; 512];
        while !stop_clone.load(Ordering::Acquire) {
            if let Ok((n, from)) = server_sock.recv_from(&mut buf) {
                if n >= 20 {
                    let mut tx_id = [0u8; 12];
                    tx_id.copy_from_slice(&buf[8..20]);
                    let resp = encode_stun_binding_response(&tx_id, expected_mapped);
                    let _ = server_sock.send_to(&resp, from);
                }
            }
        }
    });
    ready.wait();

    // 2. Create pre-host STUN mux with an occupied preferred port to verify fallback to 0.0.0.0:0
    //    AND verify `spawn_reader()` actually reads the STUN reply instead of timing out!
    let blocker = UdpSocket::bind("0.0.0.0:0").unwrap();
    let busy_port = blocker.local_addr().unwrap().port();
    let (mux, _reader_guard) =
        create_pre_host_stun_mux(Some(busy_port)).expect("fallback bind + spawn_reader must succeed");

    let cfg = StunConfig {
        rto: Duration::from_millis(500),
        attempts: 2,
    };
    let discovered = mux
        .stun_binding(server_addr, &cfg)
        .expect("spawned NatMux reader must receive STUN response without timeout");
    assert_eq!(discovered, SocketAddr::V4(expected_mapped));

    stop_server.store(true, Ordering::Release);
    drop(_reader_guard);
    drop(blocker);
    server_handle.join().unwrap();
}

#[test]
fn test_host_migration_reuses_client_local_port() {
    let dummy_host: SocketAddr = "127.0.0.1:18242".parse().unwrap();
    // Retry briefly in case a parallel test thread grabs the freshly released ephemeral port
    // on a constrained 2-vCPU CI runner between `drop(client)` and `HostServer::bind`.
    let mut last_pair = (0u16, 0u16);
    let mut reused = false;
    for _ in 0..8 {
        let client = ClientNode::bind_for_target(dummy_host, 77).expect("bind client");
        let client_port = client.local_addr().expect("client local_addr").port();
        assert_ne!(client_port, 0);

        // Drop the client socket first, just as `playback_runtime` does before HostServer::bind.
        drop(client);

        let server = bind_promoted_host_server(Some(client_port), 18242)
            .expect("promoted host must bind cleanly");
        let bound_port = server.local_addr().expect("host local_addr").port();
        last_pair = (bound_port, client_port);
        if bound_port == client_port {
            reused = true;
            break;
        }
    }
    assert!(
        reused,
        "promoted HostServer must reuse the departing client's local UDP port (last bound={}, client={})",
        last_pair.0, last_pair.1
    );
}

#[test]
fn test_cli_no_color_usage_chat_export_and_verify_outside_repo() {
    let bin = env!("CARGO_BIN_EXE_syncverse");

    // 1. `--help` under `NO_COLOR=1` (and piped non-TTY stdout) emits zero ANSI escapes and documents `chat export`.
    let help_out = Command::new(bin)
        .arg("--help")
        .env("NO_COLOR", "1")
        .output()
        .expect("run syncverse --help");
    assert!(help_out.status.success(), "syncverse --help must succeed");
    let stdout = String::from_utf8_lossy(&help_out.stdout);
    assert!(
        !stdout.contains('\x1b'),
        "NO_COLOR / non-TTY help output must contain zero ANSI escape codes; got:\n{stdout}"
    );
    assert!(
        stdout.contains("chat") && stdout.contains("export"),
        "help usage must document `chat export`; got:\n{stdout}"
    );

    // 2. `syncverse verify` outside repo root fails cleanly with a clear error message.
    let verify_out = Command::new(bin)
        .arg("verify")
        .current_dir(std::env::temp_dir())
        .env("NO_COLOR", "1")
        .output()
        .expect("run syncverse verify outside repo root");
    assert!(
        !verify_out.status.success(),
        "syncverse verify outside repo root must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&verify_out.stderr);
    assert!(
        stderr.contains("scripts/intent_harness.py") && stderr.contains("repository root"),
        "verify outside repo root must explain missing scripts/intent_harness.py and repo root; got:\n{stderr}"
    );
}
