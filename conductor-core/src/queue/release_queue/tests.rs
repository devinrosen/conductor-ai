use std::cell::Cell;

use super::*;
use crate::queue::release_wait::MilestoneIssue;
use crate::queue::test_setters::insert_item_on_base;
use crate::test_helpers::{create_test_conn, git_fixture, git_rev, insert_test_repo, t0};

/// What the fake GitHub and origin say.
#[derive(Default)]
struct FakeLookup {
    shipped: bool,
    branch: bool,
    milestone: Option<Milestone>,
    /// How often origin was asked about the branch.
    branch_asked: Cell<usize>,
}

impl ReleaseLookup for FakeLookup {
    fn shipped(&self, _: &Repo, _: &str) -> Result<bool> {
        Ok(self.shipped)
    }
    fn branch_on_origin(&self, _: &Repo, _: &str) -> Result<bool> {
        self.branch_asked.set(self.branch_asked.get() + 1);
        Ok(self.branch)
    }
    fn milestone(&self, _: &Repo, _: &str) -> Result<Option<Milestone>> {
        Ok(self.milestone.clone())
    }
}

fn on_origin() -> FakeLookup {
    FakeLookup {
        branch: true,
        ..FakeLookup::default()
    }
}

/// A database with repo `alpha`, whose checkout has a `release` workflow when `with_workflow`.
fn setup(with_workflow: bool) -> (tempfile::TempDir, Connection, Config) {
    let dir = tempfile::tempdir().unwrap();
    if with_workflow {
        let wf = dir.path().join(".conductor/workflows");
        std::fs::create_dir_all(&wf).unwrap();
        std::fs::write(
            wf.join("release.wf"),
            "workflow release {\n  meta {\n    description = \"test\"\n    trigger = \"manual\"\n    \
             targets = [\"worktree\"]\n  }\n  script notes {\n    run = \"true.sh\"\n  }\n}\n",
        )
        .unwrap();
    }
    let conn = create_test_conn();
    insert_test_repo(&conn, "r1", "alpha", dir.path().to_str().unwrap());
    (dir, conn, Config::default())
}

fn rows(conn: &Connection) -> usize {
    list_queued(conn).unwrap().len()
}

fn refusal(result: Result<ReleaseQueued>) -> String {
    match result {
        Err(ConductorError::InvalidInput(message)) => message,
        other => panic!("not refused with exit 27: {other:?}"),
    }
}

#[test]
fn a_release_on_origin_is_queued_waiting_with_its_open_issues() {
    let (_dir, conn, config) = setup(true);
    let lookup = FakeLookup {
        milestone: Some(Milestone {
            closed: false,
            issues: vec![
                MilestoneIssue {
                    number: "41".into(),
                    title: "One".into(),
                    open: true,
                },
                MilestoneIssue {
                    number: "42".into(),
                    title: "Two".into(),
                    open: true,
                },
                MilestoneIssue {
                    number: "40".into(),
                    title: "Done".into(),
                    open: false,
                },
            ],
        }),
        ..on_origin()
    };
    let queued = queue_release(&conn, &config, "alpha", "0.55.0", &lookup, t0()).unwrap();
    assert_eq!(
        queued.text(),
        "Release alpha 0.55.0 is queued: it starts when its milestone is done (2 open issues: \
         #41, #42)."
    );
    assert_eq!(queued.queued.state, QueuedReleaseState::Waiting);
    let stored = find_queued(&conn, "r1", "0.55.0").unwrap().unwrap();
    assert_eq!(stored.state, RowState::Waiting);
    assert_eq!(stored.shown(), Some(queued.queued));
}

#[test]
fn a_release_that_a_queued_item_goes_into_needs_no_branch_on_origin() {
    let (_dir, conn, config) = setup(true);
    insert_item_on_base(&conn, "r1", "7", "release/0.55.0", t0());
    let lookup = FakeLookup::default();
    queue_release(&conn, &config, "alpha", "0.55.0", &lookup, t0()).unwrap();
    assert_eq!(lookup.branch_asked.get(), 0, "origin isn't asked");
    assert_eq!(rows(&conn), 1);
}

