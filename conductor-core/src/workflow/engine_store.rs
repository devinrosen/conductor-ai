//! The store every workflow engine runs on: runkon's SQLite store, with conductor's own gate
//! answers and the records of a run's waits and figures.
//!
//! [`ConductorPersistence`] implements runkon's five store traits ([`RunStore`], [`StepStore`],
//! [`FanOutStore`], [`LeaseStore`] and [`GateDecisionStore`]), so it is a
//! `WorkflowPersistence`, plus [`SchemaStore`] for runkon's store conformance suite. It adds to
//! the SQLite store, to which everything else is delegated:
//!
//! - Gate answers go through conductor's first-answer-wins functions. An answer for a step of
//!   another run is `GateAnswer::OtherRun`, one for a missing step or a step that isn't a gate
//!   is `GateAnswer::NoGate`, and a refused answer is `GateAnswer::NotWaiting`.
//! - `list_runs` and `set_step_progress` are the SQLite store's, on conductor's tables, which
//!   migrations 108, 109, 110 and 115 brought to runkon's flow schema 10.
//! - A run tree's pause request (#3911) is the SQLite store's too, in the `workflow_runs` columns
//!   of migration 115: `request_pause`, `clear_pause_request` and `pause_request`.
//! - Each agent step attempt's tokens and cost go to `workflow_step_usage` through the SQLite
//!   store (`record_step_usage`), which `step_usage`, `run_usage` and `list_runs` read. Conductor's
//!   own cost figures still come from `agent_runs` and the run's figures.
//! - The SQLite store records a run's wait for a pool place in `workflow_run_waits`, from
//!   `set_run_waiting` to the next status write, so the run's working time leaves it out. Conductor
//!   opens no such wait itself. Its own status writes end one too, and `mark_run_resuming` records
//!   the gap before a resume, because the engine finds the run reopened. The pause for a usage
//!   limit, which runkon doesn't know, is in `conductor_usage_waits` (`run_figures`).
//! - A run the engine ends gets its cost and working time.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use runkon_flow::engine_error::EngineError;
use runkon_flow::traits::persistence::{
    FanOutItemRow, FanOutItemStatus, FanOutItemUpdate, FanOutStore, GateAnswer, GateApprovalState,
    GateDecisionStore, LeaseStore, NewRun, NewStep, PauseWrite, RunFilter, RunStatusWrite,
    RunStore, StepProgressUpdate, StepStore, StepUpdate,
};
use runkon_flow::traits::schema::{SchemaStore, SchemaVersions};
use runkon_flow::types::{
    NewRunWait, PauseRequest, RunSummary, RunWaitRow, StepUsage, StepUsageRow, UsageTotals,
    WaitingOn, WorkflowRun, WorkflowRunStep,
};
use rusqlite::{Connection, OptionalExtension};

use super::persistence_sqlite::SqliteWorkflowPersistence;
use super::run_figures;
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
    /// status, and the gate loop reads the stored answer on its next poll. A step of another run
    /// is [`GateAnswer::OtherRun`], and a missing step or one that isn't a gate (such as a step
    /// suspended for a pool place, also `waiting`) is [`GateAnswer::NoGate`], as in runkon's
    /// SQLite store; neither writes anything.
    fn decide(
        &self,
        run_id: &str,
        step_id: &str,
        write: impl FnOnce(&Connection) -> crate::error::Result<()>,
    ) -> Result<GateAnswer> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        // A step's run and whether it is a gate are set when the step is inserted and never
        // change, so checking them before conductor's status-guarded write is as safe as
        // checking them in it. The status is checked by the write itself.
        if let Some(refused) = not_a_gate_of(&conn, run_id, step_id)? {
            return Ok(refused);
        }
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

    /// For runkon's store conformance suite: set the inputs of a run, as a host does when it
    /// starts one.
    #[cfg(test)]
    fn set_run_inputs(&self, run_id: &str, inputs: &HashMap<String, String>) {
        self.inner.set_run_inputs(run_id, inputs);
    }
}

