//! The store every workflow engine runs on: runkon's SQLite store, with conductor's own gate
//! answers and the records of a run's waits and figures.
//!
//! [`ConductorPersistence`] implements runkon's five store traits ([`RunStore`], [`StepStore`],
//! [`FanOutStore`], [`LeaseStore`] and [`GateDecisionStore`]), so it is a
//! `WorkflowPersistence`, plus [`SchemaStore`] for runkon's store conformance suite. It adds to
//! the SQLite store, to which everything else is delegated:
//!
//! - Gate answers go through conductor's first-answer-wins functions, and a refused answer is
//!   `GateAnswer::NotWaiting`.
//! - A run that waits for a pool place gets an open `slot` wait, so its working time leaves the
//!   wait out. It ends when the run goes on, or when it is resumed (`mark_run_resuming`).
//! - A run the engine ends gets its cost and working time.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use runkon_flow::engine_error::EngineError;
use runkon_flow::traits::persistence::{
    FanOutItemRow, FanOutItemStatus, FanOutItemUpdate, FanOutStore, GateAnswer, GateApprovalState,
    GateDecisionStore, LeaseStore, NewRun, NewStep, RunStatusWrite, RunStore, StepStore,
    StepUpdate,
};
use runkon_flow::traits::schema::{SchemaStore, SchemaVersions};
use runkon_flow::types::{WaitingOn, WorkflowRun, WorkflowRunStep};
use rusqlite::{Connection, OptionalExtension};

use super::persistence_sqlite::SqliteWorkflowPersistence;
use super::run_figures::{self, WaitKind};
use super::{WorkflowRunStatus, WorkflowStepStatus};

type Result<T> = std::result::Result<T, EngineError>;

/// [`SqliteWorkflowPersistence`] with conductor's gate answers and run records. One per run.
pub(crate) struct ConductorPersistence {
    inner: SqliteWorkflowPersistence,
    conn: Arc<Mutex<Connection>>,
}

impl ConductorPersistence {
    pub(crate) fn new(conn: Arc<Mutex<Connection>>) -> Self {
        Self {
            // conductor owns the workflow tables and their migrations (runkon#131), so it uses
            // the unchecked constructor and never calls `SchemaStore::migrate` or `open_checked`.
            inner: SqliteWorkflowPersistence::from_shared_connection(Arc::clone(&conn)),
            conn,
        }
    }

    /// Record a decision the engine made itself, unless the gate was answered meanwhile (#3822).
    /// A gate that no longer takes an answer is [`GateAnswer::NotWaiting`] with the step's
    /// status, and the gate loop reads the stored answer on its next poll. A missing step is an
    /// error, as in runkon's SQLite store.
    fn decide(
        &self,
        step_id: &str,
        write: impl FnOnce(&Connection) -> crate::error::Result<()>,
    ) -> Result<GateAnswer> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        match write(&conn) {
            Ok(()) => Ok(GateAnswer::Recorded),
            Err(crate::error::ConductorError::GateAnswerRefused(_)) => not_waiting(&conn, step_id),
            Err(e) => Err(EngineError::Persistence(e.to_string())),
        }
    }

    /// Record the figures of a run the engine just ended. The inner store has released the
    /// shared connection by then.
    fn record_if_ended(&self, run_id: &str, ended: bool, write: &Result<RunStatusWrite>) {
        if ended && matches!(write, Ok(RunStatusWrite::Applied)) {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            run_figures::record_best_effort(&conn, run_id);
        }
    }

    /// Record that `run_id` waits for a pool place. An ancestor that waits for a descendant's
    /// place records nothing: the descendant's wait counts for the whole tree. Only logs an
    /// error: the run waits anyway.
    fn record_place_wait(&self, run_id: &str, waiting_on: &WaitingOn) {
        let WaitingOn::Resource {
            run_id: waiter,
            since,
            ..
        } = waiting_on
        else {
            return;
        };
        if waiter != run_id {
            return;
        }
        let since = match since.as_str() {
            "" => Utc::now().to_rfc3339(),
            since => since.to_string(),
        };
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = run_figures::open_wait(&conn, run_id, WaitKind::Slot, &since) {
            tracing::warn!("run {run_id}: could not record its wait for a pool place: {e}");
        }
    }

    /// End the wait [`Self::record_place_wait`] recorded, if one is open. Only logs an error.
    fn record_place_wait_end(&self, run_id: &str) {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let closed = run_figures::close_waits(&conn, run_id, Some(WaitKind::Slot), Utc::now());
        if let Err(e) = closed {
            tracing::warn!(
                "run {run_id}: could not record the end of its wait for a pool place: {e}"
            );
        }
    }
}

