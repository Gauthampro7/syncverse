//! Deterministic 10,000+ iteration adversarial fuzz hardening suite for `syncverse-sync`.
//!
//! Exercises:
//! - [`WirePacket::from_bytes`] across mutated valid packets of all opcodes, truncations,
//!   oversized length prefixes, and pure random byte streams.
//! - [`RelayFrame::decode`] / [`RelayFrame::decode_slice`] (`SVREL1`).
//! - [`RoomInvite::decode`] with adversarial `syncverse://` URLs, percent-escapes, ports, and
//!   relay parameters.
//! - [`RoomCryptoSession::decrypt`] with corrupted tags, mutated ciphertexts, wrong nonces,
//!   wrong AAD, empty buffers, and oversized slices (asserting malformed tags ALWAYS fail).
//! - [`Rfc5905Filter`] and [`PllSpeedController`] with extreme, zero, negative, NaN, and
//!   infinite inputs (asserting finite rates strictly within `[0.96, 1.04]`).

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::time::Instant;

use syncverse_sync::{
    PeerControlAction, PllSpeedController, ProbeSample, RelayFrame, Rfc5905Filter,
    RoomCryptoSession, RoomInvite, WirePacket, RELAY_MAGIC,
};
use syncverse_sync::wire::{ByeReason, HelloStatus};

/// Deterministic 64-bit XorShift PRNG for 100% reproducible CI fuzzing.
struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    fn next_usize(&mut self, max_exclusive: usize) -> usize {
        if max_exclusive == 0 {
            return 0;
        }
        (self.next_u64() as usize) % max_exclusive
    }

    fn fill_bytes(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let v = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
    }

    fn mutate_in_place(&mut self, buf: &mut Vec<u8>) {
        let strategy = self.next_usize(6);
        match strategy {
            0 => {
                // Bit-flip 1..=4 random bits
                if !buf.is_empty() {
                    let flips = 1 + self.next_usize(4);
                    for _ in 0..flips {
                        let idx = self.next_usize(buf.len());
                        let bit = 1u8 << self.next_usize(8);
                        buf[idx] ^= bit;
                    }
                }
            }
            1 => {
                // Truncate to random prefix
                if !buf.is_empty() {
                    let new_len = self.next_usize(buf.len());
                    buf.truncate(new_len);
                }
            }
            2 => {
                // Overwrite a 2-byte or 4-byte length field with extreme values
                if buf.len() >= 4 {
                    let idx = self.next_usize(buf.len() - 3);
                    let extreme: [u8; 4] = match self.next_usize(4) {
                        0 => [0xFF, 0xFF, 0xFF, 0xFF],
                        1 => [0x7F, 0xFF, 0xFF, 0xFF],
                        2 => [0x00, 0x00, 0x00, 0x00],
                        _ => [0x80, 0x00, 0x00, 0x01],
                    };
                    buf[idx..idx + 4].copy_from_slice(&extreme);
                }
            }
            3 => {
                // Append random trailing bytes
                let extra = 1 + self.next_usize(64);
                let start = buf.len();
                buf.resize(start + extra, 0);
                self.fill_bytes(&mut buf[start..]);
            }
            4 => {
                // Splice / delete middle slice
                if buf.len() > 2 {
                    let a = self.next_usize(buf.len() - 1);
                    let b = a + 1 + self.next_usize(buf.len() - a - 1);
                    buf.drain(a..b);
                }
            }
            _ => {
                // Random byte overwrite
                if !buf.is_empty() {
                    let idx = self.next_usize(buf.len());
                    buf[idx] = (self.next_u64() & 0xFF) as u8;
                }
            }
        }
    }
}

fn build_seed_wire_packets() -> Vec<Vec<u8>> {
    vec![
        WirePacket::ntp_request(1, 1_000_000).to_bytes(),
        WirePacket::ntp_response(1, 1_000_000, 2_000_000, 2_001_000).to_bytes(),
        WirePacket::room_state(1, 5_000, 65_536, 10_000_000, false).to_bytes(),
        WirePacket::room_state_with_lock(2, 5_000, 81_920, 10_000_000, true, true).to_bytes(),
        WirePacket::barrier_prepare(7, 12_000_000, 500, false).to_bytes(),
        WirePacket::barrier_ready(7, 42, 480).to_bytes(),
        WirePacket::seek_command(9, 123_456).to_bytes(),
        WirePacket::chat_message(1, 1_700_000_000_000, 42_000, b"hello world".to_vec()).to_bytes(),
        WirePacket::peer_status(1, true, true, 3_600_000, 1024, "alice", "movie.mkv").to_bytes(),
        WirePacket::reaction(1, 10_000, "🔥", "alice").to_bytes(),
        WirePacket::peer_control(1, 99, PeerControlAction::Seek, 42_000, 1.0).to_bytes(),
        WirePacket::hello(1234, 7, "bob").to_bytes(),
        WirePacket::hello_ack(1234, HelloStatus::Accepted, 2, 1).to_bytes(),
        WirePacket::bye(ByeReason::Leave, 2).to_bytes(),
        WirePacket::heartbeat(55, false).to_bytes(),
    ]
}

