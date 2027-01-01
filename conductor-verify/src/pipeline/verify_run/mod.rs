//! `conductor pipeline verify` (#4114): the checks that gate a PR, in stages, decided by exit
//! codes. It took over verify.sh's whole job (#3065); verify.sh is now a short script that
//! calls it, and a repo's override of that script is the unit a repo replaces.
//!
//! [`verify_plan`](crate::pipeline::verify_plan) decides which checks a change needs; this
//! module runs them, grouped into four [`Stage`]s
//! ([`stage_of`](crate::pipeline::verify_plan::stage_of)):
//!
//! | Stage    | Cargo mode | Command mode |
//! |----------|------------|--------------|
//! | `lint`   | `pipeline command order`, `cargo fmt`, `cargo clippy -p <crate>` | `pipeline command order`, each `lint` command |
//! | `build`  | `test targets compile`, `pending snapshots`, `cargo build` (only `--bin <X>` for validate and the smokes, or when nothing else compiles), `conductor workflow validate` | `build`, validate |
//! | `test`   | `cargo nextest -p <crate>` (run as `--workspace -E 'package(<crate>)'`), `flaky tests`, `[[test_when]]`, `workflow smokes`, `pipeline script tests` | each `test` command, `[[test_when]]`, smokes, script tests |
//! | `device` | `[[test_when]]` with `stage = "device"` | each `device` command, those `[[test_when]]` |
//!
//! Compiling once (#4205): when the change tests crates (or is a Rust change), `test targets
//! compile` (`cargo test --workspace --no-run` with [`VerifyConfig::workspace_features_args`])
//! is the build stage's compile check, and the snapshot run, nextest and the flaky reruns use
//! the same `--workspace` resolution and features, so they reuse its build instead of
//! compiling again. nextest keeps one call per crate, `-E 'package(<crate>)'`, recorded as
//! `cargo nextest -p <crate>`. `cargo build` runs only for what the tests don't build: `cargo
//! build --bin <X>` before validate and the smokes when the configured conductor is `cargo run
//! … --bin <X>`, or the whole workspace when nothing else compiled the code (a
//! `[[test_when]]`-only change, validate with an installed conductor).
//!
//! A crate the plan runs with a `[path_tests]` filter (#4204) gets `-E 'package(<crate>) &
//! (<filter>)'` and `--no-tests=fail` (a filter matching no test is stale config, not a pass),
//! its check's summary ends `(filtered: -E '<filter>')`, and it gets no clippy check.
//!
//! `pipeline script tests` (#4275) runs only the `.conductor/tests` files the change can
//! affect, chosen by [`script_select`], or every file when it can't tell. It sets `RUN_JOBS` to
//! a fair share of the cores, by the size the `compute` pool has when verify starts
//! ([`ComputePlaces`]), unless it is already set. Its summary adds the selection and the job
//! count after run.sh's own line.
//!
//! `--stage <s>` runs one stage; without it every stage runs in `[stages] order` and the run
//! stops at the first that fails (its later stages are `not_run`). A stage with nothing to run
//! passes at once. The schema tripwire ([`tripwire`]) reads the real database before and after
//! each stage. Each stage's result is kept for the commit ([`store`]); `--summary` merges them.
//!
//! The commands run through [`exec`] (a clean environment, their own process group, a time
//! limit, bounded output) and are read by [`readers`]. The result ([`result`]) keeps
//! verify.sh's fields and formats and adds `stage` and `stages`.
//!
//! Progress (#4329): a progress line goes to stderr when a check starts, and then as its
//! command's output shows how far it is ([`progress`]). Skipped, replayed and deferred checks
//! and `--summary` print none.
//!
//! Events (#4760): in a script step, each command verify runs gets an events file of its own in
//! `RUNKON_EVENTS_FILE` ([`events`]), and `RUNKON_EVENT` as the step has it. A `progress` event
//! is the command's own progress, as a progress line of its own is; `wait person`, `wait quiet`
//! and `wait clear` are passed on to the step's events file at once, and a wait the command
//! leaves open is cleared when it ends. Outside a script step the commands get no events file.
//!
//! Quiet commands (#4619): in plain verify in a script step, a repo command (`[commands]` or a
//! `[[test_when]]` suite) that passed after a minute or more without reporting progress gets
//! one warning ([`quiet`]). The result doesn't change.
//!
//! Live output (#4472): each command's output is also copied to stderr as it comes, after a
//! header line, every line prefixed with `| ` ([`echo`]), and verify's warnings are printed again
//! after it. The spool files, the result and stdout don't change.
//!
//! Skipping (#4116): a stage whose covered files haven't changed since it passed is not run
//! again ([`memo`]). Only a pass on a clean, unmoved tree with no untracked covered file is
//! remembered, with the commit it ran on, a hash of what decides the checks (conductor's
//! version, `verify.toml`, the pipeline's scripts, the base and its pin) and the stage's slice
//! of the plan. A skipped stage reports the remembered checks again with 0 seconds,
//! `stages[].passed_on` set to that commit and a note; its `tested_sha` follows the same rule
//! as a stage that ran. Failures, dirty runs and results an override kept are never used; a
//! skip keeps the memo it stood on.
//!
//! Keeping a pass of the script tests (#4696): `pipeline script tests` has a memo of its own
//! ([`script_memo`]), kept in the test stage's record also when the stage failed for another
//! reason. Before run.sh runs, verify builds the conductor the tests run (`cargo build --bin`
//! of a `cargo run --bin` conductor, else the caller's `VERIFY_CONFIG_CONDUCTOR`, else
//! `conductor` on `PATH`), passes it to run.sh as `VERIFY_CONFIG_CONDUCTOR` and hashes what the
//! tests read. When a kept pass has the same key, the check passes again with 0 seconds and
//! the summary `passed at <sha>, what the tests read unchanged; <its summary>`, and run.sh
//! doesn't run. Only a pass on a clean, unmoved tree is kept, and a reuse keeps the memo it
//! stood on. Only plain verify keeps or reads one: the acceptance checks and the quick check
//! run the tests as before.
//!
//! Deferring (#4117, decision 9): with `defer` (`--defer`, only with `--stage device`) a device
//! stage that would run checks, because a file it covers changed since it last passed, runs
//! nothing. It is reported as `deferred`, a pass, with `passed_on` set to the commit of the
//! newest remembered device pass ([`memo::last_pass`]; none when there is none), its checks
//! recorded as skipped and the marker `device_pending`. It writes no record and no memo: a
//! deferral is not a pass, and a later `--summary` outside verify.wf's loop must not count it.
//! A device stage with nothing to run, or one [`memo::find_skip`] skips, behaves as without
//! `defer`.
//!
//! Early device check (#4470): with `early` (`--early`, only with `--stage device`) a matched
//! device `[[test_when]]` entry that has `run_early` runs it in place of `run`, under the check
//! name `test_when (early): <run_early>`, which no full check has. A stage in which an early
//! check ran is not a pass of the stage, and keeps no record and no memo. When it passes it is
//! reported as a deferred stage is: `deferred`, a note starting `early:` ([`memo::early_note`]),
//! `passed_on` from [`memo::last_pass`] and the marker `device_pending`. When it fails it is an
//! ordinary failure. `device` commands and entries without `run_early` run `run` in that stage.
//! Without an entry with `run_early`, or when [`memo::find_skip`] skips the stage, `early`
//! changes nothing.
//!
//! Near script tests before the PR (#4773): with `before_pr` (`--before-pr`, `ticket-to-pr`'s
//! first verify and its fix rounds) and `script_tests_before_pr = "near"` in verify.toml, the
//! test stage runs run.sh on the files nearest to the change only ([`script_near`]), under the
//! check name `pipeline script tests (near)`, with the summary `N near files passed; M left to
//! CI; …`. When nothing is near nothing runs, and the check is skipped, `no near files; M left
//! to CI`. It is not a pass of `pipeline script tests`: the stage's record keeps no stage memo
//! and no script memo, so a later verify on the same commit runs them, and the acceptance
//! checks take CI's `ran: pipeline script tests` or run them here. With an unknown diff, or
//! when every affected file is near, the check runs as without it.
//!
//! Left to the base branch (#4492): with `device_on_base` (`--device-on-base`, merge-prepared's
//! verify after the base moved) a device stage that would run checks first asks
//! [`VerifyHost::device_on_base`] whether the queue runs the
//! device suites on the base branch and they passed on the PR's own changes. When they did,
//! nothing runs: the stage is `on_base`, a pass, with `passed_on` set to the commit they last
//! passed on, the decision's note, its checks recorded as skipped and an `ON BASE:` line in the
//! context. It keeps no record and no memo, since the stage didn't pass on this head. Otherwise
//! the stage runs as without it, with a warning that says why.
//!
//! Across stages: a failed build (`cargo build`, `build` or `test targets compile`) skips the
//! checks that need it. In a run without `--stage` they are in later stages, which don't run;
//! `--stage test` (or `device`) on its own after a failed `build` record for the same commit
//! records them as skipped, `not run: cargo build failed` (or `not run: test targets don't
//! compile`), as verify.sh did.
//!
//! The acceptance checks (#4364): `conductor pipeline acceptance-checks` ([`acceptance`]) runs
//! the same checks before the acceptance verification. Each check first passes a gate
//! ([`gate`]) that takes its result from what already ran on this commit ([`evidence`]) instead
//! of running it. Here the gate is absent, and every check runs. It also says what is known
//! about the tests a PR lists as the proof of its criteria ([`proof_tests`], #4365). A check it
//! ran and passed is kept for the later steps on the same commit ([`kept_checks`], #4706).
//!
//! The quick check (#4367): `conductor pipeline quick-check` ([`quick`]) builds, lints and runs
//! the tests near a review fix ([`near`]) with the same runner, and keeps no result.
//!
//! Suites an earlier step passed (#4410): with `passed_suites` (`--passed-suites`, the
//! `suites_passed_record` of merge-prepared's `merged-base-suites`), a matched `[[test_when]]`
//! entry it names is recorded as a pass, `passed in <step> on <sha7>`, with 0 seconds, and not
//! run again ([`passed`]). Only when the record's head is the commit under test, the tree is
//! clean and its run is `run_id`, verify's own run; otherwise every suite runs, with a warning.
//! Nothing else is ever skipped this way.

pub mod acceptance;
mod echo;
mod events;
pub mod evidence;
pub mod exec;
pub mod flaky;
mod gate;
pub mod host;
mod kept_checks;
pub mod memo;
pub mod near;
pub mod passed;
mod progress;
pub mod proof_tests;
pub mod quick;
mod quiet;
pub mod readers;
pub mod result;
pub mod schema;
pub mod script_memo;
pub mod script_near;
pub mod script_select;
pub mod store;
pub mod test_list;
pub mod tripwire;

use conductor_base::disk::FullDiskScan;
use conductor_base::queue_settings::DEFAULT_COMPUTE_PLACES;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::value::RawValue;

use self::exec::{Capture, Ended, Spec};
use self::gate::{Gate, Gated, GatedTests};
use self::host::VerifyHost;
use self::near::NearTests;
use self::progress::Reporter;
use self::result::{Common, Recorder, StageStatus, VerifyResult};
use self::store::{Got, Store};
use crate::pipeline::command_order;
use crate::pipeline::env_value::env_value;
use crate::pipeline::verify_config::{
    load_verify_config, ReaderKind, ScriptTestsBeforePr, Stage, VerifyConfig,
};
use crate::pipeline::verify_plan::{
    changed_paths, decide, resolve_crates, run_cargo_metadata, workflow_index, VerifyPlan,
};

/// The `compute` pool's size as the caller found it, by which [`script_select::run_jobs`] shares
/// the cores.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComputePlaces {
    /// How many places the pool has: 0 while it is held. `None` when the caller couldn't tell, and
    /// verify assumes [`DEFAULT_COMPUTE_PLACES`] and says so in the result line.
    pub size: Option<u32>,
    /// What to say in the result line about where `size` comes from, when it isn't the size the
    /// queue goes by.
    pub note: Option<String>,
}

impl ComputePlaces {
    /// A size there is nothing to say about.
    pub fn of(size: u32) -> Self {
        Self {
            size: Some(size),
            note: None,
        }
    }
}

