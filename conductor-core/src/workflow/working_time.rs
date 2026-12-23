//! Working time: a span of time less the waits in it.

use runkon_stats::interval::{subtract, total};
use runkon_stats::Interval;

/// The milliseconds of `span` that aren't in any of `waits`. The waits may come in any order,
/// overlap, and reach outside the span.
pub(crate) fn working_ms(span: Interval, waits: &[Interval]) -> i64 {
    total(&subtract(&[span], waits)).num_milliseconds()
}

#[cfg(test)]
mod tests {
    use chrono::DateTime;

    use super::*;

    /// From second `from` to second `to` after a fixed start.
    fn span(from: i64, to: i64) -> Interval {
        let at = |s: i64| DateTime::from_timestamp(1_796_200_000 + s, 0).unwrap();
        Interval::new(at(from), at(to))
    }

    #[test]
    fn overlapping_waits_count_once() {
        let waits = [span(20, 50), span(10, 30), span(25, 28)];
        assert_eq!(working_ms(span(0, 100), &waits), 60_000);
        assert_eq!(working_ms(span(0, 100), &[]), 100_000);
    }

    #[test]
    fn only_the_part_of_a_wait_inside_the_span_counts() {
        let waits = [span(-10, 5), span(90, 200), span(300, 400)];
        assert_eq!(working_ms(span(0, 100), &waits), 85_000);
        assert_eq!(working_ms(span(0, 100), &[span(-10, 200)]), 0);
    }

    #[test]
    fn an_empty_span_has_no_working_time() {
        assert_eq!(working_ms(span(5, 5), &[span(0, 10)]), 0);
        assert_eq!(working_ms(span(5, 5), &[]), 0);
        // One that ends before it starts is empty too.
        assert_eq!(working_ms(span(5, 1), &[]), 0);
    }
}
