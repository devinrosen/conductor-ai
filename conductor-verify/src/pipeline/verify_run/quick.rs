//! `conductor pipeline quick-check` (#4367): what the machine runs after a review fix when CI
//! runs the full tests (`checks_after_review = "quick"` in verify.toml).
//!
//! The checks are verify's, run by the same runner: `test targets compile`, `cargo fmt`, clippy
//! for the crates of verify's own plan, the tests [`near`](super::near) the files changed since
//! `since` (the last reviewed commit), and the flaky rerun of the tests changed since then, which
//! CI doesn't have. It stops at the first of build, lint and tests that fails.
//!
//! When the fix can't be placed it runs nothing and answers `mode: full`: the caller runs the full
//! verify. A fix that only changes documents passes without a check.
//!
//! It keeps **no stage result and no memo** and its result has no `tested_sha`: a quick check must
//! never count as a verify, so that no later step skips a check because of it.

use serde::Serialize;

use super::host::VerifyHost;
use super::near::{near, Near, NearTests};
use super::progress::Reporter;
use super::result::{CheckRecord, Common, Recorder};
use super::{exec, git_out, make_plan, Run, Tested, VerifyOptions};
use crate::pipeline::verify_config::{load_verify_config, Stage, VerifyConfig};
use crate::pipeline::verify_plan::{
    git, normalize_paths, resolve_crates, run_cargo_metadata, CrateFilter, VerifyPlan,
};

/// The result, printed as one JSON object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuickResult {
    /// `quick`, or `full` when the caller has to run the full verify.
    pub mode: String,
    /// Why the full verify is needed, else "".
    pub reason: String,
    /// The commit that was checked; "" when the working tree had changes or HEAD moved.
    pub head: String,
    /// Every check that ran passed. Always false with `mode: full`.
    pub passed: bool,
    pub checks: Vec<CheckRecord>,
    /// The failure signature, as verify's `failures`.
    pub failures: Vec<String>,
    pub context: String,
}

/// How the command ends.
#[derive(Debug)]
pub enum QuickOutcome {
    /// A result to print (exit 0, whether or not the checks passed).
    Result(Box<QuickResult>),
    /// A cancel signal ended the run and its commands (exit 143).
    Cancelled,
    /// A check failed on a full disk (#4449): the run stopped there, with no result (exit 75).
    DiskFull { command: String },
    /// Nothing could be decided: a bad config, or no commit to test (exit 1).
    Error(String),
}

/// Run the quick check of the change since `since`. Of `opts` it reads the repo, the config, the
/// base and the compute places.
pub fn run_quick(host: &VerifyHost, opts: &VerifyOptions, since: &str) -> QuickOutcome {
    run_quick_with(host, opts, since, Reporter::stderr())
}

fn full(reason: String) -> QuickOutcome {
    QuickOutcome::Result(Box::new(QuickResult {
        mode: "full".to_string(),
        context: format!("The full verify is needed: {reason}."),
        reason,
        head: String::new(),
        passed: false,
        checks: Vec::new(),
        failures: Vec::new(),
    }))
}

/// The files that differ from the commit `since`, untracked ones included.
fn changed_since(opts: &VerifyOptions, since: &str) -> Result<Vec<String>, String> {
    let repo = opts.repo.as_path();
    if since.is_empty() || since.starts_with('-') {
        return Err("the last reviewed commit isn't known".to_string());
    }
    if git_out(repo, &["merge-base", "--is-ancestor", since, "HEAD"]).is_none() {
        return Err(format!("{since} isn't a commit HEAD builds on"));
    }
    let unread = |e: String| format!("the changed files can't be listed: {e}");
    // Against the working tree, so that an uncommitted change is placed too.
    let diff = git(repo, &["diff", "--name-only", "--no-renames", since, "--"]).map_err(unread)?;
    let new = git(repo, &["ls-files", "--others", "--exclude-standard"]).map_err(unread)?;
    let all: Vec<&str> = diff.lines().chain(new.lines()).collect();
    Ok(normalize_paths(&all))
}

