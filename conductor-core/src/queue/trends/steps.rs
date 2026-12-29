//! Which part of a ticket's time a script step is, and which steps belong together in the totals
//! per step (#4383): the one table of step names behind `GET /api/queue/trends`.
//!
//! The role decides first: only a script step is classed by its name, so `verify-acceptance` as an
//! agent step is `agent`.

use runkon_flow::constants::STEP_ROLE_SCRIPT;
use serde::{Deserialize, Serialize};

/// A part of a ticket's time. Each moment counts once, for the first of these that applies, in
/// this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Part {
    /// An agent step works.
    Agent,
    /// A build, test or lint script of the pipeline works.
    Tests,
    /// A step waits for GitHub's checks, or a recorded `external` wait.
    Ci,
    /// A recorded wait for a place in a pool.
    Pool,
    /// A gate waits for a person.
    Person,
    /// Any other script step.
    Other,
}

impl Part {
    /// Every part, in the order that decides which one a moment counts for.
    pub const ALL: [Part; 6] = [
        Part::Agent,
        Part::Tests,
        Part::Ci,
        Part::Pool,
        Part::Person,
        Part::Other,
    ];
}

/// A step name, or a pattern with one `*` that stands for at least one character.
type Pattern = &'static str;

/// The script steps that are `tests`. `precheck-tests` is no longer called, but older runs have
/// it.
const TESTS: &[Pattern] = &[
    "verify",
    "verify-*",
    "precheck-tests",
    "analyze-lint",
    "merged-build",
    "merged-suites",
    "merged-base-suites",
    "fixed-suites",
    "resolved-suites",
];

/// The script steps that are `ci`: they wait for GitHub's checks, or for CI's results before
/// approval-checks and merged-checks run what is left (#4617). Those checks steps stay `other`,
/// as acceptance-checks does: a run stored before the split waited for CI in the same step.
const CI: &[Pattern] = &[
    "wait-for-*-checks",
    "wait-for-approval-results",
    "wait-for-merged-results",
];

/// The steps that count together in the totals per step, with the group's name: the build, test
/// and lint steps of `verify` are `verify`, and so is merge-prepared's `merged-build` (#4595), its
/// build before the suites; the four `*-suites` steps are `merged-suites`.
/// Any other step is its own group.
const GROUPS: &[(&str, &str)] = &[
    ("verify", "verify"),
    ("verify-build", "verify"),
    ("verify-test", "verify"),
    ("verify-lint", "verify"),
    ("merged-build", "verify"),
    ("merged-suites", "merged-suites"),
    ("merged-base-suites", "merged-suites"),
    ("fixed-suites", "merged-suites"),
    ("resolved-suites", "merged-suites"),
];

/// Whether `name` matches `pattern`.
fn matches(pattern: Pattern, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((prefix, suffix)) => {
            name.len() > prefix.len() + suffix.len()
                && name.starts_with(prefix)
                && name.ends_with(suffix)
        }
    }
}

/// The part of a working step `name` with the role `role`: `tests`, `ci` or `other` for a script
/// by its name, `agent` for any other role. Gates and the steps that only hold others (`workflow`,
/// `foreach`, `loop`) aren't asked about.
pub fn class(name: &str, role: &str) -> Part {
    if role != STEP_ROLE_SCRIPT {
        Part::Agent
    } else if TESTS.iter().any(|p| matches(p, name)) {
        Part::Tests
    } else if CI.iter().any(|p| matches(p, name)) {
        Part::Ci
    } else {
        Part::Other
    }
}

/// The group of the step `name` in the totals per step.
pub fn group(name: &str) -> &str {
    GROUPS
        .iter()
        .find(|(step, _)| *step == name)
        .map_or(name, |(_, group)| group)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tests_step_of_the_table_is_tests_as_a_script() {
        for name in [
            "verify",
            "verify-build",
            "verify-test",
            "verify-lint",
            "verify-device",
            "verify-acceptance",
            "precheck-tests",
            "analyze-lint",
            "merged-build",
            "merged-suites",
            "merged-base-suites",
            "fixed-suites",
            "resolved-suites",
        ] {
            assert_eq!(class(name, "script"), Part::Tests, "{name}");
        }
    }

    #[test]
    fn a_wait_for_checks_script_is_ci() {
        for name in ["wait-for-pr-checks", "wait-for-base-checks"] {
            assert_eq!(class(name, "script"), Part::Ci, "{name}");
        }
        assert_eq!(class("wait-for--checks", "script"), Part::Other);
        assert_eq!(class("wait-for-checks", "script"), Part::Other);
    }

    /// The waits for CI's results split from approval-checks and merged-checks (#4617) are `ci`;
    /// the checks steps stay `other`, on both shapes.
    #[test]
    fn the_wait_for_ci_s_results_is_ci_and_the_checks_are_other() {
        for name in ["wait-for-approval-results", "wait-for-merged-results"] {
            assert_eq!(class(name, "script"), Part::Ci, "{name}");
        }
        for name in ["approval-checks", "merged-checks", "wait-for-other-results"] {
            assert_eq!(class(name, "script"), Part::Other, "{name}");
        }
    }

    #[test]
    fn the_role_decides_before_the_name() {
        assert_eq!(class("verify-acceptance", "actor"), Part::Agent);
        assert_eq!(class("verify-acceptance", "agent"), Part::Agent);
        assert_eq!(class("verify", "reviewer"), Part::Agent);
        assert_eq!(class("wait-for-pr-checks", "actor"), Part::Agent);
    }

    #[test]
    fn a_script_not_in_the_table_is_other() {
        for name in ["frobnicate", "push", "verifyx", "verify-", "merge-suites"] {
            assert_eq!(class(name, "script"), Part::Other, "{name}");
        }
    }

    #[test]
    fn verify_and_the_suites_have_one_group_each() {
        for name in [
            "verify",
            "verify-build",
            "verify-test",
            "verify-lint",
            "merged-build",
        ] {
            assert_eq!(group(name), "verify", "{name}");
        }
        for name in [
            "merged-suites",
            "merged-base-suites",
            "fixed-suites",
            "resolved-suites",
        ] {
            assert_eq!(group(name), "merged-suites", "{name}");
        }
        for name in [
            "verify-device",
            "verify-acceptance",
            "implement",
            "precheck-tests",
        ] {
            assert_eq!(group(name), name, "{name}");
        }
    }
}
