//! Shareable `syncverse://` room invite code encoder and decoder.
//!
//! Format:
//! `syncverse://<host>:<port>/<percent-encoded-room>[?pw=<percent-encoded-password>][&relay=<host:port>]`
//!
//! IPv6 hosts are enclosed in square brackets:
//! `syncverse://[2001:db8::1]:7777/movie-night?pw=secret&relay=relay.example.com:7778`

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

/// URI scheme prefix for Syncverse watch-party invite links.
pub const INVITE_SCHEME: &str = "syncverse://";

/// Error returned when decoding or validating a `syncverse://` invite code.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum InviteError {
    /// Input does not begin with `syncverse://`.
    #[error("invite URI must start with '{INVITE_SCHEME}'")]
    InvalidScheme,
    /// Host or port segment is missing or empty.
    #[error("missing or empty host:port authority in invite URI")]
    MissingAuthority,
    /// Hostname or IP address is empty or malformed (e.g. unclosed IPv6 bracket).
    #[error("invalid host in invite URI")]
    InvalidHost,
    /// Port number is missing, zero, or not a valid `u16`.
    #[error("invalid or missing port in invite URI")]
    InvalidPort,
    /// Room name path segment is missing or empty.
    #[error("missing or empty room name in invite URI")]
    MissingRoom,
    /// Percent-encoded sequence is truncated or contains non-hex characters or invalid UTF-8.
    #[error("malformed percent-encoding in invite URI")]
    InvalidEncoding,
}

/// Decoded watch-party room invite link.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RoomInvite {
    /// Hostname, IPv4 address, or IPv6 address (without surrounding brackets).
    pub host: String,
    /// UDP port of the room host (1..=65535).
    pub port: u16,
    /// Room identifier / name.
    pub room: String,
    /// Optional room password for ChaCha20-Poly1305 AEAD encryption.
    pub password: Option<String>,
    /// Optional fallback UDP relay endpoint (`host:port` or `[ipv6]:port`).
    pub relay: Option<String>,
}

impl RoomInvite {
    /// Creates a new `RoomInvite`.
    pub fn new(
        host: impl Into<String>,
        port: u16,
        room: impl Into<String>,
        password: Option<String>,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            room: room.into(),
            password: password.filter(|p| !p.is_empty()),
            relay: None,
        }
    }

    /// Attaches an optional UDP relay endpoint (`host:port` or `[ipv6]:port`) to this invite.
    ///
    /// Empty or whitespace-only values are normalized to `None`.
    pub fn with_relay(mut self, relay: Option<String>) -> Self {
        self.relay = relay
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty());
        self
    }

    /// Encodes this invite as a shareable `syncverse://` URI string.
    pub fn encode(&self) -> String {
        let host_part = if self.host.contains(':') && !self.host.starts_with('[') {
            // RFC 6874: percent-encode `%` in IPv6 zone IDs (`fe80::1%eth0` -> `[fe80::1%25eth0]`).
            let escaped = self.host.replace('%', "%25");
            format!("[{}]", escaped)
        } else {
            self.host.clone()
        };
        let encoded_room = percent_encode(&self.room);
        let mut uri = format!("{}{}:{}/{}", INVITE_SCHEME, host_part, self.port, encoded_room);

        let mut query_parts: Vec<String> = Vec::with_capacity(2);
        if let Some(pw) = &self.password {
            if !pw.is_empty() {
                query_parts.push(format!("pw={}", percent_encode(pw)));
            }
        }
        if let Some(relay) = &self.relay {
            let trimmed = relay.trim();
            if !trimmed.is_empty() {
                query_parts.push(format!("relay={}", percent_encode_relay(trimmed)));
            }
        }
        if !query_parts.is_empty() {
            uri.push('?');
            uri.push_str(&query_parts.join("&"));
        }
        uri
    }

    /// Decodes a `syncverse://` invite URI string into a [`RoomInvite`].
    pub fn decode(input: &str) -> Result<Self, InviteError> {
        let trimmed = input.trim();
        let rest_with_fragment = trimmed
            .strip_prefix(INVITE_SCHEME)
            .ok_or(InviteError::InvalidScheme)?;
        // RFC 3986: strip any `#fragment` before parsing authority, path, and query.
        let rest = rest_with_fragment
            .split_once('#')
            .map_or(rest_with_fragment, |(before, _)| before);

        let (authority, path_and_query) = rest
            .split_once('/')
            .ok_or(InviteError::MissingRoom)?;

        if authority.is_empty() {
            return Err(InviteError::MissingAuthority);
        }

        let (host, port_str) = if let Some(after_bracket) = authority.strip_prefix('[') {
            let (ipv6_raw, after_close) = after_bracket
                .split_once("]:")
                .ok_or(InviteError::InvalidHost)?;
            if ipv6_raw.is_empty() {
                return Err(InviteError::InvalidHost);
            }
            let ipv6 = if ipv6_raw.contains('%') {
                match percent_decode(ipv6_raw) {
                    Ok(decoded) => decoded,
                    Err(_) => {
                        if let Some((addr_part, zone_part)) = ipv6_raw.split_once('%') {
                            if !addr_part.is_empty()
                                && !zone_part.is_empty()
                                && !zone_part.contains('%')
                            {
                                ipv6_raw.to_string()
                            } else {
                                return Err(InviteError::InvalidEncoding);
                            }
                        } else {
                            return Err(InviteError::InvalidEncoding);
                        }
                    }
                }
            } else {
                ipv6_raw.to_string()
            };
            (ipv6, after_close)
        } else {
            let (h, p) = authority
                .rsplit_once(':')
                .ok_or(InviteError::InvalidPort)?;
            if h.is_empty() || h.contains(':') {
                return Err(InviteError::InvalidHost);
            }
            (h.to_string(), p)
        };

        let port: u16 = port_str.parse().map_err(|_| InviteError::InvalidPort)?;
        if port == 0 {
            return Err(InviteError::InvalidPort);
        }

        let (raw_room, raw_query) = match path_and_query.split_once('?') {
            Some((r, q)) => (r, Some(q)),
            None => (path_and_query, None),
        };

        let room = percent_decode(raw_room)?;
        if room.is_empty() {
            return Err(InviteError::MissingRoom);
        }

        let mut password = None;
        let mut relay = None;
        if let Some(query) = raw_query {
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    match k {
                        "pw" | "pass" => {
                            let decoded_pw = percent_decode(v)?;
                            if !decoded_pw.is_empty() {
                                password = Some(decoded_pw);
                            }
                        }
                        "relay" => {
                            let decoded_relay = percent_decode(v)?;
                            let trimmed = decoded_relay.trim();
                            if !trimmed.is_empty() {
                                validate_relay_endpoint(trimmed)?;
                                relay = Some(trimmed.to_string());
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        Ok(Self {
            host,
            port,
            room,
            password,
            relay,
        })
    }
}

impl fmt::Display for RoomInvite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.encode())
    }
}

