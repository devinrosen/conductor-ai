//! Whether the merge of a PR may leave its device suites to the base branch (#4492).
//!
//! With `[queue.branch_suites]` (#4491) the milestone queue runs verify's device stage on a base
//! branch after every `merges_between_runs` of its merges into it, or the repo's release runs it
//! (`runs_only_at_release`, #4594). A PR into a base it covers then needn't run the stage again
//! around its own merge, as long as the stage passed on the PR's own changes. [`decide`] says
//! whether that holds; `conductor pipeline device-on-base` prints its answer for prepare-merge's
//! and merge-prepared's `device-on-base` step, and `conductor pipeline verify --device-on-base`
//! asks it again before it leaves the stage out.
//!
//! Two questions ([`Question`], #4594): prepare-merge's, with the PR's proof files, and
//! merge-prepared's, without the proof rule. merge-prepared has no check-proof and no
//! verify-acceptance: the criteria and their proof tests were checked at the prepared head, so
//! the rule protects nothing there. verify's own question is merge-prepared's: check-proof has
//! read the step's answer by then.
//!
//! It holds only when all of these do; any doubt runs the stage as before:
//!
//! - `[queue.branch_suites]` is set in the **registered checkout** (the main worktree of the
//!   repo's git directory, [`registered_checkout`]), as the queue reads it, never in the PR's
//!   own tree: a PR can't switch off its own device suites. Its `base_branch` matches the base.
//! - A full device run passed on the PR's own changes: verify's newest remembered device pass
//!   kept under the same `[commands] device_paths` ([`memo::last_pass_covering`], at commit
//!   `P`). Only a full pass is remembered, so an early check (`run_early`, #4470) never counts;
//!   a pass under other `device_paths` covered other files, so it doesn't count either.
//! - prepare-merge's question only: no file the PR lists as the proof of a criterion is covered
//!   by the device stage: such a test has to have passed on the PR's own changes, so the stage
//!   runs and check-proof sees it.
//! - The tree is clean, `P` is on HEAD's first-parent line, and every commit since `P` on that
//!   line is either a clean merge of the base (its second parent is on `origin/<base>` and its
//!   tree is what `git merge-tree --write-tree` makes of its parents) or touches no path the
//!   device stage covers ([`memo::covers`]). For a merge of the base only the hand-made part,
//!   the diff between the automatic merge and the commit, counts as the PR's own change: a
//!   conflict resolved by hand in a covered path runs the stage. `--write-tree` needs git 2.38;
//!   an older git runs the stage.
//!
//! "Covered" is [`memo::covers`]: with `[commands] device_paths` the device stage covers only
//! the code those globs match, the paths of `stage = "device"` entries and the files every stage
//! covers, so the proof rule and the walk both use the narrowed set.
//!
//! What decides the checks (conductor's version, `verify.toml`, the scripts, the base pin) and
//! the stage's slice of the plan are not compared with the memo: a base merge changes them
//! routinely, and the run on the base branch covers the merged result.

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::queue_config::{read_branch_suites, Cadence};
use super::verify_config::{load_verify_config, Stage, VerifyConfig};
use super::verify_run::memo;
use super::verify_run::store::Store;
use super::verify_run::{git_out, head_sha};

/// Which merge asks [`decide`] (#4594).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Question<'a> {
    /// prepare-merge, before check-proof: a proof test in a file the device stage covers has to
    /// pass on the PR's own changes. `proof_files` are the files of the tests the PR lists as the
    /// proof of its criteria.
    PrepareMerge { proof_files: &'a [String] },
    /// merge-prepared, and verify's own question: the proof tests were checked at the prepared
    /// head, so the proof rule is left out.
    MergePrepared,
}

/// The answer of [`decide`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decision {
    /// The device suites may be left to the base branch.
    pub on_base: bool,
    /// Why, in one sentence.
    pub reason: String,
    /// The commit the device suites last passed on for this PR (`P`), when known.
    pub passed_on: Option<String>,
    /// `[queue.branch_suites] merges_between_runs`, when the setting is read and doesn't run
    /// the suites only at the release.
    pub merges_between_runs: Option<u32>,
    /// `[queue.branch_suites] runs_only_at_release = true` (#4594): the release runs the suites.
    pub runs_only_at_release: bool,
    /// `[queue.branch_suites] base_branch`, when the setting is read.
    pub base_pattern: Option<String>,
    /// The text for the step's result, verify's device note, the merge gate and the PR comments
    /// ([`note`]); empty unless `on_base`.
    pub note: String,
}

impl Decision {
    fn no(reason: impl Into<String>) -> Decision {
        Decision {
            on_base: false,
            reason: reason.into(),
            passed_on: None,
            merges_between_runs: None,
            runs_only_at_release: false,
            base_pattern: None,
            note: String::new(),
        }
    }
}

