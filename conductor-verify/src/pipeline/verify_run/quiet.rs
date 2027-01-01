//! Quiet commands (#4619): a repo command that passed after a minute or more without saying
//! what it was doing gets one warning, so the repo learns that its script lacks progress lines.
//!
//! Only the repo's own commands are judged (`[commands]` and the `[[test_when]]` suites), only
//! after a pass, and only in a script step: outside one a script's events go nowhere, so verify
//! can't tell. Progress is a valid progress line of the command's own, a `progress` event or
//! nextest's counter ([`super::progress::Feed`]); a wait says why a command is quiet, not how far
//! it is, so it doesn't count. The warning never changes the result.
//!
//! The decision is a pure function of the command, the time it ran and what its feed saw, so it
//! is tested without a real wait.

use std::ffi::OsStr;
use std::time::Duration;

use super::cut60;

/// How long a command may run without progress before it gets the warning.
pub(super) const QUIET_AFTER: Duration = Duration::from_secs(60);

/// What one run of a command showed about its progress.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Quiet {
    /// It reported progress: its own valid line, a `progress` event or nextest's counter.
    pub(super) progressed: bool,
    /// It printed a progress line that isn't valid.
    pub(super) invalid_line: bool,
}

/// The warning for `command`, which passed after running `ran` with `quiet`'s progress; `None`
/// when it reported progress or ran less than `after`.
pub(super) fn quiet_warning(
    command: &str,
    ran: Duration,
    quiet: &Quiet,
    after: Duration,
) -> Option<String> {
    if quiet.progressed || ran < after {
        return None;
    }
    let command: String = command
        .chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    let invalid = if quiet.invalid_line {
        " (it printed a progress line that isn't valid)"
    } else {
        ""
    };
    Some(format!(
        "{} ran {} and never said what it was doing{invalid}: see \"Progress\" in pipeline/README.md",
        cut60(command.trim()),
        ran_text(ran)
    ))
}

/// The runs of one `[[test_when]]` suite taken together: the longest run's time, and the
/// progress any run showed. `None` when no run could be judged.
pub(super) fn combined(runs: &[(Duration, Quiet)]) -> Option<(Duration, Quiet)> {
    runs.iter().copied().reduce(|(a_ran, a), (b_ran, b)| {
        (
            a_ran.max(b_ran),
            Quiet {
                progressed: a.progressed || b.progressed,
                invalid_line: a.invalid_line || b.invalid_line,
            },
        )
    })
}

/// `d` in whole seconds: `59s`, `1m 0s`, `4m 10s`, `1h 2m 3s`.
pub(super) fn ran_text(d: Duration) -> String {
    let secs = d.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}h {m}m {s}s")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

/// When a quiet command is warned about: after [`QUIET_AFTER`] in a script step, that is with
/// `RUNKON_EVENT` (`event_command`) set and not empty and the step's events file (`relay`);
/// `None` otherwise, since verify can't tell then.
pub(super) fn quiet_after_in(event_command: Option<&OsStr>, relay: bool) -> Option<Duration> {
    (event_command.is_some_and(|c| !c.is_empty()) && relay).then_some(QUIET_AFTER)
}

#[cfg(test)]
mod tests;
