//! A fix after a failed verification that a merge run committed and didn't push (#4766).
//!
//! `fix-failed-verification` commits its fix, builds and tests it with `verify`, and only then
//! pushes it (`push-acceptance-fix`). A run that ends in between leaves the worktree ahead of the
//! PR, and a plain merge again refuses at `check-pr-ready`. Since #4766 `check-acceptance-fix`
//! records the fix in its output (`fix_head`, the commit after the fix, and `fix_commits`), so the
//! queue can tell the fix agent's commits from any other from what the run recorded, never from a
//! commit's author or message.
//!
//! [`recorded_fixes`] finds, in the tree of an item's last merge run, the newest
//! `fix-failed-verification` run when it recorded a fix and never pushed it. [`fix_state`] then
//! asks git whether the worktree is still exactly that fix on top of the PR head it was made on:
//! then the retry's merge again continues it ([`continue_fix_input`], the `continue_fix` input of
//! `prepare-merge`), else it is refused as before, with the local commits named. Git runs only for
//! an item that has such a recorded fix, or whose last refusal was a branch that isn't the PR head
//! ([`HEAD_NOT_PUSHED`]).

use std::collections::HashMap;
use std::path::Path;

use rusqlite::{named_params, Connection, OptionalExtension};

use crate::error::Result;
pub use crate::pipeline::pr_facts::LocalCommit;
use crate::workflow::ROOTS_TREE_CTE;

/// The workflow that makes the fix.
pub(super) const FIX_WORKFLOW: &str = "fix-failed-verification";
/// Its step that records a safe fix.
const CHECK_STEP: &str = "check-acceptance-fix";
/// Its step that records a continued one.
const CONTINUED_STEP: &str = "continued-fix";
/// Its step that pushes the fix.
const PUSH_STEP: &str = "push-acceptance-fix";

/// The words of every refusal of a local branch that isn't the PR head: `pr-ready-rules.py`'s
/// `head_pushed` and the fixed floor under it, and `continue-fix.sh`. The queue finds such a
/// refusal in a parked reason by them.
pub const HEAD_NOT_PUSHED: &str = "is not the PR head";

/// The most commits a description names.
const MOST_NAMED: usize = 5;

/// A fix a `fix-failed-verification` run committed and never pushed, as that run recorded it: its
/// inputs and its `check-acceptance-fix` (or `continued-fix`) output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedFix {
    /// The `fix-failed-verification` run.
    pub run_id: String,
    /// The PR head the fix was made on.
    pub head_sha: String,
    /// The commit after the fix.
    pub fix_head: String,
    pub pr_number: String,
    pub base_branch: String,
    pub linked_issues: String,
    pub first_verification: String,
    pub person_note: String,
    /// The fix agent's report, for the push's PR comment: a JSON string.
    pub fix_report: String,
    /// The fix's commits as recorded: a JSON string of `[{sha, subject}]`.
    pub fix_commits: String,
}

/// What the worktree is, compared with an [`InterruptedFix`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixState {
    /// Exactly the fix on top of the PR head it was made on, with a clean tree: a merge again
    /// continues it. `commits` are the fix's, oldest first.
    Continuable { commits: Vec<LocalCommit> },
    /// Ahead of or apart from the PR head in another way: a merge again refuses, as before.
    /// `reason` says why, and `commits` are the local ones the PR head lacks.
    NotContinuable {
        reason: String,
        commits: Vec<LocalCommit>,
    },
}

/// One fix run of a tree, with its steps that record or push a fix.
struct FixRun {
    run_id: String,
    status: String,
    inputs: Option<String>,
    /// `(name, status, structured_output)`.
    steps: Vec<(String, String, Option<String>)>,
}