#[test]
fn fuzz_wire_packet_decode_4000_iterations() {
    let start = Instant::now();
    let mut rng = XorShift64::new(0x51C0_F001_DEAD_BEEF);
    let seeds = build_seed_wire_packets();

    // 1. Mutated valid packets across all opcodes (2,500 iterations)
    for i in 0..2_500usize {
        let mut buf = seeds[i % seeds.len()].clone();
        let rounds = 1 + rng.next_usize(3);
        for _ in 0..rounds {
            rng.mutate_in_place(&mut buf);
        }
        let _ = WirePacket::from_bytes(&buf);
    }

    // 2. Pure random & boundary-length packets (1,500 iterations)
    let mut scratch = Vec::with_capacity(512);
    for i in 0..1_500usize {
        let len = if i < 64 {
            i
        } else {
            rng.next_usize(512)
        };
        scratch.resize(len, 0);
        rng.fill_bytes(&mut scratch);
        // Occasionally stamp valid magic prefix so parser reaches payload deserializers
        if len >= 4 && (i & 1) == 0 {
            scratch[0..4].copy_from_slice(&seeds[0][0..4]);
        }
        let _ = WirePacket::from_bytes(&scratch);
    }

    assert!(
        start.elapsed().as_secs_f64() < 15.0,
        "wire fuzz loop must stay bounded"
    );
}

#[test]
fn fuzz_relay_frame_decode_2500_iterations() {
    let mut rng = XorShift64::new(0x52E1_A700_CAFE_BABE);
    let valid_reg = RelayFrame::new_register([0xAB; 16]).encode();
    let valid_data = RelayFrame::new_data([0xCD; 16], vec![0x42; 64]).encode();

    for i in 0..2_500usize {
        let mut buf = if i % 3 == 0 {
            valid_reg.clone()
        } else if i % 3 == 1 {
            valid_data.clone()
        } else {
            let len = rng.next_usize(256);
            let mut v = vec![0u8; len];
            rng.fill_bytes(&mut v);
            if len >= RELAY_MAGIC.len() && (i & 1) == 0 {
                v[..RELAY_MAGIC.len()].copy_from_slice(RELAY_MAGIC);
            }
            v
        };

        rng.mutate_in_place(&mut buf);
        let res_owned = RelayFrame::decode(&buf);
        let res_slice = RelayFrame::decode_slice(&buf);
        assert_eq!(
            res_owned.is_ok(),
            res_slice.is_ok(),
            "RelayFrame::decode and decode_slice must agree on validity"
        );
    }
}

#[test]
fn fuzz_room_invite_decode_2000_iterations() {
    let mut rng = XorShift64::new(0x1471_7E00_1234_5678);
    let base_invite = RoomInvite::new(
        "127.0.0.1",
        7777,
        "movie-night",
        Some("secret!".into()),
    )
    .with_relay(Some("relay.example.com:7778".into()))
    .encode();

    let adversarial_corpus = [
        "",
        "syncverse://",
        "syncverse:///",
        "syncverse://[::1]:7777/room?p=%ZZ&r=%",
        "syncverse://host:999999999999/room?p=a&r=b",
        "syncverse://host:-1/room?p=%00%0a%0d",
        "syncverse://host:0/\0\n\r",
        "http://not-syncverse/room",
        "syncverse://user:pass@host:7777/room#frag",
        "syncverse://host:7777/%E2%9C%93?relay=1.2.3.4:7778&p=pw",
    ];
    for sample in adversarial_corpus {
        let _ = RoomInvite::decode(sample);
    }

    const ALPHABET: &[u8] =
        b"syncverse://0123456789abcdef.:[]/?=&%+-_@\0\r\n\t!#$^*()~{}|\\\"'<>";

    for i in 0..2_000usize {
        if i % 2 == 0 {
            let mut bytes = base_invite.as_bytes().to_vec();
            rng.mutate_in_place(&mut bytes);
            let s = String::from_utf8_lossy(&bytes);
            let _ = RoomInvite::decode(&s);
        } else {
            let len = rng.next_usize(180);
            let mut s = String::with_capacity(len + 16);
            if (i & 3) != 0 {
                s.push_str("syncverse://");
            }
            for _ in 0..len {
                let ch = ALPHABET[rng.next_usize(ALPHABET.len())] as char;
                s.push(ch);
            }
            let _ = RoomInvite::decode(&s);
        }
    }
}