/// Why `step_id` can't be answered as a gate of run `run_id`, in runkon's order: no such step,
/// a step of another run, a step that isn't a gate. `None` when it is a gate of that run.
fn not_a_gate_of(conn: &Connection, run_id: &str, step_id: &str) -> Result<Option<GateAnswer>> {
    let step: Option<(String, bool)> = conn
        .query_row(
            "SELECT workflow_run_id, gate_type IS NOT NULL FROM workflow_run_steps WHERE id = ?1",
            [step_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| EngineError::Persistence(e.to_string()))?;
    Ok(match step {
        None => Some(GateAnswer::NoGate),
        Some((step_run, _)) if step_run != run_id => Some(GateAnswer::OtherRun),
        Some((_, false)) => Some(GateAnswer::NoGate),
        Some((_, true)) => None,
    })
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
        run_id: &str,
        step_id: &str,
        approved_by: &str,
        feedback: Option<&str>,
        selections: Option<&[String]>,
        now: DateTime<Utc>,
    ) -> Result<GateAnswer> {
        self.decide(run_id, step_id, |conn| {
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
        run_id: &str,
        step_id: &str,
        rejected_by: &str,
        feedback: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<GateAnswer> {
        self.decide(run_id, step_id, |conn| {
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

    fn list_runs(
        &self,
        filter: &RunFilter,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunSummary>> {
        self.inner.list_runs(filter, after, limit)
    }

    // The trait's defaults read one run at a time.
    fn child_runs(&self, parent_ids: &[String]) -> Result<Vec<RunSummary>> {
        self.inner.child_runs(parent_ids)
    }

    fn get_runs(&self, run_ids: &[String]) -> Result<Vec<RunSummary>> {
        self.inner.get_runs(run_ids)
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

    // The trait's default refuses every run.
    fn cancel_ended_run(&self, run_id: &str, error: &str, now: DateTime<Utc>) -> Result<bool> {
        let cancelled = self.inner.cancel_ended_run(run_id, error, now)?;
        if cancelled {
            // `ended_at` moved, which the figures recorded at the first end depend on.
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            run_figures::record_best_effort(&conn, run_id);
        }
        Ok(cancelled)
    }

    fn set_run_waiting(
        &self,
        run_id: &str,
        token: &str,
        generation: i64,
        waiting_on: &WaitingOn,
    ) -> Result<bool> {
        self.inner
            .set_run_waiting(run_id, token, generation, waiting_on)
    }

    fn clear_run_waiting(&self, run_id: &str, token: &str, generation: i64) -> Result<bool> {
        self.inner.clear_run_waiting(run_id, token, generation)
    }

    // The trait's defaults record no waits.
    fn records_waits(&self) -> bool {
        self.inner.records_waits()
    }

    fn open_run_wait(&self, wait: NewRunWait) -> Result<Option<String>> {
        self.inner.open_run_wait(wait)
    }

    fn close_run_wait(&self, wait_id: &str, now: DateTime<Utc>) -> Result<bool> {
        self.inner.close_run_wait(wait_id, now)
    }

    fn run_waits(&self, run_ids: &[String]) -> Result<Vec<RunWaitRow>> {
        self.inner.run_waits(run_ids)
    }

    fn reopen_ended_run_at(
        &self,
        run_id: &str,
        token: &str,
        generation: i64,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        self.inner
            .reopen_ended_run_at(run_id, token, generation, now)
    }

    fn request_pause(&self, run_id: &str, request: &PauseRequest) -> Result<PauseWrite> {
        self.inner.request_pause(run_id, request)
    }

    fn clear_pause_request(&self, run_id: &str) -> Result<Option<PauseRequest>> {
        self.inner.clear_pause_request(run_id)
    }

    // The trait's default reads one ancestor at a time.
    fn pause_request(&self, run_id: &str) -> Result<Option<PauseRequest>> {
        self.inner.pause_request(run_id)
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

    fn get_steps_many(&self, run_ids: &[String]) -> Result<HashMap<String, Vec<WorkflowRunStep>>> {
        self.inner.get_steps_many(run_ids)
    }

    fn set_step_progress(&self, step_id: &str, update: StepProgressUpdate) -> Result<()> {
        self.inner.set_step_progress(step_id, update)
    }

    fn record_step_usage(
        &self,
        run_id: &str,
        step_id: &str,
        attempt: u32,
        usage: &StepUsage,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.inner
            .record_step_usage(run_id, step_id, attempt, usage, now)
    }

    fn step_usage(&self, run_id: &str) -> Result<Vec<StepUsageRow>> {
        self.inner.step_usage(run_id)
    }

    fn run_usage(&self, run_id: &str, include_children: bool) -> Result<Option<UsageTotals>> {
        self.inner.run_usage(run_id, include_children)
    }

    fn run_usage_many(
        &self,
        run_ids: &[String],
        include_children: bool,
    ) -> Result<HashMap<String, UsageTotals>> {
        self.inner.run_usage_many(run_ids, include_children)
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
    use crate::test_helpers::{at, insert_test_wf_run, insert_test_wf_step, setup_db, t0};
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
            set_gate_type(&conn, "step1");
            crate::workflow::approve_gate(&conn, "step1", "alice", Some("go"), None).unwrap();
            let conn = Arc::new(Mutex::new(conn));
            let persistence = ConductorPersistence::new(Arc::clone(&conn));
            Self { conn, persistence }
        }

        /// Every step row, to check that an answer changed nothing.
        fn steps(&self) -> Vec<Vec<rusqlite::types::Value>> {
            let conn = self.conn.lock().unwrap();
            let mut stmt = conn
                .prepare("SELECT * FROM workflow_run_steps ORDER BY id")
                .unwrap();
            let columns = stmt.column_count();
            let rows = stmt
                .query_map([], |r| (0..columns).map(|i| r.get(i)).collect())
                .unwrap();
            rows.collect::<rusqlite::Result<_>>().unwrap()
        }

        fn sql(&self, sql: &str) {
            let n = self.conn.lock().unwrap().execute(sql, []).unwrap();
            assert!(n > 0, "{sql} changed nothing");
        }

        /// The recorded waits as `(run, kind, start, whether it ended)`.
        fn waits(&self) -> Vec<(String, String, String, bool)> {
            crate::db::query_collect(
                &self.conn.lock().unwrap(),
                "SELECT run_id, kind, started_at, ended_at IS NOT NULL \
                 FROM workflow_run_waits ORDER BY run_id, started_at",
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
                .acquire_lease(run_id, "tok", 30, t0())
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

    /// Make the step `step_id` a gate, as the engine writes one.
    fn set_gate_type(conn: &Connection, step_id: &str) {
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = 'human_review' WHERE id = ?1",
            [step_id],
        )
        .unwrap();
    }

    /// Answer `step_id` as a step of `run_id` both ways; each must be refused with `refusal`
    /// and change nothing.
    fn assert_refused(h: &Answered, run_id: &str, step_id: &str, refusal: GateAnswer) {
        let before = h.steps();
        let p = &h.persistence;
        let now = t0();
        for answer in [
            p.approve_gate(run_id, step_id, "bob", Some("yes"), None, now),
            p.reject_gate(run_id, step_id, "bob", Some("no"), now),
        ] {
            assert_eq!(answer.unwrap(), refusal);
        }
        assert_eq!(h.steps(), before, "a refused answer changed a step");
    }

    #[test]
    fn a_run_status_written_to_an_end_raises_the_wake_counter() {
        // runkon's store raises it for a run's end; ConductorPersistence delegates to it (#4130).
        let h = Answered::new();
        let count = || crate::test_helpers::wake_count(&h.conn.lock().unwrap());
        let before = count();
        let _ = h
            .persistence
            .update_run_status("run1", WorkflowRunStatus::Running, None, None, t0())
            .unwrap();
        assert_eq!(count(), before, "a run that goes on wakes no one");
        let _ = h
            .persistence
            .update_run_status(
                "run1",
                WorkflowRunStatus::Completed,
                Some("done"),
                None,
                t0(),
            )
            .unwrap();
        assert!(count() > before, "a run's end must wake the queue runner");
    }

    #[test]
    fn an_answer_for_a_gate_of_another_run_is_refused() {
        let h = Answered::new();
        {
            let conn = h.conn.lock().unwrap();
            insert_test_wf_run(&conn, "run2", "ticket-to-pr", "waiting", None);
            insert_test_wf_step(
                &conn,
                "gate2",
                "run2",
                "human_review",
                "gate",
                "waiting",
                0,
                "2026-01-01T00:00:00Z",
                None,
                None,
            );
            set_gate_type(&conn, "gate2");
        }
        assert_refused(&h, "run1", "gate2", GateAnswer::OtherRun);
        // Named as a step of its own run, it is still a gate that waits.
        assert_eq!(
            h.persistence
                .reject_gate("run2", "gate2", "bob", None, t0())
                .unwrap(),
            GateAnswer::Recorded
        );
    }

    #[test]
    fn an_answer_for_a_step_that_is_no_gate_is_refused() {
        let h = Answered::new();
        // A step suspended for a pool place is `waiting` too, but it is no gate.
        insert_test_wf_step(
            &h.conn.lock().unwrap(),
            "build",
            "run1",
            "build",
            "actor",
            "waiting",
            1,
            "2026-01-01T00:06:00Z",
            None,
            None,
        );
        assert_refused(&h, "run1", "build", GateAnswer::NoGate);
        assert_refused(&h, "run1", "missing", GateAnswer::NoGate);
    }

    fn assert_approved(answer: Result<GateApprovalState>) {
        match answer {
            Ok(GateApprovalState::Approved { feedback, .. }) => {
                assert_eq!(feedback.as_deref(), Some("go"));
            }
            other => panic!("expected the approval, got {other:?}"),
        }
    }

    fn pool_wait(run_id: &str, since: &str, ended: bool) -> (String, String, String, bool) {
        (run_id.into(), "pool".into(), since.into(), ended)
    }

    #[test]
    fn a_wait_for_a_place_is_recorded_until_the_run_goes_on() {
        let since = "2026-01-01T00:05:00Z";
        let h = Answered::new();
        h.sql("UPDATE workflow_runs SET status = 'running'");
        let generation = h.wait_for_place("run1", "run1", since);
        assert_eq!(h.waits(), [pool_wait("run1", since, false)]);
        let write = h
            .persistence
            .update_run_status_fenced(
                "run1",
                "tok",
                generation,
                WorkflowRunStatus::Running,
                None,
                None,
                at("2026-01-01T00:10:00Z"),
            )
            .unwrap();
        assert!(matches!(write, RunStatusWrite::Applied));
        assert_eq!(h.waits(), [pool_wait("run1", since, true)]);
    }

    /// runkon reads a run's waits at every start of its engine, and refuses a kind it doesn't
    /// know: a usage-limit pause must not be among them.
    #[test]
    fn a_runs_waits_can_be_read_when_it_also_had_a_usage_limit_pause() {
        use runkon_flow::types::RunWaitKind;

        let since = "2026-01-01T00:05:00Z";
        let h = Answered::new();
        h.sql("UPDATE workflow_runs SET status = 'running'");
        h.wait_for_place("run1", "run1", since);
        run_figures::open_usage_wait(&h.conn.lock().unwrap(), "run1", since).unwrap();
        assert!(h.persistence.records_waits());
        let waits = h.persistence.run_waits(&["run1".to_string()]).unwrap();
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert_eq!(waits[0].kind, RunWaitKind::Pool);
        assert_eq!(waits[0].detail, "agent");
        assert_eq!(waits[0].ended_at, None);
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
        assert_eq!(h.waits(), [pool_wait("run1", since, false)]);
        crate::workflow::mark_run_resuming(&h.conn.lock().unwrap(), "run1").unwrap();
        assert_eq!(h.waits(), [pool_wait("run1", since, true)]);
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
            p.approve_gate("run1", "step1", resolver, Some("green"), None, t0()),
            p.reject_gate("run1", "step1", resolver, Some("red"), t0()),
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

    /// Every status a run can have, as an explicit list: an empty list means any status to
    /// `list_runs` but only the active ones to conductor's history query.
    const EVERY_STATUS: [WorkflowRunStatus; 9] = [
        WorkflowRunStatus::Pending,
        WorkflowRunStatus::Running,
        WorkflowRunStatus::Completed,
        WorkflowRunStatus::Failed,
        WorkflowRunStatus::Cancelled,
        WorkflowRunStatus::Waiting,
        WorkflowRunStatus::Stopped,
        WorkflowRunStatus::NeedsResume,
        WorkflowRunStatus::Cancelling,
    ];

    /// The runs of the database of 0.36 (`database_of_0_36`).
    const PARENT_OF_0_36: &str = "01MAB5Z110FC16AGG8BQ2WR74M";
    const CHILD_OF_0_36: &str = "01MAB5Z11AE0H410QTZDP3NB2C";
    const DISMISSED_OF_0_36: &str = "01MAB5Z35213RRC2YM5TVQ57SH";

    /// On a database that 0.36.0 made, `list_runs` gives the same runs as conductor's own
    /// history query, for each filter both have. The two order runs differently (`id` against
    /// `started_at`), which is intended, so they are compared as sets. Conductor's query has
    /// no workflow-name filter and doesn't leave dismissed runs out, so `list_runs` counts them.
    #[test]
    fn list_runs_gives_the_runs_of_the_history_query_on_a_database_of_0_36() {
        use std::collections::BTreeSet;

        use crate::workflow::{
            list_child_workflow_runs, list_workflow_runs_page, WorkflowRunListFilter,
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        drop(crate::test_helpers::database_of_0_36(&path));
        let conn = Arc::new(Mutex::new(crate::db::open_database(&path).unwrap()));
        let store = ConductorPersistence::new(Arc::clone(&conn));

        // Two at a time, through the cursor, so that paging counts too.
        let listed = |filter: &RunFilter| -> BTreeSet<String> {
            let mut ids = BTreeSet::new();
            let mut after: Option<String> = None;
            loop {
                let page = store.list_runs(filter, after.as_deref(), 2).unwrap();
                for run in &page {
                    assert!(ids.insert(run.id.clone()), "{} listed twice", run.id);
                }
                match page.last() {
                    Some(last) if page.len() == 2 => after = Some(last.id.clone()),
                    _ => return ids,
                }
            }
        };
        let history = |statuses: &[WorkflowRunStatus], top_level_only: bool| -> BTreeSet<String> {
            let filter = WorkflowRunListFilter {
                statuses,
                repo_id: None,
                worktree_id: None,
                ticket: None,
                min_percentile: None,
                include_inactive: true,
                include_dry_run: true,
                top_level_only,
                limit: 1000,
                offset: 0,
                exclude_dismissed: false,
            };
            list_workflow_runs_page(&conn.lock().unwrap(), &filter)
                .unwrap()
                .into_iter()
                .map(|r| r.run.id)
                .collect()
        };
        let counted = RunFilter::new().include_dismissed(true);

        // Every run: completed, failed, a parent and its child, a dry run, a dismissed one and
        // one waiting at a gate.
        let every = history(&EVERY_STATUS, false);
        assert_eq!(every.len(), 7);
        assert_eq!(listed(&counted.clone().statuses(EVERY_STATUS)), every);
        assert_eq!(listed(&counted), every);

        for status in EVERY_STATUS {
            let only = counted.clone().statuses([status.clone()]);
            assert_eq!(
                listed(&only),
                history(std::slice::from_ref(&status), false),
                "{status}"
            );
        }
        let two = [WorkflowRunStatus::Failed, WorkflowRunStatus::Waiting];
        let both = listed(&counted.clone().statuses(two.clone()));
        assert_eq!(both.len(), 2);
        assert_eq!(both, history(&two, false));

        let roots = listed(&counted.clone().roots_only());
        assert_eq!(roots.len(), 6);
        assert_eq!(roots, history(&EVERY_STATUS, true));

        let children = listed(&counted.clone().children_of(PARENT_OF_0_36));
        let child_runs = list_child_workflow_runs(&conn.lock().unwrap(), PARENT_OF_0_36).unwrap();
        let child_runs: BTreeSet<String> = child_runs.into_iter().map(|r| r.id).collect();
        assert_eq!(children, BTreeSet::from([CHILD_OF_0_36.to_string()]));
        assert_eq!(children, child_runs);

        // Without `include_dismissed`, exactly the dismissed run is left out.
        let mut shown = every.clone();
        assert!(shown.remove(DISMISSED_OF_0_36));
        assert_eq!(listed(&RunFilter::new()), shown);
    }

    /// An agent action that reports a model, tokens and a cost, as `ClaudeAgentExecutor` does.
    struct UsageExecutor;

    impl runkon_flow::traits::action_executor::ActionExecutor for UsageExecutor {
        fn name(&self) -> &str {
            "review"
        }

        fn execute(
            &self,
            _ctx: &dyn runkon_flow::traits::run_context::RunContext,
            _info: &runkon_flow::traits::action_executor::StepInfo,
            _params: &runkon_flow::traits::action_executor::ActionParams,
        ) -> runkon_flow::engine_error::Result<runkon_flow::traits::action_executor::ActionOutput>
        {
            use runkon_flow::constants::metadata_keys;
            let metadata = [
                (metadata_keys::MODEL, "claude-test"),
                (metadata_keys::COST_USD, "0.75"),
                (metadata_keys::INPUT_TOKENS, "100"),
                (metadata_keys::OUTPUT_TOKENS, "20"),
                (metadata_keys::CACHE_READ_INPUT_TOKENS, "300"),
                (metadata_keys::CACHE_CREATION_INPUT_TOKENS, "40"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
            Ok(runkon_flow::traits::action_executor::ActionOutput {
                metadata,
                ..Default::default()
            })
        }
    }

    /// The engine records an agent step's tokens and cost in `workflow_step_usage` through
    /// `ConductorPersistence`, and `list_runs` and `run_usage` read them back (#4282).
    #[test]
    fn an_agent_steps_usage_is_recorded_and_read_back() {
        use runkon_flow::traits::action_executor::{ActionExecutor, ActionRegistry};
        use runkon_flow::traits::persistence::WorkflowPersistence;
        use runkon_flow::traits::FLOW_SCHEMA_VERSION;

        let db = setup_db();
        let parent = crate::agent::AgentManager::new(&db)
            .create_run(Some("w1"), "workflow", None)
            .unwrap();
        let persistence = Arc::new(ConductorPersistence::new(Arc::new(Mutex::new(db))));
        assert_eq!(
            persistence.schema_version().unwrap().stored,
            Some(FLOW_SCHEMA_VERSION),
            "migration 110 records the flow schema"
        );

        let def = runkon_flow::dsl::parse_workflow_str(
            "workflow usage {\n meta { trigger = \"manual\" targets = [\"worktree\"] }\n \
             call review\n}\n",
            "<test>",
        )
        .unwrap();
        let engine = runkon_flow::FlowEngineBuilder::new()
            .action(Box::new(UsageExecutor))
            .build()
            .unwrap();
        let run = persistence
            .create_run(
                NewRun {
                    workflow_name: "usage".to_string(),
                    parent_run_id: parent.id,
                    dry_run: false,
                    trigger: "manual".to_string(),
                    definition_snapshot: None,
                    parent_workflow_run_id: None,
                },
                t0(),
            )
            .unwrap();
        let mut state = runkon_flow::test_helpers::make_test_execution_state(
            Arc::clone(&persistence) as Arc<dyn WorkflowPersistence>,
            run.id.clone(),
        );
        state.workflow_name = "usage".to_string();
        let executor: Box<dyn ActionExecutor> = Box::new(UsageExecutor);
        state.action_registry = Arc::new(ActionRegistry::from_executors(
            HashMap::from([(executor.name().to_string(), executor)]),
            None,
        ));
        engine.run(&def, &mut state).expect("the run completes");

        let steps = persistence.get_steps(&run.id).unwrap();
        let step = steps
            .iter()
            .find(|s| s.step_name == "review")
            .expect("the review step");
        let rows = persistence.step_usage(&run.id).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let row = &rows[0];
        assert_eq!(
            (row.run_id.as_str(), row.step_id.as_str(), row.attempt),
            (run.id.as_str(), step.id.as_str(), 0)
        );
        assert_eq!(
            row.usage,
            StepUsage {
                model: Some("claude-test".to_string()),
                input_tokens: Some(100),
                output_tokens: Some(20),
                cache_read_tokens: Some(300),
                cache_write_tokens: Some(40),
                cost_usd: Some(0.75),
            }
        );

        let expected = UsageTotals {
            cost_usd: Some(0.75),
            input_tokens: Some(100),
            output_tokens: Some(20),
            cache_read_tokens: Some(300),
            cache_write_tokens: Some(40),
        };
        let listed = persistence.list_runs(&RunFilter::new(), None, 10).unwrap();
        let summary = listed
            .iter()
            .find(|r| r.id == run.id)
            .expect("the run is listed");
        assert_eq!(
            UsageTotals {
                cost_usd: summary.cost_usd,
                input_tokens: summary.input_tokens,
                output_tokens: summary.output_tokens,
                cache_read_tokens: summary.cache_read_tokens,
                cache_write_tokens: summary.cache_write_tokens,
            },
            expected
        );
        assert_eq!(
            persistence.run_usage(&run.id, false).unwrap(),
            Some(expected)
        );
    }
}

/// runkon's store conformance suite (#3982) against the wrapper on conductor's own schema, so a
/// runkon upgrade that changes the store contract fails here. Without `newer_schema`: conductor
/// owns the workflow tables and versions them with its own migrations.
#[cfg(test)]
mod store_conformance {
    use std::sync::{Arc, Mutex};

    use runkon_flow::traits::persistence::{LeaseStore, NewRun, RunStore};
    use runkon_flow::types::WorkflowRun;
    use rusqlite::Connection;

    use super::ConductorPersistence;
    use crate::workflow::create_workflow_run_at;
    use crate::workflow::manager::lease::test_support::assert_lease_lasts;
    use crate::workflow::manager::lifecycle::mark_run_resuming_at;
    use crate::workflow::manager::lifecycle::RESUME_GRACE_LEASE_SECS;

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

    /// Conductor's CHECK on `workflow_run_steps.role`, and the same with `agent`. Since 0.27
    /// runkon's `migrate` refuses a CHECK without a value of its own list (runkon#473), and
    /// conductor's lacks `agent`, which neither the engine nor conductor writes. Conductor
    /// doesn't call `migrate` yet: #4418 does, and widens the real table first. Remove this then.
    const ROLE_CHECK: &str = "CHECK (role IN \
        ('actor','reviewer','gate','workflow','script','foreach','loop'))";
    const ROLE_CHECK_WITH_AGENT: &str = "CHECK (role IN \
        ('actor','reviewer','gate','workflow','script','foreach','loop','agent'))";

    fn fit_checks_to_suite(conn: &Connection) {
        let edits = SUITE_REFUSED_CHECKS
            .map(|(table, check)| (table, check, ""))
            .into_iter()
            .chain([("workflow_run_steps", ROLE_CHECK, ROLE_CHECK_WITH_AGENT)]);
        conn.execute_batch("PRAGMA writable_schema = ON;").unwrap();
        for (table, check, replacement) in edits {
            let changed = conn
                .execute(
                    "UPDATE sqlite_master SET sql = replace(sql, ?2, ?3) \
                     WHERE type = 'table' AND name = ?1 AND instr(sql, ?2) > 0",
                    [table, check, replacement],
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
        fit_checks_to_suite(&conn);
        // The suite's runs have no agent run behind `parent_run_id`, which conductor's schema
        // references.
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        ConductorPersistence::new(Arc::new(Mutex::new(conn)))
    }

    runkon_test_support::flow_store_conformance!(
        make_store(),
        dismiss: |s: &ConductorPersistence, id: &str| {
            crate::workflow::manager::lifecycle::set_dismissed(&s.conn.lock().unwrap(), id, true)
                .unwrap()
        },
    );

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

        // Written by conductor: a new run, then the grace lease of a resume. The time has
        // nanoseconds, as the clock's has.
        let start = parse("2026-12-18T10:00:00.123456789Z");
        let id = {
            let conn = store.conn.lock().unwrap();
            create_workflow_run_at(&conn, "wf", None, "agent", false, "manual", None, start)
                .unwrap()
                .run
                .id
        };
        let run = read(&id);
        assert_eq!(parse(&run.started_at), start);
        assert_eq!(run.lease_until, None);

        let conn = store.conn.lock().unwrap();
        mark_run_resuming_at(&conn, &id, start).unwrap();
        assert_lease_lasts(&conn, &id, RESUME_GRACE_LEASE_SECS, start);
    }
}