/// The newest fix of each of the run trees `roots` that was recorded and never pushed, in one
/// query: root run → the fix. A tree without one is absent.
pub(super) fn recorded_fixes(
    conn: &Connection,
    roots: &[&str],
) -> Result<HashMap<String, InterruptedFix>> {
    let roots = crate::db::unique_ids(roots.iter().copied());
    if roots.is_empty() {
        return Ok(HashMap::new());
    }
    let roots = crate::db::json_ids(&roots)?;
    let rows: Vec<(String, FixRun)> = crate::db::query_collect(
        conn,
        &fixes_sql(),
        named_params! {
            ":roots": roots,
            ":workflow": FIX_WORKFLOW,
            ":check": CHECK_STEP,
            ":continued": CONTINUED_STEP,
            ":push": PUSH_STEP,
        },
        |r| {
            let step: Option<String> = r.get(4)?;
            let step_status: Option<String> = r.get(5)?;
            let output: Option<String> = r.get(6)?;
            Ok((
                r.get(0)?,
                FixRun {
                    run_id: r.get(1)?,
                    status: r.get(2)?,
                    inputs: r.get(3)?,
                    steps: step
                        .zip(step_status)
                        .map(|(name, status)| (name, status, output))
                        .into_iter()
                        .collect(),
                },
            ))
        },
    )?;
    // The rows of each tree's newest fix run come first: that run decides.
    let mut newest: HashMap<String, FixRun> = HashMap::new();
    for (root, row) in rows {
        match newest.get_mut(&root) {
            None => {
                newest.insert(root, row);
            }
            Some(run) if run.run_id == row.run_id => run.steps.extend(row.steps),
            Some(_) => {}
        }
    }
    Ok(newest
        .into_iter()
        .filter_map(|(root, run)| Some((root, unpushed_fix(run)?)))
        .collect())
}

/// [`recorded_fixes`] of the one tree of `root`.
pub(super) fn recorded_fix(conn: &Connection, root: &str) -> Result<Option<InterruptedFix>> {
    Ok(recorded_fixes(conn, &[root])?.remove(root))
}

/// The fix runs of each tree and their steps that record or push a fix, the newest run first.
/// The steps are looked up by run, as everywhere (#4339); a run without those steps has a row of
/// its own, so it still decides.
fn fixes_sql() -> String {
    format!(
        "{ROOTS_TREE_CTE}
         SELECT t.root, r.id, r.status, r.inputs, s.step_name, s.status, s.structured_output
         FROM tree t
         CROSS JOIN workflow_runs r
         LEFT JOIN workflow_run_steps s
           ON s.workflow_run_id = r.id AND +s.step_name IN (:check, :continued, :push)
         WHERE r.id = t.id AND +r.workflow_name = :workflow AND +r.dry_run = 0
         ORDER BY datetime(r.started_at) DESC, r.id DESC, s.position"
    )
}

/// The fix of `run`, when it recorded one and never pushed it. The queue asks only about the tree
/// of a merge run it found over: a fix run whose process died may still read `running`.
fn unpushed_fix(run: FixRun) -> Option<InterruptedFix> {
    let FixRun {
        run_id,
        status,
        inputs,
        steps,
    } = run;
    // A run that completed pushed its fix, or asked a person instead.
    if status == "completed" {
        return None;
    }
    let completed = |name: &'static str| {
        steps
            .iter()
            .filter(move |(step, status, _)| step == name && status == "completed")
    };
    if completed(PUSH_STEP).next().is_some() {
        return None;
    }
    let recorded: serde_json::Value = completed(CHECK_STEP)
        .chain(completed(CONTINUED_STEP))
        .filter_map(|(_, _, output)| serde_json::from_str(output.as_deref()?).ok())
        .find(|out: &serde_json::Value| out["fix_head"].as_str().is_some_and(is_full_sha))?;
    let inputs: HashMap<String, String> = serde_json::from_str(inputs.as_deref()?).ok()?;
    let input = |name: &str| inputs.get(name).cloned().unwrap_or_default();
    let output = |name: &str| recorded[name].as_str().unwrap_or_default().to_string();
    let head_sha = input("head_sha");
    if !is_full_sha(&head_sha) {
        return None;
    }
    Some(InterruptedFix {
        run_id,
        head_sha,
        fix_head: output("fix_head"),
        pr_number: input("pr_number"),
        base_branch: input("base_branch"),
        linked_issues: input("linked_issues"),
        first_verification: input("first_verification"),
        person_note: input("person_note"),
        fix_report: output("fix_report"),
        fix_commits: output("fix_commits"),
    })
}

fn is_full_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The root of the tree a launch of `workflow` for `item` looks for an interrupted fix in: its
/// last merge run, which [`super::retry`] reads as `prepare_run_id`, else `merge_run_id`. A merge
/// again forgets `merge_run_id` (a repo without `merge-prepared`), so then it is the newest
/// top-level `workflow` run on the item's worktree.
pub(super) fn launch_tree_root(
    conn: &Connection,
    item: &super::QueueItem,
    workflow: &str,
) -> Result<Option<String>> {
    if let Some(run) = item
        .prepare_run_id
        .as_deref()
        .or(item.merge_run_id.as_deref())
    {
        return Ok(Some(run.to_string()));
    }
    let Some(worktree) = item.worktree_id.as_deref() else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT id FROM workflow_runs \
             WHERE worktree_id = :worktree AND +workflow_name = :workflow \
               AND +parent_workflow_run_id IS NULL AND +dry_run = 0 \
             ORDER BY datetime(started_at) DESC, id DESC LIMIT 1",
            named_params! { ":worktree": worktree, ":workflow": workflow },
            |r| r.get(0),
        )
        .optional()?)
}

