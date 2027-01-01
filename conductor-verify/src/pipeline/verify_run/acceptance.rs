//! `conductor pipeline acceptance-checks` (#4364): every check of `verify.toml` a PR needs, run
//! by a script before the acceptance verification, without those that already ran on exactly
//! this commit. acceptance-checks.sh gathers the [`Evidence`] and turns the result into its
//! step's output.
//!
//! The checks, their names, readers and limits are verify's: the same runner runs them. They
//! are planned for the PR's own diff plus the files changed since `since`, the head before a
//! base merge. What differs from verify:
//!
//! - A check runs only when the evidence doesn't cover it ([`gate`](super::gate)). "The files
//!   are unchanged since it passed" (#4116) doesn't count here.
//! - A check that ran and passed on a clean tree is kept for the later steps on exactly this
//!   commit, with the step and the run it ran in ([`kept_checks`](super::kept_checks), #4706).
//! - The stages run in `[stages] order` in two parts, `checks` (all but `device`) and `device`,
//!   so a workflow can hold a device pool for the second alone. The first part says which
//!   checks the second would run (`device_left`).
//! - It stops at the first stage that fails. The later checks the evidence doesn't cover are
//!   reported as `not_run`.
//! - With `list` nothing runs: `left` names the checks that would.
//! - A `ran:` step CI failed on this commit fails its check, also when verify or an earlier step
//!   passed it (#4780). One for a name that isn't among the checks (a name verify doesn't have,
//!   such as `pipeline base tests`) is added to the `checks` part as a failed check of stage
//!   `ci`, with CI's job and link.
//! - With `proof_tests` it also says, for each test the PR lists as the proof of a criterion,
//!   whether it exists and passed on this commit ([`proof_tests`](super::proof_tests), #4365).
//!   Each part answers from its own checks. That never changes the checks' result.
//!
//! When the changed files can't be listed, every check is planned, as in verify.

use std::path::PathBuf;

use serde::Serialize;

use super::evidence::Evidence;
use super::gate::{ci_failed, Gate, Source};
use super::host::VerifyHost;
use super::kept_checks::{Keeper, RanIn};
use super::memo::{deciders, DeciderInputs};
use super::progress::Reporter;
use super::proof_tests::{self, ProofTestState};
use super::result::Recorder;
use super::store::Store;
use super::{clean_at, exec, head_sha, ComputePlaces, Run, VerifyOptions};
use crate::pipeline::verify_config::{load_verify_config, Stage, VerifyConfig};
use crate::pipeline::verify_plan::{
    changed_paths, decide, git, normalize_paths, resolve_crates, run_cargo_metadata,
    workflow_index, VerifyPlan,
};

/// The longest failure detail in the result, in characters.
const DETAIL_CHARS: usize = 4000;

/// Which stages run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// Every stage but `device`.
    Checks,
    /// The `device` stage.
    Device,
}

/// What `conductor pipeline acceptance-checks` was asked to do.
#[derive(Debug, Clone)]
pub struct AcceptanceOptions {
    /// The repo or worktree root; every command runs from it.
    pub repo: PathBuf,
    /// The config file.
    pub config: PathBuf,
    /// The config file as named in errors.
    pub config_display: String,
    /// The base branch the change is diffed against.
    pub base: String,
    pub part: Part,
    /// The head before a base merge: the files changed since then count as changed too.
    pub since: Option<String>,
    /// The evidence file ([`super::evidence`]); `None`: every check runs.
    pub evidence: Option<PathBuf>,
    /// The JSON file with the tests listed as proof (`[{file, name}]`); not read with `list`.
    pub proof_tests: Option<PathBuf>,
    /// Run nothing, only say which checks are left.
    pub list: bool,
    /// The `compute` pool's size, as in [`VerifyOptions::compute_places`].
    pub compute_places: ComputePlaces,
    /// The step this runs in (`CONDUCTOR_STEP`) and its workflow run
    /// (`CONDUCTOR_WORKFLOW_RUN_ID`), which a kept pass names (#4706). Without both, passes of
    /// earlier steps count and none is kept.
    pub step: Option<String>,
    pub run_id: Option<String>,
}

