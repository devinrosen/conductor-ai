//! The gate every check passes before it starts (#4364): it runs, or its result comes from the
//! [`Evidence`] for this commit. A run without a [`Gate`] (`conductor pipeline verify`) runs
//! every check.
//!
//! A verified pass counts only for the same scope: a crate tested with a `[path_tests]` filter,
//! some of the script test files or fewer smokes in verify isn't covered when a base merge
//! brought in files that widen it. [`Run::same_scope`] compares the plan of the PR's own diff
//! with the plan that runs.

use std::collections::{BTreeMap, BTreeSet};
use std::mem::discriminant;

use super::evidence::{join_reasons, CiCheck, CiTests, Evidence, Verdict, NEXTEST_PREFIX};
use super::exec::{Capture, Spec};
use super::result::Recorder;
use super::test_list::{parse_nextest_list, rest_filter, TestId};
use super::{package_filter, readers, script_select, workspace_cargo, Run};
use crate::pipeline::verify_plan::VerifyPlan;

/// Where a check's result comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Source {
    /// It ran here.
    #[default]
    Ran,
    /// verify passed it on this commit.
    Verify,
    /// CI ran it on this commit.
    Ci { job: String, url: String },
}

/// Why a check ran, or where its result comes from.
#[derive(Debug, Clone, Default)]
pub(super) struct Note {
    pub source: Source,
    pub reason: String,
}

/// The evidence of a run and what it decided so far.
pub(super) struct Gate {
    pub evidence: Evidence,
    /// The plan of the PR's own diff, which is what verify ran.
    pub narrow: VerifyPlan,
    /// Run nothing: a check the evidence doesn't cover goes to `left`.
    pub list_only: bool,
    /// The checks left to run, with why.
    pub left: Vec<(String, String)>,
    pub notes: BTreeMap<String, Note>,
    /// The failing tests by check.
    pub tests: BTreeMap<String, Vec<String>>,
}

fn ci_source(job: &str, url: &str) -> Source {
    Source::Ci {
        job: job.to_string(),
        url: url.to_string(),
    }
}

impl Gate {
    pub(super) fn new(evidence: Evidence, narrow: VerifyPlan, list_only: bool) -> Gate {
        Gate {
            evidence,
            narrow,
            list_only,
            left: Vec::new(),
            notes: BTreeMap::new(),
            tests: BTreeMap::new(),
        }
    }

    fn note(&mut self, name: &str, source: Source, reason: &str) {
        self.notes.insert(
            name.to_string(),
            Note {
                source,
                reason: reason.to_string(),
            },
        );
    }
}

/// What the gate decided for a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Gated {
    Run,
    /// Recorded as passed, or left to run by a run that only lists.
    Pass,
    /// Recorded as failed.
    Fail,
}

/// What the gate decided for a crate's tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GatedTests {
    /// They run: all, or those `rest` selects, with `note` for the summary.
    Run {
        rest: Option<String>,
        note: Option<String>,
    },
    Pass,
    Fail,
}

const RUN_ALL: GatedTests = GatedTests::Run {
    rest: None,
    note: None,
};

const VERIFIED: &str = "verify passed it on this commit";

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

pub(super) fn job_name(job: &str) -> String {
    if job.is_empty() {
        "CI".to_string()
    } else {
        format!("CI job `{job}`")
    }
}

