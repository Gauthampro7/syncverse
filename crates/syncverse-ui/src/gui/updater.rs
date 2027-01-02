//! Asynchronous GitHub Releases auto-update checker and release launcher.
//!
//! Provides non-blocking background update checks querying the GitHub Releases API,
//! SemVer 2.0.0 normalization and comparison against the running version,
//! rate-limit / timeout / offline fault tolerance, and cross-platform browser launching.

use std::sync::mpsc::Sender;
use std::time::Duration;
use thiserror::Error;

/// Target GitHub releases endpoint for the syncplay desktop application.
pub const GITHUB_RELEASES_URL: &str =
    "https://api.github.com/repos/Gauthampro7/syncverse/releases/latest";

/// Fallback GitHub releases web page URL.
const DEFAULT_RELEASES_HTML_URL: &str =
    "https://github.com/Gauthampro7/syncverse/releases/latest";

/// Maximum allowed HTTP response body size when fetching release JSON (1 MiB).
pub const MAX_UPDATE_RESPONSE_BYTES: usize = 1024 * 1024;

/// Maximum allowed HTTP response body size when fetching a `SHA256SUMS` manifest (64 KiB).
pub const MAX_CHECKSUMS_RESPONSE_BYTES: usize = 64 * 1024;

/// Maximum allowed HTTP error response body size read for diagnostics (4 KiB).
const MAX_ERROR_RESPONSE_BYTES: usize = 4096;

/// Default network timeout in seconds for GitHub Releases API queries.
pub const DEFAULT_UPDATE_TIMEOUT_SECS: u64 = 5;

/// Validates that `url` uses `https://` and targets an allowlisted GitHub host
/// (`github.com` or `objects.githubusercontent.com`) without control characters,
/// whitespace, backslashes, userinfo (`@`), or unexpected ports.
pub fn is_allowed_release_url(url: &str) -> bool {
    if url.is_empty()
        || url.chars().any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return false;
    }

    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };

    let authority_end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return false;
    }

    let host = match authority.split_once(':') {
        Some((h, "443")) => h,
        Some(_) => return false,
        None => authority,
    };

    matches!(
        host.to_ascii_lowercase().as_str(),
        "github.com" | "objects.githubusercontent.com"
    )
}

/// Information describing an available remote application update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    /// Currently running application version string.
    pub current_version: String,
    /// Latest remote version tag string without 'v' prefix.
    pub latest_version: String,
    /// Web URL to the GitHub release page.
    pub release_url: String,
    /// Direct download URL for the target platform asset, if found.
    pub download_url: Option<String>,
    /// Release notes body text, if available.
    pub release_notes: Option<String>,
    /// Direct download URL for the release `SHA256SUMS.txt` manifest, if published.
    pub checksums_url: Option<String>,
    /// Expected SHA-256 hex digest for the selected platform asset, if resolved.
    pub expected_sha256: Option<String>,
}

/// Strongly typed errors encountered during update checking.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum UpdateError {
    /// Network connection is offline or unreachable.
    #[error("Network connection offline or unreachable: {0}")]
    NetworkOffline(String),
    /// Request timed out after the configured timeout duration.
    #[error("Update check timed out after {0} seconds")]
    Timeout(u64),
    /// GitHub API rate limit was exceeded.
    #[error("GitHub API rate limit exceeded (reset epoch: {reset_time})")]
    RateLimited {
        /// Formatted or epoch string describing when the rate limit resets.
        reset_time: String,
    },
    /// Failed to parse the JSON release response.
    #[error("Failed to parse GitHub release response: {0}")]
    ParseError(String),
    /// HTTP error response returned by the server.
    #[error("GitHub API returned HTTP status {status}: {message}")]
    HttpStatus {
        /// HTTP status code.
        status: u16,
        /// Description of the error.
        message: String,
    },
    /// Invalid SemVer tag received from the release.
    #[error("Invalid SemVer tag '{tag}': {details}")]
    InvalidSemver {
        /// The invalid tag string.
        tag: String,
        /// Details of the parse error.
        details: String,
    },
    /// Downloaded release asset failed SHA-256 integrity verification.
    #[error("SHA-256 checksum mismatch (expected {expected}, actual {actual})")]
    ChecksumMismatch {
        /// Expected SHA-256 hex digest.
        expected: String,
        /// Actual computed SHA-256 hex digest.
        actual: String,
    },
}

