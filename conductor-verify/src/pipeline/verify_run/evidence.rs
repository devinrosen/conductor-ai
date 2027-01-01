//! What already ran on the commit under test (#4364), for `conductor pipeline acceptance-checks`:
//! the checks verify recorded as passed in the PR body, and what CI reports that it ran.
//! acceptance-checks.sh gathers both and writes them to one JSON file:
//!
//! ```json
//! {"head": "<sha>",
//!  "verified": ["cargo fmt"], "verified_note": "",
//!  "ci": {"base": "<sha>",
//!         "checks": {"cargo fmt": {"result": "pass", "job": "Format", "url": "https://…"}},
//!         "tests": {"result": "pass", "job": "Test", "url": "https://…", "note": "",
//!                   "passed_file": "/…/passed-tests.txt", "failed_file": "/…/failed-tests.txt"}},
//!  "ci_note": ""}
//! ```
//!
//! `verified` and `ci` are null when there is nothing to go by, and the notes say why. Whatever
//! can't be read counts as absent: a check then runs on the machine. `pipeline verify` never uses
//! evidence.
//!
//! A `ran: <check>` step CI failed on the commit fails the check, also when verify passed it
//! here, and also for a name verify doesn't have (#4780): the repo declared that CI's result for
//! it counts. A skipped, cancelled or unfinished step changes nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::test_list::{parse_lines, TestId};

/// The name prefix of verify's test checks, which CI proves with its list of passed tests.
pub(super) const NEXTEST_PREFIX: &str = "cargo nextest -p ";

/// What CI says about one check.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CiResult {
    Pass,
    Fail,
    Pending,
    /// Skipped, cancelled, or a value this version doesn't know.
    #[default]
    #[serde(other)]
    NotRun,
}