/// What `conductor pipeline verify` was asked to do.
#[derive(Debug, Clone)]
pub struct VerifyOptions {
    /// The repo or worktree root; every command runs from it.
    pub repo: PathBuf,
    /// The config file.
    pub config: PathBuf,
    /// The config file as named in errors and `config_file`.
    pub config_display: String,
    /// The base branch the change is diffed against.
    pub base: String,
    /// One stage, or every stage.
    pub stage: Option<Stage>,
    /// Merge the stages' kept results instead of running anything.
    pub summary: bool,
    /// Leave the device stage for the end of the review when it would run (#4117): only with
    /// `stage` = device; the CLI refuses it otherwise.
    pub defer: bool,
    /// Run the early device check (#4470): a matched device `[[test_when]]` entry with
    /// `run_early` runs that in place of `run`, and the stage is not a pass of the stage. Only
    /// with `stage` = device; the CLI refuses it otherwise and with `defer` or `summary`.
    pub early: bool,
    /// Leave the device stage to the base branch when [`VerifyHost::device_on_base`] says the queue
    /// runs it there (#4492): nothing runs, the stage is `on_base`, a pass, and nothing is kept.
    /// verify asks again itself, so a stale answer of an earlier step can only run the stage.
    /// The CLI refuses it with `defer`, `early` and `summary`.
    pub device_on_base: bool,
    /// `ticket-to-pr`'s first verify, its fix rounds included (#4773): with
    /// `script_tests_before_pr = "near"` the script tests run only the near files, and the test
    /// stage keeps no memo. Only with `stage` = test or none; the CLI refuses it otherwise and
    /// with `summary`, `defer` and `device_on_base`.
    pub before_pr: bool,
    /// The size the `compute` pool has now, which the caller reads once, before verify starts.
    pub compute_places: ComputePlaces,
    /// The `[[test_when]]` suites an earlier step of the same run passed (#4410): the JSON of
    /// [`passed::PassedSuites`], as `--passed-suites` gives it; `None` in every other run.
    pub passed_suites: Option<String>,
    /// The workflow run verify belongs to (`CONDUCTOR_WORKFLOW_RUN_ID`), which
    /// `passed_suites` must name; `None` outside a workflow.
    pub run_id: Option<String>,
}

/// How the command ends.
#[derive(Debug)]
pub enum VerifyOutcome {
    /// A result to print (exit 0, whether or not it passed, as verify.sh).
    Result(Box<VerifyResult>),
    /// A cancel signal ended the run and its commands (exit 143); no stage was recorded.
    Cancelled,
    /// A command failed on a full disk (#4449): its output says `No space left on device` or
    /// `os error 28`. The run stopped there, no stage was recorded, and nothing is for a fix
    /// agent to fix (exit 75). `command` names it.
    DiskFull { command: String },
    /// `--summary` read a stage result that doesn't fit the schema (exit 1).
    Misfit(String),
}

/// `RUN_JOBS` for the script tests and, unless `RUN_JOBS` is already set, the note of
/// `compute_places`, or one that the default pool size was assumed when it has no size.
fn jobs_for(
    existing: Option<&str>,
    cpus: usize,
    compute_places: &ComputePlaces,
) -> (String, Option<String>) {
    let jobs = script_select::run_jobs(
        existing,
        cpus,
        compute_places.size.unwrap_or(DEFAULT_COMPUTE_PLACES),
    );
    if existing.is_some_and(|v| !v.is_empty()) {
        return (jobs, None);
    }
    let note = compute_places.note.clone().or_else(|| {
        compute_places.size.is_none().then(|| {
            format!("compute pool size not given, assuming {DEFAULT_COMPUTE_PLACES} compute places")
        })
    });
    (jobs, note)
}

/// The 1-minute load average when verify starts (#4166), found as verify.sh found it: the
/// first number of `$VERIFY_LOADAVG_FILE` (else `/proc/loadavg`), else `sysctl -n vm.loadavg`
/// (macOS: `{ 1.23 1.45 1.67 }`), else `uptime` (a decimal comma read as a point); "" when
/// none gives a number (`^[0-9]+(\.[0-9]+)?$`).
pub fn load_avg_1m() -> String {
    fn num(s: &str) -> Option<String> {
        let ok = !s.is_empty()
            && s.split_once('.')
                .map_or(s.chars().all(|c| c.is_ascii_digit()), |(a, b)| {
                    !a.is_empty()
                        && !b.is_empty()
                        && a.chars().all(|c| c.is_ascii_digit())
                        && b.chars().all(|c| c.is_ascii_digit())
                });
        ok.then(|| s.to_string())
    }
    fn stdout_of(program: &str, args: &[&str]) -> Option<String> {
        let out = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }
    let file = std::env::var("VERIFY_LOADAVG_FILE").unwrap_or_else(|_| "/proc/loadavg".to_string());
    if let Ok(text) = std::fs::read_to_string(&file) {
        if let Some(v) = text.split_whitespace().next().and_then(num) {
            return v;
        }
    }
    // sysctl -n vm.loadavg | tr -d '{}' | awk '{ print $1; exit }'
    if let Some(v) = stdout_of("sysctl", &["-n", "vm.loadavg"])
        .and_then(|o| {
            o.replace(['{', '}'], "")
                .split_whitespace()
                .next()
                .map(str::to_string)
        })
        .and_then(|v| num(&v))
    {
        return v;
    }
    // uptime | sed -n -E 's/.*load averages?:[[:space:]]*([0-9]+([.,][0-9]+)?).*/\1/p' | head -n 1 | tr ',' '.'
    let re = regex_lite::Regex::new(r"^.*load averages?:\s*([0-9]+([.,][0-9]+)?)")
        .expect("a valid regex");
    stdout_of("uptime", &[])
        .and_then(|o| {
            o.lines()
                .find_map(|l| re.captures(l).map(|c| c[1].replace(',', ".")))
        })
        .and_then(|v| num(&v))
        .unwrap_or_default()
}

