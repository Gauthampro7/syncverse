//! ChaCha20-Poly1305 authenticated encryption and room key derivation for Watch-Party 2.0.
//!
//! Provides end-to-end cryptographic confidentiality, tamper-proof message integrity,
//! PBKDF2-HMAC-SHA256 key stretching, and 64-packet sliding-window anti-replay protection
//! across public WAN links using RFC 8439 ChaCha20-Poly1305 AEAD.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::digest::{digest, SHA256};
use ring::pbkdf2;

use crate::error::{CryptoError, CryptoErrorKind, SyncError};

/// Tag length in bytes for Poly1305 authentication (16 bytes).
pub const AEAD_TAG_LEN: usize = 16;

/// Nonce length in bytes for ChaCha20-Poly1305 (12 bytes: 4 bytes salt + 8 bytes counter).
pub const AEAD_NONCE_LEN: usize = 12;

/// Number of PBKDF2-HMAC-SHA256 iterations used for room password key stretching.
pub const PBKDF2_ITERATIONS: u32 = 100_000;

/// Width of the per-sender sliding anti-replay window in packets.
pub const REPLAY_WINDOW_SIZE: u32 = 64;

/// Maximum number of distinct authenticated sender epochs tracked in the replay table.
const MAX_TRACKED_EPOCHS: usize = 256;

/// Returns 8 random bytes from the OS CSPRNG, failing closed if the CSPRNG is unavailable.
pub fn random_u64() -> Result<u64, CryptoError> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 8];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| CryptoErrorKind::CsprngFailed)?;
    Ok(u64::from_le_bytes(bytes))
}

/// Returns a random `u32` from the OS CSPRNG (join nonces, host epochs, sender epochs).
pub(crate) fn random_u32() -> Result<u32, CryptoError> {
    Ok((random_u64()? >> 16) as u32)
}

/// 64-packet sliding-window replay detector for a single sender sequence space.
#[derive(Debug, Clone, Copy)]
struct ReplayWindow {
    max_seq: u32,
    bitmap: u64,
    initialized: bool,
    last_access: u64,
}

impl ReplayWindow {
    const fn new() -> Self {
        Self {
            max_seq: 0,
            bitmap: 0,
            initialized: false,
            last_access: 0,
        }
    }

    /// Returns `true` if `seq` is fresh (not yet seen and within the 64-packet window).
    fn is_fresh(&self, seq: u32) -> bool {
        if !self.initialized {
            return true;
        }
        if seq > self.max_seq {
            return true;
        }
        let diff = self.max_seq - seq;
        if diff >= REPLAY_WINDOW_SIZE {
            return false;
        }
        (self.bitmap & (1u64 << diff)) == 0
    }

    /// Marks `seq` as seen after AEAD authentication succeeds.
    /// Returns `false` if `seq` was already seen or fell outside the window.
    fn record(&mut self, seq: u32, access_tick: u64) -> bool {
        if !self.initialized {
            self.initialized = true;
            self.max_seq = seq;
            self.bitmap = 1;
            self.last_access = access_tick;
            return true;
        }
        if seq > self.max_seq {
            let diff = seq - self.max_seq;
            if diff >= REPLAY_WINDOW_SIZE {
                self.bitmap = 1;
            } else {
                self.bitmap = (self.bitmap << diff) | 1;
            }
            self.max_seq = seq;
            self.last_access = access_tick;
            true
        } else {
            let diff = self.max_seq - seq;
            if diff >= REPLAY_WINDOW_SIZE {
                return false;
            }
            let mask = 1u64 << diff;
            if (self.bitmap & mask) != 0 {
                return false;
            }
            self.bitmap |= mask;
            self.last_access = access_tick;
            true
        }
    }
}

/// Bounded per-sender-epoch replay tracking table with deterministic LRU eviction.
#[derive(Debug, Default)]
struct ReplayTable {
    windows: HashMap<u32, ReplayWindow>,
    access_tick: u64,
}

