//! Lightweight single-instance IPC for forwarding media file paths
//! from secondary launches to an already-running Syncverse desktop instance.
//!
//! Uses `std::os::unix::net` (mode `0o600`) on Unix platforms, loopback TCP
//! (`127.0.0.1:0`) with a port lockfile under `%LOCALAPPDATA%\syncverse\ipc.port`
//! on Windows, and a clean no-op stub on other platforms — zero external crates
//! and zero `unsafe` code.

use std::io::Read;
use std::path::{Path, PathBuf};

/// Maximum total payload bytes accepted from a single IPC client connection (64 KiB).
pub const MAX_IPC_TOTAL_BYTES: usize = 64 * 1024;

/// Maximum allowed length in bytes for a single forwarded path line.
pub const MAX_IPC_LINE_BYTES: usize = 4096;

/// Reads newline-delimited UTF-8 file paths from `reader`, capping total bytes at
/// [`MAX_IPC_TOTAL_BYTES`] and dropping oversized or empty lines.
pub(crate) fn read_bounded_paths<R: Read>(reader: R) -> Vec<PathBuf> {
    use std::io::BufRead;

    let mut received = Vec::new();
    let limited = reader.take(MAX_IPC_TOTAL_BYTES as u64);
    let mut buf_reader = std::io::BufReader::new(limited);
    let mut line = String::new();
    let mut total_read = 0usize;

    while total_read < MAX_IPC_TOTAL_BYTES {
        line.clear();
        match buf_reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(n) => {
                total_read = total_read.saturating_add(n);
                if line.len() > MAX_IPC_LINE_BYTES {
                    continue;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if !trimmed.is_empty() {
                    received.push(PathBuf::from(trimmed));
                }
            }
            Err(_) => break,
        }
    }

    received
}

/// Errors produced while binding or managing the single-instance IPC socket.
#[derive(thiserror::Error, Debug)]
pub enum IpcError {
    /// Another Syncverse instance is already actively listening on the target socket path.
    #[error("another Syncverse instance is already listening on {0}")]
    AlreadyRunning(PathBuf),
    /// Underlying filesystem or socket I/O failure.
    #[error("single-instance IPC I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Namespace for single-instance client IPC helpers and socket path resolution.
pub struct SingleInstanceIpc;

impl SingleInstanceIpc {
    /// Returns the default per-user IPC socket / lockfile path:
    /// - Unix: `$XDG_RUNTIME_DIR/syncverse.sock`, falling back to `/tmp/syncverse-<uid>.sock`.
    /// - Windows: `%LOCALAPPDATA%\syncverse\ipc.port`, falling back to
    ///   `%USERPROFILE%\AppData\Local\syncverse\ipc.port` and then `<temp>\syncverse\ipc.port`.
    pub fn default_socket_path() -> PathBuf {
        #[cfg(windows)]
        {
            return default_windows_socket_path_from(|k| std::env::var_os(k), std::env::temp_dir);
        }
        #[cfg(not(windows))]
        {
            if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
                let trimmed = runtime_dir.trim();
                if !trimmed.is_empty() {
                    return PathBuf::from(trimmed).join("syncverse.sock");
                }
            }
            let uid_label = current_uid_label();
            PathBuf::from(format!("/tmp/syncverse-{uid_label}.sock"))
        }
    }

    /// Attempts to connect to an already-running Syncverse instance at the default socket path
    /// and forward `paths` as newline-delimited UTF-8 lines.
    ///
    /// Returns `true` if an existing instance accepted the connection and all paths were written;
    /// returns `false` if no active instance is listening.
    pub fn try_forward_to_existing(paths: &[PathBuf]) -> bool {
        let socket_path = Self::default_socket_path();
        Self::try_forward_to_socket(&socket_path, paths)
    }

