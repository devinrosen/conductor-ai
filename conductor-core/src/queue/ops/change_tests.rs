//! Conductor's part of a change, through runkon's host hooks ([`Changes`]): what a retry does to
//! the item in runkon's write, the retries a park offers, the limits of a pause and the notes of a
//! stop.

use chrono::Duration;
use runkon_queue::RetryOption;

use super::*;
use crate::queue::pause::PAUSE_REASON_MAX_CHARS;
use crate::queue::runkon::item::{CHECK_PHASE, MERGE_PHASE, PREPARE_PHASE};
use crate::queue::runner::runner_status_with;
use crate::queue::{
    edit_item, insert_item, park_item, parking, seed_runner, AlreadyFixed, ParkedFrom, SignOff,
};
use crate::test_helpers::queue_fixture::check;
use crate::test_helpers::{
    create_test_conn, insert_blocks_edge, insert_test_wf_run, insert_test_wf_step,
    insert_test_worktree, t0,
};

/// The item of ticket 1, which failed in `from`'s lane.
fn failed(conn: &Connection, from: ParkedFrom) -> String {
    let id = insert_item(conn, "r1", "1");
    park_item(conn, &id, "boom", from, None, None, None).unwrap();
    id
}

fn stored(conn: &Connection, id: &str) -> RunkonItem {
    Stores::on(conn)
        .unwrap()
        .row(conn, id)
        .unwrap()
        .unwrap()
        .item
}

fn view(conn: &Connection, id: &str) -> QueueItem {
    get_item(conn, id).unwrap()
}

/// The queue of `conn` as the API server changes it, at `t0()`.
fn served(conn: Connection) -> SettledQueue {
    SettledQueue::on(conn, Config::default(), ItemFilter::All).at(t0())
}

/// Retry `id` as `POST /api/queue/{item_id}/retry` does, and finish the retry as the route does.
fn retried(conn: Connection, id: &str, option: Option<RetryOption>) -> SettledQueue {
    let queue = served(conn);
    queue.ops().unwrap().retry(id, option, t0()).unwrap();
    queue.finish_retry();
    queue
}

fn phase_name(item: &RunkonItem) -> Option<&str> {
    match &item.phase {
        PhaseState::InPhase { name, .. } => Some(name.as_str()),
        _ => None,
    }
}

#[test]
fn a_start_over_forgets_the_run() {
    let conn = create_test_conn();
    let id = failed(&conn, ParkedFrom::Run);
    insert_test_wf_run(&conn, "run1", "ticket-to-pr", "failed", None);
    edit_item(&conn, &id, |item| {
        item.workflow_run_id = Some("run1".into());
        item.resume_from_step = Some("plan".into());
    })
    .unwrap();

    let queue = retried(conn, &id, Some(RetryOption::RunPhaseAgain));
    let conn = lock(&queue.conn);
    let item = stored(&conn, &id);
    assert_eq!(item.park, None);
    assert_eq!(item.payload.runs.run, None);
    assert_eq!(item.payload.resume_from_step, None);
    assert_eq!(view(&conn, &id).workflow_run_id, None);
}

/// The run a retry resumes keeps its stored copy: a resume never records it again, so without the
/// copy the item would forget it once it leaves the `run` phase (#4664).
#[test]
fn a_resume_keeps_the_runs_copy() {
    let conn = create_test_conn();
    let id = failed(&conn, ParkedFrom::Run);
    insert_test_worktree(&conn, "w1", "r1", "one", "/tmp/one");
    insert_test_wf_run(&conn, "run1", "ticket-to-pr", "failed", None);
    let at = "2026-01-01T00:00:01Z";
    insert_test_wf_step(
        &conn,
        "s1",
        "run1",
        "verify",
        "actor",
        "failed",
        0,
        at,
        None,
        Some("boom"),
    );
    edit_item(&conn, &id, |item| {
        item.workflow_run_id = Some("run1".into());
        item.worktree_id = Some("w1".into());
    })
    .unwrap();

    let resume = RetryOption::ResumeFrom {
        run_id: "run1".into(),
        step: Some("verify".into()),
    };
    let queue = retried(conn, &id, Some(resume));
    let conn = lock(&queue.conn);
    assert_eq!(stored(&conn, &id).payload.runs.run.as_deref(), Some("run1"));
    assert_eq!(view(&conn, &id).workflow_run_id.as_deref(), Some("run1"));
}