/// Cryptographic session managing ChaCha20-Poly1305 AEAD sealing, opening, and anti-replay
/// protection for a watch-party room.
pub struct RoomCryptoSession {
    sealing_key: LessSafeKey,
    salt: [u8; 4],
    packet_counter: AtomicU64,
    /// Per-sender-epoch (`counter >> 32`) 64-packet sliding anti-replay windows.
    replay_windows: Mutex<ReplayTable>,
}

impl RoomCryptoSession {
    /// Derives a 256-bit symmetric AEAD key from a room identifier and password.
    ///
    /// Uses PBKDF2-HMAC-SHA256 key stretching ([`PBKDF2_ITERATIONS`] rounds) with a
    /// domain-separated room salt: `salt = "Syncverse-WatchParty-v2:" || room_name`.
    pub fn from_password(room_name: &str, password: &str) -> Result<Self, SyncError> {
        let mut pbkdf2_salt = Vec::with_capacity(24 + room_name.len());
        pbkdf2_salt.extend_from_slice(b"Syncverse-WatchParty-v2:");
        pbkdf2_salt.extend_from_slice(room_name.as_bytes());

        let iterations = NonZeroU32::new(PBKDF2_ITERATIONS)
            .ok_or(SyncError::Crypto(CryptoErrorKind::KeyCreationFailed))?;
        let mut key_bytes = [0u8; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            iterations,
            &pbkdf2_salt,
            password.as_bytes(),
            &mut key_bytes,
        );

        let unbound_key = UnboundKey::new(&CHACHA20_POLY1305, &key_bytes)
            .map_err(|_| SyncError::Crypto(CryptoErrorKind::KeyCreationFailed))?;

        // Generate 4-byte session salt from derived key hash prefix
        let salt_digest = digest(&SHA256, &key_bytes);
        let mut salt = [0u8; 4];
        salt.copy_from_slice(&salt_digest.as_ref()[..4]);

        // Use a random 32-bit sender epoch in the upper half and start the low 32-bit sequence
        // counter at 1. This guarantees unique nonces across host and all clients sharing the
        // room key while enabling per-sender 64-packet sliding-window anti-replay tracking.
        let sender_epoch = random_u32()?;
        let initial_counter = ((sender_epoch as u64) << 32) | 1;

        Ok(Self {
            sealing_key: LessSafeKey::new(unbound_key),
            salt,
            packet_counter: AtomicU64::new(initial_counter),
            replay_windows: Mutex::new(ReplayTable::default()),
        })
    }

    /// Creates a 12-byte nonce from the session salt and counter.
    #[inline]
    fn make_nonce(&self, counter: u64) -> [u8; AEAD_NONCE_LEN] {
        let mut nonce = [0u8; AEAD_NONCE_LEN];
        nonce[..4].copy_from_slice(&self.salt);
        nonce[4..].copy_from_slice(&counter.to_le_bytes());
        nonce
    }

    /// Encrypts and authenticates a plaintext payload in-place using ChaCha20-Poly1305.
    ///
    /// Appends the 16-byte Poly1305 authentication tag and returns `(counter, ciphertext_with_tag)`.
    pub fn encrypt(&self, plaintext: &[u8], aad: &[u8]) -> Result<(u64, Vec<u8>), SyncError> {
        let mut in_out = Vec::with_capacity(plaintext.len() + AEAD_TAG_LEN);
        let counter = self.encrypt_into(plaintext, aad, &mut in_out)?;
        Ok((counter, in_out))
    }

