//! The pipeline script test files nearest to a change (#4773), which `ticket-to-pr`'s first
//! verify runs in place of every affected file ([`super::script_select`]) when verify.toml says
//! `script_tests_before_pr = "near"`. CI runs the rest once the PR is open.
//!
//! Only changed paths under `.conductor/` or `pipeline/` count; a change with none (Rust only)
//! has no near file. For each one:
//!
//! - **a test file** `.conductor/tests/test-X.sh` that still exists: itself;
//! - **a script** `.conductor/scripts/<name>.sh` or `.py`: `test-<name>.sh` and every
//!   `test-<name>-*.sh` that exists. A shared library `lib-foo.sh` so gives only
//!   `test-lib-foo.sh`, not the dozens of tests that source it;
//! - **any of them**, a workflow, an agent brief or a prompt included: the [`RULE_CHECKS`] that
//!   exist (a downstream base may lack one).
//!
//! The run is the check [`NAME`], `pipeline script tests (near)`, which is not a pass of
//! `pipeline script tests`: no later step that looks for that check by its name takes it as one.
//!
//! The rule checks are the files that check a rule over all scripts or briefs. Any change can
//! break them, and each only reads files with grep, with no scratch repo and no conductor run,
//! so they take seconds.

use std::collections::BTreeSet;
use std::path::Path;

use super::script_select::Selection;

/// The check name of a run of the near files only.
pub const NAME: &str = "pipeline script tests (near)";

const TESTS_DIR: &str = ".conductor/tests";
const TESTS_PREFIX: &str = ".conductor/tests/";
const SCRIPTS_PREFIX: &str = ".conductor/scripts/";

/// The test files that check a rule over every script or brief: near to any pipeline change.
pub const RULE_CHECKS: [&str; 4] = [
    // No pipe into an early-exit grep under pipefail (#3692).
    "test-script-lint.sh",
    // No script guesses from `{{` whether a value is set (#4630).
    "test-no-placeholder-checks.sh",
    // Every script reads PRIOR_CONTEXTS through env_value (#4413).
    "test-prior-contexts-reads.sh",
    // The rules every editing or posting agent brief carries (#4142).
    "test-agent-briefs.sh",
];

/// The near test files (basenames, sorted) of the change `changed` (repo-relative paths), out
/// of `tests`, the basenames of the `test-*.sh` files that exist.
pub fn near(changed: &[String], tests: &BTreeSet<String>) -> Vec<String> {
    let mut out = BTreeSet::new();
    let mut pipeline = false;
    for path in changed
        .iter()
        .filter(|p| p.starts_with(".conductor/") || p.starts_with("pipeline/"))
    {
        pipeline = true;
        if let Some(name) = path.strip_prefix(TESTS_PREFIX) {
            if !name.contains('/') && tests.contains(name) {
                out.insert(name.to_string());
            }
        } else if let Some(name) = path.strip_prefix(SCRIPTS_PREFIX) {
            let stem = name
                .strip_suffix(".sh")
                .or_else(|| name.strip_suffix(".py"))
                .filter(|s| !s.contains('/'));
            if let Some(stem) = stem {
                let own = format!("test-{stem}.sh");
                let part = format!("test-{stem}-");
                out.extend(
                    tests
                        .iter()
                        .filter(|t| **t == own || t.starts_with(&part))
                        .cloned(),
                );
            }
        }
    }
    if pipeline {
        out.extend(
            RULE_CHECKS
                .iter()
                .filter(|t| tests.contains(**t))
                .map(|t| t.to_string()),
        );
    }
    out.into_iter().collect()
}

/// The basenames of the `test-*.sh` files of `repo`'s `.conductor/tests`; none when it can't be
/// read.
pub fn list_tests(repo: &Path) -> BTreeSet<String> {
    let Ok(entries) = std::fs::read_dir(repo.join(TESTS_DIR)) else {
        return BTreeSet::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("test-") && n.ends_with(".sh"))
        .collect()
}

