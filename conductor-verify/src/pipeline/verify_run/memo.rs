//! Skipping a stage whose files haven't changed since it passed (#4116, decision 1 of the
//! verify-in-stages design).
//!
//! A stage's record of a pass holds a [`Memo`] when the pass can be trusted later: the stage
//! passed, the tracked files were clean at the start and HEAD hadn't moved at the end, and no
//! untracked file is covered by the stage. The memo names the commit the checks ran on
//! (`passed_on`), a hash of what decides the checks ([`deciders`]), the stage's slice of the
//! plan ([`stage_plan_key`]) and the settings that decide what the stage covers ([`covers_key`]).
//!
//! Before a stage runs, [`find_skip`] looks through the stage's records, newest first, for a
//! memo with the current deciders and plan key, and lists the files changed since its commit
//! (uncommitted and untracked ones too). When none of them is covered by the stage
//! ([`covers`]), the stage is skipped and its remembered checks are reported again
//! ([`replay`]). Any git error runs the stage.
//!
//! A skip keeps the memo it stood on, whatever the state of the tree: the memo still names the
//! commit the checks ran on, and [`find_skip`] diffs against that commit, never against the
//! commit a record is kept for.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::result::Recorder;
use super::store::{StageRecord, Store};
use crate::pipeline::verify_config::{Stage, VerifyConfig};
use crate::pipeline::verify_plan::{counts_as_code, path_glob_matches, VerifyPlan};

/// What a remembered pass holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memo {
    /// The commit the checks really ran on; a skip carries it forward.
    pub passed_on: String,
    /// [`deciders`] when it passed.
    pub deciders: String,
    /// [`stage_plan_key`] when it passed.
    pub plan_key: String,
    /// [`covers_key`] when it passed (#4594). A memo kept before it has none: the key of a repo
    /// without `[commands] device_paths`.
    #[serde(default)]
    pub covers_key: String,
}

/// A pass the stage may stand on instead of running.
#[derive(Debug, Clone)]
pub struct Skip {
    /// The commit its checks ran on.
    pub passed_on: String,
    pub record: StageRecord,
}

/// What decides the checks besides the changed files, as explicit inputs so tests needn't
/// set the process environment.
#[derive(Debug, Clone)]
pub struct DeciderInputs {
    /// Conductor's own version.
    pub version: String,
    /// The resolved `verify.toml`.
    pub config: PathBuf,
    /// The script folders, each hashed whole (relative path and bytes of every file).
    pub script_dirs: Vec<PathBuf>,
    /// `$CONDUCTOR_PIPELINE_BASE`, whose path holds the base version.
    pub base: Option<String>,
    /// `.conductor/pipeline.toml`, the base pin.
    pub pin: PathBuf,
}

impl DeciderInputs {
    /// The inputs of a run in `repo` with config file `config`: the script folders
    /// `find_script` searches (`$CONDUCTOR_PIPELINE_REPO/scripts`,
    /// `$CONDUCTOR_PIPELINE_BASE/scripts`) and always the worktree's `.conductor/scripts`.
    pub fn from_env(repo: &Path, config: &Path) -> DeciderInputs {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let mut script_dirs = Vec::new();
        if let Some(r) = env("CONDUCTOR_PIPELINE_REPO") {
            script_dirs.push(PathBuf::from(r).join("scripts"));
        }
        let base = env("CONDUCTOR_PIPELINE_BASE");
        if let Some(b) = &base {
            script_dirs.push(PathBuf::from(b).join("scripts"));
        }
        script_dirs.push(repo.join(".conductor/scripts"));
        DeciderInputs {
            version: env!("CARGO_PKG_VERSION").to_string(),
            config: config.to_path_buf(),
            script_dirs,
            base,
            pin: repo.join(".conductor/pipeline.toml"),
        }
    }
}

pub(super) fn part(h: &mut Sha256, label: &str, bytes: &[u8]) {
    h.update(label.as_bytes());
    h.update([0u8]);
    h.update(bytes.len().to_string().as_bytes());
    h.update([0u8]);
    h.update(bytes);
}

fn file_part(h: &mut Sha256, label: &str, path: &Path) {
    match std::fs::read(path) {
        Ok(bytes) => part(h, label, &bytes),
        Err(_) => part(h, &format!("{label} (missing)"), b""),
    }
}

/// Every file under `dir`, as `(path relative to dir, path)`, sorted.
fn files_under(dir: &Path) -> Vec<(String, PathBuf)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(root)
                    .map_or_else(|_| path.display().to_string(), |r| r.display().to_string());
                out.push((rel, path));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// The hash of what decides the checks: a change to any input reruns every stage.