    /// Encrypts and authenticates `plaintext` into caller-provided `scratch`, clearing it first
    /// so repeated calls perform zero heap allocations once `scratch` is sized.
    ///
    /// Returns the monotonic nonce `counter` used for sealing; the ciphertext plus 16-byte
    /// Poly1305 tag reside in `scratch[..plaintext.len() + AEAD_TAG_LEN]`.
    pub fn encrypt_into(
        &self,
        plaintext: &[u8],
        aad: &[u8],
        scratch: &mut Vec<u8>,
    ) -> Result<u64, SyncError> {
        let counter = self.packet_counter.fetch_add(1, Ordering::Relaxed);
        let nonce_bytes = self.make_nonce(counter);
        let nonce = Nonce::try_assume_unique_for_key(&nonce_bytes)
            .map_err(|_| SyncError::Crypto(CryptoErrorKind::NonceUniquenessFailed))?;

        scratch.clear();
        scratch.reserve(plaintext.len() + AEAD_TAG_LEN);
        scratch.extend_from_slice(plaintext);
        self.sealing_key
            .seal_in_place_append_tag(nonce, Aad::from(aad), scratch)
            .map_err(|_| SyncError::Crypto(CryptoErrorKind::EncryptionFailed))?;

        Ok(counter)
    }