/// One check of the result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AcceptanceCheck {
    pub name: String,
    pub stage: String,
    /// `pass`, `fail`, `skipped` (it doesn't apply, or can't run), `not_run` (an earlier stage
    /// failed) or `left` (`list` only).
    pub status: String,
    pub summary: String,
    /// Why it ran, or where its result comes from.
    pub reason: String,
    /// The commit a pass or a failure is for, else "".
    pub commit: String,
    /// `ran`, `verify`, `earlier_step` (#4706) or `ci`; "" without a result.
    pub source: String,
    /// The step and the workflow run it passed in, for the source `earlier_step`; else "".
    pub step: String,
    pub run_id: String,
    /// CI's job and its link, for the source `ci`; else "".
    pub job: String,
    pub url: String,
    /// The failing tests its reader found.
    pub tests: Vec<String>,
    /// A failure's detail, cut.
    pub detail: String,
    pub seconds: u64,
}

/// The result, printed as one JSON object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AcceptanceResult {
    pub head: String,
    /// No check failed.
    pub passed: bool,
    /// The checks left to run (`list` only).
    pub left: Vec<String>,
    /// The checks the `device` part would run (the `checks` part only).
    pub device_left: Vec<String>,
    /// The base commit CI merged the head with, "" when unknown.
    pub ci_base: String,
    /// Why nothing needed checking, else "".
    pub skip: String,
    pub checks: Vec<AcceptanceCheck>,
    /// The tests listed as proof, each with its state on this commit.
    pub proof_tests: Vec<ProofTestState>,
}

/// How the command ends.
#[derive(Debug)]
pub enum AcceptanceOutcome {
    /// A result to print (exit 0, whether or not the checks passed).
    Result(Box<AcceptanceResult>),
    /// A cancel signal ended the run and its commands (exit 143).
    Cancelled,
    /// A check failed on a full disk (#4449): the run stopped there, with no result (exit 75).
    DiskFull { command: String },
    /// Nothing could be decided: a bad config, or no commit to test (exit 1).
    Error(String),
}

/// Run the acceptance checks as `opts` asks.
pub fn run_acceptance(host: &VerifyHost, opts: &AcceptanceOptions) -> AcceptanceOutcome {
    run_acceptance_with(host, opts, Reporter::stderr())
}

/// The plan of the PR's own diff, and the plan with the files changed since `opts.since`. Their
/// warnings go through `progress`.
fn plans(
    opts: &AcceptanceOptions,
    cfg: &VerifyConfig,
    progress: &mut Reporter,
) -> Result<(VerifyPlan, VerifyPlan), String> {
    let repo = opts.repo.as_path();
    let (wf, mut warnings) = workflow_index(repo);
    let (changed, merge_base) = match changed_paths(repo, &opts.base) {
        Ok((mb, list)) => (Some(list), Some(mb)),
        Err(w) => {
            warnings.push(w);
            (None, None)
        }
    };
    let (crates, crate_warnings) = resolve_crates(cfg, || run_cargo_metadata(repo))?;
    warnings.extend(crate_warnings);
    let wider = match (&changed, &opts.since) {
        (Some(own), Some(since)) => {
            let range = [
                "diff",
                "--name-only",
                "--no-renames",
                since.as_str(),
                "HEAD",
                "--",
            ];
            match git(repo, &range) {
                Ok(more) => {
                    let all: Vec<&str> =
                        own.iter().map(String::as_str).chain(more.lines()).collect();
                    Some(normalize_paths(&all))
                }
                Err(e) => {
                    warnings.push(format!(
                        "could not list the files changed since {since}: {e}; checking every crate"
                    ));
                    None
                }
            }
        }
        _ => changed.clone(),
    };
    for w in &warnings {
        progress.warn(w);
    }
    let plan = |changed: Option<&[String]>| {
        let mut p = decide(changed, cfg, &crates, &wf);
        p.merge_base = merge_base.clone();
        p
    };
    Ok((plan(changed.as_deref()), plan(wider.as_deref())))
}

