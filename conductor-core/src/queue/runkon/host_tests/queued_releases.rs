//! A queued release (`queue add --release`, #4454): the runner starts its `release` run once its
//! milestone is done, follows the run, and, for a release of conductor itself, holds the queue
//! from the approval of its gate until a runner of that version starts.

use super::*;
use crate::queue::release_queue::{
    find_queued, queue_release, unqueue_release, QueuedReleaseState, ReleaseLookup, RowState,
};
use crate::queue::release_wait::{MilestoneIssue, QueueRelease};
use crate::queue::runner::runner_status_with;
use crate::queue::test_setters::{approve_gate_step, reject_gate_step};
use crate::queue::{pause_queue, read_pause_at, resume_queue, Caller, PauseRequest};
use crate::waits::{PersonRequestKind, Subject};

const VERSION: &str = "0.55.0";
const BRANCH: &str = "release/0.55.0";
const CONDUCTOR_REMOTE: &str = "https://github.com/devinrosen/conductor-ai.git";

/// Origin has every release branch, and nothing has shipped.
struct OnOrigin;

impl ReleaseLookup for OnOrigin {
    fn shipped(&self, _: &Repo, _: &str) -> Result<bool> {
        Ok(false)
    }
    fn branch_on_origin(&self, _: &Repo, _: &str) -> Result<bool> {
        Ok(true)
    }
    fn milestone(&self, _: &Repo, _: &str) -> Result<Option<Milestone>> {
        Ok(None)
    }
}

fn issue(number: &str, open: bool) -> MilestoneIssue {
    MilestoneIssue {
        number: number.into(),
        title: format!("issue {number}"),
        open,
    }
}

impl Fixture {
    /// `conductor queue add alpha --release <version>`, with a `release` workflow in alpha's
    /// checkout.
    fn queue_release(&self, version: &str) {
        let wf = self
            .alpha_dir
            .path()
            .join(".conductor/workflows/release.wf");
        std::fs::write(
            wf,
            "workflow release {\n  meta {\n    description = \"test\"\n    trigger = \"manual\"\n    \
             targets = [\"worktree\"]\n  }\n  script notes {\n    run = \"true.sh\"\n  }\n}\n",
        )
        .unwrap();
        queue_release(
            &self.conn,
            &self.config,
            "alpha",
            version,
            &OnOrigin,
            self.now.get(),
        )
        .unwrap();
    }

    /// `conductor queue remove alpha --release <version>`.
    fn unqueue_release(&self, version: &str) {
        unqueue_release(&self.conn, &self.config, "alpha", version).unwrap();
    }

    /// The queued releases started, with their runs.
    fn release_starts(&self) -> Vec<(String, String)> {
        self.fake().release_starts.clone()
    }

    /// The run of the one queued release started.
    fn release_run(&self) -> String {
        let starts = self.release_starts();
        assert_eq!(starts.len(), 1, "{starts:?}");
        starts[0].1.clone()
    }

    fn queued_state(&self, version: &str) -> Option<QueuedReleaseState> {
        self.release(version).queued.map(|q| q.state)
    }

    fn row_state(&self, version: &str) -> RowState {
        find_queued(&self.conn, "r1", version)
            .unwrap()
            .unwrap()
            .state
    }