/// `plan` with the near tests alone, diffed against `since`, for the runner's test calls.
fn near_plan(
    plan: &VerifyPlan,
    tests: &[NearTests],
    since: &str,
    changed: &[String],
) -> VerifyPlan {
    let mut p = plan.clone();
    p.crates = tests.iter().map(|t| t.krate.clone()).collect();
    p.filters = tests
        .iter()
        .map(|t| CrateFilter {
            krate: t.krate.clone(),
            filter: t.filter.clone(),
        })
        .collect();
    p.merge_base = Some(since.to_string());
    p.changed = changed.to_vec();
    p
}

pub(super) fn run_quick_with(
    host: &VerifyHost,
    opts: &VerifyOptions,
    since: &str,
    mut progress: Reporter,
) -> QuickOutcome {
    let tested = Tested::read(&opts.repo);
    if tested.sha.is_empty() {
        return QuickOutcome::Error("not in a git repo with a commit".to_string());
    }
    let cfg: VerifyConfig = match load_verify_config(&opts.config, &opts.config_display) {
        Ok(c) => c,
        Err(e) => return QuickOutcome::Error(e.to_string()),
    };
    if let Some(problem) = (host.after_review_problem)(&opts.repo, &cfg) {
        return QuickOutcome::Error(problem);
    }
    let changed = match changed_since(opts, since) {
        Ok(c) => c,
        Err(why) => return full(why),
    };
    let crates = match resolve_crates(&cfg, || run_cargo_metadata(&opts.repo)) {
        Ok((c, _)) => c,
        Err(e) => {
            // A change that asks for the full verify (a manifest, say) needs no crate list, and
            // a manifest that cargo can't read is one of them.
            if let Near::Full(why) = near(&changed, &cfg, &[], |p| opts.repo.join(p).is_file()) {
                return full(why);
            }
            return QuickOutcome::Error(e);
        }
    };
    let tests = match near(&changed, &cfg, &crates, |p| opts.repo.join(p).is_file()) {
        Near::Full(why) => return full(why),
        Near::Docs => {
            return QuickOutcome::Result(Box::new(QuickResult {
                mode: "quick".to_string(),
                reason: String::new(),
                head: tested.now(&opts.repo),
                passed: true,
                checks: Vec::new(),
                failures: Vec::new(),
                context: "PASS: the fix changes only documents; no check ran.".to_string(),
            }))
        }
        Near::Tests(tests) => tests,
    };
    let plan = match make_plan(opts, &cfg) {
        Ok(p) => p,
        Err(e) => return QuickOutcome::Error(e),
    };
    for w in &plan.warnings {
        progress.warn(w);
    }
    if plan.unknown_diff {
        return full("the files the PR changes can't be listed".to_string());
    }
    let logs = match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => {
            return QuickOutcome::Error(format!("could not create a temp dir for the logs: {e}"))
        }
    };
    let near_plan = near_plan(&plan, &tests, since, &changed);
    let mut run = Run {
        host,
        opts,
        cfg: &cfg,
        plan: &plan,
        env: exec::clean_env(),
        progress,
        logs: logs.path().to_path_buf(),
        n: 0,
        build_failed: None,
        validate_status: None,
        cancelled: false,
        disk_full: None,
        gate: None,
        near: Some(tests),
        passed: Default::default(),
        ran_early: Vec::new(),
        ran_near: false,
        scripts_store: None,
        script_memo: None,
    };
    let mut all = Recorder::default();
    for stage in [Stage::Build, Stage::Lint, Stage::Test] {
        let mut rec = Recorder::default();
        run.guarded(&mut rec, |run, rec| match stage {
            Stage::Build => run.test_targets(rec),
            Stage::Lint => run.lint(rec),
            _ => {
                run.plan = &near_plan;
                let passed = run.nextest(rec);
                if !run.cancelled {
                    run.flaky(rec, &passed);
                }
            }
        });
        if let Some(command) = run.disk_full.take() {
            return QuickOutcome::DiskFull { command };
        }
        if run.cancelled {
            return QuickOutcome::Cancelled;
        }
        let failed = rec.failed();
        all.extend(rec);
        if failed {
            break;
        }
    }
    let common = Common {
        output: cfg.output.clone(),
        ..Common::default()
    };
    let r = all.result(None, &common, "all", Vec::new());
    QuickOutcome::Result(Box::new(QuickResult {
        mode: "quick".to_string(),
        reason: String::new(),
        head: tested.now(&opts.repo),
        passed: r.passed,
        checks: r.checks,
        failures: r.failures,
        context: r.context,
    }))
}

#[cfg(test)]
mod tests;