    /// Decrypts and authenticates a ciphertext buffer using the provided nonce counter and AAD.
    ///
    /// Enforces a 64-packet sliding-window anti-replay check per sender epoch and verifies the
    /// Poly1305 authentication tag in constant time. The replay window is only advanced after
    /// authentication succeeds so forged datagrams cannot poison the window.
    pub fn decrypt(
        &self,
        counter: u64,
        ciphertext_and_tag: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, SyncError> {
        let mut scratch = Vec::with_capacity(ciphertext_and_tag.len());
        let plain_len = self.decrypt_into(counter, ciphertext_and_tag, aad, &mut scratch)?;
        scratch.truncate(plain_len);
        Ok(scratch)
    }

    /// Decrypts and authenticates `ciphertext_and_tag` using caller-provided `scratch`,
    /// performing zero heap allocations on reuse once `scratch` has sufficient capacity.
    ///
    /// On success, returns the plaintext length `n` stored in `scratch[..n]`.
    pub fn decrypt_into(
        &self,
        counter: u64,
        ciphertext_and_tag: &[u8],
        aad: &[u8],
        scratch: &mut Vec<u8>,
    ) -> Result<usize, SyncError> {
        if ciphertext_and_tag.len() < AEAD_TAG_LEN {
            return Err(SyncError::Crypto(CryptoErrorKind::CiphertextTooShort));
        }

        let epoch = (counter >> 32) as u32;
        let seq = counter as u32;

        // Fast pre-check against replay window before paying decryption cost
        {
            let guard = self
                .replay_windows
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(win) = guard.windows.get(&epoch) {
                if !win.is_fresh(seq) {
                    return Err(SyncError::Crypto(CryptoErrorKind::ReplayDetected));
                }
            }
        }

        let nonce_bytes = self.make_nonce(counter);
        let nonce = Nonce::try_assume_unique_for_key(&nonce_bytes)
            .map_err(|_| SyncError::Crypto(CryptoErrorKind::NonceUniquenessFailed))?;

        scratch.clear();
        scratch.extend_from_slice(ciphertext_and_tag);
        let decrypted_len = self
            .sealing_key
            .open_in_place(nonce, Aad::from(aad), scratch)
            .map_err(|_| SyncError::Crypto(CryptoErrorKind::AuthenticationFailed))?
            .len();

        // Commit counter to replay window only after AEAD verification succeeded
        {
            let mut table = self
                .replay_windows
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !table.windows.contains_key(&epoch) && table.windows.len() >= MAX_TRACKED_EPOCHS {
                // Evict the least-recently-used epoch deterministically (oldest last_access,
                // tie-broken by lowest epoch) so active senders are never evicted by churn.
                if let Some(evict_key) = table
                    .windows
                    .iter()
                    .min_by_key(|(&ep, win)| (win.last_access, ep))
                    .map(|(&ep, _)| ep)
                {
                    table.windows.remove(&evict_key);
                }
            }
            table.access_tick = table.access_tick.saturating_add(1);
            let tick = table.access_tick;
            let win = table
                .windows
                .entry(epoch)
                .or_insert_with(ReplayWindow::new);
            if !win.record(seq, tick) {
                return Err(SyncError::Crypto(CryptoErrorKind::ReplayDetected));
            }
        }

        scratch.truncate(decrypted_len);
        Ok(decrypted_len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crypto_round_trip() {
        let session = RoomCryptoSession::from_password("anime-night", "secret123").unwrap();
        let plaintext = b"Hello, synchronized watch party!";
        let aad = b"HEADER_AAD";

        let (counter, ciphertext) = session.encrypt(plaintext, aad).unwrap();
        assert_ne!(plaintext.as_slice(), ciphertext.as_slice());
        assert_eq!(ciphertext.len(), plaintext.len() + AEAD_TAG_LEN);

        let decrypted = session.decrypt(counter, &ciphertext, aad).unwrap();
        assert_eq!(plaintext.as_slice(), decrypted.as_slice());
    }

    #[test]
    fn test_crypto_wrong_password_fails() {
        let session1 = RoomCryptoSession::from_password("anime-night", "correct_password").unwrap();
        let session2 = RoomCryptoSession::from_password("anime-night", "wrong_password").unwrap();

        let plaintext = b"Confidential playback state";
        let aad = b"AAD";

        let (counter, ciphertext) = session1.encrypt(plaintext, aad).unwrap();
        let decrypt_res = session2.decrypt(counter, &ciphertext, aad);
        assert!(
            decrypt_res.is_err(),
            "Decryption with wrong password must fail authentication"
        );
    }

    #[test]
    fn test_crypto_tampered_ciphertext_fails() {
        let session = RoomCryptoSession::from_password("room", "pass").unwrap();
        let plaintext = b"Unmodified message";
        let aad = b"AAD";

        let (counter, mut ciphertext) = session.encrypt(plaintext, aad).unwrap();
        // Flip a bit in the ciphertext
        ciphertext[0] ^= 0x01;

        let res = session.decrypt(counter, &ciphertext, aad);
        assert!(
            res.is_err(),
            "Tampered ciphertext must fail Poly1305 authentication"
        );
    }

    #[test]
    fn test_crypto_anti_replay_sliding_window() {
        let sender = RoomCryptoSession::from_password("replay-room", "pw").unwrap();
        let receiver = RoomCryptoSession::from_password("replay-room", "pw").unwrap();
        let aad = b"AAD";

        // Generate 70 sequential packets
        let mut packets = Vec::new();
        for i in 0..70u32 {
            let msg = format!("pkt-{}", i);
            let (ctr, ct) = sender.encrypt(msg.as_bytes(), aad).unwrap();
            packets.push((ctr, ct, msg));
        }

        // Receive packet 0 -> OK
        assert_eq!(
            receiver.decrypt(packets[0].0, &packets[0].1, aad).unwrap(),
            packets[0].2.as_bytes()
        );
        // Replay packet 0 -> ReplayDetected
        assert_eq!(
            receiver.decrypt(packets[0].0, &packets[0].1, aad),
            Err(SyncError::Crypto(CryptoErrorKind::ReplayDetected))
        );

        // Receive packet 69 (advances window head to 69; window covers [6..=69])
        assert_eq!(
            receiver.decrypt(packets[69].0, &packets[69].1, aad).unwrap(),
            packets[69].2.as_bytes()
        );

        // Out-of-order packet 10 is within 64-packet window -> OK
        assert_eq!(
            receiver.decrypt(packets[10].0, &packets[10].1, aad).unwrap(),
            packets[10].2.as_bytes()
        );
        // Replaying packet 10 -> ReplayDetected
        assert_eq!(
            receiver.decrypt(packets[10].0, &packets[10].1, aad),
            Err(SyncError::Crypto(CryptoErrorKind::ReplayDetected))
        );

        // Packet 5 is 64 behind 69 (outside window) -> ReplayDetected
        assert_eq!(
            receiver.decrypt(packets[5].0, &packets[5].1, aad),
            Err(SyncError::Crypto(CryptoErrorKind::ReplayDetected))
        );
    }

    #[test]
    fn test_forged_packet_does_not_poison_replay_window() {
        let sender = RoomCryptoSession::from_password("forge-room", "pw").unwrap();
        let receiver = RoomCryptoSession::from_password("forge-room", "pw").unwrap();
        let aad = b"AAD";

        let (ctr, valid_ct) = sender.encrypt(b"hello", aad).unwrap();
        let mut forged = valid_ct.clone();
        forged[0] ^= 0xFF;

        // Forged packet with same counter fails authentication
        assert_eq!(
            receiver.decrypt(ctr, &forged, aad),
            Err(SyncError::Crypto(CryptoErrorKind::AuthenticationFailed))
        );
        // Legitimate packet with that counter must still succeed
        assert_eq!(receiver.decrypt(ctr, &valid_ct, aad).unwrap(), b"hello");
    }

    #[test]
    fn test_pbkdf2_iterations_and_csprng_random_u64() {
        assert_eq!(PBKDF2_ITERATIONS, 100_000);
        let a = random_u64().expect("CSPRNG must succeed on host OS");
        let b = random_u64().expect("CSPRNG must succeed on host OS");
        assert_ne!(a, b, "consecutive CSPRNG draws must differ");
    }

    #[test]
    fn test_replay_table_lru_evicts_oldest_epoch_preserving_active_senders() {
        let sender = RoomCryptoSession::from_password("lru-room", "pw").unwrap();
        let receiver = RoomCryptoSession::from_password("lru-room", "pw").unwrap();
        let aad = b"SPNT\x01\x01";

        // Active sender epoch 1 transmits packet 1.
        sender
            .packet_counter
            .store((1u64 << 32) | 1, Ordering::Relaxed);
        let (active_ctr0, active_ct0) = sender.encrypt(b"active-0", aad).unwrap();
        assert_eq!(
            receiver.decrypt(active_ctr0, &active_ct0, aad).unwrap(),
            b"active-0"
        );

        // Epoch 2 is recorded immediately after and never refreshed (becomes oldest LRU victim).
        sender
            .packet_counter
            .store((2u64 << 32) | 1, Ordering::Relaxed);
        let (stale_ctr, stale_ct) = sender.encrypt(b"stale", aad).unwrap();
        assert_eq!(
            receiver.decrypt(stale_ctr, &stale_ct, aad).unwrap(),
            b"stale"
        );

        // Fill > MAX_TRACKED_EPOCHS (256) distinct epochs while refreshing epoch 1 midway.
        for ep in 3u64..=(MAX_TRACKED_EPOCHS as u64 + 10) {
            sender
                .packet_counter
                .store((ep << 32) | 1, Ordering::Relaxed);
            let (ctr, ct) = sender.encrypt(b"churn", aad).unwrap();
            assert_eq!(receiver.decrypt(ctr, &ct, aad).unwrap(), b"churn");
            if ep == 150 {
                sender
                    .packet_counter
                    .store((1u64 << 32) | 2, Ordering::Relaxed);
                let (c1, ct1) = sender.encrypt(b"active-1", aad).unwrap();
                assert_eq!(receiver.decrypt(c1, &ct1, aad).unwrap(), b"active-1");
            }
        }

        // Table size remains strictly bounded at MAX_TRACKED_EPOCHS.
        assert_eq!(
            receiver.replay_windows.lock().unwrap().windows.len(),
            MAX_TRACKED_EPOCHS
        );
        // Active epoch 1 was refreshed and MUST still detect replay of its earlier packet.
        assert_eq!(
            receiver.decrypt(active_ctr0, &active_ct0, aad),
            Err(SyncError::Crypto(CryptoErrorKind::ReplayDetected))
        );
        // Oldest untouched epoch 2 was evicted deterministically by LRU.
        assert!(!receiver.replay_windows.lock().unwrap().windows.contains_key(&2));
    }
}
