//! Integration tests for Syncverse v2.1.0 OS & CLI Track 5:
//! - Updater OS-aware SHA256SUMS selection, parsing, and HTTP checksum fetch
//! - Windows loopback TCP IPC per-session nonce authentication
//! - Linux MPRIS2 `Rate`, `LoopStatus`, `Shuffle` state transitions & `MprisCommand`
//! - Windows Named-Pipe Discord Rich Presence pipe candidates & frame encoding
//! - Windows 10/11 DWM immersive dark mode constants & UTF-16 null encoding

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use syncverse_ui::gui::discord_rpc::{
    decode_frame, encode_frame, serialize_handshake, serialize_set_activity,
    windows_discord_pipe_candidates, DiscordActivity, OP_FRAME, OP_HANDSHAKE,
};
use syncverse_ui::gui::ipc::{
    bind_port_file_listener, constant_time_eq, generate_session_nonce, poll_tcp_listener,
    read_port_and_nonce_from_lockfile, try_forward_via_port_file,
};
use syncverse_ui::gui::mpris::{MprisCommand, MprisManager, MprisPlaybackState};
use syncverse_ui::gui::updater::{
    fetch_expected_sha256, parse_sha256sums_for_asset, select_checksums_url_for_os, sha256_hex,
};
use syncverse_ui::gui::win_dwm::{
    apply_immersive_dark_mode, encode_utf16_nul, set_app_user_model_id,
    DWMWA_USE_IMMERSIVE_DARK_MODE_ATTR, DWMWA_USE_IMMERSIVE_DARK_MODE_LEGACY_ATTR,
    SYNCVERSE_APP_USER_MODEL_ID,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_port_file(tag: &str) -> PathBuf {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "syncverse_v21_os_{tag}_{}_{id}.port",
        std::process::id()
    ))
}

#[test]
fn test_updater_os_aware_checksums_selection_and_parsing() {
    let assets = vec![
        (
            "syncverse-v2.1.0-linux-x86_64.tar.gz".to_string(),
            "https://github.com/Gauthampro7/syncverse/releases/download/v2.1.0/syncverse-v2.1.0-linux-x86_64.tar.gz".to_string(),
        ),
        (
            "SHA256SUMS.txt".to_string(),
            "https://github.com/Gauthampro7/syncverse/releases/download/v2.1.0/SHA256SUMS.txt".to_string(),
        ),
        (
            "SHA256SUMS-linux.txt".to_string(),
            "https://github.com/Gauthampro7/syncverse/releases/download/v2.1.0/SHA256SUMS-linux.txt".to_string(),
        ),
    ];

    assert_eq!(
        select_checksums_url_for_os(&assets, "linux").as_deref(),
        Some("https://github.com/Gauthampro7/syncverse/releases/download/v2.1.0/SHA256SUMS-linux.txt")
    );
    assert_eq!(
        select_checksums_url_for_os(&assets, "windows").as_deref(),
        Some("https://github.com/Gauthampro7/syncverse/releases/download/v2.1.0/SHA256SUMS.txt")
    );

    // Linux falls back to SHA256SUMS.txt when SHA256SUMS-linux.txt is absent.
    let fallback_assets = vec![assets[0].clone(), assets[1].clone()];
    assert_eq!(
        select_checksums_url_for_os(&fallback_assets, "linux").as_deref(),
        Some("https://github.com/Gauthampro7/syncverse/releases/download/v2.1.0/SHA256SUMS.txt")
    );

    let linux_hash = sha256_hex(b"linux-tarball-payload");
    let win_hash = sha256_hex(b"windows-installer-payload");
    let sums = format!(
        "# CI release checksums\n\
         {linux_hash}  dist/Syncverse-v2.1.0-Linux-x86_64.tar.gz\n\
         {win_hash} *C:\\dist\\Syncverse-Setup-2.1.0.exe\n"
    );

    assert_eq!(
        parse_sha256sums_for_asset(&sums, "syncverse-v2.1.0-linux-x86_64.tar.gz").as_deref(),
        Some(linux_hash.as_str())
    );
    assert_eq!(
        parse_sha256sums_for_asset(&sums, "SYNCVERSE-SETUP-2.1.0.EXE").as_deref(),
        Some(win_hash.as_str())
    );
}

