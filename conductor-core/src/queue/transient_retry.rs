//! The runner's own retries of a merge that failed on a transient GitHub error (#4265).
//!
//! When a merge-lane run (`verify-and-merge`, `prepare-merge` or `merge-prepared`) fails and its
//! failed step's stderr has the line `lib-gh-retry.sh` writes when it gives up on a transient
//! error ([`GH_RETRY_GAVE_UP_MARKER`](crate::workflow::GH_RETRY_GAVE_UP_MARKER)), the item parks
//! without asking a person, and the runner runs its merge again after [`retry_delay`]: 3 minutes
//! the first time, 6 the second. At most [`MAX_TRANSIENT_RETRIES`] since a person last approved
//! or retried the item; the next failure parks it for a person, with [`with_retry_note`] on its
//! reason.

use chrono::Duration;

/// How many times the runner retries a merge itself before a failure parks it for a person.
pub const MAX_TRANSIENT_RETRIES: u32 = 2;

/// The wait before the first retry; the n-th waits n times as long.
pub const RETRY_DELAY_MINUTES: i64 = 3;

/// The wait before the `nth` automatic retry (1-based): 3 minutes, then 6.
pub fn retry_delay(nth: u32) -> Duration {
    Duration::minutes(RETRY_DELAY_MINUTES * i64::from(nth.max(1)))
}

/// Whether an item the runner already retried `done` times may be retried once more.
pub fn may_retry(done: u32) -> bool {
    done < MAX_TRANSIENT_RETRIES
}

/// The note on the reason of a park after `times` automatic retries, with its leading space:
/// ` (retried automatically 2 times after a transient GitHub error)`. Empty for none.
pub fn retry_note(times: u32) -> String {
    match times {
        0 => String::new(),
        1 => " (retried automatically 1 time after a transient GitHub error)".to_string(),
        n => format!(" (retried automatically {n} times after a transient GitHub error)"),
    }
}

/// `reason` with the [`retry_note`] for `times` automatic retries.
pub fn with_retry_note(reason: &str, times: u32) -> String {
    format!("{reason}{}", retry_note(times))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delays_are_three_then_six_minutes() {
        assert_eq!(retry_delay(1), Duration::minutes(3));
        assert_eq!(retry_delay(2), Duration::minutes(6));
    }

    #[test]
    fn two_retries_at_most() {
        assert!(may_retry(0));
        assert!(may_retry(1));
        assert!(!may_retry(2));
    }

    #[test]
    fn the_note_is_singular_plural_or_absent() {
        assert_eq!(with_retry_note("boom", 0), "boom");
        assert_eq!(
            with_retry_note("boom", 1),
            "boom (retried automatically 1 time after a transient GitHub error)"
        );
        assert_eq!(
            with_retry_note("verify-and-merge: could not read the comments of PR #7", 2),
            "verify-and-merge: could not read the comments of PR #7 (retried automatically 2 \
             times after a transient GitHub error)"
        );
    }
}
