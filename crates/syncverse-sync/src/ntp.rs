//! NTP 4-timestamp probe exchange and RFC 5905 sliding-window minimum RTT filter.

/// Stack-allocated scratch capacity for window sorting without heap allocation.
const STACK_SCRATCH_CAP: usize = 16;

/// Clock step-jump detection threshold in nanoseconds (`5000.0 ms` = 5 seconds).
///
/// Two consecutive valid samples whose offset differs from the current filtered offset by
/// more than this threshold trigger a clean window reset (e.g., laptop suspend/resume or
/// OS NTP clock step).
const CLOCK_STEP_JUMP_THRESHOLD_NS: f64 = 5_000_000_000.0;

/// Number of consecutive valid step-jump samples required to confirm a clock step-jump.
const CLOCK_STEP_JUMP_CONFIRM_COUNT: u8 = 2;

/// An individual 4-timestamp NTP probe measurement.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbeSample {
    /// Client transmit monotonic timestamp in nanoseconds.
    pub t1: u64,
    /// Server receive monotonic timestamp in nanoseconds.
    pub t2: u64,
    /// Server reply transmit monotonic timestamp in nanoseconds.
    pub t3: u64,
    /// Client reply receive monotonic timestamp in nanoseconds.
    pub t4: u64,
    /// Estimated clock offset theta in nanoseconds: `((t2 - t1) + (t3 - t4)) / 2`.
    pub offset: f64,
    /// Round-trip time in nanoseconds: `(t4 - t1) - (t3 - t2)`.
    pub rtt: f64,
}

impl ProbeSample {
    /// Constructs a `ProbeSample` from 4 monotonic nanosecond timestamps.
    ///
    /// If the computed RTT is negative or non-finite (e.g., clock regression or forged
    /// server timestamps where `t3 - t2 > t4 - t1`), `rtt` is set to `f64::NAN` so that
    /// [`ProbeSample::is_valid`] returns `false` and [`Rfc5905Filter::process_sample`]
    /// deterministically rejects the sample.
    pub fn new(t1: u64, t2: u64, t3: u64, t4: u64) -> Self {
        let offset = ((t2 as f64 - t1 as f64) + (t3 as f64 - t4 as f64)) / 2.0;
        let raw_rtt = (t4 as f64 - t1 as f64) - (t3 as f64 - t2 as f64);
        let rtt = if raw_rtt.is_finite() && raw_rtt >= 0.0 && offset.is_finite() {
            raw_rtt
        } else {
            f64::NAN
        };
        Self {
            t1,
            t2,
            t3,
            t4,
            offset,
            rtt,
        }
    }

    /// Checked constructor returning `None` if the computed RTT is negative or non-finite,
    /// or if the computed offset is non-finite.
    pub fn try_new(t1: u64, t2: u64, t3: u64, t4: u64) -> Option<Self> {
        let sample = Self::new(t1, t2, t3, t4);
        if sample.is_valid() {
            Some(sample)
        } else {
            None
        }
    }

    /// Returns `true` if both `rtt` (non-negative) and `offset` are finite numbers.
    #[inline]
    pub fn is_valid(&self) -> bool {
        self.rtt.is_finite() && self.rtt >= 0.0 && self.offset.is_finite()
    }
}

/// RFC 5905 8-sample sliding-window minimum RTT filter with effective dispersion floor and watchdog flush.
#[derive(Debug, Clone)]
pub struct Rfc5905Filter {
    window_size: usize,
    min_dispersion_floor_ns: f64,
    window: Vec<ProbeSample>,
    consecutive_rejections: usize,
    consecutive_step_jumps: u8,
    step_jump_reset_count: usize,
    accepted_count: usize,
    rejected_count: usize,
}

impl Default for Rfc5905Filter {
    fn default() -> Self {
        Self::new(8, 5_000_000.0) // 8 samples, 5.0ms dispersion floor
    }
}

