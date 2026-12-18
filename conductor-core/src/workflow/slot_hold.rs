//! Holds a queue item's run at an answered gate until it has a `[queue] max_concurrent` slot
//! (#3801), and a queue item's merge run until no other merge runs (#3855).
//!
//! The engine's gate loop checks the gate's timeout, reads the answer with
//! `get_gate_approval` and acts on it. [`SlotHoldPersistence`] wraps the SQLite persistence and
//! **blocks** in that read while the answered run has no slot, or another merge goes first. Reporting the gate as pending
//! instead would let its timeout fire. The engine's refresh thread keeps renewing the lease
//! meanwhile, so the run looks neither stalled nor orphaned.
//!
//! A read that gives up the wait (the run was cancelled, or another engine took it) returns an
//! error, never `Pending`: after `Pending` the engine may record a resolver's decision over
//! the person's answer. On an error the gate loop checks for both and ends the run.
//!
//! Only the gate loop (`executors/gate.rs`: its poll loop, and the re-check before it records
//! a resolver's decision) and the human gate resolver call `get_gate_approval` in runkon-flow
//! 0.19. Check that again when runkon is upgraded: a new caller may not expect it to block.
//!
//! The wrapper implements runkon's five store traits ([`RunStore`], [`StepStore`],
//! [`FanOutStore`], [`LeaseStore`] and [`GateDecisionStore`]), so it is a
//! `WorkflowPersistence`, plus [`SchemaStore`] for runkon's store conformance suite. Every
//! method but the gate ones delegates to the SQLite store. Gate answers go through conductor's
//! own first-answer-wins functions, and a refused answer is `GateAnswer::NotWaiting`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use runkon_flow::cancellation_reason::CancellationReason;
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
use crate::config::Config;
use crate::queue::runner::SILENT_RUNNER_GRACE;
use crate::queue::slots::{gate_hold, GateHold, HoldReason};

type Result<T> = std::result::Result<T, EngineError>;

/// How often a held run looks whether it has its slot.
const HOLD_POLL: Duration = Duration::from_secs(1);

/// [`SqliteWorkflowPersistence`] whose `get_gate_approval` waits for a queue slot or the merge
/// lane. One per run.
pub(crate) struct SlotHoldPersistence {
    inner: SqliteWorkflowPersistence,
    conn: Arc<Mutex<Connection>>,
    config: Config,
    poll: Duration,
    silent_grace: Duration,
    /// A lease renewal failed: the refresh thread is gone and the run may be another engine's.
    lease_lost: AtomicBool,
    /// The run was cancelled while it was held, so it must not act on the answer any more.
    cancelled: AtomicBool,
}

impl SlotHoldPersistence {
    pub(crate) fn new(conn: Arc<Mutex<Connection>>, config: Config) -> Self {
        Self::with_timing(conn, config, HOLD_POLL, SILENT_RUNNER_GRACE)
    }