    /// Attempts to forward `paths` as newline-delimited UTF-8 lines to an existing instance
    /// listening on `socket_path`.
    ///
    /// Returns `true` if connection and write succeeded, `false` otherwise.
    #[cfg(unix)]
    pub fn try_forward_to_socket(socket_path: &Path, paths: &[PathBuf]) -> bool {
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        use std::time::Duration;

        let Ok(mut stream) = UnixStream::connect(socket_path) else {
            return false;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));

        let payload = encode_paths_payload(paths);
        if payload.is_empty() {
            // Still confirm the running instance is reachable (e.g. raise-window / ping)
            return true;
        }

        stream.write_all(payload.as_bytes()).is_ok() && stream.flush().is_ok()
    }

    /// Attempts to forward `paths` as newline-delimited UTF-8 lines to an existing Windows
    /// instance whose loopback TCP port is recorded in `socket_path` (`ipc.port`).
    #[cfg(windows)]
    pub fn try_forward_to_socket(socket_path: &Path, paths: &[PathBuf]) -> bool {
        try_forward_via_port_file(socket_path, paths)
    }

    /// No-op stub on unsupported platforms (always returns `false`).
    #[cfg(not(any(unix, windows)))]
    pub fn try_forward_to_socket(_socket_path: &Path, _paths: &[PathBuf]) -> bool {
        false
    }
}

/// Resolves the Windows per-user IPC port-file path, ignoring empty/whitespace env vars.
#[cfg(any(windows, test))]
fn default_windows_socket_path_from(
    get: impl Fn(&str) -> Option<std::ffi::OsString>,
    temp_dir: impl FnOnce() -> PathBuf,
) -> PathBuf {
    let non_empty = |k: &str| {
        get(k)
            .filter(|v| {
                v.to_str()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| !v.is_empty())
            })
            .map(PathBuf::from)
    };
    let base = non_empty("LOCALAPPDATA")
        .or_else(|| non_empty("USERPROFILE").map(|u| u.join("AppData").join("Local")))
        .unwrap_or_else(temp_dir);
    base.join("syncverse").join("ipc.port")
}

/// Encodes paths as newline-delimited UTF-8 lines, skipping empty entries or paths
/// containing embedded line breaks while preserving spaces, Unicode, and Windows drive/UNC paths.
#[cfg(any(unix, windows, test))]
fn encode_paths_payload(paths: &[PathBuf]) -> String {
    let mut payload = String::new();
    for p in paths {
        let raw = p.to_string_lossy();
        let line = raw.trim_end_matches(['\r', '\n']);
        if !line.is_empty() && !line.contains(['\r', '\n']) {
            payload.push_str(line);
            payload.push('\n');
        }
    }
    payload
}

/// Generates a 32-character lowercase hexadecimal (128-bit) per-session authentication nonce
/// using zero external crates and zero `unsafe` code.
pub fn generate_session_nonce() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NONCE_SEQ: AtomicU64 = AtomicU64::new(1);

    let seq = NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let s1 = RandomState::new();
    let s2 = RandomState::new();
    let hi = s1.hash_one((nanos, pid, seq));
    let lo = s2.hash_one((seq.wrapping_mul(0x9e37_79b9_7f4a_7c15), pid, nanos ^ u128::from(hi)));
    format!("{hi:016x}{lo:016x}")
}

/// Performs a constant-time byte-slice equality comparison to avoid timing side channels
/// when validating per-session IPC authentication nonces.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Parses a `<port>\t<nonce>` entry from a Windows IPC port lockfile (tolerating UTF-8 BOM and CRLF).
pub fn read_port_and_nonce_from_lockfile(port_file: &Path) -> Option<(u16, String)> {
    let contents = std::fs::read_to_string(port_file).ok()?;
    let trimmed = contents
        .strip_prefix('\u{feff}')
        .unwrap_or(&contents)
        .trim();
    let (port_str, nonce_str) = trimmed.split_once('\t')?;
    let port: u16 = port_str.trim().parse().ok()?;
    let nonce = nonce_str.trim();
    if port == 0 || nonce.is_empty() {
        return None;
    }
    Some((port, nonce.to_string()))
}