/// The checks of `rec` with where each result comes from, and the ones left.
fn collect(
    run: &mut Run<'_>,
    rec: &Recorder,
    stage: Stage,
    head: &str,
    left_status: &str,
) -> Vec<AcceptanceCheck> {
    let Some(gate) = run.gate.as_mut() else {
        return Vec::new();
    };
    let blank = |name: &str, status: &str| AcceptanceCheck {
        name: name.to_string(),
        stage: stage.as_str().to_string(),
        status: status.to_string(),
        summary: String::new(),
        reason: String::new(),
        commit: String::new(),
        source: String::new(),
        step: String::new(),
        run_id: String::new(),
        job: String::new(),
        url: String::new(),
        tests: Vec::new(),
        detail: String::new(),
        seconds: 0,
    };
    let mut out = Vec::new();
    for c in &rec.checks {
        let mut check = blank(&c.name, &c.status);
        check.summary = c.summary.clone();
        check.seconds = c.seconds;
        if c.status == "skipped" {
            check.reason = c.summary.clone();
            out.push(check);
            continue;
        }
        check.commit = head.to_string();
        let note = gate.notes.get(&c.name).cloned().unwrap_or_default();
        check.reason = note.reason;
        match note.source {
            Source::Ran => check.source = "ran".to_string(),
            Source::Verify => check.source = "verify".to_string(),
            Source::EarlierStep { step, run_id } => {
                check.source = "earlier_step".to_string();
                check.step = step;
                check.run_id = run_id;
            }
            Source::Ci { job, url } => {
                check.source = "ci".to_string();
                check.job = job;
                check.url = url;
            }
        }
        if c.status == "fail" {
            check.tests = gate.tests.get(&c.name).cloned().unwrap_or_default();
            check.detail = rec
                .fail_detail(&c.name)
                .unwrap_or_default()
                .chars()
                .take(DETAIL_CHARS)
                .collect();
        }
        out.push(check);
    }
    for (name, why) in std::mem::take(&mut gate.left) {
        let mut check = blank(&name, left_status);
        check.reason = if left_status == "not_run" {
            "an earlier stage failed".to_string()
        } else {
            why
        };
        out.push(check);
    }
    out
}

/// A failed check for each `ran:` step CI failed whose name isn't among `checks` (#4780).
fn ci_only_failures(
    run: &Run<'_>,
    checks: &[AcceptanceCheck],
    head: &str,
) -> Vec<AcceptanceCheck> {
    let Some(gate) = run.gate.as_ref() else {
        return Vec::new();
    };
    gate.evidence
        .ci_failures()
        .filter(|(name, _)| !checks.iter().any(|c| &c.name == *name))
        .map(|(name, ci)| AcceptanceCheck {
            name: name.clone(),
            stage: "ci".to_string(),
            status: "fail".to_string(),
            summary: ci_failed(&ci.job),
            reason: format!("CI's `ran: {name}` step failed on this commit"),
            commit: head.to_string(),
            source: "ci".to_string(),
            step: String::new(),
            run_id: String::new(),
            job: ci.job.clone(),
            url: ci.url.clone(),
            tests: Vec::new(),
            detail: format!("See {}", ci.url),
            seconds: 0,
        })
        .collect()
}

/// The checks earlier steps passed on `head` (#4706); `None` when the tree isn't clean or there is
/// no git dir.
fn keeper(opts: &AcceptanceOptions, head: &str) -> Option<Keeper> {
    if !clean_at(&opts.repo, head) {
        return None;
    }
    let store = Store::open(&opts.repo)?;
    let ran_in = opts
        .step
        .clone()
        .zip(opts.run_id.clone())
        .map(|(step, run_id)| RanIn { step, run_id });
    let deciders = deciders(&DeciderInputs::from_env(&opts.repo, &opts.config));
    Some(Keeper::open(store, head, deciders, ran_in))
}

