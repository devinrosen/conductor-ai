//! Each stage's result, kept for the commit it ran on (#4114), and `--summary`, which merges
//! them into one result of today's shape.
//!
//! Records live in the worktree's git directory, outside the working tree:
//! `<git dir>/conductor-verify/<sha>/<stage>.json`, with the stage's result, `clean` (the
//! tracked files were clean at the start and HEAD hadn't moved at the end) and `recorded_at`.
//! A record is written to a temp file and renamed into place. Only the [`KEEP`] newest commits'
//! directories are kept.
//!
//! A record of a pass that may be used to skip the stage later (#4116) also holds a
//! [`Memo`]: the commit the checks ran on and what decided them ([`super::memo`]). A failure,
//! a dirty run and a result an override kept with `record_result` have none.
//!
//! A test stage's record may also hold `script_tests` (#4696): a pass of `pipeline script tests`
//! on a clean, unmoved tree, kept whether the stage passed or failed, with the commit it ran on
//! and the key of what the tests read ([`super::script_memo`]). It is kept raw, so a memo that
//! can't be read leaves the rest of the record readable; a record without it reads as before.
//!
//! Beside the stage records, `checks.json` holds the checks that `pipeline acceptance-checks` ran
//! and passed on the commit (#4706, [`super::kept_checks`]), written and pruned the same way.
//!
//! `--summary` takes each stage's result from `PRIOR_CONTEXTS` (the engine sets it) when a
//! `verify-<stage>` step left one, so an override that never calls conductor still counts, and
//! from the records otherwise.
//!
//! In verify.wf's stage loop (#4115) each round ends with the `verify` summary, so the entries
//! after the last `verify` entry are the current round ([`round_order`]). When that round has a
//! stage entry, the summary reads that round's entries only, never an earlier round's or a
//! record: a stage the round didn't reach can't count with an old result. It merges them in the
//! order they ran, so a stage the loop didn't reach after a failure is `not_run`, whatever
//! `[stages] order` says.
//!
//! A device stage `--defer` left for the end of the review (#4117) keeps its `deferred`
//! status, note and `passed_on` in the merge. It counts as a pass, and the context ends with a
//! `DEFERRED:` line naming the commit it last passed on. A device stage left to the base branch
//! (`on_base`, #4492) is kept the same way, with an `ON BASE:` line and no `device_pending`
//! marker: it doesn't have to run before the PR merges.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::kept_checks::KeptChecks;
use super::memo::Memo;
use super::result::{
    context_from, pass_names, signature, unique_sorted, CheckRecord, StageStatus, VerifyResult,
};
use crate::pipeline::verify_config::{OutputSettings, Stage};

/// How many commits' records are kept.
pub const KEEP: usize = 20;
/// The records' directory under the git directory.
pub const DIR: &str = "conductor-verify";
/// The checks kept for a commit (#4706), beside its stage records.
const CHECKS_FILE: &str = "checks.json";

/// One stage's record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageRecord {
    pub result: VerifyResult,
    pub clean: bool,
    pub recorded_at: String,
    /// Set only on a pass that may skip the stage later (#4116).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memo: Option<Memo>,
    /// The test stage's kept pass of `pipeline script tests` (#4696), as written: read it with
    /// [`super::script_memo::find`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub script_tests: Option<Value>,
}

