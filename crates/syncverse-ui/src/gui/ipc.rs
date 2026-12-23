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
    /// - Windows: `%LOCALAPPDATA%\syncverse\ipc.port`, falling back to `<temp>\syncverse\ipc.port`.
    pub fn default_socket_path() -> PathBuf {
        #[cfg(windows)]
        {
            let base = std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            return base.join("syncverse").join("ipc.port");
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

/// Encodes paths as newline-delimited UTF-8 lines, skipping empty entries.
#[cfg(any(unix, windows, test))]
fn encode_paths_payload(paths: &[PathBuf]) -> String {
    let mut payload = String::new();
    for p in paths {
        let line = p.to_string_lossy();
        if !line.is_empty() {
            payload.push_str(&line);
            payload.push('\n');
        }
    }
    payload
}

/// Parses a loopback TCP port number from a port lockfile.
#[cfg(any(windows, test))]
fn read_port_from_lockfile(port_file: &Path) -> Option<u16> {
    let contents = std::fs::read_to_string(port_file).ok()?;
    let trimmed = contents.trim();
    let port: u16 = trimmed.parse().ok()?;
    if port == 0 { None } else { Some(port) }
}

/// Connects to `127.0.0.1:<port>` from `port_file` and forwards newline-delimited UTF-8 paths.
#[cfg(any(windows, test))]
fn try_forward_via_port_file(port_file: &Path, paths: &[PathBuf]) -> bool {
    use std::io::Write;
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;

    let Some(port) = read_port_from_lockfile(port_file) else {
        return false;
    };
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(250)) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(250)));

    let payload = encode_paths_payload(paths);
    if payload.is_empty() {
        return true;
    }

    stream.write_all(payload.as_bytes()).is_ok() && stream.flush().is_ok()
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
    /// its ephemeral port to `socket_path` (`ipc.port`).
    #[cfg(windows)]
    pub fn bind_at(socket_path: PathBuf) -> Result<Self, IpcError> {
        use std::net::{SocketAddr, TcpListener, TcpStream};
        use std::time::Duration;

        if socket_path.exists() {
            if let Some(port) = read_port_from_lockfile(&socket_path) {
                let addr = SocketAddr::from(([127, 0, 0, 1], port));
                if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
                    return Err(IpcError::AlreadyRunning(socket_path));
                }
            }
            // Stale port lockfile from a crashed/unclean exit: remove before re-binding.
            std::fs::remove_file(&socket_path)?;
        }

        if let Some(parent) = socket_path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        listener.set_nonblocking(true)?;
        std::fs::write(&socket_path, port.to_string())?;
        Ok(Self {
            socket_path,
            listener,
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

    /// No-op stub on unsupported platforms (always returns an empty `Vec`).
    #[cfg(not(any(unix, windows)))]
    pub fn poll_incoming_paths(&self) -> Vec<PathBuf> {
        Vec::new()
    }
}

#[cfg(any(unix, windows))]
impl Drop for SingleInstanceServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket_path);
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
    fn test_default_socket_path_ends_with_sock() {
        let path = SingleInstanceIpc::default_socket_path();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .expect("socket path must have a valid filename");
        assert!(name.starts_with("syncverse") && name.ends_with(".sock"));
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
        use std::net::TcpListener;

        let port_file = temp_socket_path("portfile");
        let _ = std::fs::remove_file(&port_file);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local addr").port();
        std::fs::write(&port_file, port.to_string()).expect("write port file");

        assert_eq!(read_port_from_lockfile(&port_file), Some(port));

        let outgoing = vec![PathBuf::from("C:\\Movies\\Demo.mkv")];
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept loopback");
            read_bounded_paths(stream)
        });

        assert!(try_forward_via_port_file(&port_file, &outgoing));
        let received = handle.join().expect("join receiver");
        assert_eq!(received, outgoing);

        let _ = std::fs::remove_file(&port_file);
    }
}
