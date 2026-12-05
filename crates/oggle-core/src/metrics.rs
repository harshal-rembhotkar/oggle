//! Fixed-bucket latency histograms (p50/p95/p99/max) with O(1), zero-allocation recording.
//!
//! Uses a log2-octave / 64-linear-subbucket layout (HDR-histogram style):
//! - Exact 1 µs precision for `0..64 µs`
//! - ≤ 1.6% relative precision across `64 µs .. 16.7 s`
//! - 1536 fixed `u64` buckets (12 KiB), zero allocations in [`LatencyHistogram::record_us`].

const SUB_BITS: u32 = 6; // 64 sub-buckets per power-of-two octave
const SUB_BUCKETS: usize = 1 << SUB_BITS;
const OCTAVES: usize = 24; // covers up to ~16.7 seconds in microseconds
const TOTAL_BUCKETS: usize = OCTAVES * SUB_BUCKETS;

/// Percentile summary of recorded microsecond latencies.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LatencySummary {
    /// Total samples recorded.
    pub count: u64,
    /// Minimum observed latency (µs).
    pub min_us: u64,
    /// Median (50th percentile) latency (µs).
    pub p50_us: u64,
    /// 95th percentile latency (µs).
    pub p95_us: u64,
    /// 99th percentile latency (µs).
    pub p99_us: u64,
    /// Maximum observed latency (µs).
    pub max_us: u64,
    /// Arithmetic mean latency (µs).
    pub mean_us: f64,
}

/// Fixed-memory microsecond latency histogram.
#[derive(Clone, Debug)]
pub struct LatencyHistogram {
    buckets: Box<[u64; TOTAL_BUCKETS]>,
    count: u64,
    sum_us: u128,
    min_us: u64,
    max_us: u64,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyHistogram {
    /// Allocates an empty histogram.
    pub fn new() -> Self {
        Self {
            buckets: Box::new([0u64; TOTAL_BUCKETS]),
            count: 0,
            sum_us: 0,
            min_us: u64::MAX,
            max_us: 0,
        }
    }

    /// Resets all counts without reallocating.
    pub fn reset(&mut self) {
        self.buckets.fill(0);
        self.count = 0;
        self.sum_us = 0;
        self.min_us = u64::MAX;
        self.max_us = 0;
    }

    /// Records one latency sample in microseconds. O(1), zero allocations.
    #[inline]
    pub fn record_us(&mut self, value_us: u64) {
        let idx = value_to_bucket(value_us);
        self.buckets[idx] += 1;
        self.count += 1;
        self.sum_us += u128::from(value_us);
        if value_us < self.min_us {
            self.min_us = value_us;
        }
        if value_us > self.max_us {
            self.max_us = value_us;
        }
    }

    /// Number of samples recorded.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Minimum recorded value (0 if empty).
    pub fn min_us(&self) -> u64 {
        if self.count == 0 { 0 } else { self.min_us }
    }

    /// Maximum recorded value (0 if empty).
    pub fn max_us(&self) -> u64 {
        self.max_us
    }

    /// Mean latency in microseconds (0.0 if empty).
    pub fn mean_us(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.sum_us as f64 / self.count as f64
        }
    }

    /// Returns the value at percentile `pct` in `[0.0, 100.0]` (`0` if empty or `pct` is `NaN`).
    pub fn percentile_us(&self, pct: f64) -> u64 {
        if self.count == 0 || pct.is_nan() {
            return 0;
        }
        let clamped = pct.clamp(0.0, 100.0);
        let rank = ((clamped / 100.0) * self.count as f64).ceil().max(1.0) as u64;
        let mut seen = 0u64;
        for (idx, &c) in self.buckets.iter().enumerate() {
            if c == 0 {
                continue;
            }
            seen += c;
            if seen >= rank {
                return bucket_upper_us(idx).min(self.max_us).max(self.min_us);
            }
        }
        self.max_us
    }

    /// Computes a full summary (min, p50, p95, p99, max, mean).
    pub fn summary(&self) -> LatencySummary {
        LatencySummary {
            count: self.count,
            min_us: self.min_us(),
            p50_us: self.percentile_us(50.0),
            p95_us: self.percentile_us(95.0),
            p99_us: self.percentile_us(99.0),
            max_us: self.max_us,
            mean_us: self.mean_us(),
        }
    }
}

/// End-to-end pipeline stage latency metrics.
#[derive(Clone, Debug, Default)]
pub struct PipelineMetrics {
    /// Opus frame encode latency (µs).
    pub encode: LatencyHistogram,
    /// Opus frame decode latency (µs).
    pub decode: LatencyHistogram,
    /// End-to-end capture-to-playout latency (µs).
    pub end_to_end: LatencyHistogram,
}

#[inline]
fn value_to_bucket(v: u64) -> usize {
    if v < SUB_BUCKETS as u64 {
        return v as usize;
    }
    let msb = 63 - v.leading_zeros();
    let shift = msb - SUB_BITS;
    let octave = (shift + 1) as usize;
    if octave >= OCTAVES {
        return TOTAL_BUCKETS - 1;
    }
    let sub = ((v >> shift) as usize) & (SUB_BUCKETS - 1);
    octave * SUB_BUCKETS + sub
}

#[inline]
fn bucket_upper_us(idx: usize) -> u64 {
    let octave = idx / SUB_BUCKETS;
    let sub = (idx % SUB_BUCKETS) as u64;
    if octave == 0 {
        return sub;
    }
    let shift = (octave - 1) as u32;
    let base = (SUB_BUCKETS as u64 + sub) << shift;
    let step = 1u64 << shift;
    base + step - 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_roundtrip_and_percentiles() {
        let mut h = LatencyHistogram::new();
        for v in 1..=10_000u64 {
            h.record_us(v);
        }
        let s = h.summary();
        assert_eq!(s.count, 10_000);
        assert_eq!(s.min_us, 1);
        assert_eq!(s.max_us, 10_000);
        // Within 2% of exact 5000 / 9500 / 9900.
        assert!((s.p50_us as i64 - 5_000).abs() < 100, "p50={}", s.p50_us);
        assert!((s.p95_us as i64 - 9_500).abs() < 200, "p95={}", s.p95_us);
        assert!((s.p99_us as i64 - 9_900).abs() < 200, "p99={}", s.p99_us);
        assert!((s.mean_us - 5_000.5).abs() < 0.01);
    }

    #[test]
    fn handles_empty_zero_and_huge_values() {
        let mut h = LatencyHistogram::new();
        assert_eq!(h.summary().count, 0);
        assert_eq!(h.percentile_us(99.0), 0);
        h.record_us(0);
        h.record_us(u64::MAX / 4);
        assert_eq!(h.min_us(), 0);
        assert_eq!(h.max_us(), u64::MAX / 4);
        assert!(h.percentile_us(99.0) > 0);
        assert_eq!(h.percentile_us(f64::NAN), 0);
    }
}