pub fn deciders(inputs: &DeciderInputs) -> String {
    let mut h = Sha256::new();
    part(&mut h, "version", inputs.version.as_bytes());
    file_part(&mut h, "config", &inputs.config);
    for (i, dir) in inputs.script_dirs.iter().enumerate() {
        let files = files_under(dir);
        part(
            &mut h,
            &format!("scripts {i}"),
            files.len().to_string().as_bytes(),
        );
        for (rel, path) in files {
            file_part(&mut h, &format!("scripts {i}: {rel}"), &path);
        }
    }
    part(
        &mut h,
        "base",
        inputs.base.as_deref().unwrap_or_default().as_bytes(),
    );
    file_part(&mut h, "pin", &inputs.pin);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The `(name, matched)` pairs of the `[[test_when]]` entries of `stage`.
fn test_when_of(plan: &VerifyPlan, stage: Stage) -> Vec<(String, bool)> {
    plan.test_when
        .iter()
        .filter(|t| t.stage == stage)
        .map(|t| (t.name.clone(), t.matched))
        .collect()
}

/// The stage's slice of the plan, as JSON: a remembered pass stands only for the same checks.
pub fn stage_plan_key(plan: &VerifyPlan, stage: Stage) -> String {
    let v = match stage {
        Stage::Lint => serde_json::json!({
            "stage": "lint",
            "command_mode": plan.command_mode,
            "commands": plan.commands,
            "build": plan.build,
            "clippy_crates": plan.clippy_crates(),
        }),
        Stage::Build => serde_json::json!({
            "stage": "build",
            "command_mode": plan.command_mode,
            "commands": plan.commands,
            "build": plan.build,
            "validate": plan.validate,
        }),
        Stage::Test => serde_json::json!({
            "stage": "test",
            "command_mode": plan.command_mode,
            "commands": plan.commands,
            "crates": plan.crates,
            "filters": plan.filters,
            "script_tests": plan.script_tests,
            "smoke": plan.smoke,
            "smokes": plan.smokes.iter().map(|s| s.workflow.as_str()).collect::<Vec<_>>(),
            "test_when": test_when_of(plan, Stage::Test),
        }),
        Stage::Device => serde_json::json!({
            "stage": "device",
            "command_mode": plan.command_mode,
            "commands": plan.commands,
            "test_when": test_when_of(plan, Stage::Device),
        }),
    };
    v.to_string()
}

/// `stage`'s checks depend on `path`:
///
/// - a file the plan doesn't count as code, that no `[[test_when]]` entry names and that isn't
///   Markdown is covered by every stage;
/// - `lint` and `build` cover code;
/// - `test` covers code and the paths of `stage = "test"` entries;
/// - `device` covers the paths of `stage = "device"` entries, and code when `[commands]` has
///   `device` commands: with `[commands] device_paths` (#4594) only the code a glob of it
///   matches.
pub fn covers(stage: Stage, path: &str, cfg: &VerifyConfig) -> bool {
    let code = counts_as_code(path, cfg);
    let named: Vec<Stage> = cfg
        .test_when
        .iter()
        .filter(|t| t.paths.iter().any(|g| path_glob_matches(g, path)))
        .map(|t| t.stage)
        .collect();
    if !code && named.is_empty() && !path.ends_with(".md") {
        return true;
    }
    match stage {
        Stage::Lint | Stage::Build => code,
        Stage::Test => code || named.contains(&Stage::Test),
        Stage::Device => {
            named.contains(&Stage::Device)
                || (code
                    && cfg.commands.as_ref().is_some_and(|c| {
                        c.has_device()
                            && (c.device_paths.is_empty()
                                || c.device_paths.iter().any(|g| path_glob_matches(g, path)))
                    }))
        }
    }
}

/// The settings that decide what `stage` covers besides the plan (#4594): for `device` the
/// `[commands] device_paths` globs, one a line; empty otherwise and without the setting, so a
/// memo kept before the setting existed still matches a repo without it.
pub fn covers_key(stage: Stage, cfg: &VerifyConfig) -> String {
    match stage {
        Stage::Device => cfg
            .commands
            .as_ref()
            .map(|c| c.device_paths.join("\n"))
            .unwrap_or_default(),
        Stage::Lint | Stage::Build | Stage::Test => String::new(),
    }
}

fn lines(s: &str) -> impl Iterator<Item = String> + '_ {
    s.lines().filter(|l| !l.is_empty()).map(str::to_string)
}

/// The untracked files of `repo` (ignored ones aside); `None` when git fails.
pub fn untracked(repo: &Path) -> Option<Vec<String>> {
    let out = super::git_out(repo, &["ls-files", "--others", "--exclude-standard"])?;
    Some(lines(&out).collect())
}

