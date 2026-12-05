//! Latency statistics with bounded memory.
//!
//! A long-running dashboard session can see hundreds of millions of tokens,
//! so per-token samples are never stored: every latency goes into a
//! log-linear histogram (HdrHistogram style, 64 sub-buckets per power of two,
//! i.e. percentiles accurate to about 1%). Count, mean and max are exact.

use lab_types::Pcts;
use std::collections::VecDeque;

const SUB_BITS: u32 = 6;
const SUB: u64 = 1 << SUB_BITS;
/// Values are clamped below 2^40 us (~12.7 days).
const MAX_BITS: u32 = 40;
const BUCKETS: usize = ((MAX_BITS - SUB_BITS + 1) as usize) * SUB as usize;

fn bucket_of(v: u64) -> usize {
    let v = v.min((1u64 << MAX_BITS) - 1);
    if v < SUB {
        return v as usize;
    }
    let msb = 63 - v.leading_zeros();
    let shift = msb - SUB_BITS;
    ((shift as u64 + 1) * SUB + ((v >> shift) - SUB)) as usize
}

/// Midpoint of a bucket's value range.
fn bucket_value(i: usize) -> f64 {
    let i = i as u64;
    if i < SUB {
        return i as f64;
    }
    let shift = i / SUB - 1;
    let m = i % SUB + SUB;
    let lower = m << shift;
    lower as f64 + ((1u64 << shift) - 1) as f64 / 2.0
}

/// Histogram of microsecond values.
#[derive(Debug, Clone, Default)]
pub(crate) struct Hist {
    /// Lazily allocated (most per-interval histograms stay empty).
    counts: Vec<u32>,
    n: u64,
    sum: f64,
    min: u64,
    max: u64,
}

impl Hist {
    pub fn record(&mut self, v_us: u64) {
        if self.counts.is_empty() {
            self.counts = vec![0; BUCKETS];
        }
        let b = bucket_of(v_us);
        self.counts[b] = self.counts[b].saturating_add(1);
        if self.n == 0 || v_us < self.min {
            self.min = v_us;
        }
        self.max = self.max.max(v_us);
        self.n += 1;
        self.sum += v_us as f64;
    }

    pub fn clear(&mut self) {
        if self.n > 0 {
            self.counts.iter_mut().for_each(|c| *c = 0);
        }
        self.n = 0;
        self.sum = 0.0;
        self.min = 0;
        self.max = 0;
    }

    /// Value at quantile `q` (0..=1), in microseconds.
    pub fn quantile_us(&self, q: f64) -> f64 {
        if self.n == 0 {
            return 0.0;
        }
        let rank = ((q * self.n as f64).ceil() as u64).clamp(1, self.n);
        let mut acc = 0u64;
        for (i, &c) in self.counts.iter().enumerate() {
            acc += c as u64;
            if acc >= rank {
                return bucket_value(i).clamp(self.min as f64, self.max as f64);
            }
        }
        self.max as f64
    }

    /// Summary in milliseconds.
    pub fn pcts_ms(&self) -> Pcts {
        if self.n == 0 {
            return Pcts::default();
        }
        Pcts {
            count: self.n.min(u32::MAX as u64) as u32,
            mean: self.sum / self.n as f64 / 1000.0,
            p50: self.quantile_us(0.50) / 1000.0,
            p95: self.quantile_us(0.95) / 1000.0,
            p99: self.quantile_us(0.99) / 1000.0,
            max: self.max as f64 / 1000.0,
        }
    }
}

/// Per-interval ITL histograms indexed by interval number.
///
/// A token emitted by a worker at `t` is *observed* at the gateway at
/// `t + latency`, which may fall into a later metrics interval than the
/// current one; those samples wait here in the right future bucket.
#[derive(Debug, Default)]
pub(crate) struct IntervalHists {
    /// Interval number of `buckets[0]` (= the interval being accumulated).
    base: u64,
    buckets: VecDeque<Hist>,
    spare: Vec<Hist>,
}

impl IntervalHists {
    pub fn record(&mut self, interval: u64, v_us: u64) {
        let idx = interval.saturating_sub(self.base) as usize;
        while self.buckets.len() <= idx {
            let h = self.spare.pop().unwrap_or_default();
            self.buckets.push_back(h);
        }
        self.buckets[idx].record(v_us);
    }

    /// Close the current interval: return its summary and move on.
    pub fn close(&mut self) -> Pcts {
        self.base += 1;
        match self.buckets.pop_front() {
            Some(mut h) => {
                let p = h.pcts_ms();
                h.clear();
                self.spare.push(h);
                p
            }
            None => Pcts::default(),
        }
    }
}

/// Counters for the metrics interval being accumulated (everything here is
/// recorded at the current simulated time).
#[derive(Debug, Default)]
pub(crate) struct IntervalAcc {
    pub arrivals: u32,
    pub completions: u32,
    pub failures: u32,
    pub sla_ok: u32,
    pub output_tokens: u64,
    pub prefill_tokens: u64,
    pub admitted_prompt_tokens: u64,
    pub admitted_cached_tokens: u64,
    pub kv_transfer_bytes: u64,
    pub ttft: Hist,
    pub e2e: Hist,
}

impl IntervalAcc {
    pub fn reset(&mut self) {
        let mut ttft = std::mem::take(&mut self.ttft);
        let mut e2e = std::mem::take(&mut self.e2e);
        ttft.clear();
        e2e.clear();
        *self = IntervalAcc { ttft, e2e, ..Default::default() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_are_monotonic_and_tight() {
        let mut last = 0;
        for v in [0u64, 1, 63, 64, 65, 127, 128, 1000, 12_345, 1 << 30, (1 << 40) - 1, u64::MAX] {
            let b = bucket_of(v);
            assert!(b >= last);
            assert!(b < BUCKETS);
            last = b;
            if v < (1 << 40) {
                let rel = (bucket_value(b) - v as f64).abs() / (v as f64).max(1.0);
                assert!(rel < 0.016, "v={v} rel={rel}");
            }
        }
    }

    #[test]
    fn percentiles() {
        let mut h = Hist::default();
        for v in 1..=1000u64 {
            h.record(v * 1000); // 1..1000 ms
        }
        let p = h.pcts_ms();
        assert_eq!(p.count, 1000);
        assert!((p.mean - 500.5).abs() < 1e-9);
        assert!((p.p50 - 500.0).abs() < 8.0, "{}", p.p50);
        assert!((p.p99 - 990.0).abs() < 15.0, "{}", p.p99);
        assert_eq!(p.max, 1000.0);
        h.clear();
        assert_eq!(h.pcts_ms(), Pcts::default());
    }

    #[test]
    fn future_intervals() {
        let mut ih = IntervalHists::default();
        ih.record(0, 5);
        ih.record(2, 7);
        assert_eq!(ih.close().count, 1);
        assert_eq!(ih.close().count, 0);
        let p = ih.close();
        assert_eq!(p.count, 1);
        assert_eq!(p.max, 0.007);
    }
}
