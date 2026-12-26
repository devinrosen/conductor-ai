//! What the server keeps of the requests it answered: a bounded histogram per measure, the
//! numbers per route, and those of the live-event stream.

use std::collections::BTreeMap;

/// Each bucket is this much wider than the one before it, so a value read back from its bucket is
/// at most 5% off.
const RATIO: f64 = 1.1;
/// Buckets above 0: 1.1^259 is about 5e10, hours in microseconds and tens of GB in bytes. Larger
/// values go in the last one; `max` stays exact.
const BUCKETS: usize = 260;

/// A log-bucket histogram of non-negative integers: fixed memory, exact count and largest value,
/// percentiles within 10%.
#[derive(Debug, Clone)]
pub struct Histogram {
    /// `[0]` holds the zeros; `[i]` for `i >= 1` holds `[1.1^(i-1), 1.1^i)`.
    buckets: Box<[u64; BUCKETS + 1]>,
    count: u64,
    max: u64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            buckets: Box::new([0; BUCKETS + 1]),
            count: 0,
            max: 0,
        }
    }
}

fn bucket_of(value: u64) -> usize {
    if value == 0 {
        return 0;
    }
    let index = ((value as f64).ln() / RATIO.ln()).floor() as usize + 1;
    index.min(BUCKETS)
}

/// The value a bucket stands for: its only integer when it holds one, else its middle.
fn value_of(bucket: usize) -> f64 {
    if bucket == 0 {
        return 0.0;
    }
    let low = RATIO.powi(bucket as i32 - 1);
    let high = RATIO.powi(bucket as i32);
    let (first, last) = (low.ceil(), high.ceil() - 1.0);
    if first == last {
        first
    } else {
        (low + high) / 2.0
    }
}

impl Histogram {
    pub fn record(&mut self, value: u64) {
        self.buckets[bucket_of(value)] += 1;
        self.count += 1;
        self.max = self.max.max(value);
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn max(&self) -> u64 {
        self.max
    }

    /// The value at quantile `q` (0 to 1), never above the largest value; 0 when empty.
    pub fn quantile(&self, q: f64) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let rank = ((q.clamp(0.0, 1.0) * self.count as f64).ceil() as u64).clamp(1, self.count);
        let mut seen = 0;
        for (bucket, n) in self.buckets.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return value_of(bucket).min(self.max as f64);
            }
        }
        self.max as f64
    }

    pub fn median(&self) -> f64 {
        self.quantile(0.5)
    }

    pub fn p95(&self) -> f64 {
        self.quantile(0.95)
    }
}

/// The numbers of one route and method.
#[derive(Debug, Clone, Default)]
pub struct RouteStats {
    pub statuses: BTreeMap<u16, u64>,
    /// Microseconds.
    pub time_us: Histogram,
    pub bytes: Histogram,
    pub statements: Histogram,
}

/// One answered request, as the middleware measured it.
#[derive(Debug, Clone)]
pub struct Measured {
    pub route: String,
    pub method: String,
    pub status: u16,
    pub time_us: u64,
    pub bytes: u64,
    pub statements: u64,
}

impl RouteStats {
    pub fn record(&mut self, m: &Measured) {
        *self.statuses.entry(m.status).or_default() += 1;
        self.time_us.record(m.time_us);
        self.bytes.record(m.bytes);
        self.statements.record(m.statements);
    }

    pub fn count(&self) -> u64 {
        self.time_us.count()
    }
}

/// The live-event stream (`/api/events`), which stays open and so has no time of its own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveStats {
    pub open: u64,
    pub connections_total: u64,
    /// Events sent; keep-alive comments aren't counted.
    pub events_sent: u64,
    /// All bytes sent, keep-alives included.
    pub bytes: u64,
}

/// The number of events in a chunk of a server-sent event stream: blocks with an `event:` or
/// `data:` line. A keep-alive is a comment only, and doesn't count.
pub fn count_events(chunk: &[u8]) -> u64 {
    let text = String::from_utf8_lossy(chunk);
    text.split("\n\n")
        .filter(|block| {
            block
                .lines()
                .any(|line| line.starts_with("event:") || line.starts_with("data:"))
        })
        .count() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn within_ten_percent(got: f64, want: f64) -> bool {
        (got - want).abs() <= want * 0.10
    }

    #[test]
    fn an_empty_histogram_reads_zero() {
        let h = Histogram::default();
        assert_eq!(h.count(), 0);
        assert_eq!(h.max(), 0);
        assert_eq!(h.median(), 0.0);
        assert_eq!(h.p95(), 0.0);
    }

    #[test]
    fn small_integers_read_back_exactly() {
        let mut h = Histogram::default();
        for v in [0, 1, 2, 3, 4, 5, 6, 7, 8, 9] {
            h.record(v);
        }
        assert_eq!(h.count(), 10);
        assert_eq!(h.max(), 9);
        assert_eq!(h.median(), 4.0);
        assert_eq!(h.quantile(1.0), 9.0);
        assert_eq!(h.quantile(0.0), 0.0);
    }

    #[test]
    fn percentiles_are_within_ten_percent_and_max_is_exact() {
        let mut h = Histogram::default();
        let values: Vec<u64> = (1..=1000).map(|i| i * 137).collect();
        for v in &values {
            h.record(*v);
        }
        assert_eq!(h.count(), 1000);
        assert_eq!(h.max(), 137_000);
        assert!(
            within_ten_percent(h.median(), 500.0 * 137.0),
            "{}",
            h.median()
        );
        assert!(within_ten_percent(h.p95(), 950.0 * 137.0), "{}", h.p95());
        assert!(h.quantile(1.0) <= 137_000.0);
    }

    #[test]
    fn a_huge_value_lands_in_the_last_bucket_and_keeps_its_max() {
        let mut h = Histogram::default();
        h.record(u64::MAX);
        assert_eq!(h.max(), u64::MAX);
        assert_eq!(h.count(), 1);
        assert!(h.median() > 1e10);
    }

    #[test]
    fn route_stats_count_statuses() {
        let mut s = RouteStats::default();
        for status in [200, 200, 404] {
            s.record(&Measured {
                route: "/r".into(),
                method: "GET".into(),
                status,
                time_us: 10,
                bytes: 5,
                statements: 2,
            });
        }
        assert_eq!(s.count(), 3);
        assert_eq!(s.statuses[&200], 2);
        assert_eq!(s.statuses[&404], 1);
        assert_eq!(s.statements.median(), 2.0);
    }

    #[test]
    fn keep_alives_are_not_events() {
        assert_eq!(count_events(b":\n\n"), 0);
        assert_eq!(count_events(b"event: queue_changed\ndata: {}\n\n"), 1);
        assert_eq!(count_events(b"data: a\n\ndata: b\n\n:\n\n"), 2);
    }
}