/// Run git in `repo` and return its trimmed stdout, `None` when it fails: the one helper
/// for every git call of the runner, its store and the CLI.
pub fn git_out(repo: &Path, args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// HEAD, "" outside git.
pub fn head_sha(repo: &Path) -> String {
    git_out(repo, &["rev-parse", "HEAD"]).unwrap_or_default()
}

/// The `verify` script's source, or the placeholder error messages show when it isn't found.
fn verify_script_source(host: &VerifyHost, root: &Path) -> schema::ScriptSource {
    schema::find_script(host, "verify", root).unwrap_or_else(|_| schema::ScriptSource {
        shown: ".conductor/scripts/verify".to_string(),
        layer: "unknown".to_string(),
        path: None,
    })
}

/// Check a verify result (`input`: JSON or text holding a FLOW_OUTPUT block) against the
/// schema of `verify` as `root` resolves it and, when `want` is set, its `stage`; with
/// `record` also keep it as `want`'s result for HEAD. `Err` is the message to print (the
/// result doesn't fit); `Ok` holds the warnings (the result couldn't be kept).
pub fn record_result(
    host: &VerifyHost,
    root: &Path,
    input: &str,
    want: Option<Stage>,
    step: Option<&str>,
    record: bool,
) -> Result<Vec<String>, String> {
    let step = step
        .map(str::to_string)
        .unwrap_or_else(|| want.map_or_else(|| "verify".to_string(), |s| format!("verify-{s}")));
    let source = verify_script_source(host, root);
    let value: serde_json::Value =
        serde_json::from_str(result::flow_output_json(input)).map_err(|e| {
            format!(
                "verify result from {} is not JSON (or a FLOW_OUTPUT block holding JSON): {e}",
                source.describe()
            )
        })?;
    schema::check_result(&value, &source, &step, want)?;
    let mut warnings = Vec::new();
    if let (true, Some(stage)) = (record, want) {
        let r: VerifyResult = serde_json::from_value(value)
            .map_err(|e| format!("verify result from {}: {e}", source.describe()))?;
        let head = head_sha(root);
        let clean = !r.tested_sha.is_empty() && r.tested_sha == head;
        match Store::open(root) {
            Some(st) => {
                if let Err(e) = st.write(&head, stage, &r, clean, None) {
                    warnings.push(format!("could not keep the {stage} result: {e}"));
                }
            }
            None => warnings.push(format!("not in a git repo; the {stage} result is not kept")),
        }
    }
    Ok(warnings)
}

/// The commit under test (#4022): HEAD at the start, and whether the tracked files were clean
/// then (untracked files are ignored, as fmt-fix.sh does).
struct Tested {
    sha: String,
    clean: bool,
}

impl Tested {
    fn read(repo: &Path) -> Tested {
        let sha = head_sha(repo);
        let clean = !sha.is_empty()
            && git_out(repo, &["status", "--porcelain", "--untracked-files=no"])
                .is_some_and(|s| s.is_empty());
        Tested { sha, clean }
    }

    /// The SHA verify may claim it tested: HEAD at the start, when the tree was clean and
    /// HEAD hasn't moved since; else "".
    fn now(&self, repo: &Path) -> String {
        if self.clean && head_sha(repo) == self.sha {
            self.sha.clone()
        } else {
            String::new()
        }
    }
}

/// `repo` is at `sha` with no changed and no untracked file (ignored ones aside).
fn clean_at(repo: &Path, sha: &str) -> bool {
    let now = Tested::read(repo);
    now.clean && now.sha == sha && memo::untracked(repo).is_some_and(|u| u.is_empty())
}

/// Run verify as `opts` asks.
pub fn run_verify(host: &VerifyHost, opts: &VerifyOptions) -> VerifyOutcome {
    run_verify_with(host, opts, Reporter::stderr().watch_quiet_from_env())
}

/// [`run_verify`], with its progress lines going to `progress`.
fn run_verify_with(
    host: &VerifyHost,
    opts: &VerifyOptions,
    mut progress: Reporter,
) -> VerifyOutcome {
    let tested = Tested::read(&opts.repo);
    let mut common = Common {
        load_at_start: load_avg_1m(),
        ..Common::default()
    };
    let stage_name = opts.stage.map_or("all", Stage::as_str);
    let cfg = match load_verify_config(&opts.config, &opts.config_display) {
        Ok(c) => c,
        Err(e) => return config_error(opts, &tested, common, &e.to_string()),
    };
    common.output = cfg.output.clone();
    common.fix_checks = cfg.fix_checks_markdown();
    if opts.summary {
        return summarize(host, opts, &cfg, &tested);
    }
    let plan = match make_plan(opts, &cfg) {
        Ok(p) => p,
        Err(e) => return config_error(opts, &tested, common, &e),
    };
    for w in &plan.warnings {
        progress.warn(w);
    }
    let (passed, passed_warning) = passed::resolve(
        opts.passed_suites.as_deref(),
        &tested.sha,
        tested.clean,
        opts.run_id.as_deref(),
    );
    if let Some(w) = passed_warning {
        progress.warn(&w);
    }
    let logs = match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => {
            return config_error(
                opts,
                &tested,
                common,
                &format!("could not create a temp dir for the logs: {e}"),
            )
        }
    };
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
        near: None,
        passed: passed.unwrap_or_default(),
        ran_early: Vec::new(),
        ran_near: false,
        scripts_store: None,
        script_memo: None,
    };
    let store = Store::open(&opts.repo);
    // Only plain verify keeps and reads a pass of the script tests (#4696).
    run.scripts_store = store.clone();
    if matches!(opts.stage, Some(Stage::Test | Stage::Device)) {
        if let Some(Ok(rec)) = store
            .as_ref()
            .and_then(|s| s.read(&tested.sha, Stage::Build))
        {
            // A failing compile gate of the build stage (#4205): the bin or whole `cargo
            // build`, command mode's `build`, or `test targets compile`.
            run.build_failed = rec
                .result
                .checks
                .iter()
                .filter(|c| c.status == "fail")
                .find_map(|c| BUILD_GATES.iter().find(|g| **g == c.name).copied());
            run.validate_status = rec
                .result
                .checks
                .iter()
                .find(|c| c.name == "conductor workflow validate")
                .map(|c| c.status.clone());
        }
    }
    let stages: Vec<Stage> = match opts.stage {
        Some(s) => vec![s],
        None => cfg.stages.order.clone(),
    };
    let skip = plan.skip.as_deref();
    // What decides the checks, once per run; no skipping or remembering when the plan skips.
    let deciders = skip
        .is_none()
        .then(|| memo::deciders(&memo::DeciderInputs::from_env(&opts.repo, &opts.config)));
    let mut all = Recorder::default();
    let mut statuses: Vec<StageStatus> = Vec::new();
    let mut stopped = false;
    // The deferred device stage's note, when it was deferred (#4117).
    let mut defer_note: Option<String> = None;
    // The note of a device stage left to the base branch (#4492).
    let mut left_on_base: Option<String> = None;
    for stage in stages {
        if stopped {
            statuses.push(StageStatus {
                stage,
                status: "not_run".to_string(),
                seconds: 0,
                note: None,
                passed_on: None,
            });
            continue;
        }
        let t0 = Instant::now();
        let mut rec = Recorder::default();
        let key = memo::stage_plan_key(&plan, stage);
        let found = match (&deciders, &store) {
            (Some(d), Some(st)) if run.build_failed.is_none() => {
                memo::find_skip(st, stage, d, &key, &cfg, &opts.repo)
            }
            _ => None,
        };
        let mut passed_on: Option<String> = None;
        let mut deferred = false;
        let mut early_note: Option<String> = None;
        // Left to the base branch (#4492): asked only when the stage would run checks.
        let on_base = if opts.device_on_base
            && stage == Stage::Device
            && skip.is_none()
            && found.is_none()
            && run.device_has_work()
        {
            // merge-prepared's question (#4594): check-proof has read the step's answer by now.
            let d = (host.device_on_base)(&opts.repo, &opts.config, &opts.base);
            if !d.on_base {
                run.progress.warn(&format!(
                    "the device stage runs here, not on the base branch: {}",
                    d.reason
                ));
            }
            d.on_base.then_some(d)
        } else {
            None
        };
        let mut on_base_note: Option<String> = None;
        // The test record's kept pass of the script tests (#4696): a skip keeps the one of the
        // record it replays; a run sets it in `script_tests`.
        let mut script_tests: Option<serde_json::Value> = None;
        run.script_memo = None;
        run.ran_near = false;
        if skip.is_some() {
            // Nothing matched (a match clears the plan's skip), but the skips are reported.
            run.test_when_skips(stage, &mut rec);
        } else if let Some(found) = found {
            // Its covered files haven't changed since it passed: nothing runs, no tripwire.
            rec = memo::replay(&found);
            script_tests = found.record.script_tests.clone();
            if stage == Stage::Build {
                run.validate_status = rec
                    .status_of("conductor workflow validate")
                    .map(str::to_string);
            }
            passed_on = Some(found.passed_on);
        } else if let Some(d) = on_base {
            // The queue runs the device suites on the base branch, and they passed on the PR's
            // own changes (#4492). Nothing runs, no tripwire, nothing is kept: not a pass.
            run.defer_device(&mut rec, &d.note);
            passed_on = d.passed_on;
            on_base_note = Some(d.note);
        } else if opts.defer && stage == Stage::Device && run.device_has_work() {
            // A covered file changed since it last passed: left for the end of the review
            // (#4117). Nothing runs, no tripwire, nothing is kept.
            passed_on = store
                .as_ref()
                .and_then(|st| memo::last_pass(st, Stage::Device));
            run.defer_device(&mut rec, &memo::defer_note(passed_on.as_deref()));
            deferred = true;
        } else {
            run.guarded_stage(stage, &mut rec);
            if let Some(command) = run.disk_full.take() {
                return VerifyOutcome::DiskFull { command };
            }
            if run.cancelled {
                return VerifyOutcome::Cancelled;
            }
            if stage == Stage::Device && !run.ran_early.is_empty() {
                // An early check ran (#4470): not a pass of the stage. A pass is reported as
                // a deferred one; a failure is an ordinary failure. Nothing is kept either way.
                early_note = Some(memo::early_note(&run.ran_early));
                if !rec.failed() {
                    passed_on = store
                        .as_ref()
                        .and_then(|st| memo::last_pass(st, Stage::Device));
                    deferred = true;
                }
            }
        }
        let status = StageStatus {
            stage,
            status: if deferred {
                "deferred"
            } else if on_base_note.is_some() {
                ON_BASE
            } else if rec.failed() {
                "fail"
            } else {
                "pass"
            }
            .to_string(),
            seconds: t0.elapsed().as_secs(),
            note: match &passed_on {
                _ if on_base_note.is_some() => on_base_note.clone(),
                _ if early_note.is_some() => early_note.clone(),
                _ if deferred => Some(memo::defer_note(passed_on.as_deref())),
                Some(p) => Some(memo::skip_note(p)),
                None => rec.checks.is_empty().then(|| "nothing to run".to_string()),
            },
            passed_on: passed_on.clone(),
        };
        let stage_common = Common {
            tested_sha: tested.now(&opts.repo),
            ..common.clone()
        };
        let stage_result = rec.result(skip, &stage_common, stage.as_str(), vec![status.clone()]);
        if deferred {
            defer_note = status.note.clone();
        } else if on_base_note.is_some() {
            // Not a pass of the stage (#4492): a later run must never stand on it.
            left_on_base = on_base_note.clone();
        } else if early_note.is_some() {
            // A failed early check keeps no record either: nothing an early run did stands for
            // `run` (#4470). The fix loop reads the round's result from PRIOR_CONTEXTS.
        } else if let Some(store) = &store {
            // Remember a pass that ran on a clean, unmoved tree with no untracked covered
            // file. A skip keeps the memo it stood on: it names the commit the checks ran on.
            // A run of the near script tests only is not a pass of the stage (#4773).
            let remember = deciders.as_ref().filter(|_| {
                !run.ran_near
                    && stage_result.passed
                    && (passed_on.is_some()
                        || (!stage_common.tested_sha.is_empty()
                            && memo::untracked(&opts.repo)
                                .is_some_and(|u| !u.iter().any(|p| memo::covers(stage, p, &cfg)))))
            });
            let stage_memo = remember.map(|d| memo::Memo {
                passed_on: passed_on.clone().unwrap_or_else(|| tested.sha.clone()),
                deciders: d.clone(),
                plan_key: key.clone(),
                covers_key: memo::covers_key(stage, &cfg),
            });
            // A pass of the script tests, or the one a reuse stood on, is kept when the tree was
            // clean and HEAD didn't move, whether the stage passed or not (#4696).
            if let Some(m) = run.script_memo.take() {
                if !stage_common.tested_sha.is_empty() && !run.ran_near {
                    script_tests = script_memo::to_value(&m);
                }
            }
            if let Err(e) = store.write_with(
                &tested.sha,
                stage,
                &stage_result,
                !stage_common.tested_sha.is_empty(),
                stage_memo.as_ref(),
                script_tests,
            ) {
                run.progress
                    .warn(&format!("could not keep the {stage} result: {e}"));
            }
        }
        stopped = rec.failed();
        statuses.push(status);
        all.extend(rec);
    }
    common.tested_sha = tested.now(&opts.repo);
    let mut result = all.result(skip, &common, stage_name, statuses);
    if let Some(note) = defer_note {
        result.context = format!("PASS: verify-device {note}.");
        result.markers.push(DEVICE_PENDING.to_string());
    }
    if let (Some(note), true) = (left_on_base, result.passed) {
        result.context.push_str(&format!("\n{ON_BASE_LINE}{note}."));
    }
    VerifyOutcome::Result(Box::new(result))
}

/// The status of a device stage left to the base branch (#4492): a pass, with no record.
pub const ON_BASE: &str = "on_base";

/// The start of the context line of a device stage left to the base branch (#4492).
pub const ON_BASE_LINE: &str = "ON BASE: verify-device was left to the base branch: ";

/// The marker of a deferred device stage (#4117): it has to run before the PR merges.
pub const DEVICE_PENDING: &str = "device_pending";

/// A config or plan error: one failing `verify config` check, nothing else run. A `--stage`
/// run keeps it as that stage's result.
fn config_error(
    opts: &VerifyOptions,
    tested: &Tested,
    mut common: Common,
    message: &str,
) -> VerifyOutcome {
    let mut rec = Recorder::default();
    rec.fail("verify config", message, 0, message, &[]);
    common.tested_sha = tested.now(&opts.repo);
    let stages = opts
        .stage
        .map(|s| {
            vec![StageStatus {
                stage: s,
                status: "fail".to_string(),
                seconds: 0,
                note: None,
                passed_on: None,
            }]
        })
        .unwrap_or_default();
    let result = rec.result(
        None,
        &common,
        opts.stage.map_or("all", Stage::as_str),
        stages,
    );
    if let (Some(stage), false) = (opts.stage, opts.summary) {
        if let Some(store) = Store::open(&opts.repo) {
            if let Err(e) = store.write(
                &tested.sha,
                stage,
                &result,
                !common.tested_sha.is_empty(),
                None,
            ) {
                eprintln!("WARNING: could not keep the {stage} result: {e}");
            }
        }
    }
    VerifyOutcome::Result(Box::new(result))
}

/// The plan for this change, as `conductor pipeline verify-plan` makes it, with verify.sh's
/// `VERIFY_CRATES` override (cargo mode): that crate list, no diff, no validate, smokes,
/// script tests or `[[test_when]]`.
fn make_plan(opts: &VerifyOptions, cfg: &VerifyConfig) -> Result<VerifyPlan, String> {
    let repo = opts.repo.as_path();
    let cmd_mode = cfg.commands.is_some();
    let crates_override: Option<Vec<String>> = (!cmd_mode)
        .then(|| std::env::var("VERIFY_CRATES").ok())
        .flatten()
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.split_whitespace().map(str::to_string).collect());
    let (wf, mut warnings) = workflow_index(repo);
    let (changed, merge_base) = if crates_override.is_some() {
        (Some(Vec::new()), None)
    } else {
        match changed_paths(repo, &opts.base) {
            Ok((mb, list)) => (Some(list), Some(mb)),
            Err(w) => {
                warnings.push(w);
                (None, None)
            }
        }
    };
    let (crates, crate_warnings) = resolve_crates(cfg, || run_cargo_metadata(repo))?;
    warnings.extend(crate_warnings);
    let mut plan = decide(changed.as_deref(), cfg, &crates, &wf);
    plan.merge_base = merge_base;
    plan.warnings = warnings;
    if let Some(list) = crates_override {
        plan.crates = list;
        plan.filters.clear();
        plan.skip = None;
        plan.build = true;
        plan.validate = false;
        plan.script_tests = false;
        plan.smoke = false;
        plan.unknown_diff = false;
        plan.changed.clear();
        plan.merge_base = None;
        // No diff was read, so no [[test_when]] entry can match: none is run or recorded.
        plan.test_when.clear();
    }
    Ok(plan)
}

/// `--summary`: merge each stage's result for HEAD, from `PRIOR_CONTEXTS` (or the file
/// `PRIOR_CONTEXTS_FILE` names, #4413) when a
/// `verify-<stage>` step left one there, else from the store. Inside verify.wf's stage loop
/// only the current round's entries count, in the order they ran ([`store::round_order`],
/// #4115): no record, and no earlier round's entry.
fn summarize(
    host: &VerifyHost,
    opts: &VerifyOptions,
    cfg: &VerifyConfig,
    tested: &Tested,
) -> VerifyOutcome {
    // $PRIOR_CONTEXTS, or the file $PRIOR_CONTEXTS_FILE names when it is too large (#4413).
    let prior = match env_value("PRIOR_CONTEXTS") {
        Ok(p) => p,
        Err(m) => return VerifyOutcome::Misfit(m),
    };
    let store = Store::open(&opts.repo);
    let source = verify_script_source(host, &opts.repo);
    let merged = store::merge_round(
        &prior,
        &cfg.stages.order,
        &tested.sha,
        &cfg.output,
        |stage, v| {
            let step = format!("verify-{stage}");
            schema::check_result(&v, &source, &step, Some(stage))?;
            let r =
                serde_json::from_value::<VerifyResult>(v).map_err(|e| format!("{step}: {e}"))?;
            let clean = !r.tested_sha.is_empty() && r.tested_sha == tested.sha;
            Ok(Got { result: r, clean })
        },
        |stage| {
            let rec = store.as_ref()?.read(&tested.sha, stage)?.ok()?;
            Some(Got {
                clean: rec.clean,
                result: rec.result,
            })
        },
    );
    let mut result = match merged {
        Ok(r) => r,
        Err(m) => return VerifyOutcome::Misfit(m),
    };
    if result.tested_sha != tested.now(&opts.repo) {
        result.tested_sha = String::new();
    }
    VerifyOutcome::Result(Box::new(result))
}

