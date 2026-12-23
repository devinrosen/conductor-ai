//! What the check found, and its text.

use std::fmt::Write;

use super::rules::{Problem, Reason};

/// How much of a statement its error line shows.
const SHORT_KEY_CHARS: usize = 100;

pub(super) struct Violation {
    pub key: String,
    pub problem: Problem,
}

pub struct Report {
    /// Statements checked. Those that differ only in values or list lengths count as one.
    checked: usize,
    /// Statements among them that SQLite couldn't explain and that name no big table.
    pub(super) not_explained: usize,
    pub(super) violations: Vec<Violation>,
    /// Bad plans that an exception allows: the statement's key and the reason.
    pub(super) excepted: Vec<(String, String)>,
    /// Exceptions whose recorded statement passes.
    pub(super) needless_exceptions: Vec<String>,
    /// Exceptions that match no recorded statement, on a full run.
    pub(super) stale_exceptions: Vec<String>,
    /// Bad plans of statements that only test code writes.
    pub(super) only_in_tests: Vec<Violation>,
}

impl Report {
    pub(super) fn new(checked: usize) -> Self {
        Self {
            checked,
            not_explained: 0,
            violations: Vec::new(),
            excepted: Vec::new(),
            needless_exceptions: Vec::new(),
            stale_exceptions: Vec::new(),
            only_in_tests: Vec::new(),
        }
    }

    pub fn passed(&self) -> bool {
        self.violations.is_empty() && self.stale_exceptions.is_empty()
    }

    /// The report's text. `verbose` also lists what was let through and why.
    pub fn text(&self, verbose: bool) -> String {
        let mut out = String::new();
        for violation in &self.violations {
            violation.write(&mut out);
        }
        for key in &self.stale_exceptions {
            line(
                &mut out,
                format_args!("error: stale query plan exception: {}", short(key)),
            );
            line(
                &mut out,
                format_args!("  No recorded statement matches it any more. Remove it: {key}\n"),
            );
        }
        for key in &self.needless_exceptions {
            line(
                &mut out,
                format_args!("note: this exception's statement passes now; remove it: {key}"),
            );
        }
        if verbose {
            for (key, reason) in &self.excepted {
                line(&mut out, format_args!("excepted: {key}\n  {reason}"));
            }
            for violation in &self.only_in_tests {
                line(
                    &mut out,
                    format_args!("left out, only in tests: {}", violation.key),
                );
            }
        }
        if self.not_explained > 0 {
            line(
                &mut out,
                format_args!(
                    "{} statements that name no big table could not be explained",
                    self.not_explained
                ),
            );
        }
        line(&mut out, format_args!("{}", self.summary()));
        out
    }

    /// The last line of the text.
    pub fn summary(&self) -> String {
        format!(
            "{} statements checked, {} violations, {} exceptions used, {} left out (only in tests)",
            self.checked,
            self.violations.len(),
            self.excepted.len(),
            self.only_in_tests.len()
        )
    }
}

impl Violation {
    fn write(&self, out: &mut String) {
        let Problem {
            table,
            reason,
            plan,
            sql,
        } = &self.problem;
        line(out, format_args!("error: query plan: {}", short(&self.key)));
        let what = match reason {
            Reason::FullRead => format!("reads all of {table}"),
            Reason::BroadSearch => format!(
                "searches {table} by a column with few different values, although the statement gives ids"
            ),
            Reason::NotExplained(e) => format!("names {table} and can't be explained: {e}"),
        };
        line(out, format_args!("  problem:   {what}"));
        let sql: Vec<&str> = sql.split_whitespace().collect();
        line(out, format_args!("  statement: {}", sql.join(" ")));
        for step in plan {
            line(out, format_args!("  plan:      {step}"));
        }
        let advice = match reason {
            Reason::FullRead => {
                "search by an id or another indexed column, or add an index (a migration)"
            }
            Reason::BroadSearch => {
                "write `+status` (or `+` before the column the plan searches by), which keeps SQLite off that index"
            }
            Reason::NotExplained(_) => "make it valid on the current schema",
        };
        line(out, format_args!("  what to do: {advice}. If the plan has to stay, add this to conductor-core/query-plan-exceptions.toml with a reason:"));
        line(
            out,
            format_args!(
                "[[exception]]\nstatement = {}\nreason = \"\"\n",
                toml::Value::String(self.key.clone())
            ),
        );
    }
}

fn line(out: &mut String, text: std::fmt::Arguments<'_>) {
    // Writing to a String can't fail.
    let _ = writeln!(out, "{text}");
}

fn short(key: &str) -> String {
    let mut short: String = key.chars().take(SHORT_KEY_CHARS).collect();
    if short.len() < key.len() {
        short.push('…');
    }
    short
}