/// What the worktree at `worktree` is, compared with `fix`. `None` when there is nothing to
/// continue or refuse: the checkout is on the PR head the fix was made on, or git can't read it.
pub fn fix_state(worktree: &Path, fix: &InterruptedFix) -> Option<FixState> {
    let head = git(worktree, &["rev-parse", "HEAD"])?;
    if head == fix.head_sha {
        return None;
    }
    let commits = commits_since(worktree, &fix.head_sha);
    let refused = |reason: &str| {
        Some(FixState::NotContinuable {
            reason: reason.to_string(),
            commits: commits.clone(),
        })
    };
    if git(worktree, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]).is_some() {
        return refused("a merge is in progress in the worktree");
    }
    if !is_ancestor(worktree, &fix.head_sha, "HEAD") {
        return refused(&format!(
            "the local branch diverged from the PR head {} the fix was made on",
            short(&fix.head_sha)
        ));
    }
    if head != fix.fix_head {
        return refused(&format!(
            "the local branch has commits the fix didn't make (the fix ended at {})",
            short(&fix.fix_head)
        ));
    }
    match git(worktree, &["status", "--porcelain"]) {
        Some(status) if status.is_empty() => Some(FixState::Continuable { commits }),
        Some(_) => refused("the worktree has uncommitted changes"),
        None => refused("git can't tell whether the worktree has uncommitted changes"),
    }
}

/// Whether the commit checked out at `worktree` is `origin/<branch>` as the worktree last saw it:
/// after a person pushed (or dropped) the local commits by hand. False when git can't tell.
pub fn branch_matches_origin(worktree: &Path, branch: &str) -> bool {
    let head = git(worktree, &["rev-parse", "HEAD"]);
    let origin = git(
        worktree,
        &[
            "rev-parse",
            "-q",
            "--verify",
            &format!("refs/remotes/origin/{branch}"),
        ],
    );
    head.is_some() && head == origin
}

/// The `continue_fix` input of `prepare-merge` and `verify-and-merge` for `fix`: the JSON that
/// `continue-fix.sh` reads.
pub fn continue_fix_input(fix: &InterruptedFix) -> String {
    serde_json::json!({
        "run_id": fix.run_id,
        "head_sha": fix.head_sha,
        "fix_head": fix.fix_head,
        "pr_number": fix.pr_number,
        "base_branch": fix.base_branch,
        "linked_issues": fix.linked_issues,
        "first_verification": fix.first_verification,
        "person_note": fix.person_note,
        "fix_report": fix.fix_report,
        "fix_commits": fix.fix_commits,
    })
    .to_string()
}

/// `commits` for a description: each short SHA in backticks with its subject, the first few,
/// and how many more there are.
pub fn named_commits(commits: &[LocalCommit]) -> String {
    if commits.is_empty() {
        return "none that git can list".to_string();
    }
    let mut text = commits
        .iter()
        .take(MOST_NAMED)
        .map(|c| format!("`{}` {}", short(&c.sha), c.subject))
        .collect::<Vec<_>>()
        .join(", ");
    if commits.len() > MOST_NAMED {
        text.push_str(&format!(" and {} more", commits.len() - MOST_NAMED));
    }
    text
}

/// The first 7 characters of a commit ID.
pub fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The commits of `HEAD` that `base` lacks, oldest first; none when git can't list them.
fn commits_since(worktree: &Path, base: &str) -> Vec<LocalCommit> {
    git(
        worktree,
        &[
            "log",
            "--reverse",
            "--format=%H%x1f%s",
            &format!("{base}..HEAD"),
        ],
    )
    .unwrap_or_default()
    .lines()
    .filter_map(|line| {
        let (sha, subject) = line.split_once('\u{1f}')?;
        Some(LocalCommit {
            sha: sha.to_string(),
            subject: subject.to_string(),
        })
    })
    .collect()
}

fn is_ancestor(worktree: &Path, ancestor: &str, of: &str) -> bool {
    crate::git::git_in(worktree)
        .args(["merge-base", "--is-ancestor", ancestor, of])
        .output()
        .is_ok_and(|out| out.status.success())
}

/// What `git args` prints in `worktree`, trimmed; `None` when it fails.
fn git(worktree: &Path, args: &[&str]) -> Option<String> {
    let out = crate::git::git_in(worktree).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests;