/// Parses a loopback TCP port number from a port lockfile (tolerating `<port>\t<nonce>`, UTF-8 BOM, and CRLF).
pub fn read_port_from_lockfile(port_file: &Path) -> Option<u16> {
    let contents = std::fs::read_to_string(port_file).ok()?;
    let trimmed = contents
        .strip_prefix('\u{feff}')
        .unwrap_or(&contents)
        .trim();
    let port_str = trimmed.split('\t').next().unwrap_or(trimmed).trim();
    let port: u16 = port_str.parse().ok()?;
    if port == 0 { None } else { Some(port) }
}

/// Connects to `127.0.0.1:<port>` from `port_file`, transmits the per-session authentication
/// `<nonce>\n` header, and forwards newline-delimited UTF-8 paths.
///
/// Enforces bounded connect, read, and write timeouts so a hung peer can never freeze startup,
/// and half-closes the write side (`Shutdown::Write`) for a clean Winsock TCP FIN handoff.
pub fn try_forward_via_port_file(port_file: &Path, paths: &[PathBuf]) -> bool {
    use std::io::Write;
    use std::net::{Shutdown, SocketAddr, TcpStream};
    use std::time::Duration;

    let Some((port, nonce)) = read_port_and_nonce_from_lockfile(port_file) else {
        return false;
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(250)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));

    let payload = encode_paths_payload(paths);
    let mut wire = String::with_capacity(nonce.len() + 1 + payload.len());
    wire.push_str(&nonce);
    wire.push('\n');
    wire.push_str(&payload);

    let ok = stream.write_all(wire.as_bytes()).is_ok() && stream.flush().is_ok();
    let _ = stream.shutdown(Shutdown::Write);
    ok
}

/// Binds a non-blocking `127.0.0.1:0` loopback TCP listener, generates a per-session
/// 128-bit authentication nonce, and records `<port>\t<nonce>` atomically in `socket_path`,
/// recovering stale/corrupt port files and detecting live instances.
pub fn bind_port_file_listener(
    socket_path: &Path,
) -> Result<(std::net::TcpListener, u16, String), IpcError> {
    use std::io::ErrorKind;
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
    use std::time::Duration;

    if socket_path.exists() {
        if let Some(port) = read_port_from_lockfile(socket_path) {
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            if let Ok(stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(150)) {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                let _ = stream.shutdown(Shutdown::Both);
                return Err(IpcError::AlreadyRunning(socket_path.to_path_buf()));
            }
        }
        // Stale or corrupt port lockfile from a crashed/unclean exit: remove before re-binding.
        if let Err(err) = std::fs::remove_file(socket_path) {
            if err.kind() != ErrorKind::NotFound {
                return Err(IpcError::Io(err));
            }
        }
    }

    if let Some(parent) = socket_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let nonce = generate_session_nonce();
    let lockfile_body = format!("{port}\t{nonce}");
    syncverse_common::atomic_write(socket_path, lockfile_body.as_bytes()).map_err(|err| {
        match err {
            syncverse_common::UserDataError::Io { source, .. } => IpcError::Io(source),
            syncverse_common::UserDataError::NoDirectory => IpcError::Io(std::io::Error::new(
                ErrorKind::NotFound,
                "no IPC directory",
            )),
        }
    })?;
    Ok((listener, port, nonce))
}