/// One `ran: <check>` step of CI.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct CiCheck {
    pub result: CiResult,
    pub job: String,
    pub url: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CiTestsJson {
    result: String,
    job: String,
    url: String,
    note: String,
    passed_file: Option<PathBuf>,
    failed_file: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CiJson {
    base: String,
    checks: BTreeMap<String, CiCheck>,
    tests: CiTestsJson,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct EvidenceJson {
    head: String,
    verified: Option<BTreeSet<String>>,
    verified_note: String,
    ci: Option<CiJson>,
    ci_note: String,
}

/// The tests CI ran on the commit.
#[derive(Debug, Clone, Default)]
pub struct CiTests {
    pub passed: BTreeSet<TestId>,
    pub failed: BTreeSet<TestId>,
    pub job: String,
    pub url: String,
}

/// What CI reports for the commit.
#[derive(Debug, Clone)]
pub struct CiReport {
    /// The base commit CI merged the head with, "" when it doesn't say.
    pub base: String,
    pub checks: BTreeMap<String, CiCheck>,
    /// The tests, or why there is no list of them.
    pub tests: Result<CiTests, String>,
}

/// The evidence for one commit.
#[derive(Debug, Clone, Default)]
pub struct Evidence {
    pub verified: Option<BTreeSet<String>>,
    verified_note: String,
    pub ci: Option<CiReport>,
    ci_note: String,
}

/// What the evidence says about a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// It has to run, and why the evidence doesn't cover it.
    Run(String),
    /// verify passed it on this commit.
    Verified,
    CiPassed(CiCheck),
    CiFailed(CiCheck),
}

/// `note`, or `default` when it is blank.
fn or_default(note: &str, default: &str) -> String {
    if note.trim().is_empty() {
        default.to_string()
    } else {
        note.trim().to_string()
    }
}

impl Evidence {
    /// No evidence, with the same reason for both kinds.
    pub fn none(why: &str) -> Evidence {
        Evidence {
            verified_note: why.to_string(),
            ci_note: why.to_string(),
            ..Evidence::default()
        }
    }

    /// The evidence in `path` for the commit `head`. A file that can't be read, or one for
    /// another commit, is no evidence.
    pub fn load(path: &Path, head: &str) -> Evidence {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => return Evidence::none(&format!("the evidence could not be read: {e}")),
        };
        let json: EvidenceJson = match serde_json::from_str(&text) {
            Ok(j) => j,
            Err(e) => return Evidence::none(&format!("the evidence could not be read: {e}")),
        };
        if head.is_empty() || json.head != head {
            return Evidence::none("the evidence is for another commit");
        }
        Evidence {
            verified: json.verified,
            verified_note: json.verified_note,
            ci: json.ci.map(|c| CiReport {
                base: c.base,
                checks: c.checks,
                tests: read_tests(c.tests),
            }),
            ci_note: json.ci_note,
        }
    }

    /// Why verify's record doesn't cover `check`; `None` when it does. `same_scope`: verify's
    /// run of it covered everything this one would.
    pub(super) fn not_verified(&self, check: &str, same_scope: bool) -> Option<String> {
        match &self.verified {
            None => Some(or_default(
                &self.verified_note,
                "verify recorded no pass on this commit",
            )),
            Some(p) if !p.contains(check) => {
                Some("verify didn't record it as passed on this commit".to_string())
            }
            Some(_) if !same_scope => {
                Some("verify ran it for fewer changed files on this commit".to_string())
            }
            Some(_) => None,
        }
    }

    /// Why there is no list of the tests CI passed, or the list.
    pub(super) fn ci_tests(&self) -> Result<&CiTests, String> {
        match &self.ci {
            None => Err(or_default(&self.ci_note, "no CI result was read")),
            Some(c) => c.tests.as_ref().map_err(Clone::clone),
        }
    }

    /// The `ran:` steps CI failed on this commit, by check name; none without a CI report.
    pub fn ci_failures(&self) -> impl Iterator<Item = (&String, &CiCheck)> {
        self.ci
            .iter()
            .flat_map(|c| c.checks.iter())
            .filter(|(_, c)| c.result == CiResult::Fail)
    }

    /// What the evidence says about `check`, any but the nextest ones, whose tests are compared
    /// one by one. A failure in CI comes first (#4780), then verify's record: with a pass in it,
    /// CI's pass or an unfinished step doesn't matter.
    pub fn verdict(&self, check: &str, same_scope: bool) -> Verdict {
        if let Some(failed) = self
            .ci
            .as_ref()
            .and_then(|c| c.checks.get(check))
            .filter(|c| c.result == CiResult::Fail)
        {
            return Verdict::CiFailed(failed.clone());
        }
        let Some(verify) = self.not_verified(check, same_scope) else {
            return Verdict::Verified;
        };
        let ci = match &self.ci {
            None => or_default(&self.ci_note, "no CI result was read"),
            Some(c) => match c.checks.get(check) {
                None => format!("CI has no `ran: {check}` step on this commit"),
                Some(c) => match c.result {
                    CiResult::Pass => return Verdict::CiPassed(c.clone()),
                    CiResult::Fail => return Verdict::CiFailed(c.clone()),
                    CiResult::Pending => "CI hadn't finished it when the wait ended".to_string(),
                    CiResult::NotRun => "CI skipped it on this commit".to_string(),
                },
            },
        };
        Verdict::Run(join_reasons(&verify, &ci))
    }
}

/// Both reasons, once when they are the same.
pub(super) fn join_reasons(verify: &str, ci: &str) -> String {
    if verify == ci {
        verify.to_string()
    } else {
        format!("{verify}; {ci}")
    }
}

