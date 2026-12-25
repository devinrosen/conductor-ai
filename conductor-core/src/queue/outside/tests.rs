use std::cell::Cell;

use super::*;
use crate::queue::assignments::Runs;
use crate::queue::runner::request_stop_at;
use crate::queue::test_setters::{
    fill_pool, pool_store, seed_outside_server, seed_runner, stop_seeded_runner, suspend_for_place,
};
use crate::test_helpers::{
    insert_test_repo, insert_test_worktree, open_test_db_file, seed_workflow_run_on_worktree, t0,
};
use crate::workflow::set_run_place;

const POOL: &str = "small";

struct Db {
    _dir: tempfile::TempDir,
    conn: Connection,
    asked: Cell<DateTime<Utc>>,
}

/// A database whose pool `small` has one place, which the run `other` has.
fn db() -> Db {
    let dir = tempfile::tempdir().unwrap();
    let conn = open_test_db_file(&dir.path().join("conductor.db"));
    insert_test_repo(&conn, "r1", "alpha", "/tmp/alpha");
    insert_test_worktree(&conn, "w1", "r1", "feat-test", "/tmp/ws/feat-test");
    fill_pool(&conn, &PoolKey::new(POOL), &Holder::run("other", "review"));
    Db {
        _dir: dir,
        conn,
        asked: Cell::new(t0()),
    }
}

impl Db {
    fn run(&self, status: WorkflowRunStatus, parent: Option<&str>, by: Option<Runs>) -> String {
        let run =
            seed_workflow_run_on_worktree(&self.conn, "w1", "review-pr", status, parent, None);
        if let Some(by) = by {
            set_run_place(&self.conn, &run, by, Some(&PoolKey::new(POOL))).unwrap();
        }
        run
    }

    /// `run` asks for a place and gets in line, a second after the last one.
    fn join(&self, run: &str) {
        self.asked
            .set(self.asked.get() + chrono::Duration::seconds(1));
        let joined = pool_store(&self.conn, &[]).join(
            &PoolKey::new(POOL),
            &Holder::run(run, "review"),
            OUTSIDE_PRIORITY,
            None,
            self.asked.get(),
        );
        assert!(joined.unwrap());
    }

    /// `run` waits in its own process, whose lease ends at `until`.
    fn waits_in_process(&self, run: &str, until: DateTime<Utc>) {
        self.conn
            .execute(
                "UPDATE workflow_runs SET owner_token = 'me', lease_until = ?2 WHERE id = ?1",
                [run, until.to_rfc3339().as_str()],
            )
            .unwrap();
        self.join(run);
    }

    fn line(&self) -> Vec<String> {
        let status = statuses(&self.conn, t0()).unwrap();
        let pool = status.iter().find(|s| s.pool.as_str() == POOL).unwrap();
        let ids = pool.waiters.iter().map(|w| w.holder.id().to_string());
        ids.collect()
    }
}

#[test]
fn only_runs_that_can_still_go_on_stay_in_line() {
    let db = db();
    let now = t0();
    let minute = chrono::Duration::minutes(1);
    let outside = |status| db.run(status, None, Some(Runs::Outside));

    let suspended = outside(WorkflowRunStatus::Running);
    suspend_for_place(&db.conn, &suspended, &PoolKey::new(POOL), "review");
    db.join(&suspended);
    let alive = outside(WorkflowRunStatus::Running);
    db.waits_in_process(&alive, now + minute);
    let killed = outside(WorkflowRunStatus::Running);
    db.waits_in_process(&killed, now - minute);
    let cancelled = outside(WorkflowRunStatus::Cancelled);
    db.join(&cancelled);
    // The queue's runs are its runner's to take out.
    let queued = db.run(WorkflowRunStatus::Cancelled, None, Some(Runs::Queue));
    db.join(&queued);
    assert_eq!(db.line().len(), 5);

    assert!(outside_run_waits_at(&db.conn, now).unwrap());
    assert_eq!(drop_dead_waiters(&db.conn, now).unwrap(), 2);
    assert_eq!(db.line(), [suspended, alive, queued]);
}

#[test]
fn a_child_run_is_outside_the_queue_when_its_root_is() {
    let db = db();
    for (by, expected) in [(Runs::Outside, true), (Runs::Queue, false)] {
        let root = db.run(WorkflowRunStatus::Running, None, Some(by));
        let child = db.run(WorkflowRunStatus::Running, Some(&root), None);
        let holder = Holder::run(&child, "review");
        assert_eq!(is_outside_holder(&db.conn, &holder).unwrap(), expected);
    }
    let from_before = db.run(WorkflowRunStatus::Running, None, None);
    let holder = Holder::run(&from_before, "review");
    assert!(!is_outside_holder(&db.conn, &holder).unwrap());
    let item = Holder::queue_item("i1", "run");
    assert!(!is_outside_holder(&db.conn, &item).unwrap());
}

/// Nothing is started in tests; the answer says whether something would be.
#[test]
fn a_server_is_needed_only_while_a_run_waits_that_nobody_serves() {
    let db = db();
    let needed = || ensure_server_at(&db.conn, None, t0()).unwrap();
    assert!(!needed(), "nobody waits");
    let run = db.run(WorkflowRunStatus::Running, None, Some(Runs::Outside));
    suspend_for_place(&db.conn, &run, &PoolKey::new(POOL), "review");
    assert!(needed(), "also for one that isn't in line");
    assert!(!serves_run_at(&db.conn, &run, t0()).unwrap());

    let me = std::process::id();
    let hour = chrono::Duration::hours(1);
    seed_runner(&db.conn, me, "test", hour);
    assert!(!needed(), "the queue's runner serves it");
    assert!(serves_run_at(&db.conn, &run, t0()).unwrap());
    request_stop_at(&db.conn, t0()).unwrap();
    assert!(needed(), "the queue's runner is about to stop");
    stop_seeded_runner(&db.conn);
    assert!(needed());

    seed_outside_server(&db.conn, me, "test", hour);
    assert!(!needed(), "there is one");
    assert!(serves_run_at(&db.conn, &run, t0()).unwrap());
    seed_outside_server(&db.conn, me, "test", -hour);
    assert!(needed(), "its lease ran out");
}

/// The server does nothing for a run of the queue.
#[test]
fn a_run_of_the_queue_is_served_by_the_queue_only() {
    let db = db();
    let run = db.run(WorkflowRunStatus::Running, None, Some(Runs::Queue));
    suspend_for_place(&db.conn, &run, &PoolKey::new(POOL), "review");
    let hour = chrono::Duration::hours(1);
    seed_outside_server(&db.conn, std::process::id(), "test", hour);
    assert!(!outside_run_waits_at(&db.conn, t0()).unwrap());
    assert!(!serves_run_at(&db.conn, &run, t0()).unwrap());
    seed_runner(&db.conn, std::process::id(), "test", hour);
    assert!(serves_run_at(&db.conn, &run, t0()).unwrap());
}

#[test]
fn the_log_is_beside_the_database() {
    let path = log_path(Path::new("/home/x/.conductor/conductor.db"));
    assert_eq!(path, Path::new("/home/x/.conductor/logs/serve-outside.log"));
}
