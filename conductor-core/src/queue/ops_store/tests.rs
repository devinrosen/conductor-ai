use runkon_ops::RefusalCode;
use runkon_queue::RetryOption;

use super::*;
use crate::queue::ops::{ItemFilter, SettledQueue};
use crate::queue::pause::PAUSE_REASON_MAX_CHARS;
use crate::queue::runkon::item::{CHECK_PHASE, MERGE_PHASE, PREPARE_PHASE};
use crate::queue::runner::runner_status;
use crate::queue::{
    edit_item, insert_item, park_item, seed_runner, AlreadyFixed, CheckState, ParkedFrom,
    QueueItem, QueueState, SignOff,
};
use crate::test_helpers::queue_fixture::check;
use crate::test_helpers::{
    create_test_conn, insert_blocks_edge, insert_test_wf_run, insert_test_wf_step,
    insert_test_worktree,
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

/// Retry `id` as `POST /api/queue/{item_id}/retry` does.
fn retry(conn: Connection, id: &str, option: Option<RetryOption>) -> (Connection, QueueResult<()>) {
    let db = Arc::new(Mutex::new(conn));
    let changed = {
        let stores = crate::queue::ops::changing_stores(&db, false).unwrap();
        let item = stores.queue.get(&id.parse().unwrap()).unwrap().unwrap();
        let mut changed = item.clone();
        let park = item.park.as_ref().unwrap();
        let option = option.unwrap_or_else(|| park.options[0].clone());
        changed.retry(option, Utc::now()).unwrap();
        stores.queue.update(&changed, Utc::now())
    };
    let conn = Arc::into_inner(db).unwrap().into_inner().unwrap();
    let changed = changed.map(|written| assert!(matches!(written, Fenced::Applied(_))));
    (conn, changed)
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

    let (conn, done) = retry(conn, &id, Some(RetryOption::RunPhaseAgain));
    done.unwrap();
    let item = stored(&conn, &id);
    assert_eq!(item.park, None);
    assert_eq!(item.payload.runs.run, None);
    assert_eq!(item.payload.resume_from_step, None);
    assert_eq!(view(&conn, &id).workflow_run_id, None);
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
    let (conn, done) = retry(conn, &id, Some(resume));
    done.unwrap();
    let item = view(&conn, &id);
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

        let (conn, done) = retry(conn, &id, None);
        done.unwrap();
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

    let (conn, done) = retry(conn, &id, None);
    done.unwrap();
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

    let (conn, done) = retry(conn, &id, Some(RetryOption::CloseAsDone));
    done.unwrap();
    let item = view(&conn, &id);
    assert_eq!(item.state, QueueState::Closed);
    assert_eq!(item.already_fixed, Some(found));
}

/// runkon offers the options of the park. Conductor's are those of its own plan.
#[test]
fn a_park_offers_conductors_retries_and_a_sign_off_none() {
    let conn = create_test_conn();
    let id = failed(&conn, ParkedFrom::Run);
    let db = Arc::new(Mutex::new(conn));
    let offered = || {
        let stores = crate::queue::ops::changing_stores(&db, false).unwrap();
        let item = stores.queue.get(&id.parse().unwrap()).unwrap().unwrap();
        item.park.unwrap().options
    };
    assert_eq!(offered(), [RetryOption::RunPhaseAgain]);

    edit_item(&lock(&db), &id, |item| {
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

    let db = Arc::new(Mutex::new(conn));
    let inner = Arc::new(SqliteQueueStore::open_checked(Arc::clone(&db)).unwrap());
    let made = MadeRetry::default();
    let store = OpsStore::new(inner, Arc::clone(&db), false, Arc::clone(&made));
    let mut item = store.get(&id.parse().unwrap()).unwrap().unwrap();
    let resume = RetryOption::ResumeFrom {
        run_id: "run1".into(),
        step: None,
    };
    item.retry(resume, Utc::now()).unwrap();
    assert!(lock(&made).is_none());
    let written = store.update(&item, Utc::now()).unwrap();
    assert!(matches!(written, Fenced::Applied(_)));

    let made = lock(&made).clone().unwrap();
    assert_eq!(made.item.id, id);
    assert_eq!(made.action, RetryAction::Resume);
    assert_eq!(made.resume_from_step.as_deref(), Some("verify"));
    assert_eq!(made.unparked, [waiting.label()]);
    assert_eq!(view(&lock(&db), &behind).state, QueueState::Pending);
}

/// What the runner wrote since the item was read isn't overwritten, and no retry is noted.
#[test]
fn a_write_of_an_item_that_changed_since_is_stale() {
    let conn = create_test_conn();
    let id = failed(&conn, ParkedFrom::Run);
    let db = Arc::new(Mutex::new(conn));
    let inner = Arc::new(SqliteQueueStore::open_checked(Arc::clone(&db)).unwrap());
    let made = MadeRetry::default();
    let store = OpsStore::new(inner, Arc::clone(&db), false, Arc::clone(&made));
    let mut item = store.get(&id.parse().unwrap()).unwrap().unwrap();
    item.retry(RetryOption::RunPhaseAgain, Utc::now()).unwrap();
    edit_item(&lock(&db), &id, |item| item.pr_number = Some(7)).unwrap();

    let written = store.update(&item, Utc::now()).unwrap();
    assert!(matches!(written, Fenced::Stale));
    assert!(lock(&made).is_none());
    let item = view(&lock(&db), &id);
    assert_eq!(item.pr_number, Some(7));
    assert_eq!(item.state, QueueState::Parked);
}

/// The queue of `conn` as the API server changes it. Needs a database file.
fn served(db: &std::path::Path) -> SettledQueue {
    SettledQueue::open(db, crate::config::Config::default(), ItemFilter::Open).unwrap()
}

#[test]
fn a_stop_is_noted_and_a_withdrawn_one_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("conductor.db");
    let conn = crate::test_helpers::open_test_db_file(&db);
    seed_runner(&conn, std::process::id(), "test", Duration::hours(1));
    let ops = served(&db).ops().unwrap();

    assert!(ops.stop_runner(Utc::now()).unwrap().runner_live);
    let status = runner_status(&conn).unwrap();
    assert!(status.queue_stopped_at.is_some());
    assert!(status.stop_requested_at.is_some());

    assert!(ops.cancel_stop(Utc::now()).unwrap().withdrawn);
    let status = runner_status(&conn).unwrap();
    assert_eq!(status.queue_stopped_at, None);
    assert_eq!(status.stop_requested_at, None);
}

#[test]
fn a_pause_over_conductors_limits_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("conductor.db");
    let _conn = crate::test_helpers::open_test_db_file(&db);
    let ops = served(&db).ops().unwrap();
    let now = Utc::now();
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