/// The text that says the device suites were left to the base branch: they run on `base`
/// every `n` merges, or at the repo's release ([`Cadence::AtRelease`], with no number), and last
/// passed for this PR at `passed_on`, and they didn't run on this head. It never says they
/// passed on the merged head.
pub fn note(base: &str, cadence: Cadence, passed_on: &str) -> String {
    let (when, key) = match cadence {
        Cadence::EveryMerges(1) => ("after every merge".to_string(), ""),
        Cadence::EveryMerges(n) => (format!("every {n} merges"), ""),
        Cadence::AtRelease => ("at the repo's release".to_string(), " runs_only_at_release"),
    };
    format!(
        "the device suites didn't run on this head: they run on the base branch {base} {when} \
         ([queue.branch_suites]{key}), and they last passed for this PR at {}",
        memo::short(passed_on)
    )
}

/// The registered checkout of the repo or worktree at `repo`: the folder that holds the git
/// common directory when it is named `.git`, else `repo` itself (a bare repo, or a git error).
pub fn registered_checkout(repo: &Path) -> PathBuf {
    let Some(common) = git_out(repo, &["rev-parse", "--git-common-dir"]) else {
        return repo.to_path_buf();
    };
    let common = PathBuf::from(common);
    let common = if common.is_absolute() {
        common
    } else {
        repo.join(common)
    };
    match common.parent() {
        Some(parent) if common.file_name().is_some_and(|n| n == ".git") => parent.to_path_buf(),
        _ => repo.to_path_buf(),
    }
}

/// Run git in `repo`: its exit code (`None` when it couldn't run or was killed), stdout and
/// stderr.
fn git_run(repo: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    match std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(out) => (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ),
        Err(e) => (None, String::new(), e.to_string()),
    }
}

/// The first path of `paths` the device stage covers.
fn first_covered<'a>(paths: &'a str, cfg: &VerifyConfig) -> Option<&'a str> {
    paths
        .lines()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .find(|p| memo::covers(Stage::Device, p, cfg))
}

/// The paths that differ between `from` and `to`; `Err` names the failure.
fn diff_names(repo: &Path, from: &str, to: &str) -> Result<String, String> {
    git_out(
        repo,
        &["diff", "--name-only", "--no-renames", from, to, "--"],
    )
    .ok_or_else(|| {
        format!(
            "git could not diff {} and {}",
            memo::short(from),
            memo::short(to)
        )
    })
}

/// The tree git's automatic merge makes of `p1` and `p2`, conflict markers and all: `Err`
/// names the failure, a git older than 2.38 too.
fn auto_merge_tree(repo: &Path, p1: &str, p2: &str) -> Result<String, String> {
    let (code, out, err) = git_run(repo, &["merge-tree", "--write-tree", p1, p2]);
    match code {
        // 0: a clean merge; 1: conflicts, written into the tree with markers. Either way the
        // first line is the tree.
        Some(0 | 1) => out
            .lines()
            .next()
            .map(str::trim)
            .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_hexdigit()))
            .map(str::to_string)
            .ok_or_else(|| "git merge-tree printed no tree".to_string()),
        _ if err.contains("write-tree") || err.contains("usage:") => Err(
            "git merge-tree has no --write-tree (git older than 2.38), so a clean base merge \
             can't be told from a hand-made one"
                .to_string(),
        ),
        _ => Err(format!(
            "git merge-tree failed: {}",
            err.lines().next().unwrap_or("").trim()
        )),
    }
}

/// Whether `commit` is an ancestor of `of`; `Err` when git can't tell.
fn is_ancestor(repo: &Path, commit: &str, of: &str) -> Result<bool, String> {
    match git_run(repo, &["merge-base", "--is-ancestor", commit, of]).0 {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(format!(
            "git could not tell whether {} is on {of}",
            memo::short(commit)
        )),
    }
}

/// Why a commit since `P` is more than a clean merge of `base` in a covered path; `Ok(None)`
/// when it is fine.
fn commit_problem(
    repo: &Path,
    line: &str,
    base_ref: &str,
    cfg: &VerifyConfig,
) -> Result<Option<String>, String> {
    let ids: Vec<&str> = line.split_whitespace().collect();
    let Some((commit, parents)) = ids.split_first() else {
        return Ok(None);
    };
    let Some(p1) = parents.first() else {
        // A root commit can't come after P.
        return Err(format!("{} has no parent", memo::short(commit)));
    };
    if let [_, p2] = parents {
        if is_ancestor(repo, p2, base_ref)? {
            let tree = auto_merge_tree(repo, p1, p2)?;
            let changed = diff_names(repo, &tree, commit)?;
            return Ok(first_covered(&changed, cfg).map(|p| {
                format!(
                    "the merge of {base_ref} at {} was changed by hand in {p}, which the device \
                     stage covers",
                    memo::short(commit)
                )
            }));
        }
    }
    let changed = diff_names(repo, p1, commit)?;
    Ok(first_covered(&changed, cfg).map(|p| {
        format!(
            "commit {} since the device suites passed touches {p}, which the device stage covers",
            memo::short(commit)
        )
    }))
}

