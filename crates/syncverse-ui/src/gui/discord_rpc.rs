//! Zero-bloat, opt-in Discord Rich Presence IPC client.
//!
//! Speaks Discord's native local IPC framing (`(op: u32, len: u32)` little-endian header
//! followed by UTF-8 JSON payload) over `$XDG_RUNTIME_DIR/discord-ipc-0` on Unix systems
//! with zero external crate dependencies and zero `unsafe` code.
//!
//! Disabled by default (opt-in) and strictly non-blocking / fail-silent when Discord
//! is not running.

#[cfg(any(unix, windows))]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::time::Duration;

/// Returns the 10 standard Windows named-pipe candidate paths (`\\.\pipe\discord-ipc-0`
/// through `\\.\pipe\discord-ipc-9`) scanned when connecting to a local Discord client.
pub fn windows_discord_pipe_candidates() -> Vec<String> {
    (0..=9u8)
        .map(|idx| format!(r"\\.\pipe\discord-ipc-{idx}"))
        .collect()
}

/// Discord IPC opcode: initial version/client_id handshake.
pub const OP_HANDSHAKE: u32 = 0;
/// Discord IPC opcode: standard JSON command frame.
pub const OP_FRAME: u32 = 1;
/// Discord IPC opcode: close connection.
pub const OP_CLOSE: u32 = 2;

/// Default Syncverse Discord application client ID.
pub const DEFAULT_DISCORD_CLIENT_ID: &str = "1350000000000000000";

/// Activity payload displayed in a user's Discord Rich Presence card.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscordActivity {
    /// Primary activity line (e.g. active media title).
    pub details: String,
    /// Secondary activity line (e.g. "Playing · Watch Party (3 peers)").
    pub state: String,
    /// Optional large image asset key.
    pub large_image: Option<String>,
    /// Optional hover tooltip for the large image.
    pub large_text: Option<String>,
    /// Optional Unix epoch start timestamp (seconds).
    pub start_timestamp: Option<i64>,
    /// Optional Unix epoch end timestamp (seconds).
    pub end_timestamp: Option<i64>,
}

