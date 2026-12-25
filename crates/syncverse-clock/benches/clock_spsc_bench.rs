//! Zero-dependency pure-Rust microbenchmark harness for `syncverse-clock`.
//!
//! Measures:
//! - [`MasterClock::current_pts`] + [`MasterClock::speed`] read throughput (ns/op & Mops/s)
//! - [`MasterClock::reanchor`] write throughput (ns/op & Mops/s)
//! - [`SpscRingBuffer`] `push_slice` / `pop_slice` batch throughput (Msamples/s & MB/s)

#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::hint::black_box;
use std::time::Instant;

use syncverse_clock::{MasterClock, PlaybackState, SpscRingBuffer};

const CLOCK_READ_ITERS: u64 = 2_000_000;
const CLOCK_REANCHOR_ITERS: u64 = 500_000;
const SPSC_CAP: usize = 65_536;
const SPSC_BATCH: usize = 1024;
const SPSC_BATCH_ITERS: usize = 50_000;

fn bench_clock_reads() {
    let clock = MasterClock::new(0.0, 1.0, PlaybackState::Playing);
    let now = Instant::now();

    // Warmup
    for _ in 0..10_000 {
        let _ = black_box((clock.current_pts(now), clock.speed()));
    }

    let start = Instant::now();
    for _ in 0..CLOCK_READ_ITERS {
        let pts = clock.current_pts(now);
        let speed = clock.speed();
        black_box((pts, speed));
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / CLOCK_READ_ITERS as f64;
    let mops = CLOCK_READ_ITERS as f64 / elapsed.as_secs_f64() / 1_000_000.0;

    println!(
        "MasterClock::current_pts+speed : {:>8.2} ns/op | {:>8.2} Mops/s ({} iters, {:?})",
        ns_per_op, mops, CLOCK_READ_ITERS, elapsed
    );
}

fn bench_clock_reanchor() {
    let clock = MasterClock::new(0.0, 1.0, PlaybackState::Playing);
    let now = Instant::now();

    // Warmup
    for i in 0..5_000u64 {
        let speed = if i & 1 == 0 { 1.01 } else { 0.99 };
        clock.reanchor(now, speed);
    }

    let start = Instant::now();
    for i in 0..CLOCK_REANCHOR_ITERS {
        let speed = if i & 1 == 0 { 1.01 } else { 0.99 };
        clock.reanchor(now, speed);
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / CLOCK_REANCHOR_ITERS as f64;
    let mops = CLOCK_REANCHOR_ITERS as f64 / elapsed.as_secs_f64() / 1_000_000.0;

    println!(
        "MasterClock::reanchor          : {:>8.2} ns/op | {:>8.2} Mops/s ({} iters, {:?})",
        ns_per_op, mops, CLOCK_REANCHOR_ITERS, elapsed
    );
}

fn bench_spsc_batch() {
    let ring: SpscRingBuffer<f32, SPSC_CAP> = SpscRingBuffer::new();
    let (mut prod, mut cons) = ring.split().expect("fresh SPSC ring buffer must split");

    let src = [0.25f32; SPSC_BATCH];
    let mut dst = [0.0f32; SPSC_BATCH];

    // Warmup
    for _ in 0..1_000 {
        let pushed = prod.push_slice(&src);
        let popped = cons.pop_slice(&mut dst);
        black_box((pushed, popped));
    }

    let mut total_samples: u64 = 0;
    let start = Instant::now();
    for _ in 0..SPSC_BATCH_ITERS {
        let pushed = prod.push_slice(&src);
        let popped = cons.pop_slice(&mut dst);
        total_samples += (pushed.min(popped)) as u64;
        black_box(dst[0]);
    }
    let elapsed = start.elapsed();
    let secs = elapsed.as_secs_f64();
    let msamples_per_s = total_samples as f64 / secs / 1_000_000.0;
    let mb_per_s = (total_samples as f64 * std::mem::size_of::<f32>() as f64) / secs / (1024.0 * 1024.0);

    println!(
        "SpscRingBuffer push/pop_slice  : {:>8.2} Msamples/s | {:>8.2} MB/s (batch={}, {} iters, {:?})",
        msamples_per_s, mb_per_s, SPSC_BATCH, SPSC_BATCH_ITERS, elapsed
    );
}

fn main() {
    println!("=== syncverse-clock pure-Rust microbenchmarks ===");
    bench_clock_reads();
    bench_clock_reanchor();
    bench_spsc_batch();
}
