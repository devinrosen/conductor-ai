//! The cleanup of an item's worktree after its merge (#4352). Only the queue runs here: no server
//! and no TUI is registered on the tests' home.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Instant;

use super::super::merged_cleanup::{MAX_CLEANUPS, RETRY_AFTER_SECS};
use super::*;
use crate::github::MergedPr;
use crate::test_helpers::{git_fixture, git_rev};

/// The id the launcher gives alpha#1's worktree.
const WORKTREE: &str = "w-alpha-1";
const BRANCH: &str = "feat/test";

/// Conductor's own cleanup, with the PR of [`BRANCH`] merged at `head`.
fn real_cleanup(
    head: String,
) -> impl Fn(&Connection, &Config, &str) -> Result<MergedWorktreeCleanup> + Send + Sync + 'static {
    move |conn, config, id| {
        WorktreeManager::new(conn, config).cleanup_merged_worktree_stubbed(id, |_, _| {
            let pr = MergedPr {
                head_oid: head.clone(),
                ..MergedPr::default()
            };
            HashMap::from([(BRANCH.to_string(), pr)])
        })
    }
}

impl Fixture {
    /// Make alpha's checkout a git repo with an `origin`, and alpha#1's worktree a real one whose
    /// branch is pushed. The cleanup is conductor's own, with the PR of that branch merged.
    /// Returns the worktree's folder.
    fn with_real_worktree(&self) -> PathBuf {
        let repo = self.alpha_dir.path();
        let origin = self.dir.path().join("origin.git");
        let folder = self.dir.path().join("wt-1");
        let folder_arg = folder.to_str().unwrap();
        std::fs::create_dir(&origin).unwrap();
        git_fixture(&origin, &["init", "-q", "--bare"]);
        git_fixture(repo, &["init", "-q"]);
        git_fixture(repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git_fixture(repo, &["remote", "add", "origin", origin.to_str().unwrap()]);
        git_fixture(repo, &["worktree", "add", "-q", "-b", BRANCH, folder_arg]);
        git_fixture(&folder, &["commit", "-q", "--allow-empty", "-m", "work"]);
        git_fixture(&folder, &["push", "-q", "origin", BRANCH]);
        insert_test_worktree(&self.conn, WORKTREE, "r1", "feat-1", folder_arg);

        self.on_clean(real_cleanup(git_rev(&folder, "HEAD")));
        folder
    }

    fn on_clean(
        &self,
        hook: impl Fn(&Connection, &Config, &str) -> Result<MergedWorktreeCleanup>
            + Send
            + Sync
            + 'static,
    ) {
        *self.launcher.on_clean.lock().unwrap() = Some(Arc::new(hook));
    }

    /// How often a cleanup was started.
    fn cleanups(&self) -> usize {
        self.fake().cleaned.len()
    }

    /// The agent runs of the seeded workflow runs are over, as they are when a real one ends.
    fn end_agent_runs(&self) {
        self.conn
            .execute("UPDATE agent_runs SET status = 'completed'", [])
            .unwrap();
    }

    /// alpha#1's merge ends, and nothing is live in its worktree.
    fn merge_first(&self) {
        self.to_merging(1);
        self.end_agent_runs();
        self.finish_merge(1);
    }

    /// Poll until `done`, for the cleanup runs on a real thread.
    fn poll_until(&self, what: &str, done: impl Fn() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed().as_secs() < 30, "never happened: {what}");
            self.poll();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn worktree_status(&self) -> String {
        self.conn
            .query_row(
                "SELECT status FROM worktrees WHERE id = ?1",
                [WORKTREE],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn has_branch(&self) -> bool {
        std::process::Command::new("git")
            .arg("-C")
            .arg(self.alpha_dir.path())
            .args(["rev-parse", "--verify", "--quiet"])
            .arg(format!("refs/heads/{BRANCH}"))
            .output()
            .unwrap()
            .status
            .success()
    }

    /// Poll until the worktree is removed.
    fn assert_removed(&self, folder: &Path) {
        self.poll_until("the worktree's removal", || {
            !folder.exists() && !self.has_branch()
        });
        assert_eq!(self.worktree_status(), "merged");
    }

    /// The first cleanup ended and kept the worktree.
    fn assert_kept(&self, folder: &Path) {
        self.poll_until("a cleanup", || self.cleanups() > 0);
        // Time for it to end and for its result to be taken.
        for _ in 0..5 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            self.poll();
        }
        assert!(folder.exists());
        assert!(self.has_branch());
        assert_eq!(self.worktree_status(), "active");
        assert_eq!(self.state(1), QueueState::Merged);
    }
}

#[test]
fn a_merged_items_worktree_is_removed_by_the_queue_alone() {
    let f = Fixture::new(1);
    let folder = f.with_real_worktree();
    f.to_merging(1);
    assert_eq!(f.item(1).worktree_id.as_deref(), Some(WORKTREE));
    assert_eq!(f.cleanups(), 0, "not before the merge");
    f.end_agent_runs();

    f.finish_merge(1);

    f.assert_removed(&folder);
    assert_eq!(f.cleanups(), 1);
    assert_eq!(f.fake().cleaned, [WORKTREE]);
}

#[test]
fn the_fixture_waits_for_a_cleanup_held_back_after_the_removal() {
    let f = Fixture::new(1);
    let folder = f.with_real_worktree();
    let clean = real_cleanup(git_rev(&folder, "HEAD"));
    let returned = Arc::new(AtomicBool::new(false));
    let seen = returned.clone();
    // After `f`, so that a failing assertion drops it first and the hook's `recv` returns.
    let (release, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    f.on_clean(move |conn, config, id| {
        let outcome = clean(conn, config, id);
        let _ = wait.lock().unwrap().recv();
        seen.store(true, Ordering::SeqCst);
        outcome
    });

    f.merge_first();
    f.assert_removed(&folder);

    // The folder and the branch are gone, and the thread, with its connection, is still there.
    assert_eq!(
        f.driver.borrow().merged_cleanup_thread_finished(),
        Some(false)
    );
    assert!(!returned.load(Ordering::SeqCst));

    release.send(()).unwrap();
    f.wait_for_cleanup();

    assert!(returned.load(Ordering::SeqCst));
    assert_eq!(
        f.driver.borrow().merged_cleanup_thread_finished(),
        Some(true)
    );
}

#[test]
fn a_worktree_merged_outside_the_queue_is_removed_too() {
    let f = Fixture::new(1);
    let folder = f.with_real_worktree();
    let run = f.to_merging(1);
    let refused = "verify-and-merge: required checks failing: Test";
    f.fail_step(&run, "check-pr-ready", refused, 0);
    f.settle();
    assert_eq!(f.state(1), QueueState::Parked);
    f.end_agent_runs();

    f.github().merged_prs.insert(42);
    f.advance(61);
    f.settle();

    assert_eq!(f.state(1), QueueState::Merged);
    f.assert_removed(&folder);
}

#[test]
fn nothing_is_cleaned_with_the_setting_off() {
    let mut config = counting_config();
    config.general.auto_cleanup_merged_branches = false;
    let f = Fixture::with_config(config, 1);
    let folder = f.with_real_worktree();

    f.merge_first();
    f.wait(120);

    assert_eq!(f.cleanups(), 0);
    assert!(folder.exists());
    assert_eq!(f.worktree_status(), "active");
}

#[test]
fn a_worktree_with_uncommitted_changes_survives() {
    let f = Fixture::new(1);
    let folder = f.with_real_worktree();
    std::fs::write(folder.join("notes.txt"), "not committed").unwrap();

    f.merge_first();

    f.assert_kept(&folder);
    assert!(folder.join("notes.txt").exists());
    // A person has to look at it: it isn't tried again.
    f.wait(RETRY_AFTER_SECS * 3);
    assert_eq!(f.cleanups(), 1);
}

#[test]
fn a_worktree_with_commits_that_arent_in_the_pr_survives() {
    let f = Fixture::new(1);
    let folder = f.with_real_worktree();
    git_fixture(&folder, &["commit", "-q", "--allow-empty", "-m", "later"]);
    let later = git_rev(&folder, "HEAD");

    f.merge_first();

    f.assert_kept(&folder);
    assert_eq!(git_rev(&folder, "HEAD"), later);
}

#[test]
fn a_worktree_with_a_live_run_survives_until_the_run_ends() {
    let f = Fixture::new(1);
    let folder = f.with_real_worktree();
    f.to_merging(1);
    f.end_agent_runs();
    let live = seed_workflow_run_on_worktree(
        &f.conn,
        WORKTREE,
        "qa-handoff",
        WorkflowRunStatus::Running,
        None,
        None,
    );
    f.end_agent_runs();
    f.finish_merge(1);

    f.assert_kept(&folder);

    f.set_run_status(&live, "completed");
    f.assert_removed(&folder);
    assert!(f.cleanups() > 1);
}

#[test]
fn a_slow_cleanup_doesnt_hold_up_the_polls() {
    let f = Fixture::new(1);
    let (release, wait) = mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    f.on_clean(move |_, _, _| {
        // Ends when the test does, at the latest, and the fixture waits for it.
        let _ = wait.lock().unwrap().recv();
        Ok(MergedWorktreeCleanup::Cleaned)
    });
    f.merge_first();
    f.poll_until("the cleanup's start", || f.cleanups() == 1);
    let merged = format!("{:?}", f.raw(1));

    // The cleanup hangs. The next ticket is taken all the way to its merge meanwhile.
    f.add("alpha", "2", "main", None);
    f.to_merging(2);
    f.wait(RETRY_AFTER_SECS * 3);

    assert_eq!(f.cleanups(), 1, "one at a time");
    assert_eq!(format!("{:?}", f.raw(1)), merged);
    assert!(f.errors.borrow().is_empty(), "{:?}", f.errors);

    // Once it ends, the next one starts.
    f.finish_merge(2);
    assert_eq!(f.cleanups(), 1);
    release.send(()).unwrap();
    f.poll_until("the second cleanup", || f.cleanups() == 2);
    drop(release);
}

/// The item and the runner's errors stay as they were through every attempt of a cleanup that
/// fails by `hook`, which then isn't tried again.
fn assert_failures_stay_out_of_the_queue(
    hook: impl Fn(&Connection, &Config, &str) -> Result<MergedWorktreeCleanup> + Send + Sync + 'static,
) {
    let f = Fixture::new(1);
    f.on_clean(hook);
    f.merge_first();
    let merged = format!("{:?}", f.raw(1));

    let started = Instant::now();
    while f.cleanups() < MAX_CLEANUPS as usize {
        assert!(started.elapsed().as_secs() < 30, "{} tries", f.cleanups());
        f.wait(RETRY_AFTER_SECS);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    f.wait(RETRY_AFTER_SECS * 5);

    assert_eq!(f.cleanups(), MAX_CLEANUPS as usize);
    assert_eq!(format!("{:?}", f.raw(1)), merged);
    assert_eq!(f.state(1), QueueState::Merged);
    assert!(f.errors.borrow().is_empty(), "{:?}", f.errors);
}

#[test]
fn a_failing_cleanup_changes_nothing_in_the_queue() {
    assert_failures_stay_out_of_the_queue(|_, _, _| {
        Err(ConductorError::Workflow("git is broken".into()))
    });
}

#[test]
fn a_panicking_cleanup_changes_nothing_in_the_queue() {
    assert_failures_stay_out_of_the_queue(|_, _, _| panic!("a bug in the cleanup"));
}

#[test]
fn a_merge_github_doesnt_show_yet_is_tried_again() {
    let f = Fixture::new(1);
    let asked = Mutex::new(0);
    f.on_clean(move |_, _, _| {
        let mut asked = asked.lock().unwrap();
        *asked += 1;
        Ok(match *asked {
            1 => MergedWorktreeCleanup::NotMergedYet,
            _ => MergedWorktreeCleanup::Cleaned,
        })
    });
    f.merge_first();

    f.poll_until("the second attempt", || f.cleanups() == 2);
    f.wait(RETRY_AFTER_SECS * 3);
    assert_eq!(f.cleanups(), 2);
}
