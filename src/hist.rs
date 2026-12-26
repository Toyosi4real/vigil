//! A small mergeable histogram for latency percentiles.
//!
//! Values land in buckets that are sixteen to the power of two, so any percentile read back is within
//! about 6% of the true value however wide the range, in a fixed 1,024 counters.

const SUB: u32 = 4; // 2^4 = 16 sub-buckets to each doubling
const BUCKETS: usize = 64 << SUB;

#[derive(Clone)]
pub struct Histogram {
    counts: Vec<u32>,
    total: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self { counts: Vec::new(), total: 0 }
    }
}

impl Histogram {
    fn index(value: u64) -> usize {
        if value < (1 << SUB) {
            return value as usize;
        }
        let top = 63 - value.leading_zeros();
        let sub = (value >> (top - SUB)) & ((1 << SUB) - 1);
        (((top - SUB + 1) as usize) << SUB) + sub as usize
    }

    /// The lowest and highest value that share a bucket.
    fn bounds(index: usize) -> (u64, u64) {
        if index < (1 << SUB) {
            return (index as u64, index as u64);
        }
        let top = (index >> SUB) as u32 + SUB - 1;
        let sub = (index & ((1 << SUB) - 1)) as u64;
        let low = (1u64 << top) + (sub << (top - SUB));
        (low, low + (1u64 << (top - SUB)) - 1)
    }

    pub fn record(&mut self, value: u64) {
        if self.counts.is_empty() {
            self.counts = vec![0; BUCKETS];
        }
        self.counts[Self::index(value)] += 1;
        self.total += 1;
    }

    pub fn merge(&mut self, other: &Histogram) {
        if other.total == 0 {
            return;
        }
        if self.counts.is_empty() {
            self.counts = vec![0; BUCKETS];
        }
        for (mine, theirs) in self.counts.iter_mut().zip(&other.counts) {
            *mine += theirs;
        }
        self.total += other.total;
    }

    #[cfg(test)]
    pub fn count(&self) -> u64 {
        self.total
    }

    /// The value below which `q` of the recorded values fall, with `q` from 0 to 1. Zero when nothing was recorded.
    pub fn quantile(&self, q: f64) -> u64 {
        if self.total == 0 {
            return 0;
        }
        let rank = ((q.clamp(0.0, 1.0) * self.total as f64).ceil() as u64).max(1);
        let mut seen = 0u64;
        for (index, count) in self.counts.iter().enumerate() {
            seen += *count as u64;
            if seen >= rank {
                let (low, high) = Self::bounds(index);
                return low + (high - low) / 2;
            }
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_value_lands_inside_its_own_bucket() {
        for value in [0u64, 1, 15, 16, 17, 31, 32, 1_000, 65_535, 65_536, 1 << 40, u64::MAX / 2] {
            let (low, high) = Histogram::bounds(Histogram::index(value));
            assert!(low <= value && value <= high, "{value} not in {low}..={high}");
        }
    }

    #[test]
    fn buckets_are_never_wider_than_a_sixteenth_of_their_value() {
        for value in [100u64, 12_345, 9_999_999, 1 << 50] {
            let (low, high) = Histogram::bounds(Histogram::index(value));
            assert!((high - low) as f64 <= low as f64 / 16.0 + 1.0);
        }
    }

    #[test]
    fn percentiles_of_a_known_spread_are_close() {
        let mut h = Histogram::default();
        for value in 1..=10_000u64 {
            h.record(value * 100);
        }
        for (q, want) in [(0.5, 500_000f64), (0.95, 950_000.0), (0.99, 990_000.0)] {
            let got = h.quantile(q) as f64;
            assert!((got - want).abs() / want < 0.07, "p{q}: got {got}, want {want}");
        }
    }

    #[test]
    fn an_empty_histogram_reads_zero() {
        assert_eq!(Histogram::default().quantile(0.99), 0);
    }

    #[test]
    fn merging_is_the_same_as_recording_everything_in_one() {
        let (mut a, mut b, mut all) = (Histogram::default(), Histogram::default(), Histogram::default());
        for value in 0..5_000u64 {
            let v = value * value % 77_777;
            if value % 2 == 0 { a.record(v) } else { b.record(v) }
            all.record(v);
        }
        a.merge(&b);
        assert_eq!(a.count(), all.count());
        for q in [0.1, 0.5, 0.9, 0.99] {
            assert_eq!(a.quantile(q), all.quantile(q));
        }
    }
}