fn read_tests(t: CiTestsJson) -> Result<CiTests, String> {
    if t.result != "pass" {
        let default = match t.result.as_str() {
            "pending" => "CI hadn't finished its tests when the wait ended",
            "unreadable" => "CI's list of passed tests could not be read",
            _ => "CI has no list of passed tests for this commit",
        };
        return Err(or_default(&t.note, default));
    }
    let read = |path: &Option<PathBuf>| {
        let text = path
            .as_deref()
            .ok_or_else(|| "no file".to_string())
            .and_then(|p| std::fs::read_to_string(p).map_err(|e| e.to_string()))?;
        parse_lines(&text)
    };
    let unreadable = |e: String| format!("CI's list of passed tests could not be read: {e}");
    let failed = read(&t.failed_file).map_err(unreadable)?;
    let mut passed = read(&t.passed_file).map_err(unreadable)?;
    // A test in both lists failed in one of CI's runs of it.
    passed.retain(|p| !failed.contains(p));
    Ok(CiTests {
        passed,
        failed,
        job: t.job,
        url: t.url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn load(json: serde_json::Value) -> Evidence {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("evidence.json");
        std::fs::write(&p, json.to_string()).unwrap();
        Evidence::load(&p, HEAD)
    }

    fn why(v: Verdict) -> String {
        match v {
            Verdict::Run(w) => w,
            other => panic!("expected a run, got {other:?}"),
        }
    }

    #[test]
    fn verifys_record_covers_a_check_only_by_name_and_scope() {
        let e = load(serde_json::json!({"head": HEAD, "verified": ["cargo fmt"]}));
        assert_eq!(e.verdict("cargo fmt", true), Verdict::Verified);
        assert!(why(e.verdict("cargo fmt", false)).contains("fewer changed files"));
        assert!(why(e.verdict("cargo build", true)).contains("didn't record it"));
    }

    #[test]
    fn evidence_for_another_commit_or_an_unreadable_file_covers_nothing() {
        let e = load(serde_json::json!({"head": "ffff", "verified": ["cargo fmt"]}));
        assert_eq!(
            why(e.verdict("cargo fmt", true)),
            "the evidence is for another commit"
        );
        let e = Evidence::load(Path::new("/nonexistent/evidence.json"), HEAD);
        assert!(why(e.verdict("cargo fmt", true)).contains("could not be read"));
    }

    #[test]
    fn cis_steps_pass_fail_or_leave_the_check_to_the_machine() {
        let step = |r: &str| serde_json::json!({"result": r, "job": "J", "url": "https://x"});
        let e = load(serde_json::json!({"head": HEAD, "verified": null,
            "verified_note": "no record",
            "ci": {"checks": {"a": step("pass"), "b": step("fail"), "c": step("pending"),
                              "d": step("not_run"), "e": step("something new")}}}));
        assert!(matches!(e.verdict("a", true), Verdict::CiPassed(c) if c.job == "J"));
        assert!(matches!(e.verdict("b", true), Verdict::CiFailed(_)));
        assert!(why(e.verdict("c", true)).contains("hadn't finished"));
        assert!(why(e.verdict("d", true)).contains("skipped it"));
        assert!(why(e.verdict("e", true)).contains("skipped it"));
        assert_eq!(
            why(e.verdict("renamed", true)),
            "no record; CI has no `ran: renamed` step on this commit"
        );
        assert!(e.ci_tests().unwrap_err().contains("no list"));
    }

    #[test]
    fn a_failure_in_ci_goes_before_verifys_record_and_an_unfinished_step_doesnt() {
        let step = |r: &str| serde_json::json!({"result": r, "job": "J", "url": "https://x"});
        let e = load(
            serde_json::json!({"head": HEAD, "verified": ["a", "b", "c", "d"],
            "ci": {"checks": {"a": step("fail"), "b": step("pending"), "c": step("not_run"),
                              "d": step("pass"), "pipeline base tests": step("fail")}}}),
        );
        assert!(matches!(e.verdict("a", true), Verdict::CiFailed(c) if c.url == "https://x"));
        assert_eq!(e.verdict("b", true), Verdict::Verified);
        assert_eq!(e.verdict("c", true), Verdict::Verified);
        assert_eq!(e.verdict("d", true), Verdict::Verified);
        let failed: Vec<&String> = e.ci_failures().map(|(n, _)| n).collect();
        assert_eq!(failed, ["a", "pipeline base tests"]);
        assert_eq!(Evidence::none("x").ci_failures().count(), 0);
    }

    #[test]
    fn cis_test_lists_are_both_read_or_neither_counts() {
        let d = tempfile::tempdir().unwrap();
        let (p, f) = (d.path().join("p"), d.path().join("f"));
        std::fs::write(&p, "a x\na y\n").unwrap();
        std::fs::write(&f, "a y\n").unwrap();
        let with = |failed: &Path| {
            load(serde_json::json!({"head": HEAD, "ci": {"tests":
                {"result": "pass", "passed_file": p, "failed_file": failed}}}))
        };
        let e = with(&f);
        let t = e.ci_tests().unwrap();
        assert_eq!((t.passed.len(), t.failed.len()), (1, 1));
        assert!(with(&d.path().join("gone")).ci_tests().is_err());
        std::fs::write(&p, "<html>\n").unwrap();
        assert!(with(&f)
            .ci_tests()
            .unwrap_err()
            .contains("could not be read"));
    }
}