/// The files that differ between commit `sha` and the working tree, staged, unstaged and
/// untracked ones too (a rename as both its paths); `None` when git fails, for instance for
/// a commit that no longer exists.
pub fn changed_since(repo: &Path, sha: &str) -> Option<Vec<String>> {
    if sha.is_empty() || sha.starts_with('-') {
        return None;
    }
    let diff = super::git_out(repo, &["diff", "--name-only", "--no-renames", sha, "--"])?;
    let mut all: Vec<String> = lines(&diff).collect();
    all.extend(untracked(repo)?);
    Some(all)
}

/// The newest remembered pass of `stage` that still holds: its memo has these `deciders` and
/// this plan `key`, and no file changed since its commit is covered by the stage.
pub fn find_skip(
    store: &Store,
    stage: Stage,
    deciders: &str,
    key: &str,
    cfg: &VerifyConfig,
    repo: &Path,
) -> Option<Skip> {
    for (_, rec) in store.records(stage) {
        let Some(memo) = rec.memo.clone() else {
            continue;
        };
        if !rec.result.passed || memo.deciders != deciders || memo.plan_key != key {
            continue;
        }
        let Some(changed) = changed_since(repo, &memo.passed_on) else {
            continue;
        };
        if changed.iter().any(|p| covers(stage, p, cfg)) {
            continue;
        }
        return Some(Skip {
            passed_on: memo.passed_on,
            record: rec,
        });
    }
    None
}

/// The commit of the newest remembered pass of `stage`, whatever decided it (#4117): the
/// commit a deferred stage last passed on. `None` when no record holds a memo.
pub fn last_pass(store: &Store, stage: Stage) -> Option<String> {
    last_pass_where(store, stage, |_| true)
}

/// The commit of the newest remembered pass of `stage` whose memo `keep` accepts.
fn last_pass_where(store: &Store, stage: Stage, keep: impl Fn(&Memo) -> bool) -> Option<String> {
    store
        .records(stage)
        .into_iter()
        .find_map(|(_, rec)| {
            if rec.result.passed {
                rec.memo.filter(&keep)
            } else {
                None
            }
        })
        .map(|m| m.passed_on)
}

/// The commit of the newest remembered pass of `stage` kept with this [`covers_key`] (#4594),
/// whatever else decided it: a pass under other `[commands] device_paths` covered other files.
/// `None` when no such record holds a memo.
pub fn last_pass_covering(store: &Store, stage: Stage, covers_key: &str) -> Option<String> {
    last_pass_where(store, stage, |m| m.covers_key == covers_key)
}

/// The first 12 characters of `sha`.
pub fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// The note of a skipped stage.
pub fn skip_note(passed_on: &str) -> String {
    format!(
        "skipped: files unchanged since it passed at {}",
        short(passed_on)
    )
}

/// The note of a deferred device stage (#4117), naming the commit it last passed on.
pub fn defer_note(passed_on: Option<&str>) -> String {
    match passed_on {
        Some(p) => format!(
            "deferred: left for the end of the review; last passed at {}",
            short(p)
        ),
        None => {
            "deferred: left for the end of the review; not passed yet on this branch".to_string()
        }
    }
}

/// The note of a device stage that ran its early check (#4470): `early: ran the early check
/// `<run_early>`; the full one (`<run>`) runs at approval`, one clause per entry in `ran`
/// (`(run_early, run)`). `pr_body` finds it by the `early:` prefix.
pub fn early_note(ran: &[(String, String)]) -> String {
    let clauses: Vec<String> = ran
        .iter()
        .map(|(early, full)| {
            format!("ran the early check `{early}`; the full one (`{full}`) runs at approval")
        })
        .collect();
    format!("{EARLY_NOTE_PREFIX}{}", clauses.join("; "))
}

/// The prefix of [`early_note`].
pub const EARLY_NOTE_PREFIX: &str = "early: ";

/// The remembered checks of `skip`, reported again: each with 0 seconds and its summary
/// prefixed `passed at <short sha>, files unchanged; `.
pub fn replay(skip: &Skip) -> Recorder {
    let prefix = format!("passed at {}, files unchanged; ", short(&skip.passed_on));
    let mut rec = Recorder::default();
    for c in &skip.record.result.checks {
        // A skip of a skip names the same commit: its summary has the prefix already.
        let summary = c.summary.strip_prefix(&prefix).unwrap_or(&c.summary);
        rec.record(
            &c.name,
            &c.status,
            &format!("{prefix}{summary}"),
            0,
            "",
            &[],
        );
    }
    rec.leaky = skip.record.result.leaky.clone();
    rec.smokes = skip.record.result.smokes.clone();
    rec
}