    /// The `queued` of release `version` in `queue status --json`'s `runner.releases`.
    fn queued_json(&self, version: &str) -> serde_json::Value {
        let status = runner_status_with(&self.conn, self.now.get(), &|_| true).unwrap();
        let json = serde_json::to_value(&status).unwrap();
        json["releases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["version"] == version)
            .unwrap_or_else(|| panic!("release {version} isn't in {json}"))["queued"]
            .clone()
    }

    /// Alpha is conductor's own repo.
    fn alpha_is_conductor(&self) {
        self.conn
            .execute(
                "UPDATE repos SET remote_url = ?1 WHERE id = 'r1'",
                [CONDUCTOR_REMOTE],
            )
            .unwrap();
    }

    /// The runner is conductor `build`.
    fn runner_build(&self, build: &str) {
        self.driver.borrow_mut().set_build(build);
    }

    /// A `release` run of alpha's `version` that a person started by hand, running, at its gate.
    fn release_by_hand(&self, version: &str) -> String {
        let worktree = format!("w-by-hand-{version}");
        insert_test_worktree(
            &self.conn,
            &worktree,
            "r1",
            &format!("chore-release-{version}"),
            "/tmp/queue-host-test/by-hand",
        );
        let run = seed_workflow_run_on_worktree(
            &self.conn,
            &worktree,
            "release",
            WorkflowRunStatus::Running,
            None,
            None,
        );
        let inputs = HashMap::from([("version".to_string(), version.to_string())]);
        crate::workflow::set_workflow_run_inputs(&self.conn, &run, &inputs).unwrap();
        set_started_at(&self.conn, &run, self.now.get());
        self.open_gate(&run);
        run
    }

    /// A person approves the gate of the release run `run`, as `conductor gate-approve` does, and
    /// it goes on.
    fn approve_release(&self, run: &str) {
        self.answers(run, true);
        approve_gate_step(&self.conn, &format!("{run}-gate"), self.now.get());
        self.set_run_status(run, "running");
    }

    /// A person rejects the gate of `run` with `feedback`, and the run fails there, as runkon
    /// records it.
    fn reject_release(&self, run: &str, feedback: &str) {
        reject_gate_step(&self.conn, &format!("{run}-gate"), feedback, self.now.get());
        // Its engine ends it: it waits for nothing any more.
        self.set_run_status(run, "failed");
        self.end_run(run, "failed", "gate rejected", 0);
    }

    fn read_pause(&self) -> Option<crate::queue::QueuePause> {
        read_pause_at(&self.conn, self.now.get()).unwrap()
    }

    /// The requests of needs-you about run `run`, by kind.
    fn needs_you_of(&self, run: &str) -> Vec<PersonRequestKind> {
        crate::needs_you::needs_you_at(&self.conn, &self.config, self.now.get(), &|_| true)
            .unwrap()
            .requests
            .into_iter()
            .filter(|e| matches!(&e.request.subject, Subject::Run { id } if id == run))
            .map(|e| e.request.kind)
            .collect()
    }
}

/// A queued release of alpha whose milestone has no open issue and no item goes into it: due at
/// the first watch.
fn due_release() -> Fixture {
    let f = Fixture::new(0);
    f.set_milestone(VERSION, vec![issue("40", false)]);
    f.queue_release(VERSION);
    f
}

// ---------------------------------------------------------------------------------------
// Starting it
// ---------------------------------------------------------------------------------------

#[test]
fn a_queued_release_starts_only_once_its_items_merged_and_its_milestone_has_no_open_issue() {
    let f = Fixture::new(0);
    f.add("alpha", "7", BRANCH, None);
    f.set_milestone(VERSION, vec![issue("7", true), issue("8", true)]);
    f.queue_release(VERSION);
    f.settle();
    assert!(f.release_starts().is_empty());
    assert_eq!(f.queued_state(VERSION), Some(QueuedReleaseState::Waiting));

    // Its milestone's issues closed, but its item hasn't merged.
    f.set_milestone(VERSION, vec![issue("7", false), issue("8", false)]);
    f.watch_again();
    assert!(f.release_starts().is_empty(), "alpha#7 hasn't merged");

    // The item merged, but an issue is open again.
    f.merged_now(7);
    f.set_milestone(VERSION, vec![issue("7", false), issue("8", true)]);
    f.watch_again();
    assert!(f.release_starts().is_empty(), "#8 is open");

    f.set_milestone(VERSION, vec![issue("7", false), issue("8", false)]);
    f.watch_again();
    let run = f.release_run();
    assert_eq!(f.release_starts()[0].0, VERSION);
    assert_eq!(
        f.queued_state(VERSION),
        Some(QueuedReleaseState::Running { run_id: run })
    );
    // It starts once.
    f.watch_again();
    assert_eq!(f.release_starts().len(), 1);
}

#[test]
fn a_queued_release_starts_while_items_of_other_repos_and_bases_run() {
    let f = Fixture::with_slots(2, 1);
    f.add_beta();
    f.set_milestone(VERSION, vec![issue("40", false)]);
    f.queue_release(VERSION);
    f.settle();
    f.release_run();
    assert_eq!(f.state(1), QueueState::Running, "alpha#1 on main goes on");
    assert_eq!(f.item_of("beta#1").state, QueueState::Running);
}

#[test]
fn a_queued_release_doesnt_start_while_the_queue_is_paused() {
    let f = due_release();
    pause_queue(&f.conn, &PauseRequest::default(), f.now.get()).unwrap();
    f.settle();
    f.watch_again();
    assert!(f.release_starts().is_empty());
    resume_queue(&f.conn, f.now.get()).unwrap();
    f.settle();
    f.release_run();
}

#[test]
fn a_release_whose_worktree_cant_be_used_fails_with_the_reason_that_names_it() {
    let f = Fixture::new(0);
    let reason =
        "the worktree chore-release-0.55.0 (/tmp/wt) has uncommitted changes: ?? notes.txt";
    f.fake().release_refusal = Some(reason.into());
    f.set_milestone(VERSION, vec![]);
    f.queue_release(VERSION);
    f.settle();
    f.watch_again();
    assert!(f.release_starts().is_empty());
    assert_eq!(f.fake().release_refusals, 1, "not tried again");
    assert_eq!(
        f.queued_state(VERSION),
        Some(QueuedReleaseState::Failed {
            run_id: None,
            reason: reason.into(),
        })
    );
}

// ---------------------------------------------------------------------------------------
// Following its run
// ---------------------------------------------------------------------------------------

#[test]
fn a_failed_release_is_in_needs_you_once_and_a_resumed_run_is_followed_to_its_end() {
    let f = due_release();
    f.settle();
    let run = f.release_run();
    f.fail_step(
        &run,
        "check-release-ready",
        "release/0.55.0 has unmerged items",
        0,
    );
    f.poll();
    let Some(QueuedReleaseState::Failed {
        run_id: Some(failed_run),
        reason,
    }) = f.queued_state(VERSION)
    else {
        panic!("{:?}", f.queued_state(VERSION));
    };
    assert_eq!(failed_run, run);
    assert!(!reason.is_empty());
    // Listed once, as the failed run of #4637: no request kind of its own.
    assert_eq!(f.needs_you_of(&run), [PersonRequestKind::Failed]);

    // A person resumes it.
    f.set_run_status(&run, "running");
    f.poll();
    assert_eq!(
        f.queued_state(VERSION),
        Some(QueuedReleaseState::Running {
            run_id: run.clone()
        })
    );
    assert!(f.needs_you_of(&run).is_empty());

    // It completes, and the release watch finds it shipped.
    f.set_run_status(&run, "completed");
    f.poll();
    assert!(matches!(
        f.queued_state(VERSION),
        Some(QueuedReleaseState::Running { .. })
    ));
    f.ship(VERSION);
    f.watch_again();
    assert_eq!(f.row_state(VERSION), RowState::Done);
    assert_eq!(
        f.queued_state(VERSION),
        None,
        "a shipped release isn't queued"
    );
    assert_eq!(f.release_starts().len(), 1);
}

#[test]
fn a_release_rejected_at_its_gate_is_failed_and_not_in_needs_you() {
    let f = due_release();
    f.settle();
    let run = f.release_run();
    f.open_gate(&run);
    f.reject_release(&run, "the notes miss #41");
    f.poll();
    assert_eq!(
        f.queued_state(VERSION),
        Some(QueuedReleaseState::Failed {
            run_id: Some(run.clone()),
            reason: "rejected at the gate: the notes miss #41".into(),
        })
    );
    assert!(f.needs_you_of(&run).is_empty(), "a person just answered it");
}

#[test]
fn removing_a_failed_release_and_adding_it_again_starts_a_new_run() {
    let f = due_release();
    f.settle();
    let first = f.release_run();
    f.fail_step(&first, "merge", "boom", 0);
    f.poll();
    assert!(
        matches!(f.row_state(VERSION), RowState::Failed { .. }),
        "{:?}",
        f.row_state(VERSION)
    );

    f.unqueue_release(VERSION);
    f.queue_release(VERSION);
    f.watch_again();
    let starts = f.release_starts();
    assert_eq!(starts.len(), 2, "{starts:?}");
    assert_ne!(starts[1].1, first);
    assert_eq!(
        f.queued_state(VERSION),
        Some(QueuedReleaseState::Running {
            run_id: starts[1].1.clone()
        })
    );
}

#[test]
fn its_gate_is_in_needs_you_and_an_agents_answer_is_refused_in_every_watch_mode() {
    let f = due_release();
    f.settle();
    let run = f.release_run();
    f.set_run_status(&run, "waiting");
    f.open_gate(&run);
    assert_eq!(f.needs_you_of(&run), [PersonRequestKind::Release]);

    // With the repo's policy allowing agents what `night` allows, in every mode.
    crate::test_helpers::let_agents_act(&f.conn, "r1", f.alpha_dir.path());
    let step = format!("{run}-gate");
    for mode in crate::queue::watch::WatchModes::default().names() {
        crate::test_helpers::set_watch_mode(&f.conn, &mode);
        let answered = crate::queue::answer_gate(
            &f.conn,
            &run,
            Some(&step),
            "agent",
            GateAnswer::Approve {
                feedback: None,
                selections: None,
            },
            Caller::agent(&f.config),
        );
        assert!(
            matches!(answered, Err(ConductorError::QueueAgentRefused(_))),
            "{mode}: {answered:?}"
        );
    }
    assert_eq!(f.needs_you_of(&run), [PersonRequestKind::Release]);
}

#[test]
fn once_a_queued_release_shipped_the_items_after_it_start() {
    let f = due_release();
    f.add_after_release(2, "release/0.56.0", VERSION);
    f.settle();
    let run = f.release_run();
    assert!(!f.has_run("alpha#2"));
    f.set_run_status(&run, "completed");
    f.ship(VERSION);
    f.watch_again();
    assert_eq!(f.row_state(VERSION), RowState::Done);
    assert!(f.has_run("alpha#2"));
}

// ---------------------------------------------------------------------------------------
// How it is shown
// ---------------------------------------------------------------------------------------

#[test]
fn queue_status_json_has_each_form_of_queued_and_null_for_a_release_that_isnt_queued() {
    let f = Fixture::new(0);
    // Release 0.54.0 is watched for an item that waits for it, and isn't queued.
    f.add_after_release(1, "main", "0.54.0");
    f.set_milestone(VERSION, vec![issue("41", true)]);
    f.queue_release(VERSION);
    f.settle();
    let waiting = f.queued_json(VERSION);
    assert_eq!(waiting["state"], serde_json::json!({ "kind": "waiting" }));
    let row = find_queued(&f.conn, "r1", VERSION).unwrap().unwrap();
    assert_eq!(waiting["id"], row.id);
    assert_eq!(waiting["added_at"], row.added_at);
    assert_eq!(f.queued_json("0.54.0"), serde_json::Value::Null);

    f.set_milestone(VERSION, vec![issue("41", false)]);
    f.watch_again();
    let run = f.release_run();
    assert_eq!(
        f.queued_json(VERSION)["state"],
        serde_json::json!({ "kind": "running", "run_id": run })
    );

    f.open_gate(&run);
    f.reject_release(&run, "the notes miss #41");
    f.poll();
    assert_eq!(
        f.queued_json(VERSION)["state"],
        serde_json::json!({
            "kind": "failed",
            "run_id": run,
            "reason": "rejected at the gate: the notes miss #41",
        })
    );
}

#[test]
fn a_queued_release_the_runner_hasnt_checked_yet_is_shown_too() {
    let f = Fixture::new(0);
    f.queue_release(VERSION);
    let release: QueueRelease = f.release(VERSION);
    assert_eq!(release.state, crate::queue::runner::NOT_CHECKED_YET);
    assert_eq!(
        release.queued.map(|q| q.state),
        Some(QueuedReleaseState::Waiting)
    );
}

// ---------------------------------------------------------------------------------------
// The install pause of a release of conductor itself
// ---------------------------------------------------------------------------------------

/// Alpha is conductor, the runner 0.54.0; alpha#1 runs, alpha#2 and beta#1 wait for a place.
fn conductor_queue() -> Fixture {
    let f = Fixture::with_slots(1, 2);
    f.add_beta();
    f.alpha_is_conductor();
    f.runner_build("0.54.0");
    f.settle();
    assert_eq!(f.state(1), QueueState::Running);
    f
}

fn assert_install_pause(f: &Fixture, version: &str) {
    let pause = f.read_pause().expect("the queue is paused");
    assert_eq!(pause.until_conductor.as_deref(), Some(version));
    assert_eq!(pause.until, None);
    assert!(pause.let_merges_finish);
    assert_eq!(
        pause.reason.as_deref(),
        Some(format!("installing conductor {version}").as_str())
    );
}

#[test]
fn the_approval_of_conductors_release_pauses_the_queue_until_a_runner_of_that_version() {
    let mut f = conductor_queue();
    let run = f.release_by_hand(VERSION);
    f.poll();
    assert_eq!(
        f.read_pause(),
        None,
        "nothing is paused before the approval"
    );
    f.approve_release(&run);
    f.poll();
    assert_install_pause(&f, VERSION);

    // What runs finishes, and an approved item merges; nothing new starts, in any repo.
    f.to_merging(1);
    f.finish_merge(1);
    f.settle();
    assert_eq!(f.state(2), QueueState::Ready, "held, not started");
    assert_eq!(f.item_of("beta#1").state, QueueState::Ready);
    assert_eq!(f.runs(), 1);

    // An older runner keeps the pause.
    f.restart();
    f.runner_build("0.54.9");
    f.settle();
    assert_install_pause(&f, VERSION);
    assert_eq!(f.runs(), 1);

    // A runner of that version ends it.
    f.restart();
    f.runner_build(VERSION);
    f.settle();
    assert_eq!(f.read_pause(), None);
    assert!(f.runs() > 1, "the queue goes on");
    // And doesn't pause again for the same approval.
    f.settle();
    assert_eq!(f.read_pause(), None);
}

#[test]
fn no_pause_has_both_until_and_until_conductor() {
    let f = conductor_queue();
    let run = f.release_by_hand(VERSION);
    f.approve_release(&run);
    f.poll();
    assert_install_pause(&f, VERSION);
    // A person's pause for a while replaces it, and ends by itself only.
    let pause = pause_queue(
        &f.conn,
        &PauseRequest {
            for_: Some("2h".into()),
            ..PauseRequest::default()
        },
        f.now.get(),
    )
    .unwrap();
    assert!(pause.until.is_some());
    assert_eq!(pause.until_conductor, None);
    let read = f.read_pause().unwrap();
    assert!(
        read.until.is_some() && read.until_conductor.is_none(),
        "{read:?}"
    );
    f.settle();
    let read = f.read_pause().unwrap();
    assert!(
        read.until.is_some() && read.until_conductor.is_none(),
        "{read:?}"
    );
}

#[test]
fn a_persons_pause_from_before_is_neither_replaced_nor_ended() {
    let mut f = conductor_queue();
    pause_queue(
        &f.conn,
        &PauseRequest {
            reason: Some("a person's pause".into()),
            ..PauseRequest::default()
        },
        f.now.get(),
    )
    .unwrap();
    let before = f.read_pause().unwrap();
    let run = f.release_by_hand(VERSION);
    f.approve_release(&run);
    f.settle();
    assert_eq!(f.read_pause(), Some(before.clone()), "not replaced");

    f.restart();
    f.runner_build(VERSION);
    f.settle();
    assert_eq!(f.read_pause(), Some(before), "not ended by the install");
}

#[test]
fn a_release_of_another_repo_pauses_nothing() {
    let f = Fixture::with_slots(1, 2);
    f.runner_build("0.54.0");
    f.settle();
    let run = f.release_by_hand(VERSION);
    f.approve_release(&run);
    f.settle();
    assert_eq!(f.read_pause(), None);
}

#[test]
fn a_release_that_fails_after_its_approval_ends_the_install_pause() {
    let f = conductor_queue();
    let run = f.release_by_hand(VERSION);
    f.approve_release(&run);
    f.poll();
    assert_install_pause(&f, VERSION);
    f.fail_step(&run, "merge", "the merge failed", 0);
    f.poll();
    assert_eq!(f.read_pause(), None);
}

#[test]
fn queue_resume_ends_the_install_pause_and_it_doesnt_come_back() {
    let f = conductor_queue();
    let run = f.release_by_hand(VERSION);
    f.approve_release(&run);
    f.poll();
    assert_install_pause(&f, VERSION);
    resume_queue(&f.conn, f.now.get()).unwrap();
    f.settle();
    assert_eq!(f.read_pause(), None);
}

#[test]
fn for_conductor_the_items_after_its_release_start_only_after_the_install_pause() {
    let mut f = Fixture::new(0);
    f.alpha_is_conductor();
    f.runner_build("0.54.0");
    f.set_milestone(VERSION, vec![]);
    f.queue_release(VERSION);
    f.add_after_release(2, "release/0.56.0", VERSION);
    f.settle();
    let run = f.release_run();
    f.open_gate(&run);
    f.approve_release(&run);
    f.poll();
    assert_install_pause(&f, VERSION);

    f.set_run_status(&run, "completed");
    f.ship(VERSION);
    f.watch_again();
    assert_eq!(f.row_state(VERSION), RowState::Done);
    assert!(
        !f.has_run("alpha#2"),
        "the queue is paused until the install"
    );

    f.restart();
    f.runner_build(VERSION);
    f.settle();
    assert_eq!(f.read_pause(), None);
    assert!(f.has_run("alpha#2"));
}

#[test]
fn a_release_start_slower_than_the_poll_is_applied_in_a_later_poll_and_not_started_twice() {
    let f = due_release();
    // Origin doesn't answer: the start holds at its gate past the poll's grace.
    f.launcher.set_start_gate(true);
    f.poll();
    assert_eq!(f.fake().release_start_calls, 1);
    assert!(f.release_starts().is_empty());
    assert_eq!(f.queued_state(VERSION), Some(QueuedReleaseState::Waiting));

    // Later polls start no second one, and the row stays waiting.
    for _ in 0..3 {
        f.advance(120);
        f.poll();
    }
    assert_eq!(f.fake().release_start_calls, 1, "started twice");
    assert_eq!(f.queued_state(VERSION), Some(QueuedReleaseState::Waiting));

    // It answers: the result is applied at the next poll.
    f.launcher.set_start_gate(false);
    f.wait_for_cleanup();
    f.poll();
    let run = f.release_run();
    assert_eq!(
        f.queued_state(VERSION),
        Some(QueuedReleaseState::Running { run_id: run })
    );
    assert_eq!(f.fake().release_start_calls, 1);
}