#[test]
fn each_refusal_of_queue_add_release_adds_nothing() {
    // A version that can't name a branch.
    let (_dir, conn, config) = setup(true);
    let message = refusal(queue_release(
        &conn,
        &config,
        "alpha",
        "0.55.0;rm",
        &on_origin(),
        t0(),
    ));
    assert!(message.contains("can't name a release"), "{message}");
    assert_eq!(rows(&conn), 0);

    // A repo without a `release` workflow.
    let (_dir, conn, config) = setup(false);
    let message = refusal(queue_release(
        &conn,
        &config,
        "alpha",
        "0.55.0",
        &on_origin(),
        t0(),
    ));
    assert!(message.contains("has no `release` workflow"), "{message}");
    assert_eq!(rows(&conn), 0);

    // One that has shipped.
    let (_dir, conn, config) = setup(true);
    let shipped = FakeLookup {
        shipped: true,
        ..on_origin()
    };
    let message = refusal(queue_release(
        &conn,
        &config,
        "alpha",
        "0.55.0",
        &shipped,
        t0(),
    ));
    assert!(message.contains("has shipped already"), "{message}");
    assert_eq!(rows(&conn), 0);

    // Neither a branch on origin nor a queued item that goes into it.
    let (_dir, conn, config) = setup(true);
    insert_item_on_base(&conn, "r1", "7", "release/0.54.0", t0());
    let message = refusal(queue_release(
        &conn,
        &config,
        "alpha",
        "0.55.0",
        &FakeLookup::default(),
        t0(),
    ));
    assert!(
        message.contains("has no branch release/0.55.0, and no queued item goes into it"),
        "{message}"
    );
    assert_eq!(rows(&conn), 0);

    // One that is queued already: the one row stays as it is.
    let (_dir, conn, config) = setup(true);
    let first = queue_release(&conn, &config, "alpha", "0.55.0", &on_origin(), t0()).unwrap();
    let message = refusal(queue_release(
        &conn,
        &config,
        "alpha",
        "0.55.0",
        &on_origin(),
        t0(),
    ));
    assert!(message.contains("is queued already"), "{message}");
    assert_eq!(rows(&conn), 1);
    let stored = find_queued(&conn, "r1", "0.55.0").unwrap().unwrap();
    assert_eq!(stored.id, first.queued.id);

    // A queued release that shipped (`done`) isn't queued again.
    set_done(&conn, &stored.id, t0()).unwrap();
    let message = refusal(queue_release(
        &conn,
        &config,
        "alpha",
        "0.55.0",
        &on_origin(),
        t0(),
    ));
    assert!(message.contains("has shipped already"), "{message}");
    assert_eq!(rows(&conn), 1);
}

#[test]
fn removing_a_queued_release_deletes_it_and_a_new_add_is_a_new_release() {
    let (_dir, conn, config) = setup(true);
    let first = queue_release(&conn, &config, "alpha", "0.55.0", &on_origin(), t0()).unwrap();
    set_running(&conn, &first.queued.id, "run-1", t0()).unwrap();
    let removed = unqueue_release(&conn, &config, "alpha", "0.55.0").unwrap();
    assert_eq!(removed.running.as_deref(), Some("run-1"));
    assert!(
        removed
            .text()
            .starts_with("Release alpha 0.55.0 is no longer queued."),
        "{}",
        removed.text()
    );
    assert_eq!(rows(&conn), 0);
    match unqueue_release(&conn, &config, "alpha", "0.55.0") {
        Err(ConductorError::InvalidInput(message)) => {
            assert!(message.contains("isn't queued"), "{message}")
        }
        other => panic!("{other:?}"),
    }
    let again = queue_release(&conn, &config, "alpha", "0.55.0", &on_origin(), t0()).unwrap();
    assert_ne!(again.queued.id, first.queued.id);
    assert_eq!(
        unqueue_release(&conn, &config, "alpha", "0.55.0")
            .unwrap()
            .text(),
        "Release alpha 0.55.0 is no longer queued."
    );
}

