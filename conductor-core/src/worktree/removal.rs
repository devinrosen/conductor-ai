//! Deleting a worktree (#4827): what a delete removes, what keeps it from happening, and the
//! delete itself. The CLI, the MCP tool, the TUI and the API call [`delete_worktree`].
//!
//! `worktree cleanup`, the queue's own cleanup and the smoke runs remove the worktrees they made,
//! or whose PR merged, by rules of their own.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use rusqlite::Connection;

use crate::config::Config;
use crate::error::{ConductorError, Result};
use crate::github::MergedPr;
pub use crate::refusals::{WorktreeDeleteRefusal, WorktreeDeleteRefusalReason, WorktreeRemoval};
use crate::repo::{queue_blockers, run_blockers, BlockerScope, Repo, RepoManager};

use super::git_helpers::{branch_exists, merged_pr_of_worktree, non_default_base};
use super::leftovers::{uncommitted_files, unpushed_commits};
use super::{Worktree, WorktreeManager};

/// Which worktree a delete is about: by its repo and name, or by its id (the API's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeKey<'a> {
    Slug { repo: &'a str, slug: &'a str },
    Id(&'a str),
}

/// How a delete goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeleteWorktree {
    /// Delete it also when uncommitted files or commits on no remote are lost with it, or git
    /// couldn't say. A person has to have agreed to that.
    pub discard_work: bool,
}

/// The `(remote_url, branch) -> merged PR` lookup.
type MergedLookup<'f> = dyn Fn(&str, &str) -> Option<MergedPr> + 'f;

/// What deleting the worktree would remove, and what is in the way. Changes nothing; it may ask
/// GitHub for a merged PR of the branch.
pub fn removal(
    conn: &Connection,
    config: &Config,
    key: WorktreeKey<'_>,
) -> Result<WorktreeRemoval> {
    removal_with(conn, config, key, crate::github::merged_pr_for_branch)
}

/// [`removal`] with the merged-PR lookup given, so tests stay off the network.
pub fn removal_with(
    conn: &Connection,
    config: &Config,
    key: WorktreeKey<'_>,
    merged_pr: impl Fn(&str, &str) -> Option<MergedPr>,
) -> Result<WorktreeRemoval> {
    let (repo, wt) = find(conn, config, key)?;
    compute(conn, &repo, &wt, &merged_pr)
}

/// Delete the worktree's folder and its local branch, and mark its record `merged` or
/// `abandoned`. The branch on GitHub stays.
///
/// Refused with [`ConductorError::WorktreeDeleteRefused`], and nothing changed, when it is
/// `merged` or `abandoned` already, when it is in use (a workflow or agent run in it that hasn't
/// ended, or a queue item that isn't finished has it), or, without `discard_work`, when it has
/// uncommitted files or commits on no remote and in no merged PR of its branch, or git couldn't
/// say.
pub fn delete_worktree(
    conn: &Connection,
    config: &Config,
    key: WorktreeKey<'_>,
    req: DeleteWorktree,
) -> Result<Worktree> {
    delete_worktree_with(conn, config, key, req, crate::github::merged_pr_for_branch)
}

/// [`delete_worktree`] with the merged-PR lookup given, so tests stay off the network.
pub fn delete_worktree_with(
    conn: &Connection,
    config: &Config,
    key: WorktreeKey<'_>,
    req: DeleteWorktree,
    merged_pr: impl Fn(&str, &str) -> Option<MergedPr>,
) -> Result<Worktree> {
    let (repo, wt) = find(conn, config, key)?;
    let refused = |reason, removal| {
        ConductorError::WorktreeDeleteRefused(Box::new(WorktreeDeleteRefusal {
            reason,
            slug: wt.slug.clone(),
            status: wt.status.to_string(),
            removal,
        }))
    };
    if wt.status.is_done() {
        return Err(refused(WorktreeDeleteRefusalReason::AlreadyRemoved, None));
    }
    // GitHub is asked at most once per branch, for the work and for the status both.
    let merged_pr = memoized(merged_pr);
    // A run can still start between this check and the removal: git and the database can't
    // share a transaction, so the check is made right before it.
    let removal = compute(conn, &repo, &wt, &merged_pr)?;
    if !removal.blockers.is_empty() {
        return Err(refused(WorktreeDeleteRefusalReason::InUse, Some(removal)));
    }
    if removal.has_work() && !req.discard_work {
        return Err(refused(WorktreeDeleteRefusalReason::HasWork, Some(removal)));
    }
    WorktreeManager::new(conn, config).delete_internal(&repo, wt, None, &merged_pr)
}