#[test]
fn a_resume_without_a_step_takes_the_failed_one() {
    let conn = create_test_conn();
    let id = failed(&conn, ParkedFrom::Run);
    insert_test_worktree(&conn, "w1", "r1", "one", "/tmp/one");
    insert_test_wf_run(&conn, "run1", "ticket-to-pr", "failed", None);
    let at = "2026-01-01T00:00:01Z";
    insert_test_wf_step(
        &conn,
        "s1",
        "run1",
        "verify",
        "actor",
        "failed",
        0,
        at,
        None,
        Some("boom"),
    );
    edit_item(&conn, &id, |item| {
        item.workflow_run_id = Some("run1".into());
        item.worktree_id = Some("w1".into());
    })
    .unwrap();

    let resume = RetryOption::ResumeFrom {
        run_id: "run1".into(),
        step: None,
    };
    let queue = retried(conn, &id, Some(resume));
    let item = view(&lock(&queue.conn), &id);
    assert_eq!(item.state, QueueState::Ready);
    assert_eq!(item.workflow_run_id.as_deref(), Some("run1"));
    assert_eq!(item.resume_from_step.as_deref(), Some("verify"));
}

/// A merge retry goes back to the first phase of the merge that the item has.
#[test]
fn a_merge_retry_prepares_again_only_an_item_that_prepares() {
    for prepares in [true, false] {
        let conn = create_test_conn();
        let id = failed(&conn, ParkedFrom::Merge);
        edit_item(&conn, &id, |item| {
            item.prepare_run_id = prepares.then(|| "prepare1".to_string());
            item.merge_run_id = Some("merge1".into());
        })
        .unwrap();

        let queue = retried(conn, &id, None);
        let conn = lock(&queue.conn);
        let item = stored(&conn, &id);
        let phase = if prepares { PREPARE_PHASE } else { MERGE_PHASE };
        assert_eq!(phase_name(&item), Some(phase), "{prepares}");
        assert_eq!(item.payload.runs.merge, None, "{prepares}");
        assert_eq!(item.payload.base_to_prepare, prepares);
        assert_eq!(item.payload.fix_from_note, None, "{prepares}");
        assert_eq!(view(&conn, &id).state, QueueState::Approved, "{prepares}");
    }
}

#[test]
fn a_not_ready_ticket_is_checked_again() {
    let conn = create_test_conn();
    let id = failed(&conn, ParkedFrom::Run);
    edit_item(&conn, &id, |item| {
        item.check = Some(check(CheckState::Held))
    })
    .unwrap();

    let queue = retried(conn, &id, None);
    let conn = lock(&queue.conn);
    assert_eq!(stored(&conn, &id).park, None);
    let item = view(&conn, &id);
    assert_eq!(item.state, QueueState::Pending);
    assert_eq!(item.check_state(), Some(CheckState::Due));
    assert!(phase_name(&stored(&conn, &id)).is_none_or(|p| p == CHECK_PHASE));
}

#[test]
fn a_close_keeps_the_record_of_the_fix() {
    let conn = create_test_conn();
    let id = insert_item(&conn, "r1", "1");
    let found = AlreadyFixed {
        run_id: "run1".into(),
        base: "main".into(),
        fixed_by: None,
        comment_url: None,
    };
    let run = ParkedFrom::Run;
    park_item(&conn, &id, "fixed", run, None, None, Some(&found)).unwrap();

    // The API server closes through a route of its own; a command was checked already.
    let item = view(&conn, &id);
    let ops = command(&conn, Some(&item), Some(RetryAction::CloseAsFixed)).unwrap();
    ops.retry(&id, Some(RetryOption::CloseAsDone), t0())
        .unwrap();
    drop(ops);
    let item = view(&conn, &id);
    assert_eq!(item.state, QueueState::Closed);
    assert_eq!(item.already_fixed, Some(found));
}

/// runkon offers the options of the park. Conductor's are those of its own plan.
#[test]
fn a_park_offers_conductors_retries_and_a_sign_off_none() {
    let conn = create_test_conn();
    let id = failed(&conn, ParkedFrom::Run);
    let queue = served(conn);
    let offered = || {
        let item = queue.ops().unwrap().get(&id, t0()).unwrap();
        item.park.unwrap().options
    };
    assert_eq!(offered(), [RetryOption::RunPhaseAgain]);

    edit_item(&lock(&queue.conn), &id, |item| {
        item.parked_from = Some(ParkedFrom::Merge);
        item.sign_off = Some(SignOff::Needed);
    })
    .unwrap();
    assert!(offered().is_empty());
}

