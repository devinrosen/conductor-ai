//! Don't prepare a PR for merge while it conflicts with a PR ahead of it (#4587).
//!
//! Before the runner starts `prepare-merge` for an `approved` item, it tries a merge of the
//! item's PR head with the PR head of each item [ahead](ahead_of) of it, by
//! `git merge-tree --write-tree` in the repo's registered checkout ([`merge_tree`]). That changes
//! no worktree or branch. On a conflict the item stays `approved` until that item is no longer
//! ahead. The runner keeps each result per pair of heads ([`pair_key`]), and a trial that fails
//! holds nothing.
//!
//! A `preparing`, `prepared` or `merging` item never waits, and an `approved` one waits only for
//! one in those states or with a lower position, so the waits follow the queue's order and never
//! go round in a circle.

use std::path::Path;
use std::time::Duration;

use super::base_check::run_output_with_timeout;
use super::{QueueItem, QueueState};
use crate::error::{ConductorError, Result, SubprocessFailure};

/// What a trial merge of two PR heads found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrialMerge {
    /// The heads merge with no conflict, also when both change the same file.
    Clean,
    /// Merging them conflicts.
    Conflicts,
}

/// How long a trial merge or the read of a head may take, so that the runner never stalls on it.
const GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The states in which an item is ahead wherever it is in the queue.
const ACTIVE: [QueueState; 3] = [
    QueueState::Preparing,
    QueueState::Prepared,
    QueueState::Merging,
];

/// What the wait of an `approved` item for `ahead` adds to "waiting for #N to merge".
pub const CONFLICTS_NOTE: &str = " (conflicts with it)";

/// Whether `other` is ahead of `item` by its state and place alone: another item with the same
/// repo and base that is `preparing`, `prepared` or `merging`, or `approved` with a lower
/// position. Failed, parked, cancelled, closed, merged, handed-off and `gated` items never are.
pub(crate) fn is_ahead(other: &QueueItem, item: &QueueItem) -> bool {
    other.id != item.id
        && other.repo_id == item.repo_id
        && other.base_branch == item.base_branch
        && (ACTIVE.contains(&other.state)
            || (other.state == QueueState::Approved && other.position < item.position))
}

/// Whether nothing waits for `other`, which is ahead by its state and place, by what the queue
/// state alone shows: its merge waits for a person at a gate (`at_gate`), or it can't finish
/// ([`QueueItem::may_finish`]). The runner adds the holds its rules make; both ask this.
pub(crate) fn never_ahead_by_state(other: &QueueItem, at_gate: bool) -> bool {
    at_gate || !other.may_finish()
}

/// The items of `items` ahead of `item` ([`is_ahead`]) that `never_ahead` doesn't leave out: a
/// merge at a person's gate, or one that is held. The `preparing`, `prepared` and `merging` ones
/// come first, then the `approved` ones, each in queue order. `never_ahead` is asked only about
/// the items [`is_ahead`] keeps.
pub(crate) fn ahead_of<'a>(
    items: &'a [QueueItem],
    item: &QueueItem,
    mut never_ahead: impl FnMut(&QueueItem) -> bool,
) -> Vec<&'a QueueItem> {
    let (active, approved): (Vec<&QueueItem>, Vec<&QueueItem>) = items
        .iter()
        .filter(|other| is_ahead(other, item))
        .partition(|other| ACTIVE.contains(&other.state));
    active
        .into_iter()
        .chain(approved)
        .filter(|&other| !never_ahead(other))
        .collect()
}

/// The key of a trial of heads `a` and `b`: the trial is symmetric, so the pair is ordered.
pub(crate) fn pair_key(a: &str, b: &str) -> (String, String) {
    if a <= b {
        (a.to_string(), b.to_string())
    } else {
        (b.to_string(), a.to_string())
    }
}

/// Why an `approved` item doesn't prepare yet: `ahead`'s PR conflicts with its own.
pub(crate) fn conflict_reason(ahead: &QueueItem) -> String {
    format!(
        "waiting for #{} to merge{CONFLICTS_NOTE}",
        ahead.ticket_source_id
    )
}

/// A failed git command `label`, as the error of this module.
fn git_failure(label: &str, message: String) -> ConductorError {
    ConductorError::Git(SubprocessFailure::from_message(label, message))
}

/// Runs git with `args` in `dir`, within [`GIT_TIMEOUT`]: its exit status, stdout and stderr. A
/// command that can't run or times out is the error, named `label`.
fn git_output(
    dir: &Path,
    label: &str,
    args: &[&str],
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    let mut cmd = crate::git::git_in(dir);
    cmd.args(args);
    run_output_with_timeout(cmd, GIT_TIMEOUT).map_err(|message| git_failure(label, message))
}