/// FIPS 180-4 SHA-256 initial hash values (first 32 bits of the fractional parts
/// of the square roots of the first 8 primes).
const SHA256_H0: [u32; 8] = [
    0x6a09_e667, 0xbb67_ae85, 0x3c6e_f372, 0xa54f_f53a, 0x510e_527f, 0x9b05_688c, 0x1f83_d9ab,
    0x5be0_cd19,
];

/// FIPS 180-4 SHA-256 round constants (first 32 bits of the fractional parts
/// of the cube roots of the first 64 primes).
const SHA256_K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
    0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
    0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
    0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
    0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
    0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
    0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
    0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
    0xc671_78f2,
];

/// Processes a single 64-byte SHA-256 message block into `state`.
fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (i, slot) in w.iter_mut().enumerate().take(16) {
        let base = i * 4;
        *slot = u32::from_be_bytes([
            block[base],
            block[base + 1],
            block[base + 2],
            block[base + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];
    let mut f = state[5];
    let mut g = state[6];
    let mut h = state[7];

    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// Computes the pure-Rust FIPS 180-4 SHA-256 digest of `data` as 32 raw bytes.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut state = SHA256_H0;

    let (chunks, rem) = data.as_chunks::<64>();
    for block in chunks {
        sha256_compress(&mut state, block);
    }

    let mut pad = [0u8; 64];
    pad[..rem.len()].copy_from_slice(rem);
    pad[rem.len()] = 0x80;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    if rem.len() >= 56 {
        sha256_compress(&mut state, &pad);
        pad = [0u8; 64];
    }
    pad[56..64].copy_from_slice(&bit_len.to_be_bytes());
    sha256_compress(&mut state, &pad);

    let mut out = [0u8; 32];
    for (i, word) in state.iter().enumerate() {
        let bytes = word.to_be_bytes();
        out[i * 4..i * 4 + 4].copy_from_slice(&bytes);
    }
    out
}

/// Encodes a 32-byte SHA-256 digest into 64 lowercase hexadecimal characters.
fn encode_sha256_hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for &b in digest {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Decodes a 64-character ASCII hexadecimal string (case-insensitive) into 32 bytes.
fn decode_sha256_hex(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = nibble(bytes[i * 2])?;
        let lo = nibble(bytes[i * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

/// Computes the pure-Rust FIPS 180-4 SHA-256 digest of `data` as 64 lowercase hex characters.
pub fn sha256_hex(data: &[u8]) -> String {
    encode_sha256_hex(&sha256_bytes(data))
}

/// Verifies that `data` matches `expected_hex` using constant-time-style byte comparison.
///
/// Accepts case-insensitive 64-character hexadecimal digests. Returns
/// [`UpdateError::ChecksumMismatch`] if `expected_hex` is malformed or does not match.
pub fn verify_sha256_hex(data: &[u8], expected_hex: &str) -> Result<(), UpdateError> {
    let actual_bytes = sha256_bytes(data);
    let actual = encode_sha256_hex(&actual_bytes);
    let trimmed = expected_hex.trim();

    let Some(expected_bytes) = decode_sha256_hex(trimmed) else {
        return Err(UpdateError::ChecksumMismatch {
            expected: trimmed.to_string(),
            actual,
        });
    };

    let mut diff = 0u8;
    for (a, b) in actual_bytes.iter().zip(expected_bytes.iter()) {
        diff |= a ^ b;
    }

    if diff == 0 {
        Ok(())
    } else {
        Err(UpdateError::ChecksumMismatch {
            expected: trimmed.to_ascii_lowercase(),
            actual,
        })
    }
}

/// Extracts the basename from a POSIX or Windows path string.
fn path_basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Parses a standard `sha256sum` / GitHub Release `SHA256SUMS.txt` document and returns
/// the lowercase 64-character SHA-256 hex digest for `asset_name`, matching by basename.
///
/// Supports both `<64-hex>  <filename>` (text mode) and `<64-hex> *<filename>` (binary mode),
/// ignores blank lines and `#` comments, and strips leading directory components when matching.
pub fn parse_sha256sums_for_asset(sums_text: &str, asset_name: &str) -> Option<String> {
    let target = path_basename(asset_name.trim());
    if target.is_empty() {
        return None;
    }

    for raw_line in sums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let Some(ws_idx) = line.find(|c: char| c.is_ascii_whitespace()) else {
            continue;
        };
        let hash_part = &line[..ws_idx];
        if decode_sha256_hex(hash_part).is_none() {
            continue;
        }

        let rest = line[ws_idx..].trim_start();
        let file_part = rest.strip_prefix('*').unwrap_or(rest).trim();
        if file_part.is_empty() {
            continue;
        }

        if path_basename(file_part).eq_ignore_ascii_case(target) {
            return Some(hash_part.to_ascii_lowercase());
        }
    }

    None
}

/// Strips leading 'v' or 'V' and trims whitespace from a tag string.
pub fn clean_semver_tag(tag: &str) -> String {
    let trimmed = tag.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    stripped.to_string()
}

/// Normalizes a version tag string and parses it into a SemVer `Version`.
pub fn normalize_semver_tag(tag: &str) -> Result<semver::Version, semver::Error> {
    let cleaned = clean_semver_tag(tag);
    semver::Version::parse(&cleaned)
}

/// Compares whether `remote_tag` represents a strictly newer version than `current_version_str`.
pub fn is_newer_version(current_version_str: &str, remote_tag: &str) -> Result<bool, semver::Error> {
    let current = normalize_semver_tag(current_version_str)?;
    let remote = normalize_semver_tag(remote_tag)?;
    Ok(remote > current)
}

/// Selects an asset download URL matching the target OS name ("linux", "windows", "macos").
pub fn select_asset_for_os(assets: &[(String, String)], os: &str) -> Option<String> {
    match os {
        "windows" => {
            for (name, url) in assets {
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".exe") || lower.ends_with(".msi") || lower.contains("windows") {
                    return Some(url.clone());
                }
            }
        }
        "linux" => {
            for (name, url) in assets {
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".appimage")
                    || lower.ends_with(".tar.gz")
                    || lower.ends_with(".rpm")
                    || lower.ends_with(".deb")
                    || lower.contains("linux")
                {
                    return Some(url.clone());
                }
            }
        }
        "macos" | "darwin" => {
            for (name, url) in assets {
                let lower = name.to_ascii_lowercase();
                if lower.ends_with(".dmg")
                    || lower.ends_with(".zip")
                    || lower.contains("darwin")
                    || lower.contains("macos")
                {
                    return Some(url.clone());
                }
            }
        }
        _ => {}
    }
    // Return None when no OS-specific match is found so callers fall back to `release_url`
    // rather than offering an executable built for a different operating system.
    None
}

/// Selects the best download URL from the available release assets for the current host operating system.
pub fn select_platform_download_url(assets: &[(String, String)]) -> Option<String> {
    select_asset_for_os(assets, std::env::consts::OS)
}

/// Selects the best `SHA256SUMS` manifest URL for the specified target OS name
/// (`"linux"`, `"windows"`, etc.).
///
/// On Linux, prefers `"SHA256SUMS-linux.txt"` and falls back to `"SHA256SUMS.txt"`.
/// On Windows and other platforms, prefers `"SHA256SUMS.txt"`.
pub fn select_checksums_url_for_os(assets: &[(String, String)], os: &str) -> Option<String> {
    if os.eq_ignore_ascii_case("linux") {
        if let Some((_, url)) = assets
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("SHA256SUMS-linux.txt"))
        {
            return Some(url.clone());
        }
    }
    assets
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .map(|(_, url)| url.clone())
}

/// Selects the best `SHA256SUMS` manifest URL for the current host operating system.
pub fn select_platform_checksums_url(assets: &[(String, String)]) -> Option<String> {
    select_checksums_url_for_os(assets, std::env::consts::OS)
}

/// Fetches a `SHA256SUMS` manifest from `checksums_url` (capped at [`MAX_CHECKSUMS_RESPONSE_BYTES`])
/// and extracts the expected SHA-256 hex digest for the asset referenced by `download_url`.
///
/// Degrades cleanly to `None` on network errors, timeouts, oversized responses, or missing entries
/// so transient checksum fetch failures never break an update check.
pub fn fetch_expected_sha256(
    checksums_url: &str,
    download_url: &str,
    timeout_secs: u64,
) -> Option<String> {
    use std::io::Read;

    let path_only = download_url.split(['?', '#']).next().unwrap_or(download_url);
    let asset_name = path_basename(path_only);
    if asset_name.is_empty() {
        return None;
    }

    let agent = ureq::builder()
        .timeout(Duration::from_secs(timeout_secs.clamp(1, 10)))
        .build();
    let resp = agent
        .get(checksums_url)
        .set("User-Agent", "syncverse-updater")
        .call()
        .ok()?;

    let mut body = Vec::new();
    let read_limit = (MAX_CHECKSUMS_RESPONSE_BYTES + 1) as u64;
    resp.into_reader()
        .take(read_limit)
        .read_to_end(&mut body)
        .ok()?;
    if body.len() > MAX_CHECKSUMS_RESPONSE_BYTES {
        return None;
    }

    let text = std::str::from_utf8(&body).ok()?;
    parse_sha256sums_for_asset(text, asset_name)
}

/// Parses the GitHub release JSON structure, extracts semver, assets, and compares against `current_version`.
pub fn parse_release_json(
    current_version: &str,
    json: &serde_json::Value,
) -> Result<Option<UpdateInfo>, UpdateError> {
    let tag_name = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| UpdateError::ParseError("Missing 'tag_name' in release JSON".to_string()))?;

    let html_url = match json.get("html_url").and_then(|v| v.as_str()) {
        Some(raw) => {
            if !is_allowed_release_url(raw) {
                return Err(UpdateError::ParseError(format!(
                    "Disallowed release URL host or scheme: '{raw}'"
                )));
            }
            raw.to_string()
        }
        None => DEFAULT_RELEASES_HTML_URL.to_string(),
    };

    let release_notes = json
        .get("body")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let is_newer = is_newer_version(current_version, tag_name).map_err(|e| {
        UpdateError::InvalidSemver {
            tag: tag_name.to_string(),
            details: e.to_string(),
        }
    })?;

    if !is_newer {
        return Ok(None);
    }

    let clean_version = clean_semver_tag(tag_name);

    // Extract assets whose download URL passes the strict HTTPS GitHub host allowlist
    let assets = json
        .get("assets")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.to_string();
                    let url = item.get("browser_download_url")?.as_str()?;
                    if !is_allowed_release_url(url) {
                        return None;
                    }
                    Some((name, url.to_string()))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let download_url = select_platform_download_url(&assets);
    let checksums_url = select_platform_checksums_url(&assets);

    Ok(Some(UpdateInfo {
        current_version: current_version.to_string(),
        latest_version: clean_version,
        release_url: html_url,
        download_url,
        release_notes,
        checksums_url,
        expected_sha256: None,
    }))
}

/// Inspects HTTP response status and headers for GitHub rate limiting conditions (HTTP 429 or HTTP 403 with remaining 0).
pub fn check_rate_limit(
    status: u16,
    remaining_header: Option<&str>,
    reset_header: Option<&str>,
) -> Option<UpdateError> {
    let remaining = remaining_header.unwrap_or("").trim();
    if status == 429 || (status == 403 && remaining == "0") {
        let reset_time = reset_header
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("unknown")
            .trim()
            .to_string();
        Some(UpdateError::RateLimited { reset_time })
    } else {
        None
    }
}

/// Checks for updates against a specified HTTP endpoint with a configurable timeout.
pub fn check_for_updates_at_endpoint(
    current_version: &str,
    endpoint_url: &str,
    timeout_secs: u64,
) -> Result<Option<UpdateInfo>, UpdateError> {
    let agent = ureq::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .build();

    let user_agent = format!("syncverse/{}", current_version);
    let response = agent
        .get(endpoint_url)
        .set("User-Agent", &user_agent)
        .set("Accept", "application/vnd.github.v3+json")
        .call();

    match response {
        Ok(resp) => {
            use std::io::Read;
            let mut body_bytes = Vec::new();
            let read_limit = (MAX_UPDATE_RESPONSE_BYTES + 1) as u64;
            resp.into_reader()
                .take(read_limit)
                .read_to_end(&mut body_bytes)
                .map_err(|e| UpdateError::ParseError(e.to_string()))?;
            if body_bytes.len() > MAX_UPDATE_RESPONSE_BYTES {
                return Err(UpdateError::ParseError(format!(
                    "GitHub release response exceeds {} byte limit",
                    MAX_UPDATE_RESPONSE_BYTES
                )));
            }
            let json_body: serde_json::Value = serde_json::from_slice(&body_bytes)
                .map_err(|e| UpdateError::ParseError(e.to_string()))?;
            let mut parsed = parse_release_json(current_version, &json_body)?;
            if let Some(ref mut info) = parsed {
                if let (Some(ref cs_url), Some(ref dl_url)) =
                    (&info.checksums_url, &info.download_url)
                {
                    if is_allowed_release_url(cs_url) && is_allowed_release_url(dl_url) {
                        info.expected_sha256 =
                            fetch_expected_sha256(cs_url, dl_url, timeout_secs.min(5));
                    }
                }
            }
            Ok(parsed)
        }
        Err(ureq::Error::Status(status, resp)) => {
            if let Some(rate_err) = check_rate_limit(
                status,
                resp.header("x-ratelimit-remaining"),
                resp.header("x-ratelimit-reset"),
            ) {
                return Err(rate_err);
            }

            use std::io::Read;
            let mut msg_bytes = Vec::new();
            let _ = resp
                .into_reader()
                .take(MAX_ERROR_RESPONSE_BYTES as u64)
                .read_to_end(&mut msg_bytes);
            let msg = if msg_bytes.is_empty() {
                "Unknown error".to_string()
            } else {
                String::from_utf8_lossy(&msg_bytes).into_owned()
            };
            Err(UpdateError::HttpStatus {
                status,
                message: msg,
            })
        }
        Err(ureq::Error::Transport(transport)) => {
            let msg = transport.to_string();
            let msg_lower = msg.to_lowercase();
            if msg_lower.contains("timed out") || msg_lower.contains("timeout") {
                Err(UpdateError::Timeout(timeout_secs))
            } else {
                Err(UpdateError::NetworkOffline(msg))
            }
        }
    }
}

/// Checks for updates against the official GitHub releases endpoint synchronously with default timeout.
pub fn check_for_updates(current_version: &str) -> Result<Option<UpdateInfo>, UpdateError> {
    check_for_updates_at_endpoint(
        current_version,
        GITHUB_RELEASES_URL,
        DEFAULT_UPDATE_TIMEOUT_SECS,
    )
}

/// Single-flight guard preventing concurrent GitHub Releases update-check threads.
static UPDATE_CHECK_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

struct UpdateCheckGuard;

impl Drop for UpdateCheckGuard {
    fn drop(&mut self) {
        UPDATE_CHECK_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Spawns a background thread to check for application updates without blocking the UI thread.
///
/// Guarded by a single-flight atomic flag so rapid repeated clicks cannot spawn unbounded
/// concurrent HTTP threads.
pub fn spawn_update_check(
    current_version: &'static str,
    event_tx: Sender<crate::event::UiEvent>,
    ctx: egui::Context,
) {
    if UPDATE_CHECK_IN_FLIGHT
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }

    let spawn_res = std::thread::Builder::new()
        .name("syncverse-updater".into())
        .spawn(move || {
            let _guard = UpdateCheckGuard;
            match check_for_updates(current_version) {
                Ok(Some(info)) => {
                    let _ = event_tx.send(crate::event::UiEvent::UpdateAvailable {
                        latest_version: info.latest_version.clone(),
                        release_url: info.release_url.clone(),
                        download_url: info.download_url.clone(),
                    });
                    let _ = event_tx.send(crate::event::UiEvent::UpdateInfoDiscovered(info));
                }
                Ok(None) => {
                    let _ = event_tx.send(crate::event::UiEvent::UpdateChecked {
                        is_latest: true,
                        current_version: current_version.to_string(),
                    });
                }
                Err(err) => {
                    let _ = event_tx.send(crate::event::UiEvent::UpdateFailed {
                        error: err.to_string(),
                    });
                }
            }
            ctx.request_repaint();
        });
    if spawn_res.is_err() {
        UPDATE_CHECK_IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Launches the system default web browser or desktop handler for an allowlisted GitHub HTTPS URL.
pub fn open_browser_url(url: &str) -> std::io::Result<()> {
    if !is_allowed_release_url(url) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "Refusing to open disallowed URL (must be https://github.com or https://objects.githubusercontent.com)",
        ));
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map(|_| ())
    }

    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("rundll32.exe")
            .args(["url.dll,FileProtocolHandler", url])
            .spawn()
            .map(|_| ())
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map(|_| ())
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Unsupported operating system for launching browser URL",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_clean_semver_tag() {
        assert_eq!(clean_semver_tag("v0.1.2"), "0.1.2");
        assert_eq!(clean_semver_tag("V1.0.0"), "1.0.0");
        assert_eq!(clean_semver_tag(" 0.2.0 "), "0.2.0");
        assert_eq!(clean_semver_tag("  v0.1.1  "), "0.1.1");
        assert_eq!(clean_semver_tag("v1.2.3-beta.1"), "1.2.3-beta.1");
        assert_eq!(clean_semver_tag(""), "");
    }

    #[test]
    fn test_normalize_semver_tag_valid() {
        let v1 = normalize_semver_tag("v0.1.2").expect("valid semver");
        assert_eq!(v1.major, 0);
        assert_eq!(v1.minor, 1);
        assert_eq!(v1.patch, 2);

        let v2 = normalize_semver_tag("1.2.3-rc.1").expect("valid prerelease");
        assert_eq!(v2.major, 1);
        assert_eq!(v2.minor, 2);
        assert_eq!(v2.patch, 3);
        assert_eq!(v2.pre.as_str(), "rc.1");
    }

    #[test]
    fn test_normalize_semver_tag_invalid() {
        assert!(normalize_semver_tag("invalid_tag").is_err());
        assert!(normalize_semver_tag("").is_err());
        assert!(normalize_semver_tag("v").is_err());
        assert!(normalize_semver_tag("1.0").is_err());
    }

    #[test]
    fn test_is_newer_version_comparisons() {
        // v0.1.2 > 0.1.1
        assert!(is_newer_version("0.1.1", "v0.1.2").unwrap());
        // 0.2.0 > 0.1.9
        assert!(is_newer_version("0.1.9", "0.2.0").unwrap());
        // 1.0.0 > 0.9.9
        assert!(is_newer_version("0.9.9", "v1.0.0").unwrap());

        // Same version is not newer
        assert!(!is_newer_version("0.1.1", "v0.1.1").unwrap());
        assert!(!is_newer_version("0.1.1", "0.1.1").unwrap());

        // Older version is not newer
        assert!(!is_newer_version("0.1.2", "v0.1.1").unwrap());
        assert!(!is_newer_version("1.0.0", "v0.9.9").unwrap());

        // Invalid tags return error
        assert!(is_newer_version("0.1.1", "not_a_version").is_err());
        assert!(is_newer_version("bad_current", "v0.1.2").is_err());
    }

    #[test]
    fn test_parse_release_json_success_with_update() {
        let json = serde_json::json!({
            "tag_name": "v0.1.2",
            "html_url": "https://github.com/Gauthampro7/syncverse/releases/tag/v0.1.2",
            "body": "Bugfixes and performance improvements.",
            "assets": [
                {
                    "name": "syncverse-linux-x86_64.tar.gz",
                    "browser_download_url": "https://github.com/downloads/syncverse-linux.tar.gz"
                },
                {
                    "name": "syncverse-windows-x64.exe",
                    "browser_download_url": "https://github.com/downloads/syncverse-windows.exe"
                }
            ]
        });

        let result = parse_release_json("0.1.1", &json).unwrap();
        assert!(result.is_some());
        let info = result.unwrap();
        assert_eq!(info.current_version, "0.1.1");
        assert_eq!(info.latest_version, "0.1.2");
        assert_eq!(
            info.release_url,
            "https://github.com/Gauthampro7/syncverse/releases/tag/v0.1.2"
        );
        assert!(info.download_url.is_some());
        assert_eq!(
            info.release_notes.as_deref(),
            Some("Bugfixes and performance improvements.")
        );
    }

    #[test]
    fn test_parse_release_json_already_latest() {
        let json = serde_json::json!({
            "tag_name": "v0.1.1",
            "html_url": "https://github.com/Gauthampro7/syncverse/releases/tag/v0.1.1",
            "assets": []
        });

        let result = parse_release_json("0.1.1", &json).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_release_json_older_version() {
        let json = serde_json::json!({
            "tag_name": "v0.1.0",
            "html_url": "https://github.com/Gauthampro7/syncverse/releases/tag/v0.1.0",
            "assets": []
        });

        let result = parse_release_json("0.1.1", &json).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_parse_release_json_missing_tag() {
        let json = serde_json::json!({
            "html_url": "https://github.com/example/release"
        });

        let result = parse_release_json("0.1.1", &json);
        assert!(matches!(result, Err(UpdateError::ParseError(_))));
    }

    #[test]
    fn test_select_asset_for_os() {
        let assets = vec![
            (
                "syncverse-linux-x86_64.tar.gz".to_string(),
                "https://example.com/linux.tar.gz".to_string(),
            ),
            (
                "syncverse-setup.exe".to_string(),
                "https://example.com/windows.exe".to_string(),
            ),
            (
                "syncverse.dmg".to_string(),
                "https://example.com/macos.dmg".to_string(),
            ),
        ];

        assert_eq!(
            select_asset_for_os(&assets, "linux"),
            Some("https://example.com/linux.tar.gz".to_string())
        );
        assert_eq!(
            select_asset_for_os(&assets, "windows"),
            Some("https://example.com/windows.exe".to_string())
        );
        assert_eq!(
            select_asset_for_os(&assets, "macos"),
            Some("https://example.com/macos.dmg".to_string())
        );

        // Unknown OS returns None (never falls back to wrong-OS asset)
        assert_eq!(select_asset_for_os(&assets, "freebsd"), None);

        // Windows-only assets on Linux return None (falls back to release_url)
        let win_only = vec![(
            "syncverse-setup.exe".to_string(),
            "https://github.com/org/repo/releases/download/v1/setup.exe".to_string(),
        )];
        assert_eq!(select_asset_for_os(&win_only, "linux"), None);
        assert_eq!(select_asset_for_os(&win_only, "macos"), None);

        // Empty assets
        assert_eq!(select_asset_for_os(&[], "linux"), None);
    }

    #[test]
    fn test_url_allowlist_and_rejection() {
        assert!(is_allowed_release_url(
            "https://github.com/Gauthampro7/syncverse/releases/tag/v0.10.0"
        ));
        assert!(is_allowed_release_url(
            "https://objects.githubusercontent.com/github-production-release-asset/12345"
        ));
        assert!(is_allowed_release_url("https://github.com:443/org/repo"));

        // Reject insecure HTTP, disallowed hosts, userinfo spoofing, control chars, shell chars
        assert!(!is_allowed_release_url("http://github.com/org/repo"));
        assert!(!is_allowed_release_url("https://evil.com/org/repo"));
        assert!(!is_allowed_release_url("https://github.com.evil.com/org/repo"));
        assert!(!is_allowed_release_url("https://github.com@evil.com/org/repo"));
        assert!(!is_allowed_release_url("https://github.com:8080/org/repo"));
        assert!(!is_allowed_release_url("https://github.com/a\r\nb"));
        assert!(!is_allowed_release_url("javascript:alert(1)"));
        assert!(!is_allowed_release_url("file:///etc/passwd"));
        assert!(!is_allowed_release_url("https://github.com/a\\b"));

        // open_browser_url refuses disallowed URLs
        let err = open_browser_url("https://evil.example/malware.exe").unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);

        // parse_release_json rejects disallowed html_url and filters disallowed assets
        let bad_html = serde_json::json!({
            "tag_name": "v9.9.9",
            "html_url": "https://evil.example/phish",
            "assets": []
        });
        assert!(matches!(
            parse_release_json("0.1.0", &bad_html),
            Err(UpdateError::ParseError(_))
        ));

        let mixed_assets = serde_json::json!({
            "tag_name": "v9.9.9",
            "html_url": "https://github.com/Gauthampro7/syncverse/releases/tag/v9.9.9",
            "assets": [
                {
                    "name": "syncverse-linux-x86_64.tar.gz",
                    "browser_download_url": "https://evil.example/syncverse-linux.tar.gz"
                }
            ]
        });
        let info = parse_release_json("0.1.0", &mixed_assets)
            .expect("valid release")
            .expect("newer");
        assert!(
            info.download_url.is_none(),
            "disallowed asset URL must be filtered out"
        );
    }

    #[test]
    fn test_offline_graceful_handling() {
        // Query an unroutable port on localhost which fails immediately
        let res = check_for_updates_at_endpoint("0.1.1", "http://127.0.0.1:9", 1);
        assert!(res.is_err());
        match res.unwrap_err() {
            UpdateError::NetworkOffline(_) | UpdateError::Timeout(_) => {}
            other => panic!("Expected NetworkOffline or Timeout, got: {:?}", other),
        }
    }

    #[test]
    fn test_check_rate_limit_conditions() {
        // HTTP 429 with reset time
        let err429 = check_rate_limit(429, Some("0"), Some("1730000000"));
        assert_eq!(
            err429,
            Some(UpdateError::RateLimited {
                reset_time: "1730000000".to_string()
            })
        );

        // HTTP 403 with x-ratelimit-remaining = 0
        let err403 = check_rate_limit(403, Some("0"), Some("1730000123"));
        assert_eq!(
            err403,
            Some(UpdateError::RateLimited {
                reset_time: "1730000123".to_string()
            })
        );

        // HTTP 403 with remaining > 0 is standard forbidden, not rate limit
        let not_rate_limit = check_rate_limit(403, Some("10"), Some("1730000123"));
        assert_eq!(not_rate_limit, None);

        // HTTP 404 is not a rate limit
        let not_rate_limit_404 = check_rate_limit(404, None, None);
        assert_eq!(not_rate_limit_404, None);
    }

    #[test]
    fn test_rate_limit_e2e_mock_server() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let addr = listener.local_addr().expect("local addr");

        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let response = "HTTP/1.1 403 Forbidden\r\n\
                                Content-Type: application/json\r\n\
                                x-ratelimit-remaining: 0\r\n\
                                x-ratelimit-reset: 1730000000\r\n\
                                Content-Length: 35\r\n\
                                \r\n\
                                {\"message\":\"API rate limit exceeded\"}";
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let url = format!("http://{}", addr);
        let res = check_for_updates_at_endpoint("0.1.1", &url, 2);
        assert_eq!(
            res,
            Err(UpdateError::RateLimited {
                reset_time: "1730000000".to_string()
            })
        );
    }

    #[test]
    fn test_mock_server_successful_update() {
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let addr = listener.local_addr().expect("local addr");

        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let body = r#"{
                    "tag_name": "v0.2.0",
                    "html_url": "https://github.com/test/repo/releases/v0.2.0",
                    "assets": [
                        {
                            "name": "syncverse-linux.tar.gz",
                            "browser_download_url": "https://github.com/test/download/syncverse-linux.tar.gz"
                        }
                    ]
                }"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\n\
                     Content-Type: application/json\r\n\
                     Content-Length: {}\r\n\
                     \r\n\
                     {}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let url = format!("http://{}", addr);
        let res = check_for_updates_at_endpoint("0.1.1", &url, 2).expect("success");
        assert!(res.is_some());
        let info = res.unwrap();
        assert_eq!(info.latest_version, "0.2.0");
        assert_eq!(info.release_url, "https://github.com/test/repo/releases/v0.2.0");
    }
}