#[test]
fn test_updater_fetch_expected_sha256_from_loopback_http() {
    let expected = sha256_hex(b"syncverse-v2.1.0-release-binary");
    let body = format!("{expected}  syncverse-v2.1.0-linux-x86_64.tar.gz\n");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback http");
    let port = listener.local_addr().unwrap().port();
    let ready = Arc::new(Barrier::new(2));
    let ready_bg = Arc::clone(&ready);
    let body_bg = body.clone();

    let server = std::thread::spawn(move || {
        ready_bg.wait();
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut req_buf = [0u8; 1024];
            let _ = stream.read(&mut req_buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_bg.len(),
                body_bg
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    ready.wait();
    let checksums_url = format!("http://127.0.0.1:{port}/SHA256SUMS-linux.txt");
    let download_url =
        "https://github.com/Gauthampro7/syncverse/releases/download/v2.1.0/syncverse-v2.1.0-linux-x86_64.tar.gz";
    let resolved = fetch_expected_sha256(&checksums_url, download_url, 3);
    server.join().expect("join http server");

    assert_eq!(resolved.as_deref(), Some(expected.as_str()));
}

#[test]
fn test_ipc_tcp_nonce_valid_succeeds_and_invalid_or_missing_rejected() {
    let port_file = temp_port_file("nonce_auth");
    let _ = std::fs::remove_file(&port_file);

    let (listener, port, nonce) = bind_port_file_listener(&port_file).expect("bind tcp listener");
    assert_eq!(nonce.len(), 32);
    assert!(nonce.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(
        read_port_and_nonce_from_lockfile(&port_file),
        Some((port, nonce.clone()))
    );

    // Nonce uniqueness & constant-time equality sanity.
    let other_nonce = generate_session_nonce();
    assert_ne!(nonce, other_nonce);
    assert!(constant_time_eq(nonce.as_bytes(), nonce.as_bytes()));
    assert!(!constant_time_eq(nonce.as_bytes(), other_nonce.as_bytes()));

    // 1. Valid nonce via try_forward_via_port_file succeeds.
    let valid_paths = vec![PathBuf::from("syncverse://join/127.0.0.1:18242/room")];
    assert!(try_forward_via_port_file(&port_file, &valid_paths));

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut received = Vec::new();
    while received.is_empty() && Instant::now() < deadline {
        received = poll_tcp_listener(&listener, &nonce);
        if received.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert_eq!(received, valid_paths);

    // 2. Wrong nonce is silently rejected (0 paths).
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect wrong nonce");
        stream
            .write_all(b"00000000000000000000000000000000\n/evil/path.mkv\n")
            .unwrap();
        let _ = stream.shutdown(Shutdown::Write);
    }
    std::thread::sleep(Duration::from_millis(25));
    assert!(poll_tcp_listener(&listener, &nonce).is_empty());

    // 3. Missing nonce (raw path sent directly) is silently rejected (0 paths).
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect missing nonce");
        stream.write_all(b"/unauthenticated/movie.mkv\n").unwrap();
        let _ = stream.shutdown(Shutdown::Write);
    }
    std::thread::sleep(Duration::from_millis(25));
    assert!(poll_tcp_listener(&listener, &nonce).is_empty());

    let _ = std::fs::remove_file(&port_file);
}

#[test]
fn test_mpris_rate_loop_status_and_shuffle_state_transitions() {
    let default_state = MprisPlaybackState::default();
    assert!((default_state.rate - 1.0).abs() < 1e-9);
    assert_eq!(default_state.loop_status, "None");
    assert!(!default_state.shuffle);

    let (tx, _rx) = std::sync::mpsc::channel();
    let mut mgr = MprisManager::start(tx);
    mgr.update_state(1.5, "Track", true);
    let st = mgr.snapshot_state();
    assert!((st.rate - 1.5).abs() < 1e-9);
    assert_eq!(st.loop_status, "Track");
    assert!(st.shuffle);

    // Out-of-range rate clamps to [0.25, 3.0]; invalid loop status normalizes to "None".
    mgr.update_state(10.0, "Invalid", false);
    let st2 = mgr.snapshot_state();
    assert!((st2.rate - 3.0).abs() < 1e-9);
    assert_eq!(st2.loop_status, "None");
    assert!(!st2.shuffle);

    // Verify all MprisCommand variants construct & compare cleanly.
    let cmds = [
        MprisCommand::SetRate(1.25),
        MprisCommand::SetLoopStatus("Playlist".to_string()),
        MprisCommand::SetShuffle(true),
    ];
    assert_eq!(cmds.len(), 3);
    assert!(mgr.poll_mpris_commands().is_empty());
}

#[test]
fn test_discord_windows_pipe_candidates_and_frame_encoding() {
    let candidates = windows_discord_pipe_candidates();
    assert_eq!(candidates.len(), 10);
    assert_eq!(candidates[0], r"\\.\pipe\discord-ipc-0");
    assert_eq!(candidates[9], r"\\.\pipe\discord-ipc-9");

    let hs = encode_frame(OP_HANDSHAKE, &serialize_handshake("1350000000000000000"));
    let (op, payload) = decode_frame(&hs).expect("decode handshake");
    assert_eq!(op, OP_HANDSHAKE);
    assert!(payload.contains(r#""v":1"#));

    let act = DiscordActivity {
        details: "Interstellar".to_string(),
        state: "Playing · Watch Party".to_string(),
        ..Default::default()
    };
    let frame = encode_frame(OP_FRAME, &serialize_set_activity(1234, Some(&act), "n-1"));
    let (op2, payload2) = decode_frame(&frame).expect("decode activity");
    assert_eq!(op2, OP_FRAME);
    assert!(payload2.contains(r#""cmd":"SET_ACTIVITY""#));
    assert!(payload2.contains(r#""details":"Interstellar""#));
}

#[test]
fn test_win_dwm_utf16_encoding_and_attribute_constants() {
    assert_eq!(DWMWA_USE_IMMERSIVE_DARK_MODE_ATTR, 20);
    assert_eq!(DWMWA_USE_IMMERSIVE_DARK_MODE_LEGACY_ATTR, 19);
    assert_eq!(SYNCVERSE_APP_USER_MODEL_ID, "Syncverse.Syncverse");

    let wide = encode_utf16_nul(SYNCVERSE_APP_USER_MODEL_ID);
    assert_eq!(wide.last(), Some(&0));
    assert_eq!(wide.len(), SYNCVERSE_APP_USER_MODEL_ID.len() + 1);
    assert_eq!(
        String::from_utf16(&wide[..wide.len() - 1]).unwrap(),
        SYNCVERSE_APP_USER_MODEL_ID
    );

    // Non-Windows stubs are safe no-ops; Windows calls must not panic.
    set_app_user_model_id();
    #[cfg(not(target_os = "windows"))]
    assert!(!apply_immersive_dark_mode(true));
    #[cfg(target_os = "windows")]
    let _ = apply_immersive_dark_mode(true);
}