fn watched(ready: bool, shipped: bool) -> QueueRelease {
    QueueRelease {
        repo: "alpha".into(),
        version: "0.55.0".into(),
        ready,
        shipped,
        ..QueueRelease::default()
    }
}

#[test]
fn a_queued_release_is_due_once_ready_and_its_items_are_merged_or_closed() {
    let (_dir, conn, _config) = setup(true);
    insert_item_on_base(&conn, "r1", "7", "release/0.55.0", t0());
    insert_item_on_base(&conn, "r1", "8", "main", t0());
    let items = crate::queue::store::list_live_items(&conn).unwrap();
    let with = |state: QueueState| -> Vec<QueueItem> {
        items
            .iter()
            .cloned()
            .map(|mut i| {
                if i.base_branch == "release/0.55.0" {
                    i.state = state;
                }
                i
            })
            .collect()
    };
    for state in [
        QueueState::Merged,
        QueueState::Closed,
        QueueState::Cancelled,
    ] {
        assert!(
            start_due(&watched(true, false), &with(state), "r1", "0.55.0"),
            "{state:?}"
        );
    }
    for state in [
        QueueState::Running,
        QueueState::Parked,
        QueueState::HandedOff,
        QueueState::Merging,
    ] {
        assert!(
            !start_due(&watched(true, false), &with(state), "r1", "0.55.0"),
            "{state:?}"
        );
    }
    let merged = with(QueueState::Merged);
    assert!(!start_due(&watched(false, false), &merged, "r1", "0.55.0"));
    assert!(!start_due(&watched(true, true), &merged, "r1", "0.55.0"));
}

#[test]
fn a_queued_release_is_described_in_each_state() {
    let queued = |state| QueuedRelease {
        id: "q".into(),
        added_at: t0().to_rfc3339(),
        state,
    };
    let open = QueueRelease {
        open_issues: vec!["#41 One".into(), "#42 Two".into(), "#43 Three".into()],
        ..watched(false, false)
    };
    assert_eq!(
        describe(&open, &queued(QueuedReleaseState::Waiting), false),
        "queued, starts when #41, #42 and #43 are closed"
    );
    let one = QueueRelease {
        open_issues: vec!["#41 One".into()],
        ..watched(false, false)
    };
    assert_eq!(
        describe(&one, &queued(QueuedReleaseState::Waiting), false),
        "queued, starts when #41 is closed"
    );
    assert_eq!(
        describe(
            &watched(true, false),
            &queued(QueuedReleaseState::Waiting),
            false
        ),
        "queued, starts at the runner's next check"
    );
    let running = queued(QueuedReleaseState::Running {
        run_id: "01MB9G".into(),
    });
    assert_eq!(
        describe(&watched(true, false), &running, true),
        "running (run 01MB9G), waits at its gate for a person"
    );
    let failed = queued(QueuedReleaseState::Failed {
        run_id: None,
        reason: "the worktree chore-release-0.55.0 has uncommitted changes".into(),
    });
    assert_eq!(
        describe(&watched(true, false), &failed, false),
        "failed, the worktree chore-release-0.55.0 has uncommitted changes"
    );
}

// ---------------------------------------------------------------------------------------
// The worktree
// ---------------------------------------------------------------------------------------

const BRANCH: &str = "release/0.55.0";
const NAME: &str = "chore-release-0.55.0";

/// A bare origin with `release/0.55.0`, a worktree cloned from it at the branch's tip
/// (`<root>/wt`), and another clone that pushes to it (`<root>/other`).
fn origin_and_worktree() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let bare = crate::test_helpers::bare_remote_with_commit(root.path(), "origin");
    git_fixture(root.path(), &["clone", "-q", &bare, "wt"]);
    let wt = root.path().join("wt");
    git_fixture(&wt, &["checkout", "-q", "-b", "chore/release-0.55.0"]);
    git_fixture(
        &wt,
        &["push", "-q", "origin", &format!("HEAD:refs/heads/{BRANCH}")],
    );
    git_fixture(root.path(), &["clone", "-q", &bare, "other"]);
    let other = root.path().join("other");
    git_fixture(
        &other,
        &["checkout", "-q", "-b", "next", &format!("origin/{BRANCH}")],
    );
    (root, wt, other)
}