/// The repo and the worktree of `key`, or `RepoNotFound` / `WorktreeNotFound`.
fn find(conn: &Connection, config: &Config, key: WorktreeKey<'_>) -> Result<(Repo, Worktree)> {
    let repos = RepoManager::new(conn, config);
    let worktrees = WorktreeManager::new(conn, config);
    match key {
        WorktreeKey::Slug { repo, slug } => {
            let repo = repos.get_by_slug(repo)?;
            let wt = worktrees.get_by_slug(&repo.id, slug)?;
            Ok((repo, wt))
        }
        WorktreeKey::Id(id) => {
            let wt = worktrees.get_by_id(id)?;
            let repo = repos.get_by_id(&wt.repo_id)?;
            Ok((repo, wt))
        }
    }
}

fn compute(
    conn: &Connection,
    repo: &Repo,
    wt: &Worktree,
    merged_pr: &MergedLookup<'_>,
) -> Result<WorktreeRemoval> {
    let mut blockers = queue_blockers(conn, BlockerScope::Worktree(&wt.id))?;
    blockers.extend(run_blockers(conn, BlockerScope::Worktree(&wt.id))?);

    let has_folder = Path::new(&wt.path).exists();
    let uncommitted = if has_folder {
        uncommitted_files(&wt.path)
    } else {
        // A folder that is gone has no uncommitted files; its branch is still checked.
        Some(0)
    };
    let commits = if !has_folder && !branch_exists(&repo.local_path, &wt.branch) {
        Some(Vec::new())
    } else {
        // A clean worktree has nothing a merged PR could excuse: skip asking GitHub.
        match unpushed_commits(&repo.local_path, wt, None) {
            Some(all) if all.is_empty() => Some(all),
            other => {
                let merged = merged_head(repo, wt, merged_pr);
                if merged.is_none() {
                    other
                } else {
                    unpushed_commits(&repo.local_path, wt, merged.as_deref())
                }
            }
        }
    };
    let count = commits.as_ref().map(|c| c.len() as u64);
    let listed = commits.map(|mut c| {
        c.truncate(WorktreeRemoval::MAX_LISTED_COMMITS);
        c
    });
    Ok(WorktreeRemoval {
        worktree_id: wt.id.clone(),
        repo_slug: repo.slug.clone(),
        slug: wt.slug.clone(),
        branch: wt.branch.clone(),
        uncommitted_files: uncommitted,
        unpushed_commits: listed,
        unpushed_commit_count: count,
        blockers,
    })
}

/// The head commit of the merged PR that makes `wt` merged, by the rule the cleanup and the
/// leftovers list use: its own branch's, or else its release base's. The base is asked only when
/// the own branch has none that counts.
fn merged_head(repo: &Repo, wt: &Worktree, merged_pr: &MergedLookup<'_>) -> Option<String> {
    let default_branch = repo.default_branch.as_str();
    let own = merged_pr(&repo.remote_url, &wt.branch);
    if let Some(pr) =
        merged_pr_of_worktree(&repo.local_path, wt, default_branch, own.as_ref(), None)
    {
        return Some(pr.head_oid.clone());
    }
    let base = merged_pr(&repo.remote_url, non_default_base(wt, default_branch)?);
    merged_pr_of_worktree(
        &repo.local_path,
        wt,
        default_branch,
        own.as_ref(),
        base.as_ref(),
    )
    .map(|pr| pr.head_oid.clone())
}