/// `KIND: CMD` with `CMD` cut to 60 characters (59 and `…`), as `vc_cmd_label`.
fn cmd_label(kind: &str, cmd: &str) -> String {
    format!("{kind}: {}", cut60(cmd))
}

/// `cmd` cut to 60 characters: as it is, or its first 59 and `…`.
fn cut60(cmd: &str) -> String {
    if cmd.chars().count() <= 60 {
        cmd.to_string()
    } else {
        format!("{}…", cmd.chars().take(59).collect::<String>())
    }
}

/// `(label, command, index)` per command of `list`, with ` (2)`, ` (3)`… on a label that
/// repeats an earlier one, as `vc_cmd_checks`.
fn cmd_checks(kind: &str, list: &[String]) -> Vec<(String, String, usize)> {
    let mut used: Vec<String> = Vec::new();
    list.iter()
        .enumerate()
        .filter(|(_, c)| !c.is_empty())
        .map(|(i, cmd)| {
            let base = cmd_label(kind, cmd);
            let mut label = base.clone();
            let mut n = 2;
            while used.contains(&label) {
                label = format!("{base} ({n})");
                n += 1;
            }
            used.push(label.clone());
            (label, cmd.clone(), i)
        })
        .collect()
}

/// A Rust change for the precheck (`\.rs$|(^|/)Cargo\.(toml|lock)$|(^|/)build\.rs$|\.snap$`).
fn is_precheck_file(p: &str) -> bool {
    let base = p.rsplit('/').next().unwrap_or(p);
    p.ends_with(".rs") || p.ends_with(".snap") || matches!(base, "Cargo.toml" | "Cargo.lock")
}

/// The `*.snap.new` files under `root`, outside `./target` and `.git`, sorted.
fn snap_new_files(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, top: bool, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let path = e.path();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if name == ".git" || (top && name == "target") {
                    continue;
                }
                walk(&path, false, out);
            } else if name.ends_with(".snap.new") {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, true, &mut out);
    out.sort();
    out
}

/// The integration tests that write the snapshots with one prefix.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SnapshotTests {
    /// A test program of its own.
    Program(String),
    /// A module of a test program that holds several files (#4707).
    Module { program: String, module: String },
}

/// The tests that write `<krate>/tests/snapshots/<prefix>__*.snap`: module `<prefix>` of program
/// `<p>` when only `tests/<p>/<prefix>.rs` beside a `tests/<p>/main.rs` has that name, otherwise
/// the program `<prefix>`.
pub fn snapshot_tests(krate: &Path, prefix: &str) -> SnapshotTests {
    let tests = krate.join("tests");
    let file = format!("{prefix}.rs");
    if !tests.join(&file).is_file() && !tests.join(prefix).join("main.rs").is_file() {
        let mut programs: Vec<String> = std::fs::read_dir(&tests)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().join("main.rs").is_file() && e.path().join(&file).is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        programs.sort();
        if let Some(program) = programs.into_iter().next() {
            return SnapshotTests::Module {
                program,
                module: prefix.to_string(),
            };
        }
    }
    SnapshotTests::Program(prefix.to_string())
}

/// What to add to `cargo test --workspace` to run `targets`, per call: the programs, then the
/// modules. A call with nothing to run is left out.
fn snapshot_test_args(targets: &[SnapshotTests]) -> Vec<Vec<String>> {
    let mut programs = Vec::new();
    let mut modules = Vec::new();
    let mut filters = Vec::new();
    for target in targets {
        match target {
            SnapshotTests::Program(name) => {
                programs.extend(["--test".to_string(), name.clone()]);
            }
            SnapshotTests::Module { program, module } => {
                modules.extend(["--test".to_string(), program.clone()]);
                filters.push(format!("{module}::"));
            }
        }
    }
    if !filters.is_empty() {
        modules.push("--".to_string());
        modules.extend(filters);
    }
    [programs, modules]
        .into_iter()
        .filter(|args| !args.is_empty())
        .collect()
}

/// `cargo build`'s check name.
const CARGO_BUILD: &str = "cargo build";
/// The test-target build's check name, the compile gate of a run that tests crates (#4205).
const TEST_TARGETS: &str = "test targets compile";
/// The build-stage checks whose failure skips the checks that need a build: `cargo build`,
/// command mode's `build` and `test targets compile`.
const BUILD_GATES: &[&str] = &[CARGO_BUILD, "build", TEST_TARGETS];

/// Whether a command's captured output says the disk was full (#4449).
fn full_disk_in(capture: &Capture) -> bool {
    match capture {
        Capture::Merged(p) => FullDiskScan::file(p),
        Capture::Split { out, err } => FullDiskScan::file(err) || FullDiskScan::file(out),
    }
}

/// `program args…`, cut to a line's length.
fn command_line(spec: &Spec) -> String {
    let line = std::iter::once(spec.program.as_str())
        .chain(spec.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ");
    match line.char_indices().nth(120) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line,
    }
}

/// The line `pipeline verify` and `pipeline acceptance-checks` print for
/// [`VerifyOutcome::DiskFull`] (#4449).
pub fn disk_full_message(command: &str) -> String {
    format!(
        "the disk is full: `{command}` failed, and its output has \"No space left on device\"; \
         nothing was recorded and no fix agent starts for it. Free disk space, then resume the \
         run: a plain resume runs this stage again"
    )
}

struct Run<'a> {
    /// What the code above this crate answers.
    host: &'a VerifyHost,
    opts: &'a VerifyOptions,
    cfg: &'a VerifyConfig,
    plan: &'a VerifyPlan,
    env: Vec<(OsString, OsString)>,
    progress: Reporter,
    logs: PathBuf,
    n: usize,
    /// The build check that failed ([`BUILD_GATES`]), in this run or (for `--stage
    /// test`/`device`) in the commit's record; it names the skip reason ([`Run::not_run`]).
    build_failed: Option<&'static str>,
    /// The status of `conductor workflow validate`, when known.
    validate_status: Option<String>,
    cancelled: bool,
    /// The command that failed on a full disk (#4449), which stops the run as a cancel does.
    disk_full: Option<String>,
    /// The acceptance checks' evidence (#4364); `None` in verify, where every check runs.
    gate: Option<Gate>,
    /// The quick check's tests (#4367), which the plan of its test calls has as filters; `None`
    /// in every other run.
    near: Option<Vec<NearTests>>,
    /// The `[[test_when]]` suites an earlier step of this run passed on this commit (#4410),
    /// name → summary: recorded as passed without running. Empty in every other run.
    passed: passed::PassedNotes,
    /// The device entries that ran their early check (#4470), `(run_early, run)`, in this
    /// run's stage; empty without `early`.
    ran_early: Vec<(String, String)>,
    /// Whether this stage's script tests ran the near files only (#4773), or skipped them for
    /// none being near: the stage's record then keeps no memo.
    ran_near: bool,
    /// Where a pass of `pipeline script tests` is kept and found (#4696): the store in plain
    /// verify, `None` in the acceptance checks and the quick check, which run the tests as
    /// before.
    scripts_store: Option<Store>,
    /// The pass of the script tests the test stage's record keeps (#4696): one that ran in this
    /// stage, or the one a reuse stood on.
    script_memo: Option<script_memo::ScriptTestsMemo>,
}