/// The records of one repo.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// The store of the repo or worktree at `repo` (`git rev-parse --absolute-git-dir`), `None`
    /// outside git.
    pub fn open(repo: &Path) -> Option<Store> {
        let dir = super::git_out(repo, &["rev-parse", "--absolute-git-dir"])?;
        (!dir.is_empty()).then(|| Store {
            root: PathBuf::from(dir).join(DIR),
        })
    }

    /// A store at `root` (tests).
    pub fn at(root: PathBuf) -> Store {
        Store { root }
    }

    fn path(&self, sha: &str, stage: Stage) -> PathBuf {
        self.root.join(sha).join(format!("{stage}.json"))
    }

    /// Write `stage`'s record for `sha`, with `memo` when the pass may skip the stage later,
    /// then prune old commits. Errors are warnings: verify's result doesn't depend on the
    /// record.
    pub fn write(
        &self,
        sha: &str,
        stage: Stage,
        result: &VerifyResult,
        clean: bool,
        memo: Option<&Memo>,
    ) -> Result<(), String> {
        self.write_with(sha, stage, result, clean, memo, None)
    }

    /// [`Store::write`], with the test stage's kept pass of the script tests (#4696).
    pub fn write_with(
        &self,
        sha: &str,
        stage: Stage,
        result: &VerifyResult,
        clean: bool,
        memo: Option<&Memo>,
        script_tests: Option<Value>,
    ) -> Result<(), String> {
        let rec = StageRecord {
            result: result.clone(),
            clean,
            recorded_at: chrono::Utc::now().to_rfc3339(),
            memo: memo.cloned(),
            script_tests,
        };
        let json = serde_json::to_string(&rec).map_err(|e| e.to_string())?;
        self.write_file(sha, &format!("{stage}.json"), &json)
    }

    /// Write `json` as `file` of `sha`'s records, through a temp file and a rename, then prune
    /// old commits.
    fn write_file(&self, sha: &str, file: &str, json: &str) -> Result<(), String> {
        if sha.is_empty() {
            return Err("no commit to record the result for".to_string());
        }
        let dir = self.root.join(sha);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut tmp = tempfile::NamedTempFile::new_in(&dir).map_err(|e| e.to_string())?;
        std::io::Write::write_all(&mut tmp, json.as_bytes()).map_err(|e| e.to_string())?;
        tmp.persist(dir.join(file)).map_err(|e| e.to_string())?;
        self.prune(sha);
        Ok(())
    }

    /// The checks kept for `sha` (#4706); an empty record when there is none this build can use.
    pub fn read_checks(&self, sha: &str) -> KeptChecks {
        std::fs::read_to_string(self.root.join(sha).join(CHECKS_FILE))
            .ok()
            .and_then(|json| KeptChecks::parse(&json, sha))
            .unwrap_or_else(|| KeptChecks::empty(sha))
    }

    /// Write the checks kept for their commit, as [`Store::write`] writes a stage's record.
    pub fn write_checks(&self, checks: &KeptChecks) -> Result<(), String> {
        let json = serde_json::to_string(checks).map_err(|e| e.to_string())?;
        self.write_file(&checks.head, CHECKS_FILE, &json)
    }

    /// `stage`'s record for `sha`: `None` when there is none, `Err` when it can't be read.
    pub fn read(&self, sha: &str, stage: Stage) -> Option<Result<StageRecord, String>> {
        let p = self.path(sha, stage);
        let text = std::fs::read_to_string(&p).ok()?;
        Some(serde_json::from_str(&text).map_err(|e| format!("{}: {e}", p.display())))
    }

    /// Every readable record of `stage`, with the commit it is kept for, newest first by
    /// `recorded_at` (not by file time).
    pub fn records(&self, stage: Stage) -> Vec<(String, StageRecord)> {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut out: Vec<(chrono::DateTime<chrono::FixedOffset>, String, StageRecord)> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| {
                let sha = e.file_name().to_string_lossy().into_owned();
                let rec = self.read(&sha, stage)?.ok()?;
                let at = chrono::DateTime::parse_from_rfc3339(&rec.recorded_at).ok()?;
                Some((at, sha, rec))
            })
            .collect();
        out.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        out.into_iter().map(|(_, sha, rec)| (sha, rec)).collect()
    }

    /// Remove every commit's directory but the [`KEEP`] newest and `current`.
    fn prune(&self, current: &str) {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
            .flatten()
            .filter(|e| e.path().is_dir() && e.file_name() != current)
            .map(|e| {
                let t = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                (t, e.path())
            })
            .collect();
        dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
        for (_, d) in dirs.into_iter().skip(KEEP.saturating_sub(1)) {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

/// The step name of a `PRIOR_CONTEXTS` entry.
fn step_of(entry: &Value) -> Option<&str> {
    entry.get("step").and_then(Value::as_str)
}

/// The entries after the last `verify` entry: the current round of verify.wf's stage loop
/// (#4115), whose previous round ended with its `verify` summary. Every entry when there is no
/// `verify` entry.
fn current_round(entries: &[Value]) -> &[Value] {
    let start = entries
        .iter()
        .rposition(|e| step_of(e) == Some("verify"))
        .map_or(0, |i| i + 1);
    &entries[start..]
}

/// The stage a `verify-<stage>` step name names.
fn stage_of_step(step: &str) -> Option<Stage> {
    step.strip_prefix("verify-").and_then(Stage::parse)
}

/// The order to merge the current round in, when it has a `verify-<stage>` entry: the stages
/// in the order they ran, then the others in `order`. `None` when the round has no stage
/// entry (a `--summary` outside verify.wf's loop): then the records count too, in `order`.
pub fn round_order(prior_contexts: &str, order: &[Stage]) -> Option<Vec<Stage>> {
    let v: Value = serde_json::from_str(prior_contexts).ok()?;
    let mut ran: Vec<Stage> = Vec::new();
    for st in current_round(v.as_array()?)
        .iter()
        .filter_map(|e| step_of(e).and_then(stage_of_step))
    {
        if !ran.contains(&st) {
            ran.push(st);
        }
    }
    if ran.is_empty() {
        return None;
    }
    let rest: Vec<Stage> = order.iter().filter(|s| !ran.contains(s)).copied().collect();
    ran.extend(rest);
    Some(ran)
}

/// The last `verify-<stage>` entry of the current round of `PRIOR_CONTEXTS` (a JSON array of
/// `{step, structured_output, …}`; see [`current_round`]) with a structured output, parsed.
/// `Err` when its output isn't JSON.
pub fn prior_result(prior_contexts: &str, stage: Stage) -> Option<Result<Value, String>> {
    let v: Value = serde_json::from_str(prior_contexts).ok()?;
    let step = format!("verify-{stage}");
    let entry = current_round(v.as_array()?)
        .iter()
        .rev()
        .find(|e| step_of(e) == Some(step.as_str()))?;
    let out = entry.get("structured_output")?;
    match out {
        Value::String(s) => Some(
            serde_json::from_str(s)
                .map_err(|e| format!("{step}'s structured output is not JSON: {e}")),
        ),
        Value::Object(_) => Some(Ok(out.clone())),
        _ => None,
    }
}

/// `--summary`'s composition (#4115): the stages in the order they ran this round (or the
/// configured order outside a round), each from its `verify-<stage>` entry of `prior_contexts`
/// (`parse` turns the entry's JSON into a [`Got`], or an error), else, outside a round only,
/// from `fallback` (the store). Then [`merge`].
pub fn merge_round(
    prior_contexts: &str,
    config_order: &[Stage],
    sha: &str,
    output: &OutputSettings,
    mut parse: impl FnMut(Stage, Value) -> Result<Got, String>,
    mut fallback: impl FnMut(Stage) -> Option<Got>,
) -> Result<VerifyResult, String> {
    let round = round_order(prior_contexts, config_order);
    let order = round.clone().unwrap_or_else(|| config_order.to_vec());
    let mut got: Vec<(Stage, Option<Got>)> = Vec::new();
    for stage in &order {
        let from_prior = match prior_result(prior_contexts, *stage) {
            Some(Ok(v)) => Some(parse(*stage, v)?),
            Some(Err(e)) => return Err(e),
            None => None,
        };
        let g = from_prior.or_else(|| {
            if round.is_none() {
                fallback(*stage)
            } else {
                None
            }
        });
        got.push((*stage, g));
    }
    Ok(merge(&order, sha, got, output))
}

/// A stage's result for the merge, with whether it may count as tested.
pub struct Got {
    pub result: VerifyResult,
    pub clean: bool,
}

/// The FAIL blocks of a stage result's context: its context without the `FAIL:` prefix and
/// the `\nPASS: …` line verify appends.
fn fail_part(r: &VerifyResult) -> String {
    let mut ctx = r.context.as_str();
    let passes = pass_names(&r.checks);
    if !passes.is_empty() {
        let tail = format!("\nPASS: {passes}.");
        if let Some(stripped) = ctx.strip_suffix(tail.as_str()) {
            ctx = stripped;
        }
    }
    match ctx.strip_prefix("FAIL:") {
        Some(rest) => rest.to_string(),
        None => format!("\n{ctx}"),
    }
}

/// Merge the stage results `got` (in `order`) into one result for `sha`, as a run without
/// `--stage` gives it: checks, smokes and leaky concatenated, the signature recomputed,
/// `passed` only when every stage passed, the context rebuilt, `fix_checks` and
/// `load_at_start` from the first stage. The merge stops at the first failed stage, as a run
/// does: later stages are `not_run`. A stage without a result, before any failure, fails as
/// `verify: stage <s> has no result for <sha>`. `tested_sha` is `sha` when every result used
/// was clean.
pub fn merge(
    order: &[Stage],
    sha: &str,
    mut got: Vec<(Stage, Option<Got>)>,
    output: &OutputSettings,
) -> VerifyResult {
    let mut checks: Vec<CheckRecord> = Vec::new();
    let mut fail_text = String::from("FAIL:");
    let mut failures: Vec<String> = Vec::new();
    let mut leaky: Vec<String> = Vec::new();
    let mut smokes = Vec::new();
    let mut stages: Vec<StageStatus> = Vec::new();
    let mut contexts: Vec<String> = Vec::new();
    let mut first: Option<(String, String)> = None;
    let mut deferred: Vec<String> = Vec::new();
    let mut all_clean = true;
    let mut stopped = false;
    for stage in order {
        if stopped {
            stages.push(StageStatus {
                stage: *stage,
                status: "not_run".to_string(),
                seconds: 0,
                note: None,
                passed_on: None,
            });
            continue;
        }
        let slot = got
            .iter_mut()
            .find(|(s, _)| s == stage)
            .and_then(|(_, g)| g.take());
        let Some(g) = slot else {
            let name = format!("verify: stage {stage} has no result for {sha}");
            let summary = format!("no {stage} result was recorded for this commit; run `conductor pipeline verify --stage {stage}` first");
            checks.push(CheckRecord {
                name: name.clone(),
                status: "fail".to_string(),
                summary: summary.clone(),
                seconds: 0,
            });
            fail_text.push_str(&format!("\n[{name} (0 s)] {summary}"));
            failures.push(name);
            stages.push(StageStatus {
                stage: *stage,
                status: "fail".to_string(),
                seconds: 0,
                note: None,
                passed_on: None,
            });
            all_clean = false;
            stopped = true;
            continue;
        };
        let r = g.result;
        all_clean &= g.clean;
        if first.is_none() {
            first = Some((r.fix_checks.clone(), r.load_at_start.clone()));
        }
        let secs = r
            .stages
            .iter()
            .find(|s| s.stage == *stage)
            .map_or_else(|| r.checks.iter().map(|c| c.seconds).sum(), |s| s.seconds);
        let own = r.stages.iter().find(|s| s.stage == *stage);
        let note = own.and_then(|s| s.note.clone());
        let passed_on = own.and_then(|s| s.passed_on.clone());
        let is_deferred = r.passed && own.is_some_and(|s| s.status == "deferred");
        let is_on_base = r.passed && own.is_some_and(|s| s.status == super::ON_BASE);
        if is_deferred {
            let why = note
                .clone()
                .unwrap_or_else(|| "deferred: left for the end of the review".to_string());
            deferred.push(format!("DEFERRED: verify-{stage} {why}."));
        } else if is_on_base {
            let why = note.clone().unwrap_or_default();
            deferred.push(format!("{}{why}.", super::ON_BASE_LINE));
        }
        if !r.passed {
            fail_text.push_str(&fail_part(&r));
            stopped = true;
        }
        contexts.push(r.context.clone());
        checks.extend(r.checks);
        failures.extend(r.failures);
        leaky.extend(r.leaky);
        if !r.smokes.is_empty() {
            smokes = r.smokes;
        }
        stages.push(StageStatus {
            stage: *stage,
            status: if is_deferred {
                "deferred"
            } else if is_on_base {
                super::ON_BASE
            } else if r.passed {
                "pass"
            } else {
                "fail"
            }
            .to_string(),
            seconds: secs,
            note,
            passed_on,
        });
    }
    let passed = !stopped;
    // A skip (the plan's message) is the same context in every stage; keep it.
    let skip = if passed
        && pass_names(&checks).is_empty()
        && !contexts.is_empty()
        && contexts.iter().all(|c| c == &contexts[0])
        && contexts[0] != "PASS: no checks ran."
    {
        contexts[0].strip_prefix("PASS: ").map(str::to_string)
    } else {
        None
    };
    let mut context = context_from(&checks, &fail_text, skip.as_deref(), output);
    if passed {
        for d in &deferred {
            context.push_str(&format!("\n{d}"));
        }
    }
    let (failures, failure_count) = signature(failures.into_iter(), output.max_failures);
    let (fix_checks, load_at_start) = first.unwrap_or_default();
    VerifyResult {
        markers: if passed {
            Vec::new()
        } else {
            vec!["has_failures".to_string()]
        },
        context,
        passed,
        checks,
        smokes,
        failures,
        failure_count,
        leaky: unique_sorted(leaky.into_iter()),
        fix_checks,
        tested_sha: if all_clean {
            sha.to_string()
        } else {
            String::new()
        },
        load_at_start,
        stage: "all".to_string(),
        stages,
    }
}