/// Encodes a Discord IPC frame with an 8-byte little-endian `(op, len)` header.
pub fn encode_frame(op: u32, payload: &str) -> Vec<u8> {
    let bytes = payload.as_bytes();
    let len = bytes.len() as u32;
    let mut out = Vec::with_capacity(8 + bytes.len());
    out.extend_from_slice(&op.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(bytes);
    out
}

/// Decodes a Discord IPC frame from a byte slice, returning `(op, payload)` if complete and valid UTF-8.
pub fn decode_frame(data: &[u8]) -> Option<(u32, String)> {
    if data.len() < 8 {
        return None;
    }
    let op = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let len = u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize;
    if data.len() < 8 + len {
        return None;
    }
    let payload = std::str::from_utf8(&data[8..8 + len]).ok()?.to_string();
    Some((op, payload))
}

/// Escapes a string for safe embedding inside a JSON string literal.
pub fn escape_json_str(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Serializes the Discord IPC handshake JSON payload.
pub fn serialize_handshake(client_id: &str) -> String {
    format!(r#"{{"v":1,"client_id":"{}"}}"#, escape_json_str(client_id))
}

/// Serializes a Discord `SET_ACTIVITY` JSON command payload.
pub fn serialize_set_activity(
    pid: u32,
    activity: Option<&DiscordActivity>,
    nonce: &str,
) -> String {
    let activity_json = match activity {
        None => "null".to_string(),
        Some(act) => {
            let mut fields = Vec::new();
            if !act.details.is_empty() {
                fields.push(format!(r#""details":"{}""#, escape_json_str(&act.details)));
            }
            if !act.state.is_empty() {
                fields.push(format!(r#""state":"{}""#, escape_json_str(&act.state)));
            }
            if act.start_timestamp.is_some() || act.end_timestamp.is_some() {
                let mut ts = Vec::new();
                if let Some(start) = act.start_timestamp {
                    ts.push(format!(r#""start":{start}"#));
                }
                if let Some(end) = act.end_timestamp {
                    ts.push(format!(r#""end":{end}"#));
                }
                fields.push(format!(r#""timestamps":{{{}}}"#, ts.join(",")));
            }
            if act.large_image.is_some() || act.large_text.is_some() {
                let mut assets = Vec::new();
                if let Some(ref img) = act.large_image {
                    assets.push(format!(r#""large_image":"{}""#, escape_json_str(img)));
                }
                if let Some(ref text) = act.large_text {
                    assets.push(format!(r#""large_text":"{}""#, escape_json_str(text)));
                }
                fields.push(format!(r#""assets":{{{}}}"#, assets.join(",")));
            }
            format!("{{{}}}", fields.join(","))
        }
    };

    format!(
        r#"{{"cmd":"SET_ACTIVITY","args":{{"pid":{pid},"activity":{activity_json}}},"nonce":"{}"}}"#,
        escape_json_str(nonce)
    )
}

/// Opt-in Discord Rich Presence IPC client.
///
/// Disabled by default; call [`DiscordRichPresence::set_enabled`] with `true` to opt in.
/// All IPC operations are non-blocking and fail-silent if Discord is not running.
pub struct DiscordRichPresence {
    client_id: String,
    enabled: bool,
    nonce_counter: u64,
    #[cfg(unix)]
    stream: Option<UnixStream>,
    #[cfg(windows)]
    pipe: Option<std::fs::File>,
}

impl Default for DiscordRichPresence {
    fn default() -> Self {
        Self::new(DEFAULT_DISCORD_CLIENT_ID)
    }
}

impl DiscordRichPresence {
    /// Creates a new Discord Rich Presence client (disabled by default).
    pub fn new(client_id: impl Into<String>) -> Self {
        Self {
            client_id: client_id.into(),
            enabled: false,
            nonce_counter: 0,
            #[cfg(unix)]
            stream: None,
            #[cfg(windows)]
            pipe: None,
        }
    }

    /// Returns whether Discord Rich Presence is currently enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Enables or disables Discord Rich Presence. Disabling clears any active presence
    /// and closes the IPC socket.
    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled == enabled {
            return;
        }
        self.enabled = enabled;
        if !enabled {
            self.disconnect();
        }
    }

    /// Publishes an updated activity to Discord if enabled and connected.
    /// Silently does nothing if disabled or if Discord is not running.
    pub fn update_activity(&mut self, activity: &DiscordActivity) {
        if !self.enabled {
            return;
        }
        self.send_activity(Some(activity));
    }

    /// Clears the active Discord Rich Presence card if enabled and connected.
    pub fn clear_activity(&mut self) {
        if !self.enabled {
            return;
        }
        self.send_activity(None);
    }

    /// Disconnects the local IPC socket if open.
    pub fn disconnect(&mut self) {
        #[cfg(unix)]
        {
            if let Some(mut stream) = self.stream.take() {
                let frame = encode_frame(OP_CLOSE, "{}");
                let _ = stream.write_all(&frame);
            }
        }
        #[cfg(windows)]
        {
            if let Some(mut pipe) = self.pipe.take() {
                let frame = encode_frame(OP_CLOSE, "{}");
                let _ = pipe.write_all(&frame);
            }
        }
    }

    fn next_nonce(&mut self) -> String {
        self.nonce_counter = self.nonce_counter.wrapping_add(1);
        format!("syncverse-{}", self.nonce_counter)
    }

    #[cfg(unix)]
    fn candidate_socket_paths() -> Vec<PathBuf> {
        let mut bases: Vec<PathBuf> = Vec::new();
        let mut push_unique = |dir: PathBuf| {
            if !dir.as_os_str().is_empty() && !bases.contains(&dir) {
                bases.push(dir);
            }
        };

        if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
            push_unique(xdg.join("app").join("com.discordapp.Discord"));
            push_unique(xdg.join("snap.discord"));
            push_unique(xdg);
        }
        if let Some(tmpdir) = std::env::var_os("TMPDIR").map(PathBuf::from) {
            push_unique(tmpdir);
        }
        push_unique(PathBuf::from("/tmp"));

        let mut candidates = Vec::with_capacity(bases.len() * 10);
        for base in bases {
            for idx in 0..=9u8 {
                candidates.push(base.join(format!("discord-ipc-{idx}")));
            }
        }
        candidates
    }

    #[cfg(unix)]
    fn ensure_connected(&mut self) -> bool {
        if self.stream.is_some() {
            return true;
        }
        let timeout = Some(Duration::from_millis(50));
        let handshake = serialize_handshake(&self.client_id);
        let frame = encode_frame(OP_HANDSHAKE, &handshake);

        for path in Self::candidate_socket_paths() {
            let Ok(mut stream) = UnixStream::connect(&path) else {
                continue;
            };
            let _ = stream.set_write_timeout(timeout);
            let _ = stream.set_read_timeout(timeout);
            if stream.write_all(&frame).is_ok() {
                self.stream = Some(stream);
                return true;
            }
        }
        false
    }

    #[cfg(unix)]
    fn send_activity(&mut self, activity: Option<&DiscordActivity>) {
        if !self.ensure_connected() {
            return;
        }
        let nonce = self.next_nonce();
        let payload = serialize_set_activity(std::process::id(), activity, &nonce);
        let frame = encode_frame(OP_FRAME, &payload);
        if let Some(ref mut stream) = self.stream {
            if stream.write_all(&frame).is_err() {
                self.stream = None;
            }
        }
    }

    #[cfg(windows)]
    fn ensure_connected(&mut self) -> bool {
        if self.pipe.is_some() {
            return true;
        }
        let handshake = serialize_handshake(&self.client_id);
        let frame = encode_frame(OP_HANDSHAKE, &handshake);

        for path in windows_discord_pipe_candidates() {
            let Ok(mut pipe) = std::fs::OpenOptions::new().read(true).write(true).open(&path)
            else {
                continue;
            };
            if pipe.write_all(&frame).is_ok() {
                self.pipe = Some(pipe);
                return true;
            }
        }
        false
    }

    #[cfg(windows)]
    fn send_activity(&mut self, activity: Option<&DiscordActivity>) {
        if !self.ensure_connected() {
            return;
        }
        let nonce = self.next_nonce();
        let payload = serialize_set_activity(std::process::id(), activity, &nonce);
        let frame = encode_frame(OP_FRAME, &payload);
        if let Some(ref mut pipe) = self.pipe {
            if pipe.write_all(&frame).is_err() {
                self.pipe = None;
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn send_activity(&mut self, activity: Option<&DiscordActivity>) {
        let _nonce = self.next_nonce();
        let _ = (activity, &self.client_id);
    }
}

impl Drop for DiscordRichPresence {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_decode_frame_roundtrip() {
        let payload = r#"{"v":1,"client_id":"12345"}"#;
        let encoded = encode_frame(OP_HANDSHAKE, payload);
        assert_eq!(encoded.len(), 8 + payload.len());
        let (op, decoded) = decode_frame(&encoded).expect("valid frame");
        assert_eq!(op, OP_HANDSHAKE);
        assert_eq!(decoded, payload);
    }

    #[test]
    fn test_decode_frame_truncated_returns_none() {
        assert!(decode_frame(&[0, 1, 2]).is_none());
        let encoded = encode_frame(OP_FRAME, r#"{"hello":"world"}"#);
        assert!(decode_frame(&encoded[..encoded.len() - 1]).is_none());
    }

    #[test]
    fn test_activity_json_serialization_and_escaping() {
        let activity = DiscordActivity {
            details: "Movie \"Special\"\nCut\\v2".to_string(),
            state: "Playing · Watch Party".to_string(),
            large_image: Some("syncverse_logo".to_string()),
            large_text: Some("Syncverse\tPlayer".to_string()),
            start_timestamp: Some(1_700_000_000),
            end_timestamp: Some(1_700_003_600),
        };
        let json = serialize_set_activity(4242, Some(&activity), "n-1");
        assert!(json.contains(r#""cmd":"SET_ACTIVITY""#));
        assert!(json.contains(r#""pid":4242"#));
        assert!(json.contains(r#""details":"Movie \"Special\"\nCut\\v2""#));
        assert!(json.contains(r#""large_text":"Syncverse\tPlayer""#));
        assert!(json.contains(r#""timestamps":{"start":1700000000,"end":1700003600}"#));
        assert!(json.contains(r#""nonce":"n-1""#));

        let cleared = serialize_set_activity(4242, None, "n-2");
        assert!(cleared.contains(r#""activity":null"#));
    }

    #[test]
    fn test_disabled_by_default_is_noop() {
        let mut rpc = DiscordRichPresence::default();
        assert!(!rpc.is_enabled());
        rpc.update_activity(&DiscordActivity {
            details: "Test".to_string(),
            ..Default::default()
        });
        rpc.clear_activity();
        assert!(!rpc.is_enabled());
    }
}