#[test]
fn a_clean_worktree_at_the_tip_is_used_as_it_is() {
    let (_root, wt, _other) = origin_and_worktree();
    let head = git_rev(&wt, "HEAD");
    assert_eq!(
        check_worktree(&wt, NAME, BRANCH).unwrap(),
        WorktreeCheck::AtTip
    );
    assert_eq!(git_rev(&wt, "HEAD"), head);
}

#[test]
fn a_clean_worktree_behind_the_tip_is_fast_forwarded() {
    let (_root, wt, other) = origin_and_worktree();
    git_fixture(&other, &["commit", "-q", "--allow-empty", "-m", "a fix"]);
    git_fixture(
        &other,
        &["push", "-q", "origin", &format!("HEAD:refs/heads/{BRANCH}")],
    );
    let tip = git_rev(&other, "HEAD");
    assert_eq!(
        check_worktree(&wt, NAME, BRANCH).unwrap(),
        WorktreeCheck::FastForwarded
    );
    assert_eq!(git_rev(&wt, "HEAD"), tip);
}

#[test]
fn a_worktree_with_uncommitted_changes_is_refused_and_left_as_it_is() {
    let (_root, wt, other) = origin_and_worktree();
    // Origin moved on too: nothing is fast-forwarded.
    git_fixture(&other, &["commit", "-q", "--allow-empty", "-m", "a fix"]);
    git_fixture(
        &other,
        &["push", "-q", "origin", &format!("HEAD:refs/heads/{BRANCH}")],
    );
    std::fs::write(wt.join("notes.txt"), "mine\n").unwrap();
    let head = git_rev(&wt, "HEAD");
    let WorktreeCheck::Refused(reason) = check_worktree(&wt, NAME, BRANCH).unwrap() else {
        panic!("not refused");
    };
    assert!(reason.contains(NAME), "{reason}");
    assert!(reason.contains(&wt.display().to_string()), "{reason}");
    assert!(reason.contains("uncommitted changes"), "{reason}");
    assert!(reason.contains("notes.txt"), "{reason}");
    assert_eq!(git_rev(&wt, "HEAD"), head);
    assert_eq!(
        std::fs::read_to_string(wt.join("notes.txt")).unwrap(),
        "mine\n"
    );
}

#[test]
fn a_worktree_with_commits_of_its_own_is_refused_and_left_as_it_is() {
    let (_root, wt, _other) = origin_and_worktree();
    git_fixture(
        &wt,
        &["commit", "-q", "--allow-empty", "-m", "my own change"],
    );
    let head = git_rev(&wt, "HEAD");
    let WorktreeCheck::Refused(reason) = check_worktree(&wt, NAME, BRANCH).unwrap() else {
        panic!("not refused");
    };
    assert!(reason.contains(NAME), "{reason}");
    assert!(reason.contains("commits that origin's"), "{reason}");
    assert!(reason.contains("my own change"), "{reason}");
    assert_eq!(git_rev(&wt, "HEAD"), head);
}

#[test]
fn a_running_row_without_a_run_is_an_error_when_read() {
    let (_dir, conn, config) = setup(true);
    let queued = queue_release(&conn, &config, "alpha", "0.55.0", &on_origin(), t0()).unwrap();
    conn.execute(
        "UPDATE queue_releases SET state = 'running', run_id = NULL WHERE id = ?1",
        [&queued.queued.id],
    )
    .unwrap();
    let message = list_queued(&conn).unwrap_err().to_string();
    assert!(message.contains("running but has no run"), "{message}");

    conn.execute(
        "UPDATE queue_releases SET state = 'failed', run_id = NULL, reason = NULL WHERE id = ?1",
        [&queued.queued.id],
    )
    .unwrap();
    let message = find_queued(&conn, "r1", "0.55.0").unwrap_err().to_string();
    assert!(message.contains("failed but has no reason"), "{message}");
}