/// The answer needs what the written item doesn't show: the action, the step that was worked out,
/// and the items that the retry released.
#[test]
fn a_retry_notes_what_it_did() {
    let conn = create_test_conn();
    let id = failed(&conn, ParkedFrom::Run);
    insert_test_worktree(&conn, "w1", "r1", "one", "/tmp/one");
    insert_test_wf_run(&conn, "run1", "ticket-to-pr", "failed", None);
    let (step, run, at) = ("s1", "run1", "2026-01-01T00:00:01Z");
    let why = Some("boom");
    insert_test_wf_step(
        &conn, step, run, "verify", "actor", "failed", 0, at, None, why,
    );
    edit_item(&conn, &id, |item| {
        item.workflow_run_id = Some("run1".into());
        item.worktree_id = Some("w1".into());
    })
    .unwrap();
    let behind = insert_item(&conn, "r1", "2");
    let ticket = |id: &str| view(&conn, id).ticket_id;
    insert_blocks_edge(&conn, &ticket(&id), &ticket(&behind));
    parking::reconcile_parked(&conn).unwrap();
    let waiting = view(&conn, &behind);
    assert_eq!(waiting.parked_on.as_deref(), Some(id.as_str()));

    let queue = served(conn);
    assert!(!queue.has_retried());
    let resume = RetryOption::ResumeFrom {
        run_id: "run1".into(),
        step: None,
    };
    queue.ops().unwrap().retry(&id, Some(resume), t0()).unwrap();
    queue.finish_retry();

    let made = queue.changes.made().unwrap();
    assert_eq!(made.action, RetryAction::Resume);
    let outcome = made.outcome.unwrap();
    assert_eq!(outcome.item.id, id);
    assert_eq!(outcome.action, RetryAction::Resume);
    assert_eq!(outcome.resume_from_step.as_deref(), Some("verify"));
    assert_eq!(outcome.unparked, [waiting.label()]);
    assert_eq!(view(&lock(&queue.conn), &behind).state, QueueState::Pending);
}

/// What the runner wrote since the item was read isn't overwritten: the retry is made on the item
/// as it is now.
#[test]
fn a_retry_reads_the_item_as_it_is_now() {
    let conn = create_test_conn();
    let id = failed(&conn, ParkedFrom::Run);
    let queue = served(conn);
    let ops = queue.ops().unwrap();
    let before = ops.get(&id, t0()).unwrap();
    edit_item(&lock(&queue.conn), &id, |item| item.pr_number = Some(7)).unwrap();

    let changed = ops.retry(&id, None, t0()).unwrap();
    assert!(changed.item.updated_at >= before.updated_at);
    let item = view(&lock(&queue.conn), &id);
    assert_eq!(item.pr_number, Some(7));
    assert_eq!(item.state, QueueState::Pending);
}

/// A database file, with what conductor needs.
fn file_db() -> (tempfile::TempDir, std::path::PathBuf, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("conductor.db");
    let conn = crate::test_helpers::open_test_db_file(&db);
    (dir, db, conn)
}

fn served_file(db: &std::path::Path) -> SettledQueue {
    SettledQueue::open(db, Config::default(), ItemFilter::Open)
        .unwrap()
        .at(t0())
}

#[test]
fn a_stop_is_noted_and_a_withdrawn_one_forgotten() {
    let (_dir, db, conn) = file_db();
    seed_runner(&conn, std::process::id(), "test", Duration::hours(1));
    let ops = served_file(&db).ops().unwrap();

    assert!(ops.stop_runner(t0()).unwrap().runner_live);
    let status = runner_status_with(&conn, t0(), &crate::process_utils::pid_is_alive).unwrap();
    assert!(status.queue_stopped_at.is_some());
    assert!(status.stop_requested_at.is_some());

    assert!(ops.cancel_stop(t0()).unwrap().withdrawn);
    let status = runner_status_with(&conn, t0(), &crate::process_utils::pid_is_alive).unwrap();
    assert_eq!(status.queue_stopped_at, None);
    assert_eq!(status.stop_requested_at, None);
}

#[test]
fn a_pause_over_conductors_limits_is_refused() {
    let (_dir, db, _conn) = file_db();
    let ops = served_file(&db).ops().unwrap();
    let now = t0();
    let pause = |reason: String, days: i64| {
        let request = runkon_ops::PauseRequest {
            reason,
            until: Some(now + Duration::days(days)),
            allow: runkon_queue::PauseAllow::StartedRuns,
        };
        ops.pause(&request, now)
    };
    for (reason, days, why) in [
        ("x".repeat(PAUSE_REASON_MAX_CHARS + 1), 1, "200 characters"),
        ("release".to_string(), 31, "30 days"),
    ] {
        let error = pause(reason, days).unwrap_err();
        let refusal = error.refusal().unwrap();
        assert_eq!(refusal.code, RefusalCode::InvalidPause);
        assert!(refusal.message.contains(why), "{refusal}");
    }
    pause("release".to_string(), 30).unwrap();
}