impl FromStr for RoomInvite {
    type Err = InviteError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::decode(s)
    }
}

/// Validates that a decoded `relay` query value has valid `host:port` or `[ipv6]:port` syntax
/// with a non-zero `u16` port and no URI/control delimiters.
fn validate_relay_endpoint(raw: &str) -> Result<(), InviteError> {
    if raw.bytes().any(|b| {
        b.is_ascii_whitespace() || b.is_ascii_control() || matches!(b, b'/' | b'?' | b'#' | b'@')
    }) {
        return Err(InviteError::InvalidHost);
    }
    let port_str = if let Some(after_bracket) = raw.strip_prefix('[') {
        let (ipv6, after_close) = after_bracket
            .split_once("]:")
            .ok_or(InviteError::InvalidHost)?;
        if ipv6.is_empty() || ipv6.contains('[') || ipv6.contains(']') {
            return Err(InviteError::InvalidHost);
        }
        after_close
    } else {
        let (host, port_part) = raw.rsplit_once(':').ok_or(InviteError::InvalidPort)?;
        if host.is_empty() || host.contains(':') || host.contains('[') || host.contains(']') {
            return Err(InviteError::InvalidHost);
        }
        port_part
    };
    let port: u16 = port_str.parse().map_err(|_| InviteError::InvalidPort)?;
    if port == 0 {
        return Err(InviteError::InvalidPort);
    }
    Ok(())
}

/// Percent-encodes bytes outside RFC 3986 unreserved characters (`A-Z a-z 0-9 - . _ ~`).
fn percent_encode(input: &str) -> String {
    percent_encode_with(input, false)
}

/// Percent-encodes a relay endpoint query value, preserving `:` (allowed unencoded in
/// RFC 3986 query components) so `host:port` remains human-readable while special
/// characters (`&`, `=`, `?`, `%`, brackets, spaces) are safely percent-encoded.
fn percent_encode_relay(input: &str) -> String {
    percent_encode_with(input, true)
}

fn percent_encode_with(input: &str, allow_colon: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~')
            || (allow_colon && b == b':')
        {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

/// Decodes a percent-encoded UTF-8 string.
fn percent_decode(input: &str) -> Result<String, InviteError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(InviteError::InvalidEncoding);
            }
            let hi = hex_val(bytes[i + 1]).ok_or(InviteError::InvalidEncoding)?;
            let lo = hex_val(bytes[i + 2]).ok_or(InviteError::InvalidEncoding)?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| InviteError::InvalidEncoding)
}

#[inline]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_invite_roundtrip_ipv4_no_password() {
        let inv = RoomInvite::new("203.0.113.42", 7777, "anime-night", None);
        let uri = inv.encode();
        assert_eq!(uri, "syncverse://203.0.113.42:7777/anime-night");
        let parsed = RoomInvite::decode(&uri).unwrap();
        assert_eq!(parsed, inv);
    }

    #[test]
    fn test_invite_roundtrip_ipv6_and_special_chars() {
        let inv = RoomInvite::new(
            "2001:db8::1",
            8888,
            "movie night / 映画",
            Some("p@ss&w=rd%100!".to_string()),
        );
        let uri = inv.encode();
        assert!(uri.starts_with("syncverse://[2001:db8::1]:8888/"));
        let parsed: RoomInvite = uri.parse().unwrap();
        assert_eq!(parsed, inv);
    }

    #[test]
    fn test_invite_decode_validation_errors() {
        assert_eq!(
            RoomInvite::decode("https://example.com:7777/room"),
            Err(InviteError::InvalidScheme)
        );
        assert_eq!(
            RoomInvite::decode("syncverse://example.com:7777"),
            Err(InviteError::MissingRoom)
        );
        assert_eq!(
            RoomInvite::decode("syncverse://example.com:7777/"),
            Err(InviteError::MissingRoom)
        );
        assert_eq!(
            RoomInvite::decode("syncverse://example.com:0/room"),
            Err(InviteError::InvalidPort)
        );
        assert_eq!(
            RoomInvite::decode("syncverse://example.com:99999/room"),
            Err(InviteError::InvalidPort)
        );
        assert_eq!(
            RoomInvite::decode("syncverse://example.com:7777/bad%ZZroom"),
            Err(InviteError::InvalidEncoding)
        );
    }
}
