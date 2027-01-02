//! Zero-dependency pure-Rust microbenchmark harness for `syncverse-sync`.
//!
//! Measures:
//! - [`WirePacket::to_bytes`] / [`WirePacket::from_bytes`] round-trip throughput
//! - [`RoomCryptoSession::encrypt`] / [`RoomCryptoSession::decrypt`] AEAD seal/open throughput
//! - [`RelayFrame::encode`] / [`RelayFrame::decode`] (`SVREL1`) framing throughput
//! - [`Rfc5905Filter::process_sample`] NTP sample filtering throughput
//! - [`PllSpeedController::update`] discrete PI PLL step throughput

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::hint::black_box;
use std::time::Instant;

use syncverse_sync::{
    PllSpeedController, ProbeSample, RelayFrame, Rfc5905Filter, RoomCryptoSession, WirePacket,
    room_token_from_room,
};

const WIRE_ITERS: u64 = 200_000;
const CRYPTO_ITERS: u64 = 100_000;
const RELAY_ITERS: u64 = 300_000;
const NTP_ITERS: u64 = 500_000;
const PLL_ITERS: u64 = 1_000_000;

fn bench_wire_packet_roundtrip() {
    let pkt = WirePacket::room_state(42, 12_345_678, 65_536, 98_765_432_100, false);

    // Warmup
    for _ in 0..2_000 {
        let bytes = pkt.to_bytes();
        let decoded = WirePacket::from_bytes(black_box(&bytes)).expect("valid wire packet");
        black_box(decoded);
    }

    let start = Instant::now();
    for _ in 0..WIRE_ITERS {
        let bytes = pkt.to_bytes();
        let decoded = WirePacket::from_bytes(black_box(&bytes)).expect("valid wire packet");
        black_box(decoded);
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / WIRE_ITERS as f64;
    let mops = WIRE_ITERS as f64 / elapsed.as_secs_f64() / 1_000_000.0;

    println!(
        "WirePacket encode+decode       : {:>8.2} ns/op | {:>8.2} Mops/s ({} iters, {:?})",
        ns_per_op, mops, WIRE_ITERS, elapsed
    );
}

fn bench_room_crypto_aead() {
    let crypto = RoomCryptoSession::from_password("bench-room", "correct-horse-battery-staple")
        .expect("room crypto derivation must succeed");
    let plaintext = [0x5Au8; 128];
    let aad = b"SVSYNC1-bench-header";

    // Warmup
    for _ in 0..1_000 {
        let (nonce, ct) = crypto
            .encrypt(black_box(&plaintext), black_box(aad))
            .expect("encrypt must succeed");
        let pt = crypto
            .decrypt(nonce, black_box(&ct), black_box(aad))
            .expect("decrypt must succeed");
        black_box(pt);
    }

    let start = Instant::now();
    for _ in 0..CRYPTO_ITERS {
        let (nonce, ct) = crypto
            .encrypt(black_box(&plaintext), black_box(aad))
            .expect("encrypt must succeed");
        let pt = crypto
            .decrypt(nonce, black_box(&ct), black_box(aad))
            .expect("decrypt must succeed");
        black_box(pt);
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / CRYPTO_ITERS as f64;
    let kops = CRYPTO_ITERS as f64 / elapsed.as_secs_f64() / 1_000.0;

    println!(
        "RoomCryptoSession seal+open    : {:>8.2} ns/op | {:>8.2} Kops/s ({} iters, {:?})",
        ns_per_op, kops, CRYPTO_ITERS, elapsed
    );
}

fn bench_room_crypto_aead_zero_alloc() {
    let crypto = RoomCryptoSession::from_password("bench-room", "correct-horse-battery-staple")
        .expect("room crypto derivation must succeed");
    let plaintext = [0x5Au8; 128];
    let aad = b"SVSYNC1-bench-header";
    let mut ct_scratch = Vec::with_capacity(256);
    let mut pt_scratch = Vec::with_capacity(256);

    // Warmup
    for _ in 0..1_000 {
        let nonce = crypto
            .encrypt_into(black_box(&plaintext), black_box(aad), &mut ct_scratch)
            .expect("encrypt_into must succeed");
        let len = crypto
            .decrypt_into(nonce, black_box(&ct_scratch), black_box(aad), &mut pt_scratch)
            .expect("decrypt_into must succeed");
        black_box(&pt_scratch[..len]);
    }

    let start = Instant::now();
    for _ in 0..CRYPTO_ITERS {
        let nonce = crypto
            .encrypt_into(black_box(&plaintext), black_box(aad), &mut ct_scratch)
            .expect("encrypt_into must succeed");
        let len = crypto
            .decrypt_into(nonce, black_box(&ct_scratch), black_box(aad), &mut pt_scratch)
            .expect("decrypt_into must succeed");
        black_box(&pt_scratch[..len]);
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / CRYPTO_ITERS as f64;
    let kops = CRYPTO_ITERS as f64 / elapsed.as_secs_f64() / 1_000.0;

    println!(
        "RoomCryptoSession 0-alloc      : {:>8.2} ns/op | {:>8.2} Kops/s ({} iters, {:?})",
        ns_per_op, kops, CRYPTO_ITERS, elapsed
    );
}

fn bench_relay_frame_roundtrip() {
    let token = room_token_from_room("bench-relay-room");
    let frame = RelayFrame::new_data(token, vec![0xA5u8; 96]);

    // Warmup
    for _ in 0..2_000 {
        let encoded = frame.encode();
        let decoded = RelayFrame::decode(black_box(&encoded)).expect("valid SVREL1 frame");
        black_box(decoded);
    }

    let start = Instant::now();
    for _ in 0..RELAY_ITERS {
        let encoded = frame.encode();
        let decoded = RelayFrame::decode(black_box(&encoded)).expect("valid SVREL1 frame");
        black_box(decoded);
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / RELAY_ITERS as f64;
    let mops = RELAY_ITERS as f64 / elapsed.as_secs_f64() / 1_000_000.0;

    println!(
        "RelayFrame (SVREL1) enc+dec    : {:>8.2} ns/op | {:>8.2} Mops/s ({} iters, {:?})",
        ns_per_op, mops, RELAY_ITERS, elapsed
    );
}

fn bench_ntp_filter() {
    let mut filter = Rfc5905Filter::new(8, 5_000_000.0);

    // Warmup
    for i in 0..2_000u64 {
        let base = 1_000_000_000u64 + i * 100_000_000;
        let sample = ProbeSample::new(base, base + 120_000_000, base + 121_000_000, base + 245_000_000);
        black_box(filter.process_sample(sample));
    }

    let start = Instant::now();
    for i in 0..NTP_ITERS {
        let base = 1_000_000_000u64 + i * 1_000_000;
        let jitter = (i & 0x7) * 500_000;
        let sample = ProbeSample::new(
            base,
            base + 120_000_000 + jitter,
            base + 121_000_000 + jitter,
            base + 245_000_000 + jitter * 2,
        );
        black_box(filter.process_sample(sample));
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / NTP_ITERS as f64;
    let mops = NTP_ITERS as f64 / elapsed.as_secs_f64() / 1_000_000.0;

    println!(
        "Rfc5905Filter::process_sample  : {:>8.2} ns/op | {:>8.2} Mops/s ({} iters, {:?})",
        ns_per_op, mops, NTP_ITERS, elapsed
    );
}

fn bench_pll_step() {
    let mut pll = PllSpeedController::new();

    // Warmup
    for i in 0..5_000u64 {
        let target = 10_000 + i * 100;
        let actual = target.saturating_sub(45);
        black_box(pll.update(target, actual, 0.1));
    }

    let start = Instant::now();
    for i in 0..PLL_ITERS {
        let target = 500_000 + i * 100;
        let drift = (i & 0x3F) + 20;
        let actual = target.saturating_sub(drift);
        black_box(pll.update(target, actual, 0.1));
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / PLL_ITERS as f64;
    let mops = PLL_ITERS as f64 / elapsed.as_secs_f64() / 1_000_000.0;

    println!(
        "PllSpeedController::update     : {:>8.2} ns/op | {:>8.2} Mops/s ({} iters, {:?})",
        ns_per_op, mops, PLL_ITERS, elapsed
    );
}

fn main() {
    println!("=== syncverse-sync pure-Rust microbenchmarks ===");
    bench_wire_packet_roundtrip();
    bench_room_crypto_aead();
    bench_room_crypto_aead_zero_alloc();
    bench_relay_frame_roundtrip();
    bench_ntp_filter();
    bench_pll_step();
}
