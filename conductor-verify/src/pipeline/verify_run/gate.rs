//! The gate every check passes before it starts (#4364): it runs, or its result comes from the
//! [`Evidence`] for this commit. A run without a [`Gate`] (`conductor pipeline verify`) runs
//! every check.
//!
//! A verified pass counts only for the same scope: a crate tested with a `[path_tests]` filter,
//! some of the script test files or fewer smokes in verify isn't covered when a base merge
//! brought in files that widen it. [`Run::same_scope`] compares the plan of the PR's own diff
//! with the plan that runs.
//!
//! After verify's record and before CI's results comes what an earlier step ran and passed on
//! this commit (#4706, [`super::kept_checks`]), with the same scope ([`scope_of`]) and the same
//! deciding files. [`Run::settle`] keeps the passes of a finished stage there. A `ran:` step CI
//! failed goes before both (#4780).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::evidence::{join_reasons, CiCheck, CiTests, Evidence, Verdict, NEXTEST_PREFIX};
use super::exec::{Capture, Spec};
use super::kept_checks::{Keeper, KeptCheck, Passed};
use super::passed::short;
use super::result::{CheckRecord, Recorder};
use super::script_select::Selection;
use super::test_list::{parse_nextest_list, rest_filter, TestId};
use super::{
    clean_at, flaky, package_filter, readers, script_select, tripwire, workspace_cargo, Run,
};
use crate::pipeline::verify_plan::VerifyPlan;