impl Rfc5905Filter {
    /// Constructs an `Rfc5905Filter` with specified window size and dispersion floor.
    pub fn new(window_size: usize, min_dispersion_floor_ns: f64) -> Self {
        let cap = window_size.max(1);
        let floor = if min_dispersion_floor_ns.is_finite() && min_dispersion_floor_ns >= 0.0 {
            min_dispersion_floor_ns
        } else {
            5_000_000.0
        };
        Self {
            window_size: cap,
            min_dispersion_floor_ns: floor,
            window: Vec::with_capacity(cap),
            consecutive_rejections: 0,
            consecutive_step_jumps: 0,
            step_jump_reset_count: 0,
            accepted_count: 0,
            rejected_count: 0,
        }
    }

    /// Computes the RFC 5905 window dispersion $D = \sum_{i=0}^{W-1} \frac{|\theta_i - \theta_0|}{2^{i+1}}$.
    ///
    /// Uses stack-allocated index sorting for windows up to 16 samples to avoid per-call heap allocations.
    pub fn compute_dispersion(&self) -> f64 {
        let n = self.window.len();
        if n == 0 {
            return 0.0;
        }
        if n <= STACK_SCRATCH_CAP {
            let mut indices = [0usize; STACK_SCRATCH_CAP];
            for (slot, idx) in indices[..n].iter_mut().enumerate() {
                *idx = slot;
            }
            indices[..n].sort_by(|&a, &b| self.window[a].rtt.total_cmp(&self.window[b].rtt));
            let s0 = self.window[indices[0]];
            let mut dispersion = 0.0;
            for (i, &idx) in indices[..n].iter().enumerate() {
                let weight = 2.0f64.powi((i + 1) as i32);
                dispersion += (self.window[idx].offset - s0.offset).abs() / weight;
            }
            dispersion
        } else {
            let mut indices: Vec<usize> = (0..n).collect();
            indices.sort_by(|&a, &b| self.window[a].rtt.total_cmp(&self.window[b].rtt));
            let s0 = self.window[indices[0]];
            let mut dispersion = 0.0;
            for (i, &idx) in indices.iter().enumerate() {
                let weight = 2.0f64.powi((i + 1) as i32);
                dispersion += (self.window[idx].offset - s0.offset).abs() / weight;
            }
            dispersion
        }
    }

    /// Returns the effective window dispersion: $\max(D, D_{\text{min}})$.
    #[inline]
    pub fn get_effective_dispersion(&self) -> f64 {
        self.compute_dispersion().max(self.min_dispersion_floor_ns)
    }

    /// Returns the filtered authoritative clock offset $\hat{\theta}$ from the minimum RTT sample.
    pub fn get_filtered_offset(&self) -> Option<f64> {
        self.window
            .iter()
            .min_by(|a, b| a.rtt.total_cmp(&b.rtt))
            .map(|s| s.offset)
    }

    /// Returns the median RTT of all samples currently in the window.
    ///
    /// Uses a stack-allocated scratch buffer for windows up to 16 samples to avoid per-call heap allocations.
    pub fn get_median_rtt(&self) -> f64 {
        let n = self.window.len();
        if n == 0 {
            return 0.0;
        }
        if n <= STACK_SCRATCH_CAP {
            let mut rtts = [0.0f64; STACK_SCRATCH_CAP];
            for (dst, s) in rtts[..n].iter_mut().zip(self.window.iter()) {
                *dst = s.rtt;
            }
            rtts[..n].sort_by(f64::total_cmp);
            if n % 2 == 1 {
                rtts[n / 2]
            } else {
                (rtts[n / 2 - 1] + rtts[n / 2]) / 2.0
            }
        } else {
            let mut rtts: Vec<f64> = self.window.iter().map(|s| s.rtt).collect();
            rtts.sort_by(f64::total_cmp);
            if n % 2 == 1 {
                rtts[n / 2]
            } else {
                (rtts[n / 2 - 1] + rtts[n / 2]) / 2.0
            }
        }
    }