/// [`run_acceptance`], with its progress lines going to `progress`.
pub(super) fn run_acceptance_with(
    host: &VerifyHost,
    opts: &AcceptanceOptions,
    mut progress: Reporter,
) -> AcceptanceOutcome {
    let head = head_sha(&opts.repo);
    if head.is_empty() {
        return AcceptanceOutcome::Error("not in a git repo with a commit".to_string());
    }
    let cfg = match load_verify_config(&opts.config, &opts.config_display) {
        Ok(c) => c,
        Err(e) => return AcceptanceOutcome::Error(e.to_string()),
    };
    let (narrow, wide) = match plans(opts, &cfg, &mut progress) {
        Ok(p) => p,
        Err(e) => return AcceptanceOutcome::Error(e),
    };
    let logs = match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => {
            return AcceptanceOutcome::Error(format!(
                "could not create a temp dir for the logs: {e}"
            ))
        }
    };
    let evidence = match &opts.evidence {
        Some(p) => Evidence::load(p, &head),
        None => Evidence::none("nothing says what already ran on this commit"),
    };
    let ci_base = evidence
        .ci
        .as_ref()
        .map(|c| c.base.clone())
        .unwrap_or_default();
    let run_opts = VerifyOptions {
        repo: opts.repo.clone(),
        config: opts.config.clone(),
        config_display: opts.config_display.clone(),
        base: opts.base.clone(),
        stage: None,
        summary: false,
        defer: false,
        early: false,
        device_on_base: false,
        before_pr: false,
        compute_places: opts.compute_places.clone(),
        passed_suites: None,
        run_id: None,
    };
    let mut run = Run {
        host,
        opts: &run_opts,
        cfg: &cfg,
        plan: &wide,
        env: exec::clean_env(),
        progress,
        logs: logs.path().to_path_buf(),
        n: 0,
        build_failed: None,
        validate_status: None,
        cancelled: false,
        disk_full: None,
        gate: Some(Gate::new(evidence, narrow, opts.list, keeper(opts, &head))),
        near: None,
        passed: Default::default(),
        ran_early: Vec::new(),
        ran_near: false,
        scripts_store: None,
        script_memo: None,
    };
    let left_status = if opts.list { "left" } else { "not_run" };
    let stages: Vec<Stage> = cfg
        .stages
        .order
        .iter()
        .copied()
        .filter(|s| (*s == Stage::Device) == (opts.part == Part::Device))
        .collect();
    let mut checks = Vec::new();
    for stage in stages {
        let mut rec = Recorder::default();
        let listing = run.gate.as_ref().is_some_and(|g| g.list_only);
        if wide.skip.is_some() {
            run.test_when_skips(stage, &mut rec);
        } else if listing {
            run.stage(stage, &mut rec);
        } else {
            run.guarded_stage(stage, &mut rec);
            // Before the returns below: what passed before a full disk or a cancel still holds.
            run.settle(&rec);
        }
        if let Some(command) = run.disk_full.take() {
            return AcceptanceOutcome::DiskFull { command };
        }
        if run.cancelled {
            return AcceptanceOutcome::Cancelled;
        }
        checks.extend(collect(&mut run, &rec, stage, &head, left_status));
        if rec.failed() {
            // The rest is only listed.
            if let Some(g) = run.gate.as_mut() {
                g.list_only = true;
            }
        }
    }
    let mut device_left = Vec::new();
    if opts.part == Part::Checks && cfg.stages.order.contains(&Stage::Device) {
        if let Some(g) = run.gate.as_mut() {
            g.list_only = true;
        }
        let mut rec = Recorder::default();
        if wide.skip.is_some() {
            run.test_when_skips(Stage::Device, &mut rec);
        } else {
            run.stage(Stage::Device, &mut rec);
        }
        let listed = collect(&mut run, &rec, Stage::Device, &head, "left");
        device_left = listed
            .iter()
            .filter(|c| c.status == "left")
            .map(|c| c.name.clone())
            .collect();
        // With nothing left the device part doesn't run, so this part reports its checks.
        if device_left.is_empty() || rec.failed() {
            checks.extend(listed.into_iter().filter(|c| c.status != "left"));
        }
    }
    if opts.part == Part::Checks {
        let failed_in_ci = ci_only_failures(&run, &checks, &head);
        checks.extend(failed_in_ci);
    }
    let proof_tests = match opts.proof_tests.as_deref().filter(|_| !opts.list) {
        None => Vec::new(),
        Some(p) => match proof_tests::load(p) {
            Ok(tests) => proof_tests::evaluate(&mut run, &checks, &tests),
            Err(e) => {
                run.progress
                    .warn(&format!("the list of proof tests can't be read: {e}"));
                Vec::new()
            }
        },
    };
    if let Some(command) = run.disk_full.take() {
        return AcceptanceOutcome::DiskFull { command };
    }
    if run.cancelled {
        return AcceptanceOutcome::Cancelled;
    }
    if head_sha(&opts.repo) != head {
        return AcceptanceOutcome::Error(format!(
            "HEAD moved from {head} while the checks ran; their results are for no one commit"
        ));
    }
    AcceptanceOutcome::Result(Box::new(AcceptanceResult {
        head,
        passed: !checks.iter().any(|c| c.status == "fail"),
        left: checks
            .iter()
            .filter(|c| c.status == "left")
            .map(|c| c.name.clone())
            .collect(),
        device_left,
        ci_base,
        skip: wide.skip.clone().unwrap_or_default(),
        checks,
        proof_tests,
    }))
}

#[cfg(test)]
mod tests;