/// Where a check's result comes from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Source {
    /// It ran here.
    #[default]
    Ran,
    /// verify passed it on this commit.
    Verify,
    /// An earlier step ran it and passed on this commit (#4706).
    EarlierStep { step: String, run_id: String },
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
    /// What earlier steps passed on this commit; `None` when the tree isn't clean or there is no
    /// git dir: then nothing is read or kept.
    pub keeper: Option<Keeper>,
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
    pub(super) fn new(
        evidence: Evidence,
        narrow: VerifyPlan,
        list_only: bool,
        keeper: Option<Keeper>,
    ) -> Gate {
        Gate {
            evidence,
            narrow,
            list_only,
            keeper,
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

    /// Record check `name` as passed in the earlier step that `kept` names.
    fn reuse(&mut self, rec: &mut Recorder, name: &str, kept: KeptCheck) {
        let head = self.keeper.as_ref().map_or("", Keeper::head);
        let why = format!("passed in {} on {}", kept.step, short(head));
        rec.pass(name, &format!("{why}: {}", kept.summary), 0);
        let source = Source::EarlierStep {
            step: kept.step,
            run_id: kept.run_id,
        };
        self.note(name, source, &why);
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

/// The summary of a check whose `ran:` step CI's `job` failed.
pub(super) fn ci_failed(job: &str) -> String {
    format!("{} failed it on this commit", job_name(job))
}

pub(super) fn job_name(job: &str) -> String {
    if job.is_empty() {
        "CI".to_string()
    } else {
        format!("CI job `{job}`")
    }
}

/// What check `check` covers when `plan` runs, as text to compare: a crate's `[path_tests]`
/// filter (none is not the same as any filter), the smokes, or the script test files. Empty for
/// every other check, which covers the same whatever changed.
pub(super) fn scope_of(repo: &Path, plan: &VerifyPlan, check: &str) -> String {
    if let Some(krate) = check.strip_prefix(NEXTEST_PREFIX) {
        return serde_json::json!({ "filter": plan.filter_for(krate) }).to_string();
    }
    match check {
        "workflow smokes" => {
            serde_json::json!({ "smoke": plan.smoke, "smokes": plan.smokes }).to_string()
        }
        "pipeline script tests" => {
            let selection = script_select::select(repo, &plan.changed, plan.unknown_diff);
            serde_json::json!({
                "all": matches!(selection, Selection::All { .. }),
                "files": selection.args(),
            })
            .to_string()
        }
        _ => String::new(),
    }
}

/// The checks of a finished stage that ran here: those whose pass may be kept, and those that
/// failed. A result that was reused or came from CI is in neither, nor is a skipped check.
///
/// - A stage where the schema tripwire failed keeps no pass: the tripwire only looks around
///   checks that run, so reusing them would hide its failure from the next run.
/// - `flaky tests` covers only the crates whose tests passed, so it is kept only when no check of
///   its stage failed.
fn ran_here<'r>(
    rec: &'r Recorder,
    notes: &BTreeMap<String, Note>,
) -> (Vec<&'r CheckRecord>, Vec<String>) {
    let (mut passed, mut failed) = (Vec::new(), Vec::new());
    let tripped = rec.status_of(tripwire::CHECK_NAME) == Some("fail");
    for c in &rec.checks {
        if notes.get(&c.name).is_none_or(|n| n.source != Source::Ran) {
            continue;
        }
        let partial = c.name == flaky::CHECK_NAME && rec.failed();
        match c.status.as_str() {
            "pass" if !tripped && !partial => passed.push(c),
            "fail" => failed.push(c.name.clone()),
            _ => {}
        }
    }
    (passed, failed)
}

impl Run<'_> {
    /// Whether verify's run of `check` covered what this run would check.
    fn same_scope(&self, narrow: &VerifyPlan, check: &str) -> bool {
        let planned = if let Some(krate) = check.strip_prefix(NEXTEST_PREFIX) {
            !narrow.unknown_diff && narrow.crates.iter().any(|c| c == krate)
        } else {
            match check {
                "workflow smokes" => !narrow.unknown_diff,
                "pipeline script tests" => !narrow.unknown_diff && narrow.script_tests,
                _ => true,
            }
        };
        let repo = &self.opts.repo;
        planned && scope_of(repo, narrow, check) == scope_of(repo, self.plan, check)
    }

    /// The pass an earlier step kept of check `name` that covers what this run would check.
    fn kept(&self, name: &str) -> Option<KeptCheck> {
        let keeper = self.gate.as_ref()?.keeper.as_ref()?;
        let scope = scope_of(&self.opts.repo, self.plan, name);
        keeper.find(name, &scope).cloned()
    }

    /// Keep what the finished checks of a stage passed here, for the later steps on this commit,
    /// and forget the pass of a check that failed (#4706). A pass counts only when HEAD hasn't
    /// moved and the tree is still clean. A check that was cut short isn't in `rec`.
    pub(super) fn settle(&mut self, rec: &Recorder) {
        let (repo, plan) = (self.opts.repo.as_path(), self.plan);
        let Some(g) = self.gate.as_mut() else {
            return;
        };
        let Some(keeper) = g.keeper.as_mut() else {
            return;
        };
        let (mut passed, failed) = ran_here(rec, &g.notes);
        if !passed.is_empty() && !clean_at(repo, keeper.head()) {
            passed.clear();
        }
        let passed = passed
            .into_iter()
            .map(|c| Passed {
                name: c.name.clone(),
                summary: c.summary.clone(),
                scope: scope_of(repo, plan, &c.name),
            })
            .collect();
        if let Err(e) = keeper.settle(passed, &failed) {
            self.progress.warn(&format!(
                "could not keep the checks that passed for later steps: {e}"
            ));
        }
    }

    /// Decide whether `name` runs. Any other answer is already recorded in `rec` (a check left
    /// to run isn't, it is in [`Gate::left`]).
    pub(super) fn gate(&mut self, rec: &mut Recorder, name: &str) -> Gated {
        let verdict = match &self.gate {
            None => return Gated::Run,
            Some(g) => g.evidence.verdict(name, self.same_scope(&g.narrow, name)),
        };
        let kept = match verdict {
            Verdict::Verified | Verdict::CiFailed(_) => None,
            _ => self.kept(name),
        };
        let Some(g) = self.gate.as_mut() else {
            return Gated::Run;
        };
        if let Some(kept) = kept {
            g.reuse(rec, name, kept);
            return Gated::Pass;
        }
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
                let why = ci_failed(&job);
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
        let kept = verify.as_ref().and_then(|_| self.kept(name));
        let Some(g) = self.gate.as_mut() else {
            return RUN_ALL;
        };
        let Some(verify) = verify else {
            g.note(name, Source::Verify, VERIFIED);
            rec.pass(name, VERIFIED, 0);
            return GatedTests::Pass;
        };
        if let Some(kept) = kept {
            g.reuse(rec, name, kept);
            return GatedTests::Pass;
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::verify_config::parse_verify_config;
    use crate::pipeline::verify_plan::{decide, resolve_crates, CrateFilter, WorkflowIndex};

    fn plan(changed: &[&str]) -> VerifyPlan {
        let cfg = parse_verify_config("crates = [\"core\"]\n", "verify.toml").unwrap();
        let (crates, _) = resolve_crates(&cfg, || Err("no metadata".to_string())).unwrap();
        let changed: Vec<String> = changed.iter().map(|c| c.to_string()).collect();
        decide(Some(&changed), &cfg, &crates, &WorkflowIndex::default())
    }

    #[test]
    fn a_crates_scope_is_its_filter_and_none_is_no_filter() {
        let repo = Path::new("/nonexistent");
        let of = |p: &VerifyPlan| scope_of(repo, p, "cargo nextest -p core");
        let whole = plan(&["core/src/lib.rs"]);
        let filtered = |f: &str| {
            let mut p = whole.clone();
            p.filters = vec![CrateFilter {
                krate: "core".to_string(),
                filter: f.to_string(),
            }];
            p
        };
        assert_eq!(of(&whole), of(&whole.clone()));
        assert_ne!(of(&whole), of(&filtered("")));
        assert_ne!(of(&whole), of(&filtered("null")));
        assert_ne!(of(&filtered("a")), of(&filtered("b")));
        // Another check covers the same with either.
        assert_eq!(
            scope_of(repo, &whole, "cargo fmt"),
            scope_of(repo, &filtered("a"), "cargo fmt")
        );
    }

    #[test]
    fn the_smokes_and_the_script_test_files_are_their_checks_scope() {
        let dir = tempfile::tempdir().unwrap();
        let tests = dir.path().join(".conductor/tests");
        std::fs::create_dir_all(&tests).unwrap();
        for t in ["test-a.sh", "test-b.sh"] {
            std::fs::write(tests.join(t), "case_begin x\n").unwrap();
        }
        let of = |p: &VerifyPlan| scope_of(dir.path(), p, "pipeline script tests");
        let (a, b) = (".conductor/tests/test-a.sh", ".conductor/tests/test-b.sh");
        assert_eq!(of(&plan(&[a])), of(&plan(&[a, "README.md"])));
        assert_ne!(of(&plan(&[a])), of(&plan(&[a, b])));
        assert_ne!(of(&plan(&[a])), of(&plan(&[a, ".conductor/tests/run.sh"])));

        let mut one = plan(&[a]);
        one.smoke = true;
        let mut other = one.clone();
        other.smokes = vec![crate::pipeline::verify_plan::SmokeTarget {
            workflow: "w".to_string(),
            reason: "changed".to_string(),
        }];
        let of = |p: &VerifyPlan| scope_of(dir.path(), p, "workflow smokes");
        assert_eq!(of(&one), of(&one.clone()));
        assert_ne!(of(&one), of(&other));
    }

    /// What [`ran_here`] keeps and forgets of `checks`, `(name, status, source)`.
    fn settled(checks: &[(&str, &str, Option<Source>)]) -> (Vec<String>, Vec<String>) {
        let mut rec = Recorder::default();
        let mut notes = BTreeMap::new();
        for (name, status, source) in checks {
            rec.record(name, status, "s", 1, "", &[]);
            if let Some(source) = source.clone() {
                let reason = String::new();
                notes.insert(name.to_string(), Note { source, reason });
            }
        }
        let (passed, failed) = ran_here(&rec, &notes);
        (passed.iter().map(|c| c.name.clone()).collect(), failed)
    }

    #[test]
    fn only_checks_that_ran_here_are_kept_or_forgotten() {
        let earlier = Source::EarlierStep {
            step: "s".to_string(),
            run_id: "r".to_string(),
        };
        let (passed, failed) = settled(&[
            ("ran", "pass", Some(Source::Ran)),
            ("broken", "fail", Some(Source::Ran)),
            ("verified", "pass", Some(Source::Verify)),
            ("earlier", "pass", Some(earlier)),
            ("ci", "pass", Some(ci_source("J", "u"))),
            ("ci broken", "fail", Some(ci_source("J", "u"))),
            ("skipped", "skipped", None),
        ]);
        assert_eq!(passed, ["ran"]);
        assert_eq!(failed, ["broken"]);
    }

    #[test]
    fn a_stage_where_the_schema_tripwire_failed_keeps_no_pass() {
        let ran = Some(Source::Ran);
        let (passed, failed) = settled(&[
            ("a", "pass", ran.clone()),
            ("b", "fail", ran),
            (tripwire::CHECK_NAME, "fail", None),
        ]);
        assert!(passed.is_empty(), "{passed:?}");
        assert_eq!(failed, ["b"]);
    }

    #[test]
    fn the_flaky_rerun_is_kept_only_when_no_check_of_its_stage_failed() {
        let ran = || Some(Source::Ran);
        let rerun = (flaky::CHECK_NAME, "pass", ran());
        let (passed, _) = settled(&[("a", "pass", ran()), rerun.clone()]);
        assert_eq!(passed, ["a", flaky::CHECK_NAME]);
        let (passed, _) = settled(&[("a", "pass", ran()), ("b", "fail", ran()), rerun]);
        assert_eq!(passed, ["a"]);
    }
}