/// The trial merge of commits `a` and `b` in the git repository at `dir`: one
/// `git merge-tree --write-tree`, which writes objects only. Exit 0 is [`TrialMerge::Clean`] and
/// exit 1 is [`TrialMerge::Conflicts`]; anything else is an error, which names git 2.38 when the
/// option is unknown.
pub(crate) fn merge_tree(dir: &Path, a: &str, b: &str) -> Result<TrialMerge> {
    let (status, stdout, stderr) =
        git_output(dir, "git merge-tree", &["merge-tree", "--write-tree", a, b])?;
    let failed = |message: String| git_failure("git merge-tree", message);
    // A conflict prints the tree it wrote first; an unknown commit also exits 1 but prints
    // nothing on stdout.
    let wrote_tree = !String::from_utf8_lossy(&stdout).trim().is_empty();
    match status.code() {
        Some(0) => Ok(TrialMerge::Clean),
        Some(1) if wrote_tree => Ok(TrialMerge::Conflicts),
        _ => {
            let stderr = String::from_utf8_lossy(&stderr);
            let first = stderr.lines().next().unwrap_or("").trim().to_string();
            let message = if stderr.contains("write-tree") || stderr.contains("usage:") {
                "git merge-tree has no --write-tree (git older than 2.38)".to_string()
            } else if first.is_empty() {
                status.to_string()
            } else {
                first
            };
            Err(failed(message))
        }
    }
}