impl Run<'_> {
    /// Whether verify's run of `check` covered what this run would check.
    fn same_scope(&self, narrow: &VerifyPlan, check: &str) -> bool {
        let wide = self.plan;
        if let Some(krate) = check.strip_prefix(NEXTEST_PREFIX) {
            return !narrow.unknown_diff
                && narrow.crates.iter().any(|c| c == krate)
                && narrow.filter_for(krate) == wide.filter_for(krate);
        }
        match check {
            "workflow smokes" => {
                !narrow.unknown_diff && narrow.smoke == wide.smoke && narrow.smokes == wide.smokes
            }
            "pipeline script tests" => {
                if narrow.unknown_diff || !narrow.script_tests {
                    return false;
                }
                let of = |p: &VerifyPlan| {
                    script_select::select(&self.opts.repo, &p.changed, p.unknown_diff)
                };
                let (n, w) = (of(narrow), of(wide));
                discriminant(&n) == discriminant(&w) && n.args() == w.args()
            }
            _ => true,
        }
    }

    /// Decide whether `name` runs. Any other answer is already recorded in `rec` (a check left
    /// to run isn't, it is in [`Gate::left`]).
    pub(super) fn gate(&mut self, rec: &mut Recorder, name: &str) -> Gated {
        let verdict = match &self.gate {
            None => return Gated::Run,
            Some(g) => g.evidence.verdict(name, self.same_scope(&g.narrow, name)),
        };
        let Some(g) = self.gate.as_mut() else {
            return Gated::Run;
        };
        match verdict {
            Verdict::Verified => {
                g.note(name, Source::Verify, VERIFIED);
                rec.pass(name, VERIFIED, 0);
                Gated::Pass
            }
            Verdict::CiPassed(CiCheck { job, url, .. }) => {
                let why = format!("{} passed it on this commit", job_name(&job));
                g.note(name, ci_source(&job, &url), &why);
                rec.pass(name, &why, 0);
                Gated::Pass
            }
            Verdict::CiFailed(CiCheck { job, url, .. }) => {
                let why = format!("{} failed it on this commit", job_name(&job));
                g.note(name, ci_source(&job, &url), &why);
                rec.fail(name, &why, 0, &format!("See {url}"), &[]);
                Gated::Fail
            }
            Verdict::Run(why) if g.list_only => {
                g.left.push((name.to_string(), why));
                Gated::Pass
            }
            Verdict::Run(why) => {
                g.note(name, Source::Ran, &why);
                Gated::Run
            }
        }
    }

    /// [`Run::gate`] for `krate`'s tests, compared one by one with the tests CI ran: only those
    /// CI hasn't run are left.
    pub(super) fn gate_tests(
        &mut self,
        rec: &mut Recorder,
        name: &str,
        krate: &str,
        filter: Option<&str>,
    ) -> GatedTests {
        let (verify, ci) = match &self.gate {
            None => return RUN_ALL,
            Some(g) => (
                g.evidence
                    .not_verified(name, self.same_scope(&g.narrow, name)),
                g.evidence.ci_tests().cloned(),
            ),
        };
        let Some(g) = self.gate.as_mut() else {
            return RUN_ALL;
        };
        let Some(verify) = verify else {
            g.note(name, Source::Verify, VERIFIED);
            rec.pass(name, VERIFIED, 0);
            return GatedTests::Pass;
        };
        if g.list_only {
            let why = match ci {
                Ok(_) => verify,
                Err(ci) => join_reasons(&verify, &ci),
            };
            g.left.push((name.to_string(), why));
            return GatedTests::Pass;
        }
        let ci = match ci {
            Ok(t) => t,
            Err(why) => {
                g.note(name, Source::Ran, &join_reasons(&verify, &why));
                return RUN_ALL;
            }
        };
        self.begin(name);
        let listed = self.list_tests(krate, filter);
        if self.cancelled {
            return RUN_ALL;
        }
        self.compare_tests(rec, name, &verify, listed, &ci)
    }

    /// The tests `filter` selects of `krate` on this machine.
    pub(super) fn list_tests(
        &mut self,
        krate: &str,
        filter: Option<&str>,
    ) -> Result<BTreeSet<TestId>, String> {
        let mut args = workspace_cargo(
            &["nextest", "list"],
            &["--message-format", "json"],
            self.cfg.workspace_features_args(),
        );
        args.extend(["-E".to_string(), package_filter(krate, filter)]);
        let (out, err) = (self.log("list-out"), self.log("list-err"));
        let spec = Spec {
            program: "cargo".to_string(),
            args,
            cwd: self.opts.repo.clone(),
            env: self.env.clone(),
            timeout: self.timeout(None).map(std::time::Duration::from_secs),
            capture: Capture::Split {
                out: out.clone(),
                err: err.clone(),
            },
        };
        let ended = self.exec(&spec);
        if !ended.success() {
            let last = readers::join_trim(&readers::tail(&err, 1));
            return Err(format!("cargo nextest list {}: {last}", ended.describe()));
        }
        let text = std::fs::read(&out).map_err(|e| e.to_string())?;
        parse_nextest_list(&String::from_utf8_lossy(&text))
    }

    fn compare_tests(
        &mut self,
        rec: &mut Recorder,
        name: &str,
        verify: &str,
        listed: Result<BTreeSet<TestId>, String>,
        ci: &CiTests,
    ) -> GatedTests {
        let Some(g) = self.gate.as_mut() else {
            return RUN_ALL;
        };
        let selected = match listed {
            Ok(l) if !l.is_empty() => l,
            other => {
                let why = match other {
                    Ok(_) => "this machine lists no test to compare with CI's".to_string(),
                    Err(e) => format!("this machine's tests could not be listed ({e})"),
                };
                g.note(name, Source::Ran, &join_reasons(verify, &why));
                return RUN_ALL;
            }
        };
        let failed: Vec<String> = selected
            .intersection(&ci.failed)
            .map(TestId::to_string)
            .collect();
        if !failed.is_empty() {
            let why = format!(
                "{} test{} failed in {} on this commit",
                failed.len(),
                plural(failed.len()),
                job_name(&ci.job)
            );
            g.note(name, ci_source(&ci.job, &ci.url), &why);
            let detail = format!("Failing tests:\n{}\nSee {}", failed.join("\n"), ci.url);
            rec.fail(name, &why, 0, &detail, &failed);
            g.tests.insert(name.to_string(), failed);
            return GatedTests::Fail;
        }
        let rest: BTreeSet<TestId> = selected.difference(&ci.passed).cloned().collect();
        let (total, left) = (selected.len(), rest.len());
        if rest.is_empty() {
            let why = format!(
                "{} passed its {total} test{} on this commit",
                job_name(&ci.job),
                plural(total)
            );
            g.note(name, ci_source(&ci.job, &ci.url), &why);
            rec.pass(name, &why, 0);
            return GatedTests::Pass;
        }
        if left == total {
            let why = "CI's list of passed tests has none of its tests";
            g.note(name, Source::Ran, &join_reasons(verify, why));
            return RUN_ALL;
        }
        let filter = rest_filter(&selected, &rest);
        let mut note = format!("{left} of {total} tests aren't in CI's list of passed tests");
        if let Some(n) = &filter.note {
            note.push_str(&format!("; {n}"));
        }
        g.note(name, Source::Ran, &join_reasons(verify, &note));
        GatedTests::Run {
            rest: filter.expr,
            note: Some(note),
        }
    }

    /// Keep the failing `tests` of check `name` for the report.
    pub(super) fn failing(&mut self, name: &str, tests: &[String]) {
        if let Some(g) = self.gate.as_mut() {
            g.tests.insert(name.to_string(), tests.to_vec());
        }
    }
}