#[test]
fn fuzz_room_crypto_aead_tamper_1500_iterations() {
    let mut rng = XorShift64::new(0xAEAD_C0DE_9876_5432);
    let crypto = RoomCryptoSession::from_password("fuzz-room", "fuzz-passphrase")
        .expect("crypto session init");
    let aad = b"SVSYNC1-aad";
    let plaintext = b"deterministic adversarial plaintext payload for AEAD verification";

    let (valid_nonce, valid_ct) = crypto.encrypt(plaintext, aad).expect("encrypt must succeed");
    assert_eq!(
        crypto.decrypt(valid_nonce, &valid_ct, aad).expect("valid decrypt"),
        plaintext
    );

    // 1. Single/multi-bit tag or ciphertext corruption MUST ALWAYS fail decryption
    for _ in 0..800 {
        let mut tampered = valid_ct.clone();
        let idx = rng.next_usize(tampered.len());
        let bit = 1u8 << rng.next_usize(8);
        tampered[idx] ^= bit;
        assert!(
            crypto.decrypt(valid_nonce, &tampered, aad).is_err(),
            "corrupted ciphertext/tag must NEVER decrypt"
        );
    }

    // 2. Wrong nonce or wrong AAD MUST ALWAYS fail decryption
    for _ in 0..300 {
        let bad_nonce = valid_nonce ^ (1u64 << rng.next_usize(64));
        assert!(
            crypto.decrypt(bad_nonce, &valid_ct, aad).is_err(),
            "wrong nonce must NEVER decrypt"
        );
        let mut bad_aad = aad.to_vec();
        bad_aad[0] ^= 0x01;
        assert!(
            crypto.decrypt(valid_nonce, &valid_ct, &bad_aad).is_err(),
            "wrong AAD must NEVER decrypt"
        );
    }

    // 3. Empty, truncated, and oversized random slices MUST NEVER panic or decrypt
    let mut buf = Vec::new();
    for i in 0..400usize {
        let len = if i == 0 {
            0
        } else if i < 32 {
            i
        } else {
            rng.next_usize(2048)
        };
        buf.resize(len, 0);
        rng.fill_bytes(&mut buf);
        let nonce = rng.next_u64();
        assert!(
            crypto.decrypt(nonce, &buf, aad).is_err(),
            "random forged ciphertext must NEVER decrypt"
        );
    }
}

#[test]
fn fuzz_ntp_filter_and_pll_invariants_2500_iterations() {
    let mut rng = XorShift64::new(0x4790_9110_FACE_FEED);
    let mut ntp = Rfc5905Filter::new(8, 5_000_000.0);
    let mut pll = PllSpeedController::new();

    let weird_dts = [
        0.0,
        -0.0,
        -1.0,
        -1e9,
        1e-9,
        0.1,
        10.0,
        1e9,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::MIN_POSITIVE,
    ];

    for i in 0..2_500usize {
        // Fuzz NTP filter with extreme & random u64 timestamps (including inverted/overflowing)
        let t1 = rng.next_u64();
        let t2 = rng.next_u64();
        let t3 = rng.next_u64();
        let t4 = rng.next_u64();
        let sample = ProbeSample::new(t1, t2, t3, t4);
        let _ = ntp.process_sample(sample);
        if let Some(offset) = ntp.get_filtered_offset() {
            assert!(offset.is_finite(), "NTP filtered offset must stay finite");
        }
        assert!(
            ntp.get_effective_dispersion().is_finite(),
            "NTP effective dispersion must stay finite"
        );

        // Fuzz PLL controller with extreme target/actual PTS and weird dt values
        let target_pts = match i % 5 {
            0 => 0,
            1 => u64::MAX,
            2 => u64::MAX - 10,
            _ => rng.next_u64(),
        };
        let actual_pts = match i % 7 {
            0 => 0,
            1 => u64::MAX,
            _ => rng.next_u64(),
        };
        let dt = weird_dts[i % weird_dts.len()];
        let correction = pll.update(target_pts, actual_pts, dt);

        assert!(
            correction.speed_multiplier.is_finite(),
            "PLL speed_multiplier must ALWAYS be finite (got {} for dt={})",
            correction.speed_multiplier,
            dt
        );
        assert!(
            (0.96..=1.04).contains(&correction.speed_multiplier),
            "PLL speed_multiplier {} escaped [0.96, 1.04] bounds (target={}, actual={}, dt={})",
            correction.speed_multiplier,
            target_pts,
            actual_pts,
            dt
        );
        assert!(
            pll.integral().is_finite(),
            "PLL integrator must ALWAYS stay finite"
        );
    }
}