/// `lookup` with each `(remote, branch)` asked once.
fn memoized(
    lookup: impl Fn(&str, &str) -> Option<MergedPr>,
) -> impl Fn(&str, &str) -> Option<MergedPr> {
    let asked: RefCell<HashMap<(String, String), Option<MergedPr>>> = RefCell::default();
    move |remote: &str, branch: &str| {
        let key = (remote.to_string(), branch.to_string());
        if let Some(found) = asked.borrow().get(&key) {
            return found.clone();
        }
        let found = lookup(remote, branch);
        asked.borrow_mut().insert(key, found.clone());
        found
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::PathBuf;

    use super::*;
    use crate::refusals::{RemovalBlocker, UnpushedCommit};
    use crate::test_helpers::{
        create_test_conn, git_fixture, git_rev, insert_test_agent_run, insert_test_repo,
        insert_test_wf_run, place_test_wf_run, set_test_wf_run_wait,
    };
    use crate::worktree::WorktreeStatus;

    const CREATED: &str = "2026-01-01T00:00:00+00:00";
    const AFTER: &str = "2026-02-01T00:00:00Z";

    /// A repo `app` with a local bare `origin`, and a worktree `feat-a` on branch `feat-a` with
    /// one pushed commit.
    struct Fixture {
        dir: tempfile::TempDir,
        conn: Connection,
        config: Config,
    }

    /// The worktree's record, folder and branch, to show that nothing changed.
    #[derive(Debug, PartialEq)]
    struct State {
        status: String,
        completed_at: Option<String>,
        folder: bool,
        branch: bool,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (repo, origin) = (dir.path().join("repo"), dir.path().join("origin.git"));
            std::fs::create_dir(&repo).unwrap();
            std::fs::create_dir(&origin).unwrap();
            git_fixture(&origin, &["init", "-q", "--bare"]);
            git_fixture(&repo, &["init", "-q"]);
            git_fixture(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
            git_fixture(
                &repo,
                &["remote", "add", "origin", origin.to_str().unwrap()],
            );
            git_fixture(&repo, &["push", "-q", "origin", "main"]);
            let conn = create_test_conn();
            insert_test_repo(&conn, "r1", "app", repo.to_str().unwrap());
            let f = Self {
                dir,
                conn,
                config: Config::default(),
            };
            let folder = f.folder();
            git_fixture(
                &f.repo(),
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    "feat-a",
                    folder.to_str().unwrap(),
                    "main",
                ],
            );
            f.commit("work");
            git_fixture(&folder, &["push", "-q", "origin", "feat-a"]);
            f.conn
                .execute(
                    "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
                     VALUES ('w1', 'r1', 'feat-a', 'feat-a', ?1, 'active', ?2)",
                    rusqlite::params![folder.to_str().unwrap(), CREATED],
                )
                .unwrap();
            f
        }

        fn repo(&self) -> PathBuf {
            self.dir.path().join("repo")
        }

        fn folder(&self) -> PathBuf {
            self.dir.path().join("feat-a")
        }

        /// A commit in the worktree that isn't pushed. Returns its sha.
        fn commit(&self, subject: &str) -> String {
            git_fixture(
                &self.folder(),
                &["commit", "-q", "--allow-empty", "-m", subject],
            );
            git_rev(&self.folder(), "HEAD")
        }

        fn state(&self) -> State {
            let (status, completed_at) = self
                .conn
                .query_row(
                    "SELECT status, completed_at FROM worktrees WHERE id = 'w1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            State {
                status,
                completed_at,
                folder: self.folder().exists(),
                branch: branch_exists(self.repo().to_str().unwrap(), "feat-a"),
            }
        }

        fn removal(&self) -> WorktreeRemoval {
            removal_with(&self.conn, &self.config, WorktreeKey::Id("w1"), |_, _| None).unwrap()
        }

        fn delete(&self, discard_work: bool) -> Result<Worktree> {
            self.delete_with(discard_work, |_, _| None)
        }

        fn delete_with(
            &self,
            discard_work: bool,
            merged_pr: impl Fn(&str, &str) -> Option<MergedPr>,
        ) -> Result<Worktree> {
            delete_worktree_with(
                &self.conn,
                &self.config,
                WorktreeKey::Slug {
                    repo: "app",
                    slug: "feat-a",
                },
                DeleteWorktree { discard_work },
                merged_pr,
            )
        }

        /// The refusal of a delete, after which nothing changed.
        fn refused(&self, discard_work: bool) -> WorktreeDeleteRefusal {
            let before = self.state();
            let refusal = match self.delete(discard_work) {
                Err(ConductorError::WorktreeDeleteRefused(refusal)) => *refusal,
                other => panic!("expected a refusal, got {other:?}"),
            };
            assert_eq!(self.state(), before, "the refusal changed nothing");
            assert!(before.folder && before.branch);
            refusal
        }

        fn in_use_by(&self) -> Vec<RemovalBlocker> {
            let refusal = self.refused(true);
            assert_eq!(refusal.reason, WorktreeDeleteRefusalReason::InUse);
            let removal = refusal.removal.unwrap();
            assert_eq!(removal.blockers, self.removal().blockers);
            removal.blockers
        }

        /// A workflow run `id` in the worktree, in `status`.
        fn run(&self, id: &str, status: &str) {
            insert_test_wf_run(&self.conn, id, "iterate-pr", status, None);
            place_test_wf_run(&self.conn, id, None, "w1");
        }
    }

    #[test]
    fn a_free_worktree_without_work_is_deleted_without_discard_work() {
        let f = Fixture::new();
        let removal = f.removal();
        assert_eq!(
            removal,
            WorktreeRemoval {
                worktree_id: "w1".into(),
                repo_slug: "app".into(),
                slug: "feat-a".into(),
                branch: "feat-a".into(),
                uncommitted_files: Some(0),
                unpushed_commits: Some(vec![]),
                unpushed_commit_count: Some(0),
                blockers: vec![],
            }
        );
        let wt = f.delete(false).unwrap();
        assert_eq!(wt.status, WorktreeStatus::Abandoned);
        let after = f.state();
        assert_eq!(after.status, "abandoned");
        assert!(!after.folder && !after.branch, "{after:?}");
    }

    #[test]
    fn a_worktree_with_work_is_refused_and_nothing_changes_then_discard_work_deletes_it() {
        let f = Fixture::new();
        std::fs::write(f.folder().join("a.txt"), "a").unwrap();
        std::fs::write(f.folder().join("b.txt"), "b").unwrap();
        let sha = f.commit("try another parser");

        let refusal = f.refused(false);
        assert_eq!(refusal.reason, WorktreeDeleteRefusalReason::HasWork);
        let removal = refusal.removal.clone().unwrap();
        assert_eq!(removal.uncommitted_files, Some(2));
        assert_eq!(removal.unpushed_commit_count, Some(1));
        assert_eq!(
            removal.unpushed_commits,
            Some(vec![UnpushedCommit {
                sha,
                subject: "try another parser".into(),
            }])
        );
        assert_eq!(
            refusal.message(),
            "feat-a has 2 uncommitted files and 1 commit that is on no remote. Push or save \
             them, or delete it with discard_work."
        );
        assert_eq!(
            ConductorError::WorktreeDeleteRefused(Box::new(refusal)).exit_code(),
            39
        );

        let wt = f.delete(true).unwrap();
        assert_eq!(wt.status, WorktreeStatus::Abandoned);
        let after = f.state();
        assert!(!after.folder && !after.branch, "{after:?}");
    }

    #[test]
    fn a_worktree_removed_already_is_refused_also_with_discard_work() {
        let f = Fixture::new();
        f.conn
            .execute("UPDATE worktrees SET status = 'merged' WHERE id = 'w1'", [])
            .unwrap();
        let refusal = f.refused(true);
        assert_eq!(refusal.reason, WorktreeDeleteRefusalReason::AlreadyRemoved);
        assert_eq!(refusal.removal, None);
        assert_eq!(
            refusal.message(),
            "feat-a is merged already: there is nothing to delete."
        );
    }

    #[test]
    fn a_worktree_in_use_with_work_is_refused_also_with_discard_work() {
        let f = Fixture::new();
        f.commit("unpushed");
        insert_test_agent_run(&f.conn, "a1", "w1");
        let refusal = f.refused(true);
        assert_eq!(refusal.reason, WorktreeDeleteRefusalReason::InUse);
        assert_eq!(
            refusal.message(),
            "feat-a is in use: agent run a1 (running). Let it finish or cancel it, then delete \
             the worktree."
        );
        // The removal still says what would be lost.
        assert_eq!(refusal.removal.unwrap().unpushed_commit_count, Some(1));
    }

    #[test]
    fn a_running_run_keeps_it_in_use() {
        let f = Fixture::new();
        f.run("run1", "running");
        assert_eq!(
            f.in_use_by(),
            [RemovalBlocker::WorkflowRun {
                id: "run1".into(),
                workflow: "iterate-pr".into(),
                status: "running".into(),
            }]
        );
    }

    #[test]
    fn a_run_at_a_gate_keeps_it_in_use() {
        let f = Fixture::new();
        f.run("gated", "waiting");
        set_test_wf_run_wait(&f.conn, "gated", Some(r#"{"type":"human_approval"}"#), None);
        assert_eq!(
            f.in_use_by(),
            [RemovalBlocker::WorkflowRun {
                id: "gated".into(),
                workflow: "iterate-pr".into(),
                status: "waiting".into(),
            }]
        );
    }

    #[test]
    fn a_paused_run_keeps_it_in_use() {
        let f = Fixture::new();
        f.run("paused", "waiting");
        let wait =
            crate::test_helpers::paused_by("paused", "sam", "review", "2027-01-01T00:00:00Z");
        set_test_wf_run_wait(&f.conn, "paused", Some(&wait), Some("sam"));
        assert_eq!(
            f.in_use_by(),
            [RemovalBlocker::WorkflowRun {
                id: "paused".into(),
                workflow: "iterate-pr".into(),
                status: "paused".into(),
            }]
        );
    }

    #[test]
    fn an_agent_run_keeps_it_in_use_until_it_ended() {
        let f = Fixture::new();
        insert_test_agent_run(&f.conn, "a1", "w1");
        assert_eq!(
            f.in_use_by(),
            [RemovalBlocker::AgentRun {
                id: "a1".into(),
                status: "running".into(),
            }]
        );
        f.conn
            .execute("UPDATE agent_runs SET status = 'completed'", [])
            .unwrap();
        f.delete(false).unwrap();
    }

    #[test]
    fn a_failed_queue_item_that_isnt_finished_keeps_it_in_use() {
        let f = Fixture::new();
        let item = crate::queue::insert_item(&f.conn, "r1", "41");
        crate::queue::edit_item(&f.conn, &item, |i| {
            i.state = crate::queue::QueueState::Failed;
            i.worktree_id = Some("w1".into());
        })
        .unwrap();
        assert_eq!(
            f.in_use_by(),
            [RemovalBlocker::QueueItem {
                id: item.clone(),
                ticket: "app#41".into(),
                // A failed item is stored as parked, with the failure as its reason.
                state: "parked".into(),
            }]
        );
        // Once it is finished, the worktree is free.
        crate::queue::edit_item(&f.conn, &item, |i| {
            i.state = crate::queue::QueueState::Closed;
        })
        .unwrap();
        assert!(f.removal().blockers.is_empty());
    }

    #[test]
    fn work_of_another_worktree_doesnt_keep_it_in_use() {
        let f = Fixture::new();
        f.conn
            .execute(
                "INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
                 VALUES ('w2', 'r1', 'feat-b', 'feat-b', '/nonexistent', 'active', ?1)",
                [CREATED],
            )
            .unwrap();
        insert_test_agent_run(&f.conn, "a2", "w2");
        insert_test_wf_run(&f.conn, "run2", "iterate-pr", "running", None);
        place_test_wf_run(&f.conn, "run2", None, "w2");
        assert!(f.removal().blockers.is_empty());
    }

    #[test]
    fn commits_in_a_merged_pr_of_the_branch_arent_work() {
        let f = Fixture::new();
        // Pushed, merged by a squash, and the branch deleted on the remote.
        let head = f.commit("in the PR");
        git_fixture(&f.folder(), &["push", "-q", "origin", "feat-a"]);
        git_fixture(&f.repo(), &["push", "-q", "origin", "--delete", "feat-a"]);
        git_fixture(&f.repo(), &["fetch", "-q", "--prune", "origin"]);
        let merged = |head: &str| MergedPr {
            merged_at: AFTER.into(),
            head_oid: head.to_string(),
            number: Some(7),
        };
        let asked = Cell::new(0);
        let lookup = |_: &str, branch: &str| {
            asked.set(asked.get() + 1);
            (branch == "feat-a").then(|| merged(&head))
        };
        let counted = removal_with(&f.conn, &f.config, WorktreeKey::Id("w1"), lookup).unwrap();
        assert_eq!(counted.unpushed_commit_count, Some(0), "{counted:?}");
        assert!(!counted.has_work());

        // A commit after the PR's head is work.
        let after = f.commit("after the PR");
        let counted = removal_with(&f.conn, &f.config, WorktreeKey::Id("w1"), |_, _| {
            Some(merged(&head))
        })
        .unwrap();
        assert_eq!(
            counted.unpushed_commits.unwrap(),
            [UnpushedCommit {
                sha: after,
                subject: "after the PR".into(),
            }]
        );
        git_fixture(&f.folder(), &["reset", "-q", "--hard", &head]);

        // Then the delete goes on without discard_work, as merged, asking GitHub once.
        asked.set(0);
        let wt = f.delete_with(false, lookup).unwrap();
        assert_eq!(wt.status, WorktreeStatus::Merged);
        assert_eq!(asked.get(), 1);
    }

    #[test]
    fn the_list_has_the_20_newest_commits_and_the_count_all_of_them() {
        let f = Fixture::new();
        let mut shas: Vec<String> = (0..25).map(|i| f.commit(&format!("c{i}"))).collect();
        shas.reverse();
        let removal = f.removal();
        assert_eq!(removal.unpushed_commit_count, Some(25));
        let listed: Vec<String> = removal
            .unpushed_commits
            .unwrap()
            .into_iter()
            .map(|c| c.sha)
            .collect();
        assert_eq!(listed, shas[..20]);
    }

    #[test]
    fn a_folder_that_is_gone_has_no_uncommitted_files_and_its_branch_is_still_checked() {
        let f = Fixture::new();
        f.commit("unpushed");
        std::fs::remove_dir_all(f.folder()).unwrap();
        let removal = f.removal();
        assert_eq!(removal.uncommitted_files, Some(0));
        assert_eq!(removal.unpushed_commit_count, Some(1));

        // With the branch gone too, there is nothing to lose.
        git_fixture(&f.repo(), &["worktree", "prune"]);
        git_fixture(&f.repo(), &["branch", "-q", "-D", "feat-a"]);
        let removal = f.removal();
        assert_eq!(removal.unpushed_commit_count, Some(0));
        assert!(!removal.has_work());
        f.delete(false).unwrap();
    }

    #[test]
    fn a_git_failure_refuses_and_says_it_couldnt_be_checked() {
        let f = Fixture::new();
        std::fs::write(f.folder().join(".git"), "gitdir: /nonexistent/worktree\n").unwrap();
        let removal = f.removal();
        assert_eq!(removal.uncommitted_files, None);
        assert_eq!(removal.unpushed_commits, None);
        assert_eq!(removal.unpushed_commit_count, None);

        let refusal = f.refused(false);
        assert_eq!(refusal.reason, WorktreeDeleteRefusalReason::HasWork);
        assert_eq!(
            refusal.message(),
            "feat-a couldn't be checked for uncommitted files or commits that are on no remote. \
             Push or save them, or delete it with discard_work."
        );
    }

    #[test]
    fn an_unknown_worktree_is_not_found() {
        let f = Fixture::new();
        assert!(matches!(
            removal_with(&f.conn, &f.config, WorktreeKey::Id("ghost"), |_, _| None),
            Err(ConductorError::WorktreeNotFound { .. })
        ));
        assert!(matches!(
            delete_worktree_with(
                &f.conn,
                &f.config,
                WorktreeKey::Slug {
                    repo: "app",
                    slug: "ghost"
                },
                DeleteWorktree::default(),
                |_, _| None
            ),
            Err(ConductorError::WorktreeNotFound { .. })
        ));
    }
}