    /// Evaluates a candidate probe sample against outlier criteria and inserts if accepted.
    ///
    /// Samples with negative or non-finite RTT/offset are rejected immediately without
    /// advancing the watchdog or clock step-jump counters.
    ///
    /// Clock step-jump protection (suspend/resume or OS NTP step):
    /// - If `|sample.offset - prev_filtered_offset| > 5000.0 ms` (`5_000_000_000 ns`) for
    ///   2 consecutive valid samples, cleanly resets the sliding window and seeds it with
    ///   the post-jump sample instead of rejecting for 8 probes or poisoning dispersion.
    ///
    /// Outlier criteria (when window is full):
    /// - `rtt > 2.0 * median(rtt)`
    /// - `|offset - theta_hat| > 3.0 * D_effective`
    ///
    /// Watchdog:
    /// - 8 consecutive rejections flushes stale window and seeds with candidate sample.
    pub fn process_sample(&mut self, sample: ProbeSample) -> bool {
        if !sample.is_valid() {
            self.rejected_count += 1;
            return false;
        }

        if let Some(prev_filtered_theta) = self.get_filtered_offset() {
            if (sample.offset - prev_filtered_theta).abs() > CLOCK_STEP_JUMP_THRESHOLD_NS {
                self.consecutive_step_jumps = self.consecutive_step_jumps.saturating_add(1);
                if self.consecutive_step_jumps >= CLOCK_STEP_JUMP_CONFIRM_COUNT {
                    // Confirmed system suspend/resume or OS NTP clock step:
                    // cleanly reset the 8-sample window and seed with the new sample.
                    self.window.clear();
                    self.window.push(sample);
                    self.consecutive_rejections = 0;
                    self.consecutive_step_jumps = 0;
                    self.step_jump_reset_count = self.step_jump_reset_count.saturating_add(1);
                    self.accepted_count += 1;
                    return true;
                }
                self.consecutive_rejections += 1;
                self.rejected_count += 1;
                return false;
            }
            self.consecutive_step_jumps = 0;
        }

        if self.window.len() >= self.window_size {
            let med_rtt = self.get_median_rtt();
            let dispersion_eff = self.get_effective_dispersion();
            let filtered_theta = self.get_filtered_offset().unwrap_or(0.0);

            let rtt_outlier = sample.rtt > 2.0 * med_rtt;
            let dispersion_outlier = (sample.offset - filtered_theta).abs() > 3.0 * dispersion_eff;

            if rtt_outlier || dispersion_outlier {
                self.consecutive_rejections += 1;
                if self.consecutive_rejections >= 8 {
                    // Watchdog trip: path reroute or persistent step shift
                    self.window.clear();
                    self.window.push(sample);
                    self.consecutive_rejections = 0;
                    self.consecutive_step_jumps = 0;
                    self.accepted_count += 1;
                    return true;
                }
                self.rejected_count += 1;
                return false;
            }
        }

        // Accepted
        self.consecutive_rejections = 0;
        self.consecutive_step_jumps = 0;
        self.accepted_count += 1;
        if self.window.len() >= self.window_size {
            self.window.remove(0);
        }
        self.window.push(sample);
        true
    }

    /// Returns the number of times the sliding window was cleanly reset due to a
    /// confirmed clock step-jump (`|offset - prev_filtered_offset| > 5000 ms` for 2
    /// consecutive valid samples).
    #[inline]
    pub fn step_jump_reset_count(&self) -> usize {
        self.step_jump_reset_count
    }

    /// Returns current number of samples in the window.
    #[inline]
    pub fn sample_count(&self) -> usize {
        self.window.len()
    }

    /// Returns the cumulative number of accepted probe samples.
    #[inline]
    pub fn accepted_count(&self) -> usize {
        self.accepted_count
    }

    /// Returns the cumulative number of rejected probe samples.
    #[inline]
    pub fn rejected_count(&self) -> usize {
        self.rejected_count
    }

    /// Returns the current number of consecutive outlier rejections toward the watchdog threshold.
    #[inline]
    pub fn consecutive_rejections(&self) -> usize {
        self.consecutive_rejections
    }