/// Whether every commit on HEAD's first-parent line since `p` is a clean merge of `base` or
/// touches no covered path: `Ok(None)` when they are, `Ok(Some(why))` when one isn't.
fn walk(repo: &Path, p: &str, base: &str, cfg: &VerifyConfig) -> Result<Option<String>, String> {
    let range = format!("{p}..HEAD");
    let list = git_out(repo, &["rev-list", "--first-parent", "--parents", &range])
        .ok_or_else(|| format!("git could not list the commits since {}", memo::short(p)))?;
    let lines: Vec<&str> = list.lines().filter(|l| !l.trim().is_empty()).collect();
    let on_line = lines
        .last()
        .and_then(|l| l.split_whitespace().nth(1))
        .is_some_and(|first_parent| first_parent == p);
    if !on_line {
        return Ok(Some(format!(
            "the device suites last passed at {}, which isn't on this branch's first-parent line",
            memo::short(p)
        )));
    }
    let base_ref = format!("origin/{base}");
    for line in lines {
        if let Some(why) = commit_problem(repo, line, &base_ref, cfg)? {
            return Ok(Some(why));
        }
    }
    Ok(None)
}

/// Whether the merge of the PR checked out at `repo`, into `base`, may leave its device suites
/// to the base branch; `config` is the `verify.toml` verify reads, and `question` which merge
/// asks. See the module doc for the rules.
pub fn decide(repo: &Path, config: &Path, base: &str, question: Question<'_>) -> Decision {
    let checkout = registered_checkout(repo);
    let table = match read_branch_suites(&checkout) {
        Ok(Some(t)) => t,
        Ok(None) => {
            return Decision::no(format!(
                "no [queue.branch_suites] in {}/.conductor/pipeline.toml",
                checkout.display()
            ))
        }
        Err(e) => {
            return Decision::no(format!("[queue.branch_suites] can't be read: {e}"));
        }
    };
    let cadence = table.cadence();
    let pattern = table.base_branch().to_string();
    let with_setting = |mut d: Decision| {
        match cadence {
            Cadence::EveryMerges(n) => d.merges_between_runs = Some(n),
            Cadence::AtRelease => d.runs_only_at_release = true,
        }
        d.base_pattern = Some(pattern.clone());
        d
    };
    if !table.matches(base) {
        return with_setting(Decision::no(format!(
            "the base {base} doesn't match [queue.branch_suites] base_branch {pattern}"
        )));
    }
    let cfg = match load_verify_config(config, &config.display().to_string()) {
        Ok(c) => c,
        Err(e) => return with_setting(Decision::no(format!("verify.toml can't be read: {e}"))),
    };
    let Some(store) = Store::open(repo) else {
        return with_setting(Decision::no("not in a git repo"));
    };
    let covers_key = memo::covers_key(Stage::Device, &cfg);
    let Some(p) = memo::last_pass_covering(&store, Stage::Device, &covers_key) else {
        if let Some(other) = memo::last_pass(&store, Stage::Device) {
            let mut d = with_setting(Decision::no(format!(
                "[commands] device_paths changed since the device suites passed at {}, so that \
                 pass covered other files",
                memo::short(&other)
            )));
            d.passed_on = Some(other);
            return d;
        }
        return with_setting(Decision::no(
            "no full device run passed on this PR's changes (an early check doesn't count)",
        ));
    };
    let with_pass = |d: Decision| {
        let mut d = with_setting(d);
        d.passed_on = Some(p.clone());
        d
    };
    let proof_files: &[String] = match question {
        Question::PrepareMerge { proof_files } => proof_files,
        Question::MergePrepared => &[],
    };
    if let Some(f) = proof_files
        .iter()
        .map(|f| f.trim())
        .find(|f| !f.is_empty() && memo::covers(Stage::Device, f, &cfg))
    {
        return with_pass(Decision::no(format!(
            "the PR lists a proof test in {f}, which the device stage covers, so it has to pass \
             on the PR's own changes"
        )));
    }
    let clean = git_out(repo, &["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|s| s.is_empty())
        && memo::untracked(repo)
            .is_some_and(|u| !u.iter().any(|f| memo::covers(Stage::Device, f, &cfg)));
    if !clean {
        return with_pass(Decision::no(
            "the worktree has changes, so what the device suites would test isn't a commit",
        ));
    }
    if head_sha(repo) == p {
        return with_pass(Decision::no(
            "the device suites passed on this head, so there is nothing to leave out",
        ));
    }
    match walk(repo, &p, base, &cfg) {
        Err(e) => with_pass(Decision::no(e)),
        Ok(Some(why)) => with_pass(Decision::no(why)),
        Ok(None) => {
            let mut d = with_pass(Decision::no(format!(
                "only clean merges of {base} since the device suites passed at {}",
                memo::short(&p)
            )));
            d.on_base = true;
            d.note = note(base, cadence, &p);
            d
        }
    }
}

#[cfg(test)]
mod tests;