/// How many of the `affected` files are not `near`, so left to CI. For a selection of every
/// file, that is the `total` test files less the near ones.
pub fn left_to_ci(affected: &Selection, near: &[String], total: usize) -> usize {
    match affected {
        Selection::Files { files, .. } => files.iter().filter(|f| !near.contains(f)).count(),
        Selection::All { .. } => total.saturating_sub(near.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: [&str; 4] = RULE_CHECKS;

    fn tests_of(names: &[&str]) -> BTreeSet<String> {
        names
            .iter()
            .map(|n| n.to_string())
            .chain(RULES.iter().map(|n| n.to_string()))
            .collect()
    }

    fn near_of(changed: &[&str], tests: &[&str]) -> Vec<String> {
        let changed: Vec<String> = changed.iter().map(|c| c.to_string()).collect();
        near(&changed, &tests_of(tests))
    }

    fn with_rules(files: &[&str]) -> Vec<String> {
        let mut v: Vec<String> = files
            .iter()
            .chain(RULES.iter())
            .map(|n| n.to_string())
            .collect();
        v.sort();
        v.dedup();
        v
    }

    #[test]
    fn a_changed_test_file_is_near_itself() {
        assert_eq!(
            near_of(
                &[".conductor/tests/test-verify.sh"],
                &["test-verify.sh", "test-verify-override.sh"]
            ),
            with_rules(&["test-verify.sh"])
        );
    }

    #[test]
    fn a_script_with_one_test_file() {
        assert_eq!(
            near_of(
                &[".conductor/scripts/push-and-pr.sh"],
                &["test-push-and-pr.sh", "test-verify.sh"]
            ),
            with_rules(&["test-push-and-pr.sh"])
        );
    }

    #[test]
    fn a_script_with_several_test_files() {
        assert_eq!(
            near_of(
                &[".conductor/scripts/verify.sh"],
                &[
                    "test-verify.sh",
                    "test-verify-a.sh",
                    "test-verify-b.sh",
                    "test-verifyx.sh",
                    "test-push-and-pr.sh",
                ]
            ),
            with_rules(&["test-verify.sh", "test-verify-a.sh", "test-verify-b.sh"])
        );
    }

    #[test]
    fn a_python_script_is_near_its_tests() {
        assert_eq!(
            near_of(
                &[".conductor/scripts/pr_ready.py"],
                &[
                    "test-pr_ready.sh",
                    "test-pr_ready-rules.sh",
                    "test-other.sh"
                ]
            ),
            with_rules(&["test-pr_ready.sh", "test-pr_ready-rules.sh"])
        );
    }

    #[test]
    fn a_shared_library_is_near_only_its_own_test() {
        assert_eq!(
            near_of(
                &[".conductor/scripts/lib-gh-retry.sh"],
                &[
                    "test-lib-gh-retry.sh",
                    "test-push-and-pr.sh",
                    "test-verify.sh"
                ]
            ),
            with_rules(&["test-lib-gh-retry.sh"])
        );
    }

    #[test]
    fn a_workflow_or_an_agent_file_is_near_only_the_rule_checks() {
        for path in [
            ".conductor/workflows/ticket-to-pr.wf",
            ".conductor/agents/implement.md",
            "pipeline/README.md",
        ] {
            assert_eq!(
                near_of(&[path], &["test-verify.sh", "test-ticket-to-pr.sh"]),
                with_rules(&[]),
                "{path}"
            );
        }
    }

    #[test]
    fn a_rust_only_change_has_no_near_file() {
        assert!(near_of(
            &["conductor-core/src/lib.rs", "docs/README.md"],
            &["test-verify.sh"]
        )
        .is_empty());
        assert!(near_of(&[], &["test-verify.sh"]).is_empty());
    }

    #[test]
    fn a_deleted_test_file_and_a_missing_rule_check_are_not_near() {
        let changed = vec![".conductor/tests/test-gone.sh".to_string()];
        let tests: BTreeSet<String> = ["test-verify.sh", "test-script-lint.sh"]
            .iter()
            .map(|n| n.to_string())
            .collect();
        assert_eq!(near(&changed, &tests), vec!["test-script-lint.sh"]);
    }

    #[test]
    fn left_to_ci_counts_the_affected_files_that_are_not_near() {
        let near = vec!["test-a.sh".to_string(), "test-script-lint.sh".to_string()];
        let files = |f: &[&str]| Selection::Files {
            files: f.iter().map(|n| n.to_string()).collect(),
            total: 10,
            why: Vec::new(),
        };
        assert_eq!(
            left_to_ci(&files(&["test-a.sh", "test-b.sh", "test-c.sh"]), &near, 10),
            2
        );
        assert_eq!(left_to_ci(&files(&["test-a.sh"]), &near, 10), 0);
        let all = Selection::All {
            reason: ".conductor/tests/lib.sh changed".to_string(),
        };
        assert_eq!(left_to_ci(&all, &near, 10), 8);
    }

    /// The rule checks are a list in the code: each must still be a file of conductor-ai's
    /// `.conductor/tests`.
    #[test]
    fn every_rule_check_exists() {
        let repo = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.."));
        let tests = list_tests(repo);
        for check in RULE_CHECKS {
            assert!(
                tests.contains(check),
                "RULE_CHECKS names {check}, which is not in {TESTS_DIR}: take it off the list or \
                 point it at the file that checks that rule now"
            );
        }
    }
}