/// Polls all pending non-blocking TCP connections on `listener` with bounded read/write timeouts,
/// requiring the first line of each connection to match `expected_nonce` in constant time.
///
/// Unauthenticated connections (missing or mismatched nonce) are silently dropped with 0 paths returned.
pub fn poll_tcp_listener(listener: &std::net::TcpListener, expected_nonce: &str) -> Vec<PathBuf> {
    use std::io::{BufRead, ErrorKind};
    use std::time::Duration;

    let mut received = Vec::new();
    loop {
        match listener.accept() {
            Ok((stream, _addr)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));

                let limited = stream.take(MAX_IPC_TOTAL_BYTES as u64);
                let mut reader = std::io::BufReader::new(limited);
                let mut auth_line = String::new();
                match reader.read_line(&mut auth_line) {
                    Ok(n) if n > 0 && auth_line.len() <= MAX_IPC_LINE_BYTES => {
                        let provided = auth_line.trim_end_matches(['\r', '\n']);
                        if constant_time_eq(provided.as_bytes(), expected_nonce.as_bytes()) {
                            received.extend(read_bounded_paths(reader));
                        }
                    }
                    _ => {}
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
    received
}

/// Resolves a stable per-user UID string using safe standard-library APIs (zero `unsafe`).
#[cfg(unix)]
fn current_uid_label() -> String {
    use std::os::unix::fs::MetadataExt;

    if let Ok(meta) = std::fs::metadata("/proc/self") {
        return meta.uid().to_string();
    }
    if let Ok(uid) = std::env::var("UID") {
        let trimmed = uid.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(user) = std::env::var("USER") {
        let sanitized: String = user
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if !sanitized.is_empty() {
            return sanitized;
        }
    }
    "user".to_string()
}

/// Fallback user label on non-Unix platforms.
#[cfg(not(unix))]
#[allow(dead_code)]
fn current_uid_label() -> String {
    "user".to_string()
}

/// Non-blocking single-instance IPC server that listens for file paths forwarded by
/// secondary Syncverse invocations.
#[derive(Debug)]
pub struct SingleInstanceServer {
    socket_path: PathBuf,
    #[cfg(unix)]
    listener: std::os::unix::net::UnixListener,
    #[cfg(windows)]
    listener: std::net::TcpListener,
    #[cfg(windows)]
    bound_port: u16,
    #[cfg(windows)]
    nonce: String,
}

impl SingleInstanceServer {
    /// Binds a new non-blocking single-instance server at [`SingleInstanceIpc::default_socket_path`].
    ///
    /// Automatically cleans up a stale socket/lockfile left behind by a crashed previous process,
    /// while returning [`IpcError::AlreadyRunning`] if a live instance is actively listening.
    pub fn bind() -> Result<Self, IpcError> {
        Self::bind_at(SingleInstanceIpc::default_socket_path())
    }

    /// Binds a new non-blocking single-instance server at an explicit `socket_path`
    /// with restrictive `0o600` owner-only permissions.
    #[cfg(unix)]
    pub fn bind_at(socket_path: PathBuf) -> Result<Self, IpcError> {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::{UnixListener, UnixStream};

        if socket_path.exists() {
            // Probe whether a live instance is actively accepting connections.
            if UnixStream::connect(&socket_path).is_ok() {
                return Err(IpcError::AlreadyRunning(socket_path));
            }
            // Stale socket file from a crashed/unclean exit: remove before re-binding.
            std::fs::remove_file(&socket_path)?;
        }

        if let Some(parent) = socket_path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let listener = UnixListener::bind(&socket_path)?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            socket_path,
            listener,
        })
    }

    /// Binds a new non-blocking loopback TCP single-instance server on Windows and writes
    /// its ephemeral port and session nonce atomically to `socket_path` (`ipc.port`).
    #[cfg(windows)]
    pub fn bind_at(socket_path: PathBuf) -> Result<Self, IpcError> {
        let (listener, bound_port, nonce) = bind_port_file_listener(&socket_path)?;
        Ok(Self {
            socket_path,
            listener,
            bound_port,
            nonce,
        })
    }

    /// No-op server stub on unsupported platforms.
    #[cfg(not(any(unix, windows)))]
    pub fn bind_at(socket_path: PathBuf) -> Result<Self, IpcError> {
        Ok(Self { socket_path })
    }

    /// Returns the filesystem path of the bound IPC socket or port lockfile.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Polls all pending non-blocking connections and returns every forwarded file path.
    ///
    /// Caps read size per connection at [`MAX_IPC_TOTAL_BYTES`] (64 KiB) to prevent
    /// unbounded memory allocation from malformed or hostile clients.
    #[cfg(unix)]
    pub fn poll_incoming_paths(&self) -> Vec<PathBuf> {
        use std::io::ErrorKind;
        use std::time::Duration;

        let mut received = Vec::new();
        loop {
            match self.listener.accept() {
                Ok((stream, _addr)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                    received.extend(read_bounded_paths(stream));
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        received
    }

    /// Polls all pending non-blocking loopback TCP connections on Windows.
    #[cfg(windows)]
    pub fn poll_incoming_paths(&self) -> Vec<PathBuf> {
        poll_tcp_listener(&self.listener, &self.nonce)
    }

    /// No-op stub on unsupported platforms (always returns an empty `Vec`).
    #[cfg(not(any(unix, windows)))]
    pub fn poll_incoming_paths(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

#[cfg(unix)]
impl Drop for SingleInstanceServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

#[cfg(windows)]
impl Drop for SingleInstanceServer {
    fn drop(&mut self) {
        if read_port_from_lockfile(&self.socket_path) == Some(self.bound_port) {
            let _ = std::fs::remove_file(&self.socket_path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_socket_path(tag: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        std::env::temp_dir().join(format!("syncverse_ipc_test_{tag}_{pid}_{id}.sock"))
    }

    #[test]
    fn test_default_socket_path_platform_convention() {
        let path = SingleInstanceIpc::default_socket_path();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .expect("socket path must have a valid filename");
        #[cfg(windows)]
        {
            assert_eq!(name, "ipc.port");
            assert_eq!(
                path.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()),
                Some("syncverse")
            );
        }
        #[cfg(not(windows))]
        {
            assert!(name.starts_with("syncverse") && name.ends_with(".sock"));
        }
    }

    #[test]
    fn test_windows_default_socket_path_empty_env_fallbacks() {
        let local = default_windows_socket_path_from(
            |k| (k == "LOCALAPPDATA").then(|| "C:\\Users\\Alice\\AppData\\Local".into()),
            || PathBuf::from("C:\\Temp"),
        );
        assert_eq!(
            local,
            PathBuf::from("C:\\Users\\Alice\\AppData\\Local")
                .join("syncverse")
                .join("ipc.port")
        );

        let fallback_profile = default_windows_socket_path_from(
            |k| match k {
                "LOCALAPPDATA" => Some("   ".into()),
                "USERPROFILE" => Some("C:\\Users\\Bob".into()),
                _ => None,
            },
            || PathBuf::from("C:\\Temp"),
        );
        assert_eq!(
            fallback_profile,
            PathBuf::from("C:\\Users\\Bob")
                .join("AppData")
                .join("Local")
                .join("syncverse")
                .join("ipc.port")
        );

        let fallback_temp =
            default_windows_socket_path_from(|_| Some("".into()), || PathBuf::from("C:\\Temp"));
        assert_eq!(
            fallback_temp,
            PathBuf::from("C:\\Temp").join("syncverse").join("ipc.port")
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_ipc_round_trip_forwarding_and_nonblocking_poll() {
        let sock = temp_socket_path("roundtrip");
        let _ = std::fs::remove_file(&sock);

        let server = SingleInstanceServer::bind_at(sock.clone()).expect("bind should succeed");
        assert_eq!(server.socket_path(), sock.as_path());

        // Polling with no clients must return immediately with an empty list
        assert!(server.poll_incoming_paths().is_empty());

        let outgoing = vec![
            PathBuf::from("/media/movies/Blade Runner 2049 (2017).mkv"),
            PathBuf::from("/media/anime/君の名は.mp4"),
        ];
        assert!(
            SingleInstanceIpc::try_forward_to_socket(&sock, &outgoing),
            "forwarding to live server must succeed"
        );

        let received = server.poll_incoming_paths();
        assert_eq!(received, outgoing);

        // Subsequent poll has no leftover paths
        assert!(server.poll_incoming_paths().is_empty());

        // Dropping server cleans up socket file
        drop(server);
        assert!(!sock.exists(), "socket file should be removed on Drop");
    }

    #[cfg(unix)]
    #[test]
    fn test_ipc_stale_socket_cleanup_and_active_instance_detection() {
        let sock = temp_socket_path("stale");
        let _ = std::fs::remove_file(&sock);

        // Create a stale file at the socket path (simulating crashed instance)
        std::fs::write(&sock, b"stale").expect("create stale placeholder");
        assert!(sock.exists());

        // Forwarding to a stale socket must return false
        assert!(
            !SingleInstanceIpc::try_forward_to_socket(&sock, &[PathBuf::from("/tmp/a.mkv")]),
            "stale socket must not appear alive"
        );

        // Binding cleans up the stale file and succeeds
        let server = SingleInstanceServer::bind_at(sock.clone())
            .expect("bind_at must clean up stale socket and succeed");

        // Binding a second server while the first is live must return AlreadyRunning
        let second = SingleInstanceServer::bind_at(sock.clone());
        assert!(
            matches!(second, Err(IpcError::AlreadyRunning(ref p)) if p == &sock),
            "second live bind must fail with AlreadyRunning, got: {second:?}"
        );

        // Forwarding to the freshly bound server succeeds
        let path = PathBuf::from("/tmp/recovered.mkv");
        assert!(SingleInstanceIpc::try_forward_to_socket(&sock, std::slice::from_ref(&path)));
        assert_eq!(server.poll_incoming_paths(), vec![path]);
    }

    #[cfg(unix)]
    #[test]
    fn test_ipc_unix_socket_permissions_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let sock = temp_socket_path("perms");
        let _ = std::fs::remove_file(&sock);

        let _server = SingleInstanceServer::bind_at(sock.clone()).expect("bind should succeed");
        let mode = std::fs::metadata(&sock)
            .expect("socket metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "IPC socket must be owner-only (0o600)");
    }

    #[test]
    fn test_ipc_read_bounded_paths_caps_total_and_drops_oversized_lines() {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"/media/first.mkv\n");
        // Oversized single line exceeding MAX_IPC_LINE_BYTES
        payload.extend(std::iter::repeat_n(b'x', MAX_IPC_LINE_BYTES + 128));
        payload.push(b'\n');
        payload.extend_from_slice(b"/media/second.mp4\n");
        // Pad far past MAX_IPC_TOTAL_BYTES
        payload.extend(std::iter::repeat_n(b'a', MAX_IPC_TOTAL_BYTES * 2));
        payload.extend_from_slice(b"\n/media/after_cap.mkv\n");

        let parsed = read_bounded_paths(std::io::Cursor::new(payload));
        assert_eq!(
            parsed,
            vec![
                PathBuf::from("/media/first.mkv"),
                PathBuf::from("/media/second.mp4"),
            ]
        );
    }

    #[test]
    fn test_ipc_port_file_forward_round_trip() {
        let port_file = temp_socket_path("portfile");
        let _ = std::fs::remove_file(&port_file);

        let (listener, port, nonce) = bind_port_file_listener(&port_file).expect("bind port file");
        assert_eq!(read_port_from_lockfile(&port_file), Some(port));
        assert_eq!(
            read_port_and_nonce_from_lockfile(&port_file),
            Some((port, nonce.clone()))
        );

        // Windows paths with spaces, parentheses, brackets, UTF-8/CJK, and UNC prefixes.
        let outgoing = vec![
            PathBuf::from("C:\\Users\\Gautham Pro\\My Videos\\Blade Runner 2049 (2017) [HDR10].mkv"),
            PathBuf::from("D:\\アニメ\\君の名は (2016)\\映画 01.mp4"),
            PathBuf::from("\\\\MediaServer\\Shared Movies\\Watch Party Night.mkv"),
        ];

        assert!(try_forward_via_port_file(&port_file, &outgoing));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut received = Vec::new();
        while received.is_empty() && std::time::Instant::now() < deadline {
            received = poll_tcp_listener(&listener, &nonce);
            if received.is_empty() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        assert_eq!(received, outgoing);

        let _ = std::fs::remove_file(&port_file);
    }

    #[test]
    fn test_ipc_read_bounded_paths_handles_windows_crlf_spaces_and_utf8() {
        let payload = concat!(
            "C:\\Users\\My User\\Movies\\Film Name (2026).mkv\r\n",
            "\r\n",
            "D:\\Media\\日本語 テスト\\video 01.mp4\r\n",
            "\\\\NAS\\Video Share\\Space Path\\clip.webm\r\n",
        );
        let parsed = read_bounded_paths(std::io::Cursor::new(payload.as_bytes()));
        assert_eq!(
            parsed,
            vec![
                PathBuf::from("C:\\Users\\My User\\Movies\\Film Name (2026).mkv"),
                PathBuf::from("D:\\Media\\日本語 テスト\\video 01.mp4"),
                PathBuf::from("\\\\NAS\\Video Share\\Space Path\\clip.webm"),
            ]
        );
    }

    #[test]
    fn test_ipc_port_file_stale_recovery_and_already_running() {
        let port_file = temp_socket_path("port_stale");
        let _ = std::fs::remove_file(&port_file);

        // Corrupt content + BOM/CRLF + zero port are rejected cleanly.
        std::fs::write(&port_file, b"not-a-port").unwrap();
        assert_eq!(read_port_from_lockfile(&port_file), None);
        assert!(!try_forward_via_port_file(
            &port_file,
            &[PathBuf::from("C:\\Movies\\a.mkv")]
        ));

        std::fs::write(&port_file, "\u{feff}0\r\n").unwrap();
        assert_eq!(read_port_from_lockfile(&port_file), None);

        // Stale port pointing to a closed ephemeral port.
        let closed_port = {
            let tmp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            tmp.local_addr().unwrap().port()
        };
        std::fs::write(&port_file, format!("\u{feff}{closed_port}\r\n")).unwrap();
        assert_eq!(read_port_from_lockfile(&port_file), Some(closed_port));
        assert!(!try_forward_via_port_file(
            &port_file,
            &[PathBuf::from("C:\\Movies\\a.mkv")]
        ));

        // Binding recovers from the stale file and detects a live duplicate.
        let (_listener, live_port, _nonce) =
            bind_port_file_listener(&port_file).expect("must recover stale port file");
        assert_eq!(read_port_from_lockfile(&port_file), Some(live_port));

        let dup = bind_port_file_listener(&port_file);
        assert!(
            matches!(dup, Err(IpcError::AlreadyRunning(ref p)) if p == &port_file),
            "live port-file listener must return AlreadyRunning, got: {dup:?}"
        );

        let _ = std::fs::remove_file(&port_file);
    }

    #[test]
    fn test_ipc_port_file_hung_peer_respects_read_timeout() {
        use std::net::TcpStream;
        use std::sync::{Arc, Barrier};
        use std::time::{Duration, Instant};

        let port_file = temp_socket_path("port_hung");
        let _ = std::fs::remove_file(&port_file);

        let (listener, port, nonce) = bind_port_file_listener(&port_file).expect("bind port file");
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let connected = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let c_bg = Arc::clone(&connected);
        let r_bg = Arc::clone(&release);

        // Hold an open connection that never sends bytes or closes until released.
        let peer = std::thread::spawn(move || {
            let _stream = TcpStream::connect(addr).expect("connect hung peer");
            c_bg.wait();
            r_bg.wait();
        });

        connected.wait();
        let start = Instant::now();
        let received = poll_tcp_listener(&listener, &nonce);
        let elapsed = start.elapsed();

        release.wait();
        peer.join().expect("join hung peer");
        let _ = std::fs::remove_file(&port_file);

        assert!(received.is_empty());
        assert!(
            elapsed < Duration::from_secs(2),
            "poll_tcp_listener must not hang on silent peer (took {elapsed:?})"
        );
    }
}
