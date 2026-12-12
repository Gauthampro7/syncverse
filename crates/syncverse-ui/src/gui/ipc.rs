//! Lightweight single-instance Unix domain socket IPC for forwarding media file paths
//! from secondary launches to an already-running Syncverse desktop instance.
//!
//! Uses only `std::os::unix::net` on Unix platforms and provides a clean no-op stub on
//! non-Unix platforms so no external crates or `unsafe` code are required.

use std::path::{Path, PathBuf};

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
    /// Returns the default per-user IPC socket path:
    /// `$XDG_RUNTIME_DIR/syncverse.sock`, falling back to `/tmp/syncverse-<uid>.sock`.
    pub fn default_socket_path() -> PathBuf {
        if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
            let trimmed = runtime_dir.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("syncverse.sock");
            }
        }
        let uid_label = current_uid_label();
        PathBuf::from(format!("/tmp/syncverse-{uid_label}.sock"))
    }

    /// Attempts to connect to an already-running Syncverse instance at the default socket path
    /// and forward `paths` as newline-delimited UTF-8 lines.
    ///
    /// Returns `true` if an existing instance accepted the connection and all paths were written;
    /// returns `false` if no active instance is listening (or on non-Unix platforms).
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

        let mut payload = String::new();
        for p in paths {
            let line = p.to_string_lossy();
            if !line.is_empty() {
                payload.push_str(&line);
                payload.push('\n');
            }
        }

        if payload.is_empty() {
            // Still confirm the running instance is reachable (e.g. raise-window / ping)
            return true;
        }

        stream.write_all(payload.as_bytes()).is_ok() && stream.flush().is_ok()
    }

    /// No-op stub on non-Unix platforms (always returns `false`).
    #[cfg(not(unix))]
    pub fn try_forward_to_socket(_socket_path: &Path, _paths: &[PathBuf]) -> bool {
        false
    }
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
}

impl SingleInstanceServer {
    /// Binds a new non-blocking single-instance server at [`SingleInstanceIpc::default_socket_path`].
    ///
    /// Automatically cleans up a stale socket file left behind by a crashed previous process,
    /// while returning [`IpcError::AlreadyRunning`] if a live instance is actively listening.
    pub fn bind() -> Result<Self, IpcError> {
        Self::bind_at(SingleInstanceIpc::default_socket_path())
    }

    /// Binds a new non-blocking single-instance server at an explicit `socket_path`.
    #[cfg(unix)]
    pub fn bind_at(socket_path: PathBuf) -> Result<Self, IpcError> {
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
        listener.set_nonblocking(true)?;
        Ok(Self {
            socket_path,
            listener,
        })
    }

    /// No-op server stub on non-Unix platforms.
    #[cfg(not(unix))]
    pub fn bind_at(socket_path: PathBuf) -> Result<Self, IpcError> {
        Ok(Self { socket_path })
    }

    /// Returns the filesystem path of the bound IPC socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Polls all pending non-blocking connections and returns every forwarded file path.
    ///
    /// Returns an empty `Vec` immediately when no secondary instance has connected.
    #[cfg(unix)]
    pub fn poll_incoming_paths(&self) -> Vec<PathBuf> {
        use std::io::{BufRead, BufReader, ErrorKind};
        use std::time::Duration;

        let mut received = Vec::new();
        loop {
            match self.listener.accept() {
                Ok((stream, _addr)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
                    let reader = BufReader::new(stream);
                    for line in reader.lines().map_while(Result::ok) {
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        if !trimmed.is_empty() {
                            received.push(PathBuf::from(trimmed));
                        }
                    }
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        received
    }

    /// No-op stub on non-Unix platforms (always returns an empty `Vec`).
    #[cfg(not(unix))]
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
}