/// The answer for a gate step that no longer takes one: its current status.
fn not_waiting(conn: &Connection, step_id: &str) -> Result<GateAnswer> {
    let status: Option<String> = conn
        .query_row(
            "SELECT status FROM workflow_run_steps WHERE id = ?1",
            [step_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| EngineError::Persistence(e.to_string()))?;
    let status =
        status.ok_or_else(|| EngineError::Persistence(format!("step {step_id} not found")))?;
    let status = status.parse::<WorkflowStepStatus>().map_err(|e| {
        EngineError::Persistence(format!(
            "step {step_id}: unrecognised status '{status}': {e}"
        ))
    })?;
    Ok(GateAnswer::NotWaiting { status })
}

impl GateDecisionStore for ConductorPersistence {
    fn get_gate_approval(&self, step_id: &str) -> Result<GateApprovalState> {
        self.inner.get_gate_approval(step_id)
    }

    fn approve_gate(
        &self,
        step_id: &str,
        approved_by: &str,
        feedback: Option<&str>,
        selections: Option<&[String]>,
        now: DateTime<Utc>,
    ) -> Result<GateAnswer> {
        self.decide(step_id, |conn| {
            super::manager::steps::approve_gate_at(
                conn,
                step_id,
                approved_by,
                feedback,
                selections,
                now,
            )
        })
    }

    fn reject_gate(
        &self,
        step_id: &str,
        rejected_by: &str,
        feedback: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<GateAnswer> {
        self.decide(step_id, |conn| {
            super::manager::steps::reject_gate_at(conn, step_id, rejected_by, feedback, now)
        })
    }
}

impl RunStore for ConductorPersistence {
    fn create_run(&self, new_run: NewRun, now: DateTime<Utc>) -> Result<WorkflowRun> {
        self.inner.create_run(new_run, now)
    }

    fn get_run(&self, run_id: &str) -> Result<Option<WorkflowRun>> {
        self.inner.get_run(run_id)
    }

    fn list_active_runs(&self, statuses: &[WorkflowRunStatus]) -> Result<Vec<WorkflowRun>> {
        self.inner.list_active_runs(statuses)
    }

    fn update_run_status(
        &self,
        run_id: &str,
        status: WorkflowRunStatus,
        result_summary: Option<&str>,
        error: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<RunStatusWrite> {
        let ended = status.is_terminal();
        let write = self
            .inner
            .update_run_status(run_id, status, result_summary, error, now);
        self.record_if_ended(run_id, ended, &write);
        write
    }

    fn update_run_status_fenced(
        &self,
        run_id: &str,
        token: &str,
        generation: i64,
        status: WorkflowRunStatus,
        result_summary: Option<&str>,
        error: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<RunStatusWrite> {
        let ended = status.is_terminal();
        let write = self.inner.update_run_status_fenced(
            run_id,
            token,
            generation,
            status,
            result_summary,
            error,
            now,
        );
        self.record_if_ended(run_id, ended, &write);
        write
    }

    fn reopen_ended_run(&self, run_id: &str, token: &str, generation: i64) -> Result<bool> {
        self.inner.reopen_ended_run(run_id, token, generation)
    }

    fn set_run_waiting(
        &self,
        run_id: &str,
        token: &str,
        generation: i64,
        waiting_on: &WaitingOn,
    ) -> Result<bool> {
        let written = self
            .inner
            .set_run_waiting(run_id, token, generation, waiting_on)?;
        if written {
            self.record_place_wait(run_id, waiting_on);
        }
        Ok(written)
    }

    fn clear_run_waiting(&self, run_id: &str, token: &str, generation: i64) -> Result<bool> {
        let cleared = self.inner.clear_run_waiting(run_id, token, generation)?;
        if cleared {
            self.record_place_wait_end(run_id);
        }
        Ok(cleared)
    }
}

impl StepStore for ConductorPersistence {
    fn insert_step(&self, new_step: NewStep, now: DateTime<Utc>) -> Result<String> {
        self.inner.insert_step(new_step, now)
    }

    fn update_step(&self, step_id: &str, update: StepUpdate, now: DateTime<Utc>) -> Result<()> {
        self.inner.update_step(step_id, update, now)
    }

    fn get_steps(&self, run_id: &str) -> Result<Vec<WorkflowRunStep>> {
        self.inner.get_steps(run_id)
    }
}

impl FanOutStore for ConductorPersistence {
    fn insert_fan_out_item(
        &self,
        step_run_id: &str,
        item_type: &str,
        item_id: &str,
        item_ref: &str,
        context: &HashMap<String, String>,
    ) -> Result<String> {
        self.inner
            .insert_fan_out_item(step_run_id, item_type, item_id, item_ref, context)
    }

    fn update_fan_out_item(
        &self,
        item_id: &str,
        update: FanOutItemUpdate,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.inner.update_fan_out_item(item_id, update, now)
    }

    // The trait's default would replace the bulk write with one write per item.
    fn batch_update_fan_out_items(
        &self,
        updates: &[(String, FanOutItemUpdate)],
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.inner.batch_update_fan_out_items(updates, now)
    }

    fn get_fan_out_items(
        &self,
        step_run_id: &str,
        status_filter: Option<FanOutItemStatus>,
    ) -> Result<Vec<FanOutItemRow>> {
        self.inner.get_fan_out_items(step_run_id, status_filter)
    }
}

impl LeaseStore for ConductorPersistence {
    fn acquire_lease(
        &self,
        run_id: &str,
        token: &str,
        ttl_seconds: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<i64>> {
        self.inner.acquire_lease(run_id, token, ttl_seconds, now)
    }

    fn release_lease(&self, run_id: &str, token: &str, generation: i64) -> Result<bool> {
        self.inner.release_lease(run_id, token, generation)
    }

    fn is_run_cancelled(&self, run_id: &str) -> Result<bool> {
        self.inner.is_run_cancelled(run_id)
    }
}

/// For runkon's store conformance suite. conductor itself never calls `migrate`: it owns the
/// workflow tables and their migrations (runkon#131).
impl SchemaStore for ConductorPersistence {
    fn schema_version(&self) -> Result<SchemaVersions> {
        self.inner.schema_version()
    }

    fn migrate(&self) -> Result<()> {
        self.inner.migrate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step, setup_db};
    use runkon_flow::types::PoolKey;

    /// Run `run1` at the gate `step1`, which alice approved with a note.
    struct Answered {
        conn: Arc<Mutex<Connection>>,
        persistence: ConductorPersistence,
    }

    impl Answered {
        fn new() -> Self {
            let conn = setup_db();
            insert_test_wf_run(&conn, "run1", "ticket-to-pr", "waiting", None);
            insert_test_wf_step(
                &conn,
                "step1",
                "run1",
                "human_review",
                "gate",
                "waiting",
                0,
                "2026-01-01T00:00:00Z",
                None,
                None,
            );
            crate::workflow::approve_gate(&conn, "step1", "alice", Some("go"), None).unwrap();
            let conn = Arc::new(Mutex::new(conn));
            let persistence = ConductorPersistence::new(Arc::clone(&conn));
            Self { conn, persistence }
        }

        fn sql(&self, sql: &str) {
            let n = self.conn.lock().unwrap().execute(sql, []).unwrap();
            assert!(n > 0, "{sql} changed nothing");
        }

        /// The recorded waits as `(run, kind, start, whether it ended)`.
        fn waits(&self) -> Vec<(String, String, String, bool)> {
            crate::db::query_collect(
                &self.conn.lock().unwrap(),
                "SELECT workflow_run_id, kind, started_at, ended_at IS NOT NULL \
                 FROM workflow_run_waits ORDER BY workflow_run_id, started_at",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
        }

        /// Take the lease of `run_id` and make it wait for a place that `waiter` needs.
        /// Returns the lease's generation.
        fn wait_for_place(&self, run_id: &str, waiter: &str, since: &str) -> i64 {
            let p = &self.persistence;
            let generation = p
                .acquire_lease(run_id, "tok", 30, Utc::now())
                .unwrap()
                .expect("the lease is free");
            let waiting_on = WaitingOn::Resource {
                run_id: waiter.to_string(),
                pool: PoolKey::new("agent"),
                step: "build".to_string(),
                since: since.to_string(),
            };
            assert!(p
                .set_run_waiting(run_id, "tok", generation, &waiting_on)
                .unwrap());
            generation
        }
    }

    fn assert_approved(answer: Result<GateApprovalState>) {
        match answer {
            Ok(GateApprovalState::Approved { feedback, .. }) => {
                assert_eq!(feedback.as_deref(), Some("go"));
            }
            other => panic!("expected the approval, got {other:?}"),
        }
    }

    fn slot_wait(run_id: &str, since: &str, ended: bool) -> (String, String, String, bool) {
        (run_id.into(), "slot".into(), since.into(), ended)
    }

    #[test]
    fn a_wait_for_a_place_is_recorded_until_the_run_goes_on() {
        let since = "2026-01-01T00:05:00Z";
        let h = Answered::new();
        h.sql("UPDATE workflow_runs SET status = 'running'");
        let generation = h.wait_for_place("run1", "run1", since);
        assert_eq!(h.waits(), [slot_wait("run1", since, false)]);
        assert!(h
            .persistence
            .clear_run_waiting("run1", "tok", generation)
            .unwrap());
        assert_eq!(h.waits(), [slot_wait("run1", since, true)]);
    }

    #[test]
    fn a_suspended_runs_wait_for_a_place_ends_when_it_is_resumed() {
        let since = "2026-01-01T00:05:00Z";
        let h = Answered::new();
        h.sql("UPDATE workflow_runs SET status = 'running'");
        let generation = h.wait_for_place("run1", "run1", since);
        assert!(h
            .persistence
            .release_lease("run1", "tok", generation)
            .unwrap());
        assert_eq!(h.waits(), [slot_wait("run1", since, false)]);
        crate::workflow::mark_run_resuming(&h.conn.lock().unwrap(), "run1").unwrap();
        assert_eq!(h.waits(), [slot_wait("run1", since, true)]);
    }

    #[test]
    fn a_parent_of_a_waiting_run_records_no_wait_of_its_own() {
        let h = Answered::new();
        h.sql("UPDATE workflow_runs SET status = 'running'");
        h.wait_for_place("run1", "kid", "2026-01-01T00:05:00Z");
        assert!(h.waits().is_empty());
    }

    #[test]
    fn a_run_the_engine_ends_gets_its_figures() {
        let h = Answered::new();
        let ended = DateTime::from_timestamp(1_767_225_600 + 600, 0).unwrap();
        // The run and its gate started at 00:00. The answer came at 00:05, the end at 00:10.
        h.sql("UPDATE workflow_run_steps SET ended_at = '2026-01-01T00:05:00Z'");
        let write = h
            .persistence
            .update_run_status("run1", WorkflowRunStatus::Completed, None, None, ended)
            .unwrap();
        assert!(matches!(write, RunStatusWrite::Applied));
        let run = crate::workflow::get_workflow_run(&h.conn.lock().unwrap(), "run1")
            .unwrap()
            .unwrap();
        assert_eq!(run.figures.active_duration_ms, Some(5 * 60_000));
    }

    #[test]
    fn a_resolver_decision_does_not_replace_a_persons_answer() {
        let h = Answered::new();
        let resolver = "gate_resolver:pr_checks";
        let p = &h.persistence;
        for refused in [
            p.approve_gate("step1", resolver, Some("green"), None, Utc::now()),
            p.reject_gate("step1", resolver, Some("red"), Utc::now()),
        ] {
            assert_eq!(
                refused.unwrap(),
                GateAnswer::NotWaiting {
                    status: WorkflowStepStatus::Completed
                }
            );
        }
        assert_approved(p.get_gate_approval("step1"));
        let by: String = h
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT gate_approved_by FROM workflow_run_steps WHERE id = 'step1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(by, "alice");
    }
}

/// runkon's store conformance suite (#3982) against the wrapper on conductor's own schema, so a
/// runkon upgrade that changes the store contract fails here. Without `newer_schema`: conductor
/// owns the workflow tables and versions them with its own migrations.
#[cfg(test)]
mod store_conformance {
    use std::sync::{Arc, Mutex};

    use chrono::Utc;
    use runkon_flow::traits::persistence::{LeaseStore, NewRun, RunStore};
    use runkon_flow::types::WorkflowRun;
    use rusqlite::Connection;

    use super::ConductorPersistence;
    use crate::workflow::manager::lease::test_support::assert_lease_lasts;
    use crate::workflow::manager::lifecycle::RESUME_GRACE_LEASE_SECS;
    use crate::workflow::{create_workflow_run, mark_run_resuming};

    /// The CHECKs of conductor's schema that refuse the suite's made-up values: its runs have
    /// the trigger `conformance` and its fan-out items the type `t`, which conductor never
    /// writes. Every other constraint, the status CHECKs among them, stays in force.
    const SUITE_REFUSED_CHECKS: [(&str, &str); 2] = [
        (
            "workflow_runs",
            "CHECK (trigger IN ('manual','pr','scheduled','hook'))",
        ),
        (
            "workflow_run_step_fan_out_items",
            "CHECK (item_type IN ('ticket', 'repo', 'workflow_run', 'worktree'))",
        ),
    ];

    fn drop_refused_checks(conn: &Connection) {
        conn.execute_batch("PRAGMA writable_schema = ON;").unwrap();
        for (table, check) in SUITE_REFUSED_CHECKS {
            let changed = conn
                .execute(
                    "UPDATE sqlite_master SET sql = replace(sql, ?2, '') \
                     WHERE type = 'table' AND name = ?1 AND instr(sql, ?2) > 0",
                    [table, check],
                )
                .unwrap();
            assert_eq!(changed, 1, "{table} no longer has `{check}`");
        }
        // Reloads the schema, so the connection sees the edit.
        conn.execute_batch("PRAGMA writable_schema = RESET;")
            .unwrap();
    }

    fn make_store() -> ConductorPersistence {
        let conn = crate::test_helpers::setup_db();
        drop_refused_checks(&conn);
        // The suite's runs have no agent run behind `parent_run_id`, which conductor's schema
        // references.
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        ConductorPersistence::new(Arc::new(Mutex::new(conn)))
    }

    runkon_test_support::flow_store_conformance!(make_store());

    /// runkon reads `started_at` and `lease_until` only as RFC 3339 or
    /// `YYYY-MM-DD HH:MM:SS[.f]` UTC (since 0.18). The suite above has no case for it, so this
    /// checks the store's writes and conductor's own.
    #[test]
    fn runkon_reads_the_stored_run_times() {
        let parse = |stored: &str| {
            WorkflowRun::parse_stored_time(stored)
                .unwrap_or_else(|| panic!("runkon can't read the stored time '{stored}'"))
        };
        let store = make_store();
        let read = |id: &str| store.get_run(id).unwrap().expect("run row");

        // Written by the store.
        let now = parse("2026-12-18T10:00:00.250Z");
        let new_run = NewRun {
            workflow_name: "wf".into(),
            parent_run_id: "agent".into(),
            dry_run: false,
            trigger: "manual".into(),
            definition_snapshot: None,
            parent_workflow_run_id: None,
        };
        let id = store.create_run(new_run, now).unwrap().id;
        assert!(store.acquire_lease(&id, "tok", 60, now).unwrap().is_some());
        let run = read(&id);
        assert_eq!(parse(&run.started_at), now);
        // Leases are stored to the second.
        assert_eq!(
            parse(run.lease_until.as_deref().expect("a lease")),
            parse("2026-12-18T10:01:00Z")
        );

        // Written by conductor: a new run, then the grace lease of a resume.
        let before = Utc::now();
        let id = {
            let conn = store.conn.lock().unwrap();
            create_workflow_run(&conn, "wf", None, "agent", false, "manual", None)
                .unwrap()
                .run
                .id
        };
        let run = read(&id);
        let started = parse(&run.started_at);
        assert!((before..=Utc::now()).contains(&started), "{started}");
        assert_eq!(run.lease_until, None);

        let conn = store.conn.lock().unwrap();
        mark_run_resuming(&conn, &id).unwrap();
        assert_lease_lasts(&conn, &id, RESUME_GRACE_LEASE_SECS);
    }
}