/// The commit of the local branch `branch` in the git repository at `dir`; `None` when there is
/// no such branch. Worktrees of the checkout share its branches, so this is the head the ticket
/// run committed and pushed.
pub(crate) fn branch_head(dir: &Path, branch: &str) -> Result<Option<String>> {
    let reference = format!("refs/heads/{branch}^{{commit}}");
    let (status, stdout, stderr) = git_output(
        dir,
        "git rev-parse",
        &["rev-parse", "--verify", "--quiet", reference.as_str()],
    )?;
    let failed = |message: String| git_failure("git rev-parse", message);
    match status.code() {
        Some(0) => {
            let sha = String::from_utf8_lossy(&stdout).trim().to_string();
            Ok(Some(sha).filter(|sha| !sha.is_empty()))
        }
        Some(1) => Ok(None),
        _ => {
            let stderr = String::from_utf8_lossy(&stderr);
            Err(failed(format!(
                "{branch}: {}",
                stderr.lines().next().unwrap_or("").trim()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn item(n: i64, state: QueueState) -> QueueItem {
        QueueItem {
            id: format!("i{n}"),
            repo_id: "r".into(),
            repo_slug: "alpha".into(),
            ticket_id: format!("t{n}"),
            ticket_source_id: n.to_string(),
            ticket_title: "a ticket".into(),
            ticket_url: format!("https://github.com/o/alpha/issues/{n}"),
            base_branch: "main".into(),
            workflow: "ticket-to-pr".into(),
            position: n,
            state,
            workflow_run_id: None,
            worktree_id: None,
            pr_number: None,
            parked_reason: None,
            created_at: "2026-12-16T09:00:00Z".into(),
            updated_at: "2026-12-16T10:00:00Z".into(),
            merge_run_id: None,
            prepare_run_id: None,
            sign_off: None,
            parked_from: None,
            parked_on: None,
            resume_from_step: None,
            already_fixed: None,
            after: None,
            being_fixed: None,
            check: None,
            hold: None,
            hold_ended: None,
            transient_retry_at: None,
            fix_from_note: None,
            base_conflict: None,
            send_backs: Vec::new(),
            done_blockers: Vec::new(),
            handed_off: None,
            after_release: None,
            milestone_mismatch: None,
            finished_run: None,
            start_holds: Vec::new(),
        }
    }

    fn ids(items: &[&QueueItem]) -> Vec<String> {
        items.iter().map(|i| i.id.clone()).collect()
    }

    #[test]
    fn the_active_items_are_ahead_anywhere_and_approved_ones_only_with_a_lower_position() {
        let me = item(3, QueueState::Approved);
        let items = vec![
            item(1, QueueState::Approved),
            item(2, QueueState::Running),
            me.clone(),
            item(4, QueueState::Approved),
            item(5, QueueState::Preparing),
            item(6, QueueState::Prepared),
            item(7, QueueState::Merging),
            item(8, QueueState::Gated),
        ];
        let ahead = ahead_of(&items, &me, |_| false);
        assert_eq!(ids(&ahead), ["i5", "i6", "i7", "i1"]);
    }

    #[test]
    fn finished_failed_and_gated_items_are_never_ahead() {
        let me = item(9, QueueState::Approved);
        let mut items: Vec<QueueItem> = [
            QueueState::Gated,
            QueueState::Parked,
            QueueState::Failed,
            QueueState::Cancelled,
            QueueState::Closed,
            QueueState::Merged,
            QueueState::HandedOff,
            QueueState::Pending,
            QueueState::Ready,
        ]
        .into_iter()
        .enumerate()
        .map(|(n, state)| item(n as i64, state))
        .collect();
        items.push(me.clone());
        assert!(ahead_of(&items, &me, |_| false).is_empty());
    }

    #[test]
    fn items_of_another_repo_or_base_are_never_ahead() {
        let me = item(3, QueueState::Approved);
        let mut other_repo = item(1, QueueState::Preparing);
        other_repo.repo_id = "r2".into();
        let mut other_base = item(2, QueueState::Merging);
        other_base.base_branch = "release/1.0".into();
        let items = vec![other_repo, other_base, me.clone()];
        assert!(ahead_of(&items, &me, |_| false).is_empty());
    }

    #[test]
    fn never_ahead_leaves_an_item_out_and_is_asked_only_about_the_ones_ahead() {
        let me = item(3, QueueState::Approved);
        let items = vec![
            item(1, QueueState::Merging),
            item(2, QueueState::Preparing),
            me.clone(),
            item(4, QueueState::Approved),
        ];
        let mut asked = Vec::new();
        let ahead = ahead_of(&items, &me, |other| {
            asked.push(other.id.clone());
            other.id == "i1"
        });
        assert_eq!(ids(&ahead), ["i2"]);
        assert_eq!(asked, ["i1", "i2"]);
    }

    #[test]
    fn a_pair_is_the_same_either_way_round() {
        assert_eq!(pair_key("b", "a"), pair_key("a", "b"));
        assert_eq!(pair_key("a", "b"), ("a".to_string(), "b".to_string()));
    }

    #[test]
    fn the_reason_names_the_ticket_ahead() {
        assert_eq!(
            conflict_reason(&item(51, QueueState::Preparing)),
            "waiting for #51 to merge (conflicts with it)"
        );
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c"])
            .arg("commit.gpgsign=false")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Commit `files` on a new branch `branch` from `main`, and return its head.
    fn branch(dir: &Path, branch: &str, files: &[(&str, &str)]) -> String {
        git(dir, &["checkout", "-q", "-b", branch, "main"]);
        for (name, text) in files {
            std::fs::write(dir.join(name), text).unwrap();
        }
        git(dir, &["commit", "-q", "-am", branch]);
        git(dir, &["checkout", "-q", "main"]);
        git(dir, &["rev-parse", branch])
    }

    /// A repository whose `main` has `a.txt` and `b.txt`, of five lines each.
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        let lines = "1\n2\n3\n4\n5\n";
        std::fs::write(dir.path().join("a.txt"), lines).unwrap();
        std::fs::write(dir.path().join("b.txt"), lines).unwrap();
        git(dir.path(), &["add", "."]);
        git(dir.path(), &["commit", "-q", "-m", "base"]);
        dir
    }

    #[test]
    fn heads_that_change_the_same_lines_conflict() {
        let dir = repo();
        let a = branch(dir.path(), "one", &[("a.txt", "1\nX\n3\n4\n5\n")]);
        let b = branch(dir.path(), "two", &[("a.txt", "1\nY\n3\n4\n5\n")]);
        assert_eq!(
            merge_tree(dir.path(), &a, &b).unwrap(),
            TrialMerge::Conflicts
        );
        // Nothing was checked out or changed.
        assert_eq!(git(dir.path(), &["status", "--porcelain"]), "");
        assert_eq!(git(dir.path(), &["branch", "--show-current"]), "main");
    }

    #[test]
    fn heads_that_change_the_same_file_apart_merge_cleanly() {
        let dir = repo();
        let a = branch(dir.path(), "one", &[("a.txt", "X\n2\n3\n4\n5\n")]);
        let b = branch(dir.path(), "two", &[("a.txt", "1\n2\n3\n4\nY\n")]);
        assert_eq!(merge_tree(dir.path(), &a, &b).unwrap(), TrialMerge::Clean);
        let c = branch(dir.path(), "three", &[("b.txt", "Z\n2\n3\n4\n5\n")]);
        assert_eq!(merge_tree(dir.path(), &a, &c).unwrap(), TrialMerge::Clean);
    }

    #[test]
    fn an_unknown_commit_is_an_error() {
        let dir = repo();
        let a = branch(dir.path(), "one", &[("a.txt", "X\n2\n3\n4\n5\n")]);
        let unknown = "0123456789abcdef0123456789abcdef01234567";
        assert!(merge_tree(dir.path(), &a, unknown).is_err());
    }

    #[test]
    fn a_branch_head_is_its_commit_and_a_missing_branch_has_none() {
        let dir = repo();
        let a = branch(dir.path(), "feat/one", &[("a.txt", "X\n2\n3\n4\n5\n")]);
        assert_eq!(
            branch_head(dir.path(), "feat/one").unwrap().as_deref(),
            Some(a.as_str())
        );
        assert_eq!(branch_head(dir.path(), "feat/none").unwrap(), None);
    }
}