    fn with_timing(
        conn: Arc<Mutex<Connection>>,
        config: Config,
        poll: Duration,
        silent_grace: Duration,
    ) -> Self {
        Self {
            // conductor owns the workflow tables and their migrations (runkon#131), so it uses
            // the unchecked constructor and never calls `SchemaStore::migrate` or `open_checked`.
            inner: SqliteWorkflowPersistence::from_shared_connection(Arc::clone(&conn)),
            conn,
            config,
            poll,
            silent_grace,
            lease_lost: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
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

    /// Reads under the shared connection's lock, and releases it before the caller sleeps: the
    /// lease refresh thread needs the same connection.
    fn check(&self, step_id: &str) -> crate::error::Result<GateHold> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        gate_hold(&conn, &self.config, step_id)
    }

    /// An error when the held run was cancelled or lost its lease.
    fn error_if_ended(&self, run_id: &str) -> Result<()> {
        if self.lease_lost.load(Ordering::SeqCst) {
            return Err(EngineError::Cancelled(CancellationReason::LeaseLost));
        }
        match self.inner.is_run_cancelled(run_id) {
            Ok(true) => {
                self.cancelled.store(true, Ordering::SeqCst);
                Err(user_cancelled())
            }
            Ok(false) => Ok(()),
            Err(e) => {
                tracing::warn!("run {run_id}: cancellation check failed while held: {e}");
                Ok(())
            }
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

    /// Record that `run_id` waits for a slot since its gate `step_id` was answered, so the wait
    /// follows the gate's own without a gap. Only logs an error: the run must be held anyway.
    fn record_slot_wait(&self, run_id: &str, step_id: &str) {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let answered_at = conn
            .query_row(
                "SELECT ended_at FROM workflow_run_steps WHERE id = ?1",
                [step_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .map_err(crate::error::ConductorError::from);
        let recorded = answered_at.and_then(|at| {
            let since = at.unwrap_or_else(|| Utc::now().to_rfc3339());
            run_figures::open_wait(&conn, run_id, WaitKind::Slot, &since)
        });
        if let Err(e) = recorded {
            tracing::warn!("run {run_id}: could not record its wait for a slot: {e}");
        }
    }

    /// Block until the run at the answered gate `step_id` may continue. Returns at once for
    /// any gate the queue doesn't hold. A wait for a slot is recorded, however it ends.
    fn wait_for_slot(&self, step_id: &str) -> Result<()> {
        let mut slot_waiter = None;
        let result = self.hold(step_id, &mut slot_waiter);
        if let Some(run_id) = slot_waiter {
            let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
            let closed =
                run_figures::close_waits(&conn, &run_id, Some(WaitKind::Slot), Utc::now());
            if let Err(e) = closed {
                tracing::warn!("run {run_id}: could not record the end of its slot wait: {e}");
            }
        }
        result
    }

    /// [`Self::wait_for_slot`] without the end of the recorded wait. Sets `slot_waiter` to the
    /// run once it waits for a slot.
    fn hold(&self, step_id: &str, slot_waiter: &mut Option<String>) -> Result<()> {
        let mut held_run: Option<String> = None;
        let mut silent_since: Option<Instant> = None;
        loop {
            if let Some(run_id) = &held_run {
                self.error_if_ended(run_id)?;
            }
            match self.check(step_id) {
                Ok(GateHold::Free) => {
                    if let Some(run_id) = &held_run {
                        tracing::info!("run {run_id}: continuing after waiting for the queue");
                    }
                    return Ok(());
                }
                Ok(GateHold::Held {
                    run_id,
                    reason,
                    runner_silent,
                }) => {
                    if reason == HoldReason::Slot && slot_waiter.is_none() {
                        self.record_slot_wait(&run_id, step_id);
                        *slot_waiter = Some(run_id.clone());
                    }
                    if held_run.is_none() {
                        tracing::info!(
                            "run {run_id}: gate answered; waiting for a free queue slot or another merge"
                        );
                        // Look for a cancel before the first sleep.
                        held_run = Some(run_id);
                        continue;
                    }
                    if !runner_silent {
                        silent_since = None;
                    } else if silent_since.get_or_insert_with(Instant::now).elapsed()
                        >= self.silent_grace
                    {
                        tracing::warn!(
                            "run {run_id}: the queue runner stopped responding; continuing \
                             without a queue slot"
                        );
                        return Ok(());
                    }
                }
                // Going on because of a busy database would break the cap.
                Err(e) => tracing::warn!("gate step {step_id}: queue check failed: {e}"),
            }
            std::thread::sleep(self.poll);
        }
    }
}

fn user_cancelled() -> EngineError {
    EngineError::Cancelled(CancellationReason::UserRequested(None))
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

impl GateDecisionStore for SlotHoldPersistence {
    fn get_gate_approval(&self, step_id: &str) -> Result<GateApprovalState> {
        let answer = self.inner.get_gate_approval(step_id)?;
        if matches!(answer, GateApprovalState::Pending) {
            return Ok(answer);
        }
        if self.cancelled.load(Ordering::SeqCst) {
            return Err(user_cancelled());
        }
        self.wait_for_slot(step_id)?;
        Ok(answer)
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

impl RunStore for SlotHoldPersistence {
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
        self.inner
            .set_run_waiting(run_id, token, generation, waiting_on)
    }

    fn clear_run_waiting(&self, run_id: &str, token: &str, generation: i64) -> Result<bool> {
        self.inner.clear_run_waiting(run_id, token, generation)
    }
}

impl StepStore for SlotHoldPersistence {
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

impl FanOutStore for SlotHoldPersistence {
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

impl LeaseStore for SlotHoldPersistence {
    fn acquire_lease(
        &self,
        run_id: &str,
        token: &str,
        ttl_seconds: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<i64>> {
        let lease = self.inner.acquire_lease(run_id, token, ttl_seconds, now);
        // The refresh thread aborts the run on either, but it can only set a flag that the gate
        // loop reads after this call returns.
        if !matches!(lease, Ok(Some(_))) {
            self.lease_lost.store(true, Ordering::SeqCst);
        }
        lease
    }

    // Giving a lease up on purpose is not losing it, so `lease_lost` stays as it is.
    fn release_lease(&self, run_id: &str, token: &str, generation: i64) -> Result<bool> {
        self.inner.release_lease(run_id, token, generation)
    }

    fn is_run_cancelled(&self, run_id: &str) -> Result<bool> {
        self.inner.is_run_cancelled(run_id)
    }
}

/// For runkon's store conformance suite. conductor itself never calls `migrate`: it owns the
/// workflow tables and their migrations (runkon#131).
impl SchemaStore for SlotHoldPersistence {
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
    use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step, seed_full_queue, setup_db};
    use crate::workflow::manager::lease::ExpiredLeases;
    use crate::workflow::manager::recovery::reap_orphaned_workflow_runs_gated;
    use crate::workflow::{WaitOptions, WaitOutcome};

    const LONG: Duration = Duration::from_secs(3600);

    /// Run `run1` at the gate `step1`, which alice approved with a note. With `queued` it is
    /// the run of a `gated` queue item, and no slot is free.
    struct Held {
        conn: Arc<Mutex<Connection>>,
        persistence: Arc<SlotHoldPersistence>,
        item_id: Option<String>,
    }

    impl Held {
        fn new(queued: bool, silent_grace: Duration) -> Self {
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
            let item_id = queued.then(|| seed_full_queue(&conn, "r1", "run1").0);
            crate::workflow::approve_gate(&conn, "step1", "alice", Some("go"), None).unwrap();
            let conn = Arc::new(Mutex::new(conn));
            let persistence = Arc::new(SlotHoldPersistence::with_timing(
                Arc::clone(&conn),
                Config::default(),
                Duration::from_millis(5),
                silent_grace,
            ));
            Self {
                conn,
                persistence,
                item_id,
            }
        }

        fn sql(&self, sql: &str) {
            let n = self.conn.lock().unwrap().execute(sql, []).unwrap();
            assert!(n > 0, "{sql} changed nothing");
        }

        /// Read the gate's answer on another thread, as the engine does.
        fn read(&self) -> std::thread::JoinHandle<Result<GateApprovalState>> {
            let p = Arc::clone(&self.persistence);
            std::thread::spawn(move || p.get_gate_approval("step1"))
        }

        /// [`Self::read`], checked to be blocked.
        fn read_held(&self) -> std::thread::JoinHandle<Result<GateApprovalState>> {
            let reader = self.read();
            std::thread::sleep(Duration::from_millis(100));
            assert!(!reader.is_finished(), "the answered run must be held");
            reader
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

    #[test]
    fn an_answer_is_held_until_the_item_has_a_slot() {
        let h = Held::new(true, LONG);
        let reader = h.read_held();
        crate::queue::set_state(
            &h.conn.lock().unwrap(),
            h.item_id.as_deref().unwrap(),
            crate::queue::QueueState::Running,
            None,
        )
        .unwrap();
        assert_approved(reader.join().unwrap());
    }

    /// The recorded waits of `run1` as `(kind, start, whether it ended)`.
    fn waits(h: &Held) -> Vec<(String, String, bool)> {
        crate::db::query_collect(
            &h.conn.lock().unwrap(),
            "SELECT kind, started_at, ended_at IS NOT NULL FROM workflow_run_waits \
             WHERE workflow_run_id = 'run1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
    }

    #[test]
    fn a_slot_wait_is_recorded_from_the_answer_and_closed_on_every_way_out() {
        let ways_out = [
            "UPDATE queue_items SET state = 'running' WHERE state = 'gated'",
            "UPDATE workflow_runs SET status = 'cancelled' WHERE id = 'run1'",
            "UPDATE queue_runner SET pid = NULL",
        ];
        for way_out in ways_out {
            let h = Held::new(true, LONG);
            h.sql("UPDATE workflow_run_steps SET ended_at = '2026-01-01T00:05:00Z'");
            let reader = h.read_held();
            let wait = |ended: bool| {
                let start = "2026-01-01T00:05:00Z".to_string();
                ("slot".to_string(), start, ended)
            };
            assert_eq!(waits(&h), [wait(false)], "{way_out}");
            h.sql(way_out);
            let _ = reader.join().unwrap();
            assert_eq!(waits(&h), [wait(true)], "{way_out}");
        }

        // A lost lease, and a runner that went silent.
        let h = Held::new(true, LONG);
        let reader = h.read_held();
        h.persistence.lease_lost.store(true, Ordering::SeqCst);
        assert!(reader.join().unwrap().is_err());
        assert!(waits(&h)[0].2);
        let h = Held::new(true, Duration::from_millis(20));
        h.sql("UPDATE queue_runner SET heartbeat_at = '2026-01-01T00:00:00Z'");
        assert_approved(h.read().join().unwrap());
        assert!(waits(&h)[0].2);
    }

    #[test]
    fn a_merge_lane_hold_records_no_wait() {
        let h = Held::new(false, LONG);
        crate::test_helpers::seed_busy_merge_lane(&h.conn.lock().unwrap(), "r1", "run1");
        let reader = h.read_held();
        assert!(waits(&h).is_empty());
        h.sql("UPDATE workflow_runs SET status = 'cancelled' WHERE id = 'run1'");
        assert!(reader.join().unwrap().is_err());
        assert!(waits(&h).is_empty());
    }

    #[test]
    fn a_run_the_engine_ends_gets_its_figures() {
        let h = Held::new(false, LONG);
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
    fn a_run_outside_the_queue_is_not_held() {
        let h = Held::new(false, LONG);
        assert_approved(h.persistence.get_gate_approval("step1"));
    }

    #[test]
    fn a_gate_conductor_decided_itself_is_not_held() {
        let h = Held::new(true, LONG);
        h.sql("UPDATE workflow_run_steps SET gate_approved_by = 'gate_resolver:pr_checks'");
        assert_approved(h.persistence.get_gate_approval("step1"));
    }

    #[test]
    fn a_resolver_decision_does_not_replace_a_persons_answer() {
        let h = Held::new(false, LONG);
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

    #[test]
    fn a_cancelled_run_gets_an_error_and_never_the_answer() {
        let h = Held::new(true, LONG);
        let reader = h.read_held();
        h.sql("UPDATE workflow_runs SET status = 'cancelled' WHERE id = 'run1'");
        let cancelled = |r: Result<GateApprovalState>| {
            assert!(
                matches!(
                    r,
                    Err(EngineError::Cancelled(CancellationReason::UserRequested(_)))
                ),
                "got {r:?}"
            );
        };
        cancelled(reader.join().unwrap());
        // The runner parks the item, which ends the hold. A later read still fails.
        h.sql("UPDATE queue_items SET state = 'parked' WHERE state = 'gated'");
        cancelled(h.persistence.get_gate_approval("step1"));
    }

    #[test]
    fn a_lost_lease_ends_the_hold() {
        let h = Held::new(true, LONG);
        let lease = |token| {
            h.persistence
                .acquire_lease("run1", token, 30, Utc::now())
                .unwrap()
        };
        assert!(lease("mine").is_some());
        let reader = h.read_held();
        // The refresh thread finds that another engine took the run.
        h.sql("UPDATE workflow_runs SET owner_token = 'theirs' WHERE id = 'run1'");
        assert!(lease("mine").is_none());
        let got = reader.join().unwrap();
        assert!(
            matches!(
                got,
                Err(EngineError::Cancelled(CancellationReason::LeaseLost))
            ),
            "got {got:?}"
        );
    }

    #[test]
    fn an_old_heartbeat_holds_until_the_grace_passed() {
        let old = "UPDATE queue_runner SET heartbeat_at = '2026-01-01T00:00:00Z'";
        let h = Held::new(true, LONG);
        h.sql(old);
        let reader = h.read_held();
        h.sql("UPDATE queue_runner SET pid = NULL");
        assert_approved(reader.join().unwrap());

        let h = Held::new(true, Duration::from_millis(20));
        h.sql(old);
        assert_approved(h.read().join().unwrap());
    }

    #[test]
    fn a_dead_or_stopping_runner_ends_the_hold_at_once() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        for change in [format!("pid = {dead}"), "stop_requested_at = 'now'".into()] {
            let h = Held::new(true, LONG);
            let reader = h.read_held();
            h.sql(&format!("UPDATE queue_runner SET {change}"));
            assert_approved(reader.join().unwrap());
        }
    }

    /// The engine renews its lease during the hold, and that alone keeps the run from looking
    /// stalled or orphaned, however long ago the gate was answered.
    #[test]
    fn a_held_run_with_a_live_lease_is_neither_stalled_nor_reaped() {
        let h = Held::new(true, LONG);
        h.sql("UPDATE workflow_run_steps SET ended_at = '2026-01-01T00:05:00Z'");
        h.sql("UPDATE workflow_runs SET lease_until = datetime('now', '+25 seconds')");
        let conn = h.conn.lock().unwrap();
        let opts = WaitOptions {
            timeout: Some(Duration::from_millis(50)),
            stall_confirm: Duration::ZERO,
            poll_interval: Duration::from_millis(10),
            ..WaitOptions::default()
        };
        let wait = || crate::workflow::wait_for_workflow_run(&conn, "run1", &opts).unwrap();
        assert_eq!(wait().outcome, WaitOutcome::Timeout);
        let reap = || reap_orphaned_workflow_runs_gated(&conn, ExpiredLeases::Trusted).unwrap();
        assert_eq!(reap(), 0);

        // The lease is what made the difference.
        conn.execute(
            "UPDATE workflow_runs SET lease_until = '2026-01-01 00:10:00'",
            [],
        )
        .unwrap();
        assert_eq!(wait().outcome, WaitOutcome::Stalled);
        assert_eq!(reap(), 1);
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

    use super::SlotHoldPersistence;
    use crate::config::Config;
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

    fn make_slot_hold_store() -> SlotHoldPersistence {
        let conn = crate::test_helpers::setup_db();
        drop_refused_checks(&conn);
        // The suite's runs have no agent run behind `parent_run_id`, which conductor's schema
        // references.
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        SlotHoldPersistence::new(Arc::new(Mutex::new(conn)), Config::default())
    }

    runkon_test_support::flow_store_conformance!(make_slot_hold_store());

    /// runkon reads `started_at` and `lease_until` only as RFC 3339 or
    /// `YYYY-MM-DD HH:MM:SS[.f]` UTC (since 0.18). The suite above has no case for it, so this
    /// checks the store's writes and conductor's own.
    #[test]
    fn runkon_reads_the_stored_run_times() {
        let parse = |stored: &str| {
            WorkflowRun::parse_stored_time(stored)
                .unwrap_or_else(|| panic!("runkon can't read the stored time '{stored}'"))
        };
        let store = make_slot_hold_store();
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