    /// Returns the current raw window dispersion $D$ in nanoseconds.
    #[inline]
    pub fn current_dispersion(&self) -> f64 {
        self.compute_dispersion()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ntp_filter_outlier_rejection_and_watchdog() {
        let mut filter = Rfc5905Filter::new(8, 5_000_000.0);

        // Seed with 8 stable samples: RTT = 250ms, offset = +50ms
        for i in 0..8 {
            let s = ProbeSample::new(
                i * 1_000_000_000,
                i * 1_000_000_000 + 175_000_000,
                i * 1_000_000_000 + 180_000_000,
                i * 1_000_000_000 + 255_000_000,
            );
            assert!(filter.process_sample(s));
        }

        assert_eq!(filter.sample_count(), 8);
        assert_eq!(filter.accepted_count(), 8);
        assert_eq!(filter.rejected_count(), 0);
        assert_eq!(filter.consecutive_rejections(), 0);
        assert!(filter.current_dispersion() >= 0.0);
        assert!((filter.get_filtered_offset().unwrap() - 50_000_000.0).abs() < 1e-3);

        // Asymmetric delay spike: offset error = +75ms -> rejected!
        let asym = ProbeSample::new(
            10_000_000_000,
            10_250_000_000,
            10_255_000_000,
            10_255_000_000,
        );
        assert!(!filter.process_sample(asym));
        assert_eq!(filter.rejected_count(), 1);
        assert_eq!(filter.consecutive_rejections(), 1);

        // Legitimate +10ms step: delta = 10ms <= 3 * 5ms = 15ms -> accepted!
        let step = ProbeSample::new(
            11_000_000_000,
            11_185_000_000,
            11_190_000_000,
            11_245_000_000,
        );
        assert!(filter.process_sample(step));
        assert_eq!(filter.consecutive_rejections(), 0);

        // Route change: RTT doubles to 210ms (> 2.0 * median)
        // Watchdog triggers within 8 rejections
        let mut rejected = 0;
        let mut accepted = 0;
        for k in 0..50 {
            let s = ProbeSample::new(
                (12 + k) * 1_000_000_000,
                (12 + k) * 1_000_000_000 + 105_000_000,
                (12 + k) * 1_000_000_000 + 110_000_000,
                (12 + k) * 1_000_000_000 + 650_000_000, // RTT > 2.0 * median
            );
            if filter.process_sample(s) {
                accepted += 1;
            } else {
                rejected += 1;
            }
        }
        assert!(rejected <= 8, "Watchdog must trigger within 8 rejections");
        assert!(accepted >= 42);
    }

    #[test]
    fn test_negative_and_nan_rtt_rejected_without_panic() {
        // t4 < t1 produces negative RTT -> marked invalid (NaN)
        let bad = ProbeSample::new(1000, 1100, 1200, 500);
        assert!(!bad.is_valid());
        assert!(ProbeSample::try_new(1000, 1100, 1200, 500).is_none());

        let mut filter = Rfc5905Filter::default();
        assert!(!filter.process_sample(bad));
        assert_eq!(filter.sample_count(), 0);
        assert_eq!(filter.rejected_count(), 1);
        assert_eq!(filter.consecutive_rejections(), 0);

        // Manually injected NaN/negative sample must also be rejected cleanly
        let nan_sample = ProbeSample {
            t1: 0,
            t2: 0,
            t3: 0,
            t4: 0,
            offset: f64::NAN,
            rtt: 10.0,
        };
        assert!(!filter.process_sample(nan_sample));
        assert_eq!(filter.rejected_count(), 2);
    }

    #[test]
    fn test_suspend_resume_clock_step_jump_resets_window_after_two_valid_samples() {
        let mut filter = Rfc5905Filter::new(8, 5_000_000.0);

        // Seed 8 stable samples: RTT = 20ms, offset = +50ms
        for i in 0..8 {
            let t1 = (i + 1) * 1_000_000_000;
            let t2 = t1 + 60_000_000;
            let t3 = t2 + 1_000_000;
            let t4 = t1 + 21_000_000;
            let s = ProbeSample::new(t1, t2, t3, t4);
            assert!(filter.process_sample(s));
        }
        assert_eq!(filter.sample_count(), 8);
        assert_eq!(filter.step_jump_reset_count(), 0);
        assert!((filter.get_filtered_offset().unwrap() - 50_000_000.0).abs() < 1e-3);

        // 1. Single transient >5000ms spike must NOT reset window or poison dispersion
        let spike = ProbeSample::new(
            20_000_000_000,
            50_060_000_000, // +30s jump
            50_061_000_000,
            20_021_000_000,
        );
        assert!(!filter.process_sample(spike));
        assert_eq!(filter.sample_count(), 8);
        assert_eq!(filter.step_jump_reset_count(), 0);
        assert!(filter.current_dispersion() < 1_000.0);

        // Normal sample resets consecutive step-jump counter
        let normal = ProbeSample::new(
            21_000_000_000,
            21_060_000_000,
            21_061_000_000,
            21_021_000_000,
        );
        assert!(filter.process_sample(normal));
        assert_eq!(filter.step_jump_reset_count(), 0);

        // 2. Real suspend/resume (+60s clock step):
        // Sample 1 rejected while awaiting confirmation; invalid sample in between ignored
        let jump1 = ProbeSample::new(
            30_000_000_000,
            90_060_000_000,
            90_061_000_000,
            30_021_000_000,
        );
        assert!(!filter.process_sample(jump1));
        assert_eq!(filter.step_jump_reset_count(), 0);

        // Invalid sample (negative RTT) must NOT trigger or reset step-jump counter
        let invalid = ProbeSample::new(31_000_000_000, 91_060_000_000, 91_061_000_000, 30_900_000_000);
        assert!(!invalid.is_valid());
        assert!(!filter.process_sample(invalid));
        assert_eq!(filter.step_jump_reset_count(), 0);

        // Sample 2 confirms the clock step-jump -> clean window reset!
        let jump2 = ProbeSample::new(
            32_000_000_000,
            92_060_000_000,
            92_061_000_000,
            32_021_000_000,
        );
        assert!(filter.process_sample(jump2));
        assert_eq!(filter.step_jump_reset_count(), 1);
        assert_eq!(filter.sample_count(), 1);
        assert_eq!(filter.consecutive_rejections(), 0);
        assert_eq!(filter.current_dispersion(), 0.0);
        assert!((filter.get_filtered_offset().unwrap() - 60_050_000_000.0).abs() < 1e-3);

        // Subsequent post-resume sample accepted cleanly with zero dispersion poisoning
        let post = ProbeSample::new(
            33_000_000_000,
            93_061_000_000,
            93_062_000_000,
            33_021_000_000,
        );
        assert!(filter.process_sample(post));
        assert_eq!(filter.sample_count(), 2);
        assert!(filter.current_dispersion() < 2_000_000.0);
    }

    #[test]
    fn test_clock_step_jump_on_partially_filled_window_does_not_poison_dispersion() {
        let mut filter = Rfc5905Filter::new(8, 5_000_000.0);

        // Only 3 samples (window not full)
        for i in 0..3 {
            let t1 = (i + 1) * 1_000_000_000;
            let s = ProbeSample::new(t1, t1 + 10_000_000, t1 + 11_000_000, t1 + 21_000_000);
            assert!(filter.process_sample(s));
        }
        assert_eq!(filter.sample_count(), 3);

        // Negative 10-second OS NTP step
        let j1 = ProbeSample::new(
            20_000_000_000,
            10_010_000_000,
            10_011_000_000,
            20_021_000_000,
        );
        let j2 = ProbeSample::new(
            21_000_000_000,
            11_010_000_000,
            11_011_000_000,
            21_021_000_000,
        );
        assert!(!filter.process_sample(j1));
        assert!(filter.process_sample(j2));
        assert_eq!(filter.step_jump_reset_count(), 1);
        assert_eq!(filter.sample_count(), 1);
        assert_eq!(filter.current_dispersion(), 0.0);
        assert!((filter.get_filtered_offset().unwrap() - (-10_000_000_000.0)).abs() < 1e-3);
    }
}