impl Run<'_> {
    fn cmd_mode(&self) -> bool {
        self.cfg.commands.is_some()
    }

    /// The skip reason of a check a failed build makes pointless: `not run: test targets
    /// don't compile` after the compile gate, else `not run: cargo build failed` (command
    /// mode: `not run: build failed`).
    fn not_run(&self) -> &'static str {
        match self.build_failed {
            Some(TEST_TARGETS) => "not run: test targets don't compile",
            _ if self.cmd_mode() => "not run: build failed",
            _ => "not run: cargo build failed",
        }
    }

    fn log(&mut self, what: &str) -> PathBuf {
        self.n += 1;
        self.logs.join(format!("{}-{what}.log", self.n))
    }

    fn timeout(&self, own: Option<u64>) -> Option<u64> {
        own.or(self.cfg.stages.timeout)
    }

    /// The check `name` starts: called just before its first command.
    fn begin(&mut self, name: &str) {
        self.progress.start(name, Instant::now());
    }

    /// Run `spec`; a cancel marks the run cancelled.
    fn exec(&mut self, spec: &Spec) -> Ended {
        let ended = match exec::run_watched(spec, &mut self.progress) {
            Ok(ended) => ended,
            Err(e) => {
                let (Capture::Merged(p) | Capture::Split { err: p, .. }) = &spec.capture;
                if let Err(we) =
                    std::fs::write(p, format!("could not run `{}`: {e}\n", spec.program))
                {
                    self.progress.warn(&format!(
                        "`{}` could not run ({e}), and the reason could not be kept in {}: {we}",
                        spec.program,
                        p.display()
                    ));
                }
                Ended::NotStarted
            }
        };
        if ended == Ended::Cancelled || exec::cancelled() {
            self.cancelled = true;
        } else if !ended.success() && self.disk_full.is_none() && full_disk_in(&spec.capture) {
            // Nothing for a fix agent: the rest would fail the same way (#4449).
            self.disk_full = Some(command_line(spec));
            self.cancelled = true;
        }
        ended
    }

    /// `cargo ARGS…` from the repo root, output merged into `log`.
    fn cargo(&mut self, args: &[String], log: &Path, extra: &[(&str, &str)]) -> Ended {
        let mut env = self.env.clone();
        for (k, v) in extra {
            env.retain(|(ek, _)| ek != k);
            env.push(((*k).into(), (*v).into()));
        }
        let spec = Spec {
            program: "cargo".to_string(),
            args: args.to_vec(),
            cwd: self.opts.repo.clone(),
            env,
            timeout: self.timeout(None).map(std::time::Duration::from_secs),
            capture: Capture::Merged(log.to_path_buf()),
        };
        self.exec(&spec)
    }

    /// [`Run::stage`] between two reads of the real database's schema ([`Run::guarded`]).
    fn guarded_stage(&mut self, stage: Stage, rec: &mut Recorder) {
        self.guarded(rec, |run, rec| run.stage(stage, rec));
    }

    /// `checks` between two reads of the real database's schema ([`tripwire`]).
    fn guarded(&mut self, rec: &mut Recorder, checks: impl FnOnce(&mut Self, &mut Recorder)) {
        let before = match tripwire::real_schema_versions() {
            Ok(r) => Some(r),
            Err(e) => {
                self.progress.warn(&format!(
                    "could not read the schema versions of {} ({e}); the schema tripwire is off",
                    tripwire::real_db_path().display()
                ));
                None
            }
        };
        checks(self, rec);
        if self.cancelled {
            return;
        }
        if let Some(before) = before {
            if let Some((summary, detail)) =
                tripwire::compare(&before, tripwire::real_schema_versions())
            {
                rec.fail(tripwire::CHECK_NAME, &summary, 0, &detail, &[]);
            }
        }
    }

    fn stage(&mut self, stage: Stage, rec: &mut Recorder) {
        match stage {
            Stage::Lint => self.lint(rec),
            Stage::Build => self.build(rec),
            Stage::Test => self.test(rec),
            Stage::Device => self.device(rec),
        }
    }

    // --- lint ---------------------------------------------------------------------------

    fn lint(&mut self, rec: &mut Recorder) {
        self.command_order(rec);
        if let Some(c) = self.cfg.commands.clone() {
            if self.plan.commands {
                for (name, cmd, i) in cmd_checks("lint", &c.lint) {
                    let (reader, timeout) = c.option("lint", i);
                    self.cmd_check(rec, &name, &cmd, reader, timeout);
                    if self.cancelled {
                        return;
                    }
                }
            }
            return;
        }
        self.fmt(rec);
        if self.cancelled {
            return;
        }
        // A [path_tests] crate runs filtered tests only, no clippy (#4204).
        for krate in self.plan.clippy_crates() {
            self.clippy(rec, &krate);
            if self.cancelled {
                return;
            }
        }
    }

    /// `pipeline command order` (#4752): a changed script calls no `conductor pipeline`
    /// subcommand that is new in this PR ([`command_order`]). Recorded only when it applies: a
    /// changed script, and the CLI reference at the merge base and in the tree.
    fn command_order(&mut self, rec: &mut Recorder) {
        let name = command_order::CHECK_NAME;
        let Some(base) = self.plan.merge_base.clone() else {
            return;
        };
        let found =
            command_order::command_order_problems(&self.opts.repo, &base, &self.plan.changed);
        let Some(problems) = found.transpose() else {
            return;
        };
        if self.gate(rec, name) != Gated::Run {
            return;
        }
        match problems {
            Ok(p) if p.is_empty() => rec.pass(
                name,
                "no changed script calls a pipeline subcommand new in this PR",
                0,
            ),
            Ok(p) => rec.fail(name, &p.join(" "), 0, &p.join("\n"), &[]),
            Err(e) => rec.skip(name, &format!("not run: {e}")),
        }
    }

    fn fmt(&mut self, rec: &mut Recorder) {
        if self.gate(rec, "cargo fmt") != Gated::Run {
            return;
        }
        // fmt-fix runs just before verify, so a failure here means rustfmt itself couldn't
        // format the code, usually a parse error.
        self.begin("cargo fmt");
        let log = self.log("fmt");
        let t0 = Instant::now();
        let ended = self.cargo(
            &args(&["fmt", "--all", "--check", "--", "--color", "never"]),
            &log,
            &[],
        );
        if self.cancelled {
            return;
        }
        let secs = t0.elapsed().as_secs();
        if ended.success() {
            rec.pass("cargo fmt", "ok", secs);
        } else {
            rec.fail(
                "cargo fmt",
                "cargo fmt --all --check failed after fmt-fix (rustfmt couldn't format the code, usually a parse error)",
                secs,
                &readers::join_trim(&readers::head(&log, 30)),
                &[],
            );
        }
    }

    fn clippy(&mut self, rec: &mut Recorder, krate: &str) {
        let name = format!("cargo clippy -p {krate}");
        if self.gate(rec, &name) != Gated::Run {
            return;
        }
        self.begin(&name);
        let log = self.log("clippy");
        let mut a = args(&["clippy", "-p", krate, "--all-targets"]);
        a.extend(self.cfg.clippy_args.iter().cloned());
        a.extend(args(&["--", "-D", "warnings"]));
        let t0 = Instant::now();
        let ended = self.cargo(&a, &log, &[]);
        if self.cancelled {
            return;
        }
        let secs = t0.elapsed().as_secs();
        if ended.success() {
            rec.pass(&name, "no warnings", secs);
        } else {
            rec.fail(
                &name,
                &timed_out_or(&ended, "clippy reported errors"),
                secs,
                &readers::first_errors(&log),
                &readers::error_sig(&log),
            );
        }
    }

    // --- build --------------------------------------------------------------------------

    fn build(&mut self, rec: &mut Recorder) {
        if let Some(c) = self.cfg.commands.clone() {
            if self.plan.commands && !c.build.is_empty() {
                let (reader, timeout) = c.option("build", 0);
                if !self.cmd_check(rec, "build", &c.build, reader, timeout) {
                    self.build_failed = Some("build");
                }
                if self.cancelled {
                    return;
                }
            }
            // In command mode the build is the repo's app, not conductor: validate doesn't
            // wait on it.
            self.validate(rec);
            return;
        }
        // The test-target build is the compile check of a run that tests crates (#4205): the
        // test calls after it resolve features alike and reuse it, so no separate `cargo
        // build` compiles the crates again.
        let rust_change =
            self.plan.unknown_diff || self.plan.changed.iter().any(|p| is_precheck_file(p));
        let gate = rust_change || !self.plan.crates.is_empty();
        if gate {
            self.test_targets(rec);
            if self.cancelled {
                return;
            }
        }
        if rust_change {
            self.snapshots(rec);
            if self.cancelled {
                return;
            }
        }
        // `cargo build` only for what the tests don't build: the binary validate and the
        // smokes run when the repo's conductor is `cargo run --bin <X>`, else (nothing else
        // compiled the code) the whole workspace, as before.
        let bin = if self.plan.validate || self.plan.smoke {
            cargo_run_bin_args(&self.cfg.conductor)
        } else {
            None
        };
        if let Some(bin) = bin {
            self.cargo_build(rec, &bin);
        } else if !gate && self.plan.build {
            self.cargo_build(rec, &[]);
        }
        if self.cancelled {
            return;
        }
        self.validate(rec);
    }

    /// One compile gate: skipped after an earlier failed gate, else runs `cargo <a>` to a log,
    /// records `name` as passed (`ok_summary`) or failed (`fail_msg`, with `detail` of the log)
    /// and sets `build_failed` on a failure, so every gate skips what needs a build the same way.
    #[allow(clippy::too_many_arguments)]
    fn compile_check(
        &mut self,
        rec: &mut Recorder,
        name: &'static str,
        log_name: &str,
        a: &[String],
        ok_summary: &str,
        fail_msg: &str,
        detail: &dyn Fn(&Path) -> String,
    ) {
        if self.build_failed.is_some() {
            rec.skip(name, self.not_run());
            return;
        }
        match self.gate(rec, name) {
            Gated::Run => {}
            Gated::Pass => return,
            Gated::Fail => {
                self.build_failed = Some(name);
                return;
            }
        }
        self.begin(name);
        let log = self.log(log_name);
        let t0 = Instant::now();
        let ended = self.cargo(a, &log, &[]);
        if self.cancelled {
            return;
        }
        let secs = t0.elapsed().as_secs();
        if ended.success() {
            rec.pass(name, ok_summary, secs);
        } else {
            self.build_failed = Some(name);
            rec.fail(
                name,
                &timed_out_or(&ended, fail_msg),
                secs,
                &detail(&log),
                &readers::error_sig(&log),
            );
        }
    }

    /// `cargo build` with `extra` (the `--bin` of the configured `cargo run`, or nothing for
    /// the whole workspace), recorded as `cargo build`; skipped after a failed compile gate.
    fn cargo_build(&mut self, rec: &mut Recorder, extra: &[String]) {
        let mut a = args(&["build"]);
        a.extend(extra.iter().cloned());
        let summary = if extra.is_empty() {
            "ok".to_string()
        } else {
            format!("ok ({})", extra.join(" "))
        };
        self.compile_check(
            rec,
            CARGO_BUILD,
            "build",
            &a,
            &summary,
            "build failed",
            &readers::first_errors,
        );
    }

    /// precheck-tests.sh's first check (#3238): every test target in the workspace compiles,
    /// with the workspace features the test calls use. Since #4205 it is the compile gate:
    /// a failure skips the checks that need a build.
    fn test_targets(&mut self, rec: &mut Recorder) {
        let a = workspace_cargo(&["test"], &["--no-run"], self.cfg.workspace_features_args());
        self.compile_check(
            rec,
            TEST_TARGETS,
            "no-run",
            &a,
            "ok",
            "test targets don't compile (cargo test --workspace --no-run)",
            &|log| {
                format!(
                    "Fix every error, including test code in other modules and crates that builds the types you changed:\n{}",
                    readers::compile_errors(log)
                )
            },
        );
    }

    /// precheck-tests.sh's second check (#3238): no insta snapshot is pending. Recorded only
    /// when the repo tracks snapshots (`<crate>/tests/snapshots/<prefix>__<name>.snap`, where the
    /// prefix is a test binary or a module of one, [`snapshot_tests`]).
    fn snapshots(&mut self, rec: &mut Recorder) {
        const NAME: &str = "pending snapshots";
        let tracked =
            git_out(&self.opts.repo, &["ls-files", "*/tests/snapshots/*.snap"]).unwrap_or_default();
        let mut targets: Vec<SnapshotTests> = tracked
            .lines()
            .filter_map(|l| {
                let (krate, rest) = l.split_once("/tests/snapshots/")?;
                if krate.contains('/') || rest.contains('/') {
                    return None;
                }
                let (prefix, _) = rest.split_once("__")?;
                Some(snapshot_tests(&self.opts.repo.join(krate), prefix))
            })
            .collect();
        targets.sort();
        targets.dedup();
        if targets.is_empty() {
            return;
        }
        if self.build_failed.is_some() {
            rec.skip(NAME, self.not_run());
            return;
        }
        if self.gate(rec, NAME) != Gated::Run {
            return;
        }
        // Clear leftovers from earlier runs first, so only this change's are reported.
        for f in snap_new_files(&self.opts.repo) {
            let _ = std::fs::remove_file(f);
        }
        let t0 = Instant::now();
        // One call for every snapshot test binary, with the workspace's feature resolution, so
        // it reuses the test targets just built (#4205), and one for the modules of a binary, which
        // leaves out its other tests (#4707). A failing snapshot assertion fails the test; only
        // the .snap.new files matter.
        self.begin(NAME);
        for args in snapshot_test_args(&targets) {
            let log = self.log("snap");
            let mut a = workspace_cargo(&["test"], &[], self.cfg.workspace_features_args());
            a.extend(args);
            self.cargo(&a, &log, &[("INSTA_UPDATE", "new")]);
            if self.cancelled {
                return;
            }
        }
        let secs = t0.elapsed().as_secs();
        let pending = snap_new_files(&self.opts.repo);
        if pending.is_empty() {
            rec.pass(NAME, "no pending snapshots", secs);
            return;
        }
        let rel = |p: &Path| {
            p.strip_prefix(&self.opts.repo)
                .unwrap_or(p)
                .display()
                .to_string()
        };
        let mut diffs = String::new();
        let mut items = Vec::new();
        for new in &pending {
            let old = new.with_extension("");
            items.push(rel(&old));
            if old.is_file() {
                let out = std::process::Command::new("diff")
                    .arg("-u")
                    .arg(&old)
                    .arg(new)
                    .output();
                let text = match out {
                    Ok(o) if o.status.code().is_some_and(|c| c <= 1) => {
                        String::from_utf8_lossy(&o.stdout)
                            .lines()
                            .skip(2)
                            .take(40)
                            .collect::<Vec<_>>()
                            .join("\n")
                    }
                    _ => format!(
                        "(diff failed; compare {} with {} directly)",
                        rel(new),
                        rel(&old)
                    ),
                };
                diffs.push_str(&format!("\n--- {}\n{text}", rel(&old)));
            } else {
                diffs.push_str(&format!(
                    "\n--- {} (new snapshot, no .snap yet)\n{}",
                    rel(&old),
                    readers::join_trim(&readers::head(new, 40))
                ));
            }
        }
        rec.fail(
            NAME,
            &format!("{} insta snapshot(s) changed", pending.len()),
            secs,
            &format!(
                "For each, if the new rendering is what the change intends, replace the .snap with the .snap.new (mv); otherwise fix the code. Never commit a .snap.new file.{diffs}"
            ),
            &items,
        );
    }

    /// `conductor workflow validate --all`, with the conductor the repo configures (#3290). Static
    /// validate is read-only and never migrates the database (#3470).
    fn validate(&mut self, rec: &mut Recorder) {
        const NAME: &str = "conductor workflow validate";
        if !self.plan.validate {
            return;
        }
        if !self.cmd_mode() && self.build_failed.is_some() {
            rec.skip(NAME, self.not_run());
            self.validate_status = Some("skipped".to_string());
            return;
        }
        match self.gate(rec, NAME) {
            Gated::Run => {}
            decided => {
                let status = if decided == Gated::Pass {
                    "pass"
                } else {
                    "fail"
                };
                self.validate_status = Some(status.to_string());
                return;
            }
        }
        self.begin(NAME);
        let log = self.log("validate");
        let mut conductor = self.cfg.conductor.clone();
        let program = conductor.remove(0);
        conductor.extend(args(&["workflow", "validate", "--all"]));
        if !self.cfg.templates.is_empty() {
            conductor.push("--templates".to_string());
        }
        conductor.extend(args(&["--path", "."]));
        let spec = Spec {
            program,
            args: conductor,
            cwd: self.opts.repo.clone(),
            env: self.env.clone(),
            timeout: self.timeout(None).map(std::time::Duration::from_secs),
            capture: Capture::Merged(log.clone()),
        };
        let t0 = Instant::now();
        let ended = self.exec(&spec);
        if self.cancelled {
            return;
        }
        let secs = t0.elapsed().as_secs();
        if ended.success() {
            rec.pass(NAME, &readers::join_trim(&readers::tail(&log, 1)), secs);
            self.validate_status = Some("pass".to_string());
        } else {
            let shown: Vec<String> = readers::validate_failures(&log, 40)
                .into_iter()
                .filter(|l| !l.is_empty())
                .collect();
            let detail = if shown.is_empty() {
                readers::join_trim(&readers::tail(&log, 5))
            } else {
                shown.join("\n")
            };
            let items = result::unique_sorted(
                readers::validate_failures(&log, usize::MAX)
                    .into_iter()
                    .map(|l| l.trim_start().to_string()),
            );
            rec.fail(
                NAME,
                &timed_out_or(&ended, "workflow or template validation failed"),
                secs,
                &detail,
                &items,
            );
            self.validate_status = Some("fail".to_string());
        }
    }

    // --- test ---------------------------------------------------------------------------

    fn test(&mut self, rec: &mut Recorder) {
        if let Some(c) = self.cfg.commands.clone() {
            if self.plan.commands {
                for (name, cmd, i) in cmd_checks("test", &c.test) {
                    if self.build_failed.is_some() {
                        rec.skip(&name, self.not_run());
                        continue;
                    }
                    let (reader, timeout) = c.option("test", i);
                    self.cmd_check(rec, &name, &cmd, reader, timeout);
                    if self.cancelled {
                        return;
                    }
                }
            }
        } else if self.build_failed.is_some() {
            for krate in &self.plan.crates {
                rec.skip(&format!("cargo nextest -p {krate}"), self.not_run());
            }
        } else {
            let passed = self.nextest(rec);
            if self.cancelled {
                return;
            }
            self.flaky(rec, &passed);
            if self.cancelled {
                return;
            }
        }
        self.test_when(Stage::Test, rec);
        if self.cancelled {
            return;
        }
        self.smokes(rec);
        if self.cancelled {
            return;
        }
        self.script_tests(rec);
    }

    /// `cargo nextest run` per crate; returns the crates whose run passed.
    fn nextest(&mut self, rec: &mut Recorder) -> Vec<String> {
        let mut passed = Vec::new();
        for krate in self.plan.crates.clone() {
            // The name stays `cargo nextest -p <crate>`: stages, the summary merge and the
            // build-failed skips key on it. The filter goes in the summary (#4204).
            let name = format!("cargo nextest -p {krate}");
            let filter = self.plan.filter_for(&krate).map(str::to_string);
            let gated = self.gate_tests(rec, &name, &krate, filter.as_deref());
            if self.cancelled {
                return passed;
            }
            let (rest, rest_note) = match gated {
                GatedTests::Run { rest, note } => (rest, note),
                GatedTests::Pass => {
                    passed.push(krate);
                    continue;
                }
                GatedTests::Fail => continue,
            };
            self.begin(&name);
            let log = self.log("nextest");
            // The crate's own filter, AND-ed with the tests CI hasn't run (#4364).
            let selected = match (&filter, &rest) {
                (Some(f), Some(r)) => Some(format!("({f}) & ({r})")),
                (f, r) => f.clone().or_else(|| r.clone()),
            };
            let mut a = nextest_args(
                &krate,
                selected.as_deref(),
                self.cfg.workspace_features_args(),
                false,
            );
            // A module without tests is no failure of the quick check (#4367).
            let near = self.near.iter().flatten().find(|t| t.krate == krate);
            if near.is_some_and(|t| t.may_be_empty) {
                for flag in a.iter_mut().filter(|f| f.as_str() == "--no-tests=fail") {
                    *flag = "--no-tests=pass".to_string();
                }
            }
            let t0 = Instant::now();
            let ended = self.cargo(&a, &log, &[]);
            if self.cancelled {
                return passed;
            }
            let secs = t0.elapsed().as_secs();
            let mut summary = readers::nextest_summary(&log);
            let leaks = readers::leaky_tests(&log);
            if !leaks.is_empty() {
                summary = readers::name_leaky(&summary, &leaks);
                rec.leaky
                    .extend(leaks.iter().map(|t| format!("{name}: {t}")));
            }
            if let (Some(note), false) = (&rest_note, summary.is_empty()) {
                summary.push_str(&format!(" ({note})"));
            }
            if ended.success() {
                let none = self.near.is_some()
                    && readers::lines(&log).any(|l| l.contains("] 0 tests run"));
                let s = if none {
                    "no tests near it"
                } else if summary.is_empty() {
                    "passed"
                } else {
                    summary.as_str()
                };
                rec.pass(&name, &filtered_summary(s, filter.as_deref()), secs);
                passed.push(krate);
                continue;
            }
            let all = readers::nextest_failing(&log);
            self.failing(&name, &all);
            let failing = readers::failing_for_detail(&all);
            if let Some(f) = filter
                .as_deref()
                .filter(|_| failing.is_empty())
                .filter(|_| readers::lines(&log).any(|l| l.contains("no tests to run")))
            {
                // --no-tests=fail: the [path_tests] filter selected nothing.
                rec.fail(
                    &name,
                    &filtered_summary("the [path_tests] filter matched no tests", Some(f)),
                    secs,
                    &format!(
                        "The [path_tests] filter for {krate} in .conductor/verify.toml matched no tests; fix or remove it: {f}\n{}",
                        readers::join_trim(&readers::tail(&log, 5))
                    ),
                    &[],
                );
            } else if !failing.is_empty() {
                let panics = readers::panics(&log, 20);
                let mut detail = format!("Failing tests:\n{}", failing.join("\n"));
                if !panics.is_empty() {
                    detail.push('\n');
                    detail.push_str(&readers::join_trim(&panics));
                }
                let s = if summary.is_empty() {
                    "tests failed".to_string()
                } else {
                    summary
                };
                rec.fail(
                    &name,
                    &filtered_summary(&s, filter.as_deref()),
                    secs,
                    &detail,
                    &all,
                );
            } else {
                // No test failed, so it didn't compile or nextest couldn't run.
                let s = match ended {
                    Ended::TimedOut { .. } => ended.describe(),
                    _ => format!("nextest exited {} without a test result", ended.code()),
                };
                rec.fail(
                    &name,
                    &filtered_summary(&s, filter.as_deref()),
                    secs,
                    &readers::first_errors(&log),
                    &readers::error_sig(&log),
                );
            }
        }
        passed
    }

    /// The flaky-test rerun (#3485), for the crates whose main nextest run passed.
    fn flaky(&mut self, rec: &mut Recorder, passed: &[String]) {
        const NAME: &str = flaky::CHECK_NAME;
        if !self.cfg.flaky.enabled {
            return;
        }
        let (reruns, max_tests, budget) = flaky::settings(&self.cfg.flaky);
        let Some(merge_base) = self.plan.merge_base.clone() else {
            // Diffing against HEAD would list only uncommitted changes and select no tests.
            if !passed.is_empty() {
                self.progress.warn(&format!(
                    "no merge base with {}; changed tests can't be selected for the flaky rerun",
                    self.opts.base
                ));
                rec.skip(
                    NAME,
                    "not run: no merge base with the base branch; changed tests can't be selected",
                );
            }
            return;
        };
        let mut targets: Vec<(String, String)> = Vec::new();
        let mut total = 0usize;
        let mut diff_failed: Vec<String> = Vec::new();
        for krate in passed {
            // A [path_tests] crate has no changed Rust files, and a rerun must never run it
            // without its filter (#4204). The quick check's filters (#4367) don't say that.
            if self.near.is_none() && self.plan.filter_for(krate).is_some() {
                continue;
            }
            let (names, failed) =
                flaky::changed_tests(&self.opts.repo, krate, &merge_base, &self.plan.changed);
            for f in &failed {
                self.progress.warn(&format!(
                    "git diff failed for {f}; its changed tests can't be selected"
                ));
            }
            diff_failed.extend(failed);
            if names.is_empty() {
                continue;
            }
            total += names.len();
            targets.push((krate.clone(), flaky::filter_expr(&names)));
        }
        if !diff_failed.is_empty() {
            rec.skip(
                NAME,
                &format!(
                    "not run: git diff failed for {}; changed tests can't be selected",
                    diff_failed.join(" ")
                ),
            );
            return;
        }
        if total > max_tests as usize {
            rec.skip(
                NAME,
                &format!("not run: {total} tests changed (limit {max_tests})"),
            );
            return;
        }
        if total == 0 || self.gate(rec, NAME) != Gated::Run {
            return;
        }
        self.begin(NAME);
        let start = Instant::now();
        let mut done = 0u32;
        let mut capped = false;
        let mut fail_at = 0u32;
        let mut fail_names: Vec<String> = Vec::new();
        let mut fail_detail = String::new();
        let mut i = 1u32;
        while i <= reruns {
            if i > 1 && start.elapsed().as_secs() >= budget {
                capped = true;
                break;
            }
            for (krate, expr) in &targets {
                let log = self.log("rerun");
                // The same workspace resolution as the main run, so nothing rebuilds (#4205).
                let a = nextest_args(
                    krate,
                    Some(expr.as_str()),
                    self.cfg.workspace_features_args(),
                    true,
                );
                let ended = self.cargo(&a, &log, &[]);
                if self.cancelled {
                    return;
                }
                if ended.success() {
                    continue;
                }
                fail_at = i;
                let failing = readers::nextest_failing(&log);
                if !failing.is_empty() {
                    fail_names.extend(failing);
                    fail_detail.push_str(&readers::join_trim(&readers::panics(&log, 10)));
                } else if readers::lines(&log).any(|l| l.contains("no tests to run")) {
                    // Without --no-tests=pass nextest fails an empty selection: the filter named
                    // tests that were not built or not found, so nothing was rerun.
                    fail_names.push(format!("{krate} (the rerun filter matched no tests)"));
                    fail_detail.push_str(&readers::join_trim(&readers::tail(&log, 5)));
                } else {
                    fail_names.push(format!(
                        "{krate} (nextest {} without a test result)",
                        ended.describe()
                    ));
                    fail_detail.push_str(&readers::first_errors(&log));
                }
                fail_detail.push('\n');
            }
            if fail_at != 0 {
                break;
            }
            done = i;
            i += 1;
        }
        // The flaky check's time is the whole rerun loop.
        let secs = start.elapsed().as_secs();
        if fail_at == 0 {
            let cap = if capped {
                format!(" (stopped at the {budget}s time cap)")
            } else {
                String::new()
            };
            rec.pass(
                NAME,
                &format!("{total} changed tests passed {done} reruns{cap}"),
                secs,
            );
        } else {
            self.failing(NAME, &fail_names);
            let n = fail_names.iter().filter(|l| !l.is_empty()).count();
            rec.fail(
                NAME,
                &format!("{n} of {total} changed tests failed rerun {fail_at} of {reruns}"),
                secs,
                &format!(
                    "Flaky tests (passed the first run, failed a rerun):\n{}\n{fail_detail}",
                    fail_names.join("\n")
                ),
                &fail_names,
            );
        }
    }

    /// The workflow smokes (#3453): CLAUDE.md's `validate --dry-run` of each changed workflow
    /// and its callers, through smoke-workflows.
    fn smokes(&mut self, rec: &mut Recorder) {
        const NAME: &str = "workflow smokes";
        if !(self.plan.smoke || (self.plan.unknown_diff && self.plan.validate)) {
            return;
        }
        if !self.plan.smoke {
            rec.skip(NAME, "not run: could not list the changed files");
            return;
        }
        if !self.cmd_mode() && self.build_failed.is_some() {
            rec.skip(NAME, self.not_run());
            return;
        }
        if let Some(s) = &self.validate_status {
            if s != "pass" {
                rec.skip(NAME, "not run: conductor workflow validate failed");
                return;
            }
        }
        if self.gate(rec, NAME) != Gated::Run {
            return;
        }
        let script = match smoke_script(self.host, &self.opts.repo) {
            Ok(p) => p,
            Err(e) => {
                rec.fail(NAME, "smoke-workflows could not be found", 0, &e, &[]);
                return;
            }
        };
        let plan_file = self.logs.join("plan.json");
        if let Err(e) = std::fs::write(
            &plan_file,
            serde_json::to_string(self.plan).unwrap_or_default() + "\n",
        ) {
            rec.fail(
                NAME,
                "could not write the smoke plan",
                0,
                &e.to_string(),
                &[],
            );
            return;
        }
        let out = self.log("smokes-out");
        let err = self.log("smokes-err");
        let mut env = self.env.clone();
        // The layer variables go back for this one call: a repo's override needs them to find
        // lib-path.sh and the base's libraries.
        for k in [
            "CONDUCTOR_PIPELINE_REPO",
            "CONDUCTOR_PIPELINE_BASE",
            "SMOKE_PLAN",
        ] {
            env.retain(|(ek, _)| ek != k);
        }
        for k in ["CONDUCTOR_PIPELINE_REPO", "CONDUCTOR_PIPELINE_BASE"] {
            env.push((k.into(), std::env::var_os(k).unwrap_or_default()));
        }
        env.push(("SMOKE_PLAN".into(), plan_file.into_os_string()));
        let (program, a) = script_invocation(&script);
        let spec = Spec {
            program,
            args: a,
            cwd: self.opts.repo.clone(),
            env,
            timeout: self.timeout(None).map(std::time::Duration::from_secs),
            capture: Capture::Split {
                out: out.clone(),
                err: err.clone(),
            },
        };
        self.begin(NAME);
        let t0 = Instant::now();
        let ended = self.exec(&spec);
        if self.cancelled {
            return;
        }
        let secs = t0.elapsed().as_secs();
        let stdout = std::fs::read(&out)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        let Some(smokes) = smokes_of(&stdout) else {
            rec.fail(
                NAME,
                &format!("smoke-workflows.sh {} without a result", ended.describe()),
                secs,
                &readers::join_trim(&readers::tail(&err, 20)),
                &[],
            );
            return;
        };
        let entries: Vec<serde_json::Value> = smokes
            .iter()
            .map(|r| serde_json::from_str(r.get()).unwrap_or(serde_json::Value::Null))
            .collect();
        let count = |s: &str| {
            entries
                .iter()
                .filter(|e| e.get("status").and_then(|v| v.as_str()) == Some(s))
                .count()
        };
        let counts = format!(
            "{} passed, {} skipped, {} failed",
            count("pass"),
            count("skip"),
            count("fail")
        );
        rec.smokes = smokes;
        if ended.success() {
            rec.pass(NAME, &counts, secs);
            return;
        }
        let failed: Vec<&serde_json::Value> = entries
            .iter()
            .filter(|e| e.get("status").and_then(|v| v.as_str()) == Some("fail"))
            .collect();
        let detail_text: String = failed
            .iter()
            .map(|e| {
                let run = match e.get("run_id") {
                    Some(serde_json::Value::String(s)) if s.is_empty() => String::new(),
                    Some(v) => format!(" run {}", jq_text(v)),
                    None => " run ".to_string(),
                };
                format!(
                    "{} ({}){run}:\n{}",
                    jq_text(e.get("workflow").unwrap_or(&serde_json::Value::Null)),
                    jq_text(e.get("reason").unwrap_or(&serde_json::Value::Null)),
                    jq_text(e.get("detail").unwrap_or(&serde_json::Value::Null)),
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let detail = detail_text.lines().take(40).collect::<Vec<_>>().join("\n");
        let items: Vec<String> = failed
            .iter()
            .map(|e| jq_text(e.get("workflow").unwrap_or(&serde_json::Value::Null)))
            .collect();
        self.failing(NAME, &items);
        rec.fail(NAME, &counts, secs, &detail, &items);
    }

    /// `bash .conductor/tests/run.sh`, the pipeline script fixture tests (#3347).
    fn script_tests(&mut self, rec: &mut Recorder) {
        const NAME: &str = "pipeline script tests";
        if !self.plan.script_tests {
            return;
        }
        if !self.opts.repo.join(".conductor/tests/run.sh").is_file() {
            rec.skip(NAME, "not run: no .conductor/tests/run.sh");
            return;
        }
        if self.gate(rec, NAME) != Gated::Run {
            return;
        }
        // Only the test files the change can affect (#4275), on a fair share of the cores.
        let selection =
            script_select::select(&self.opts.repo, &self.plan.changed, self.plan.unknown_diff);
        let mut env = self.env.clone();
        let existing = env
            .iter()
            .find(|(k, _)| k == "RUN_JOBS")
            .map(|(_, v)| v.to_string_lossy().into_owned());
        let (jobs, places_note) = jobs_for(
            existing.as_deref(),
            script_select::cpus(),
            &self.opts.compute_places,
        );
        if existing.as_deref().is_none_or(str::is_empty) {
            env.retain(|(k, _)| k != "RUN_JOBS");
            env.push(("RUN_JOBS".into(), jobs.clone().into()));
        }
        let mut jobs_part = format!("RUN_JOBS={jobs}");
        if let Some(note) = places_note {
            jobs_part.push_str(&format!(" ({note})"));
        }
        // Before the PR, only the near files (#4773): under its own name, and nothing kept.
        let near = self.near_scripts(&selection);
        let (name, args, pass_lead, fail_lead, suffix) = match &near {
            Some((files, left)) => {
                self.ran_near = true;
                if files.is_empty() {
                    rec.skip(
                        script_near::NAME,
                        &format!("no near files; {left} left to CI"),
                    );
                    return;
                }
                let n = files.len();
                (
                    script_near::NAME,
                    files.clone(),
                    format!("{n} near files passed; {left} left to CI; "),
                    format!("{n} near files; {left} left to CI; "),
                    jobs_part,
                )
            }
            None => (
                NAME,
                selection.args().to_vec(),
                String::new(),
                String::new(),
                format!("{}; {jobs_part}", selection.describe()),
            ),
        };
        self.begin(name);
        // A kept pass that still holds (#4696): plain verify only, and not for the near files.
        let mut key: Option<String> = None;
        let tested_on = head_sha(&self.opts.repo);
        if let Some(store) = self.scripts_store.clone().filter(|_| near.is_none()) {
            let binary = self.script_binary();
            if self.cancelled {
                return;
            }
            if let Some(b) = binary {
                if b.set_env {
                    env.retain(|(k, _)| k != script_memo::CONDUCTOR_ENV);
                    env.push((
                        script_memo::CONDUCTOR_ENV.into(),
                        b.path.clone().into_os_string(),
                    ));
                }
                key = script_memo::key(&script_memo::KeyInputs {
                    repo: self.opts.repo.clone(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    selection: selection.clone(),
                    binary: b.path,
                });
            }
            if let Some(k) = &key {
                let mut warnings: Vec<String> = Vec::new();
                let found = script_memo::find(&store, k, |w| warnings.push(w.to_string()));
                for w in &warnings {
                    self.progress.warn(w);
                }
                if let Some(m) = found {
                    let summary =
                        format!("{}{}", script_memo::reuse_prefix(&m.passed_on), m.summary);
                    rec.pass(NAME, &summary, 0);
                    self.script_memo = Some(m);
                    return;
                }
            }
        }
        let log = self.log("script-tests");
        let mut spec =
            Spec::bash_file(".conductor/tests/run.sh", &self.opts.repo, env, log.clone())
                .with_timeout(self.timeout(None));
        spec.args.extend(args);
        let t0 = Instant::now();
        let ended = self.exec(&spec);
        if self.cancelled {
            return;
        }
        let secs = t0.elapsed().as_secs();
        let summary = readers::script_summary(&log);
        if ended.success() {
            let s = if summary.is_empty() {
                "passed".to_string()
            } else {
                summary
            };
            let s = format!("{pass_lead}{s}; {suffix}");
            rec.pass(name, &s, secs);
            if let (Some(key), false) = (key, tested_on.is_empty()) {
                self.script_memo = Some(script_memo::ScriptTestsMemo {
                    passed_on: tested_on,
                    key,
                    summary: s,
                });
            }
        } else {
            let s = if summary.is_empty() {
                format!("{fail_lead}run.sh {}; {suffix}", ended.describe())
            } else {
                format!("{fail_lead}{summary}; {suffix}")
            };
            let names = readers::script_failure_names(&log);
            self.failing(name, &names);
            rec.fail(
                name,
                &s,
                secs,
                &format!("Failing cases:\n{}", readers::script_failures(&log)),
                &names,
            );
        }
    }

    /// The near files and how many affected files that leaves to CI (#4773), when this run is
    /// `ticket-to-pr`'s first verify, verify.toml says `script_tests_before_pr = "near"`, the
    /// diff is known and some affected file is not near; `None` when the affected files run.
    fn near_scripts(&self, affected: &script_select::Selection) -> Option<(Vec<String>, usize)> {
        if !self.opts.before_pr
            || self.cfg.script_tests_before_pr != ScriptTestsBeforePr::Near
            || self.plan.unknown_diff
            || self.gate.is_some()
        {
            return None;
        }
        let tests = script_near::list_tests(&self.opts.repo);
        let near = script_near::near(&self.plan.changed, &tests);
        let left = script_near::left_to_ci(affected, &near, tests.len());
        (left > 0).then_some((near, left))
    }

    /// The conductor the script tests run (#4696), the one their kept pass is keyed on: for a
    /// `cargo run --bin` conductor the binary `cargo build --bin` makes (verify passes it to
    /// run.sh, which would build the same one), else the caller's `VERIFY_CONFIG_CONDUCTOR`,
    /// else `conductor` on `PATH`, as run.sh picks it. `None` when the build fails or nothing
    /// can be found.
    fn script_binary(&mut self) -> Option<script_memo::Binary> {
        let (path, set_env) = match cargo_run_bin_args(&self.cfg.conductor) {
            Some(args) => {
                let bin = script_memo::bin_name(&args)?.to_string();
                let out = self.log("script-tests-bin");
                let err = self.log("script-tests-bin-err");
                let mut a = vec!["build".to_string(), "-q".to_string()];
                a.extend(args);
                a.push("--message-format=json-render-diagnostics".to_string());
                let spec = Spec {
                    program: "cargo".to_string(),
                    args: a,
                    cwd: self.opts.repo.clone(),
                    env: self.env.clone(),
                    timeout: self.timeout(None).map(std::time::Duration::from_secs),
                    capture: Capture::Split {
                        out: out.clone(),
                        err,
                    },
                };
                if !self.exec(&spec).success() {
                    return None;
                }
                let stdout = std::fs::read_to_string(&out).ok()?;
                (script_memo::artifact_executable(&stdout, &bin)?, true)
            }
            None => {
                let var = |name: &str| {
                    self.env
                        .iter()
                        .find(|(k, _)| k == name)
                        .map(|(_, v)| v.clone())
                };
                let given = var(script_memo::CONDUCTOR_ENV)
                    .map(|v| v.to_string_lossy().trim().to_string())
                    .filter(|v| !v.is_empty());
                let path_var = var("PATH").unwrap_or_default();
                match given {
                    Some(v) => {
                        let first = v.split_whitespace().next()?.to_string();
                        let p = if first.contains('/') {
                            self.opts.repo.join(first)
                        } else {
                            script_memo::on_path(&path_var, &first)?
                        };
                        (p, false)
                    }
                    None => (script_memo::on_path(&path_var, "conductor")?, true),
                }
            }
        };
        let path = std::fs::canonicalize(self.opts.repo.join(path)).ok()?;
        Some(script_memo::Binary { path, set_env })
    }

    // --- device -------------------------------------------------------------------------

    fn device(&mut self, rec: &mut Recorder) {
        if let Some(c) = self.cfg.commands.clone() {
            if self.plan.commands {
                for (name, cmd, i) in cmd_checks("device", &c.device) {
                    if self.build_failed.is_some() {
                        rec.skip(&name, self.not_run());
                        continue;
                    }
                    let (reader, timeout) = c.option("device", i);
                    self.cmd_check(rec, &name, &cmd, reader, timeout);
                    if self.cancelled {
                        return;
                    }
                }
            }
        }
        self.test_when(Stage::Device, rec);
    }

    /// The device stage would run a check (#4117): a `device` command the plan runs, or a
    /// matched `stage = "device"` `[[test_when]]` entry, and the build didn't fail.
    fn device_has_work(&self) -> bool {
        if self.build_failed.is_some() {
            return false;
        }
        let commands = self.plan.commands
            && self
                .cfg
                .commands
                .as_ref()
                .is_some_and(|c| c.device.iter().any(|d| !d.is_empty()));
        commands
            || self.plan.test_when.iter().any(|t| {
                t.stage == Stage::Device && t.matched && !self.passed.contains_key(&t.name)
            })
    }

    /// The device stage's checks recorded as skipped with `note`, an unmatched
    /// `[[test_when]]` entry with its usual reason: the stage is deferred (#4117).
    fn defer_device(&self, rec: &mut Recorder, note: &str) {
        if let (Some(c), true) = (&self.cfg.commands, self.plan.commands) {
            for (name, _, _) in cmd_checks("device", &c.device) {
                rec.skip(&name, note);
            }
        }
        for t in self
            .plan
            .test_when
            .iter()
            .filter(|t| t.stage == Stage::Device)
        {
            if t.matched {
                rec.skip(&t.name, note);
            } else {
                rec.skip(&t.name, &t.unmatched_note());
            }
        }
    }

    // --- shared -------------------------------------------------------------------------

    /// Record the unmatched `[[test_when]]` entries of `stage` as skipped.
    fn test_when_skips(&self, stage: Stage, rec: &mut Recorder) {
        for t in self.plan.test_when.iter().filter(|t| t.stage == stage) {
            rec.skip(&t.name, &t.unmatched_note());
        }
    }

    /// The `[[test_when]]` suites of `stage` (#3785): each matched one runs up to `repeat`
    /// times, stopping at the first failure; an unmatched one is recorded as skipped; one an
    /// earlier step of the run passed is recorded as passed (#4410); a failed build skips the
    /// others.
    fn test_when(&mut self, stage: Stage, rec: &mut Recorder) {
        let entries: Vec<_> = self
            .plan
            .test_when
            .iter()
            .filter(|t| t.stage == stage)
            .cloned()
            .collect();
        for t in entries {
            if !t.matched {
                rec.skip(&t.name, &t.unmatched_note());
                continue;
            }
            // Passed in an earlier step of this run on this clean commit (#4410): a pass,
            // whatever the build did, since the suite ran on exactly this tree.
            if let Some(note) = self.passed.get(&t.name) {
                rec.pass(&t.name, note, 0);
                continue;
            }
            // The early check (#4470): `run_early` in place of `run`, under its own name.
            let early = match (&t.run_early, &t.early_name) {
                (Some(cmd), Some(name)) if self.opts.early && stage == Stage::Device => {
                    Some((cmd.clone(), name.clone()))
                }
                _ => None,
            };
            let (name, command) = match &early {
                Some((cmd, name)) => (name.clone(), cmd.clone()),
                None => (t.name.clone(), t.run.clone()),
            };
            if self.build_failed.is_some() {
                rec.skip(&name, self.not_run());
                continue;
            }
            if self.gate(rec, &name) != Gated::Run {
                continue;
            }
            if let Some((cmd, _)) = &early {
                self.ran_early.push((cmd.clone(), t.run.clone()));
            }
            let reader = t.reader.unwrap_or(ReaderKind::ExitCode);
            let mut env = self.env.clone();
            env.retain(|(k, _)| k != "FEATURE_BASE_BRANCH");
            env.push(("FEATURE_BASE_BRANCH".into(), self.opts.base.clone().into()));
            self.begin(&name);
            let t0 = Instant::now();
            let mut failure: Option<(String, PathBuf)> = None;
            // Each passed run's time and progress, for the quiet-command warning (#4619).
            let mut runs: Vec<(Duration, quiet::Quiet)> = Vec::new();
            for i in 1..=t.repeat {
                let log = self.log("test-when");
                let spec = Spec::bash(&command, &self.opts.repo, env.clone(), log.clone())
                    .with_timeout(self.timeout(t.timeout));
                let r0 = Instant::now();
                let ended = self.exec(&spec);
                let ran = r0.elapsed();
                if self.cancelled {
                    return;
                }
                if !ended.success() {
                    let summary = if t.repeat == 1 {
                        ended.describe()
                    } else {
                        format!("failed run {i} of {} ({})", t.repeat, ended.describe())
                    };
                    failure = Some((summary, log));
                    break;
                }
                if let Some(q) = self.progress.last_quiet() {
                    runs.push((ran, q));
                }
            }
            let secs = t0.elapsed().as_secs();
            match failure {
                None => {
                    if let Some((ran, q)) = quiet::combined(&runs) {
                        self.progress.warn_quiet(&command, ran, &q);
                    }
                    let s = if t.repeat == 1 {
                        "ok".to_string()
                    } else {
                        format!("passed {0} of {0} runs", t.repeat)
                    };
                    rec.pass(&name, &s, secs);
                }
                Some((summary, log)) => {
                    let reading = readers::read_failure(reader, &log);
                    self.failing(&name, &reading.tests);
                    let tests = if reading.tests.is_empty() {
                        "not recognised in the output".to_string()
                    } else {
                        reading.tests.join(", ")
                    };
                    let mut detail = format!(
                        "Command: {command}\nFailing tests: {tests}\n{}",
                        reading.errors
                    );
                    if let Some(n) = &reading.note {
                        detail.push('\n');
                        detail.push_str(n);
                    }
                    let items = if reader == ReaderKind::ExitCode {
                        Vec::new()
                    } else {
                        reading.items
                    };
                    rec.fail(&name, &summary, secs, &detail, &items);
                }
            }
        }
    }

    /// A configured command (#3625) with `bash -c` from the repo root, recorded as check
    /// `name`; a failure's signature entry is `name` alone when read by exit code. Returns
    /// whether it passed.
    fn cmd_check(
        &mut self,
        rec: &mut Recorder,
        name: &str,
        cmd: &str,
        reader: Option<ReaderKind>,
        timeout: Option<u64>,
    ) -> bool {
        match self.gate(rec, name) {
            Gated::Run => {}
            decided => return decided == Gated::Pass,
        }
        self.begin(name);
        let log = self.log("cmd");
        let spec = Spec::bash(cmd, &self.opts.repo, self.env.clone(), log.clone())
            .with_timeout(self.timeout(timeout));
        let t0 = Instant::now();
        let ended = self.exec(&spec);
        if self.cancelled {
            return false;
        }
        let ran = t0.elapsed();
        let secs = ran.as_secs();
        if ended.success() {
            if let Some(q) = self.progress.last_quiet() {
                self.progress.warn_quiet(cmd, ran, &q);
            }
            rec.pass(name, "ok", secs);
            return true;
        }
        let reader = reader.unwrap_or(ReaderKind::ExitCode);
        let reading = readers::read_failure(reader, &log);
        self.failing(name, &reading.tests);
        let mut detail = format!("Command: {cmd}\n");
        if reader != ReaderKind::ExitCode && !reading.tests.is_empty() {
            detail.push_str(&format!("Failing tests: {}\n", reading.tests.join(", ")));
        }
        detail.push_str(&reading.errors);
        if let Some(n) = &reading.note {
            detail.push('\n');
            detail.push_str(n);
        }
        let items = if reader == ReaderKind::ExitCode {
            Vec::new()
        } else {
            reading.items
        };
        rec.fail(name, &ended.describe(), secs, &detail, &items);
        false
    }
}

fn args(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// The `cargo nextest run` arguments for `krate`: the whole suite (`--no-tests=pass`), or with
/// a `[path_tests]` filter `--no-tests=fail` (#4204), so a filter that selects nothing fails
/// instead of passing. Since #4205 it runs `--workspace` with the workspace `features` (the
/// resolution `test targets compile` built with, so nothing rebuilds) and selects the crate
/// with `-E 'package(<krate>)'`, AND-ed with the filter. The expression is one argument: no
/// shell quoting.
fn nextest_args(
    krate: &str,
    filter: Option<&str>,
    features: Vec<String>,
    rerun: bool,
) -> Vec<String> {
    let flags: &[&str] = if rerun {
        // The flaky rerun: no retries, and the empty-selection check is read from the log.
        &["--no-fail-fast", "--retries", "0"]
    } else if filter.is_some() {
        &["--no-fail-fast", "--no-tests=fail"]
    } else {
        &["--no-fail-fast", "--no-tests=pass"]
    };
    let mut a = workspace_cargo(&["nextest", "run"], flags, features);
    a.extend(args(&["-E", &package_filter(krate, filter)]));
    a
}

/// The one workspace recipe every cargo call that must share a build uses (#4205): `verb`,
/// `--workspace`, `flags`, then the workspace feature arguments. Resolving the workspace the
/// same way in every call is what keeps nothing from rebuilding between them.
fn workspace_cargo(verb: &[&str], flags: &[&str], features: Vec<String>) -> Vec<String> {
    let mut a = args(verb);
    a.push("--workspace".to_string());
    a.extend(args(flags));
    a.extend(features);
    a
}

/// The nextest filter expression selecting `krate`'s tests: `package(<krate>)`, or with a
/// filter `package(<krate>) & (<filter>)`.
fn package_filter(krate: &str, filter: Option<&str>) -> String {
    match filter {
        Some(f) => format!("package({krate}) & ({f})"),
        None => format!("package({krate})"),
    }
}

/// The `cargo build` arguments after `build` that build the binary a `cargo run` conductor
/// command runs (#4205): its `--bin`, with its `-p`/`--package`, `--release` and `--profile`,
/// in the order given. `None` when the command isn't `cargo run` or names no `--bin` (then
/// there is no one binary to build). The queue's build of a base branch reads the same key
/// (conductor-core's `queue::branch_build`, #4752).
pub fn cargo_run_bin_args(conductor: &[String]) -> Option<Vec<String>> {
    let mut words = conductor.iter().map(String::as_str);
    if words.next() != Some("cargo") || words.next() != Some("run") {
        return None;
    }
    let mut out: Vec<String> = Vec::new();
    let mut has_bin = false;
    while let Some(w) = words.next() {
        if w == "--" {
            break;
        }
        match w {
            "--bin" | "-p" | "--package" | "--profile" => {
                let v = words.next()?;
                has_bin |= w == "--bin";
                out.push(w.to_string());
                out.push(v.to_string());
            }
            "--release" | "-r" => out.push("--release".to_string()),
            _ => {
                for flag in ["--bin=", "--package=", "--profile="] {
                    if w.starts_with(flag) {
                        has_bin |= flag == "--bin=";
                        out.push(w.to_string());
                    }
                }
            }
        }
    }
    has_bin.then_some(out)
}

/// A nextest check's summary with its `[path_tests]` filter named (#4204), so the record line
/// and the PR's Verification list show the run was filtered.
fn filtered_summary(summary: &str, filter: Option<&str>) -> String {
    match filter {
        Some(f) => format!("{summary} (filtered: -E '{f}')"),
        None => summary.to_string(),
    }
}

/// `timed out after N s` for a command that ran out of time, else `what`.
fn timed_out_or(ended: &Ended, what: &str) -> String {
    match ended {
        Ended::TimedOut { .. } => ended.describe(),
        _ => what.to_string(),
    }
}

/// jq's string interpolation of `v`: a string as it is, anything else as JSON (`null`).
fn jq_text(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The `smokes` array of smoke-workflows' stdout (the last JSON value that has one), each
/// entry compacted with its key order kept, as `jq -c '.smokes | arrays'` gave it.
fn smokes_of(stdout: &str) -> Option<Vec<Box<RawValue>>> {
    #[derive(serde::Deserialize)]
    struct Out {
        smokes: Option<Vec<Box<RawValue>>>,
    }
    let mut found = None;
    for v in serde_json::Deserializer::from_str(stdout).into_iter::<Out>() {
        match v {
            Ok(Out { smokes: Some(s) }) => found = Some(s),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    found.map(|s| {
        s.into_iter()
            .filter_map(|r| RawValue::from_string(result::compact_json(r.get())).ok())
            .collect()
    })
}

/// smoke-workflows, found as verify.sh found it: `$VERIFY_SMOKE_SCRIPT` (verify.sh resolves it
/// with `lib_path` before calling the runner), `$VERIFY_SMOKE_LOOKUP_ERROR` when that lookup
/// failed, else the layers ([`schema::find_script`]).
fn smoke_script(host: &VerifyHost, repo: &Path) -> Result<PathBuf, String> {
    if let Some(e) = std::env::var("VERIFY_SMOKE_LOOKUP_ERROR")
        .ok()
        .filter(|e| !e.is_empty())
    {
        return Err(e);
    }
    if let Some(p) = std::env::var("VERIFY_SMOKE_SCRIPT")
        .ok()
        .filter(|p| !p.is_empty())
    {
        return Ok(PathBuf::from(p));
    }
    schema::find_script(host, "smoke-workflows", repo)?
        .path
        .ok_or_else(|| "smoke-workflows not found".to_string())
}

/// How `lib_run` runs a script: a `.sh` file through bash (an override without +x keeps
/// working), any other file directly, by its shebang.
fn script_invocation(script: &Path) -> (String, Vec<String>) {
    let s = script.display().to_string();
    if s.ends_with(".sh") {
        ("bash".to_string(), vec![s])
    } else {
        (s, Vec::new())
    }
}

#[cfg(test)]
mod tests;
