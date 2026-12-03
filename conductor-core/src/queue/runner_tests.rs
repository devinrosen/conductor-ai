use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection};

use super::runner::{
    claim, release, request_stop, run_loop, runner_status_with, tick, Claim, LaunchRequest,
    LoopEnd, QueueHost, RunnerState, TickReport, MERGE_WORKFLOW,
};
use super::*;
use crate::test_helpers::{
    create_test_conn, insert_test_repo, insert_test_worktree, make_ticket,
    seed_workflow_run_on_worktree,
};
use crate::usage::admission::{
    AdmissionDecision, AdmissionReason, RunSize, RunSizeSource, WindowCheck,
};
use crate::workflow::WorkflowRunStatus;
use crate::worktree::{Worktree, WorktreeManager};

const RUNNER: u32 = 1000;

/// Answers the readiness rule: nothing is merged. The items here have no dependencies, so it
/// is never asked.
struct NoLookup;

impl MergeLookup for NoLookup {
    fn merged_pr_into(&self, _: &Repo, _: &str, _: &str) -> Result<Option<i64>> {
        Ok(None)
    }
    fn closed_as_completed(&self, _: &Repo, _: &str) -> Result<bool> {
        Ok(false)
    }
}

/// One `notify_parked` call: label, reason, sign-off needed, PR number.
type ParkedCall = (String, String, bool, Option<i64>);

struct FakeHost {
    now: Cell<DateTime<Utc>>,
    /// Pids `pid_alive` reports as running.
    alive: RefCell<HashSet<u32>>,
    /// Ids of the items whose ticket runs were launched.
    launches: RefCell<Vec<String>>,
    /// Each `verify-and-merge` launch: the item's id and the inputs passed.
    merge_launches: RefCell<Vec<(String, HashMap<String, String>)>>,
    /// Each `notify_parked` call: label, reason, sign-off needed, PR number.
    parked: RefCell<Vec<ParkedCall>>,
    /// The workflow names `admit` was asked about.
    admitted_workflows: RefCell<Vec<String>>,
    admit_calls: Cell<u32>,
    /// `Some(resets_at)`: admission refuses, naming that reset time.
    refuse: RefCell<Option<Option<DateTime<Utc>>>>,
    launch_fails: Cell<bool>,
    /// The runner's heartbeat as `create_worktree` saw it, one entry per call.
    heartbeats_seen: RefCell<Vec<Option<String>>>,
    /// Seconds the (slow) `create_worktree` takes, as the fake clock sees it.
    worktree_secs: Cell<i64>,
    /// Another runner takes the claim during the first `create_worktree`.
    steal_claim: Cell<bool>,
    lookup: NoLookup,
}

impl FakeHost {
    fn new() -> Self {
        FakeHost {
            now: Cell::new(Utc::now()),
            alive: RefCell::new(HashSet::from([RUNNER])),
            launches: RefCell::default(),
            merge_launches: RefCell::default(),
            parked: RefCell::default(),
            admitted_workflows: RefCell::default(),
            admit_calls: Cell::new(0),
            refuse: RefCell::new(None),
            launch_fails: Cell::new(false),
            heartbeats_seen: RefCell::default(),
            worktree_secs: Cell::new(0),
            steal_claim: Cell::new(false),
            lookup: NoLookup,
        }
    }

    fn advance(&self, secs: i64) {
        self.now
            .set(self.now.get() + chrono::Duration::seconds(secs));
    }
}

fn refusal(resets_at: Option<DateTime<Utc>>) -> AdmissionDecision {
    AdmissionDecision {
        admitted: false,
        forced: false,
        reason: AdmissionReason::FiveHourOver,
        workflow: "ticket-to-pr".into(),
        repo_id: None,
        size: RunSize {
            cost_usd: 1.0,
            duration_secs: 60,
            samples: 0,
            source: RunSizeSource::Default,
        },
        five_hour: Some(WindowCheck {
            estimated_pct: 95.0,
            k: 1.0,
            projected_points: 5.0,
            projected_pct: 100.0,
            threshold_pct: 90.0,
            resets_at: resets_at.map(|t| t.to_rfc3339()),
            resets_at_local: None,
        }),
        seven_day: None,
        checked_at: Utc::now().to_rfc3339(),
        probed: false,
        probe_error: None,
        message: "over the 5-hour threshold".into(),
    }
}

impl QueueHost for FakeHost {
    fn now(&self) -> DateTime<Utc> {
        self.now.get()
    }

    fn sleep(&self, d: Duration) {
        self.advance(d.as_secs() as i64);
    }

    fn pid_alive(&self, pid: u32) -> bool {
        self.alive.borrow().contains(&pid)
    }

    fn lookup(&self) -> &dyn MergeLookup {
        &self.lookup
    }

    fn admit(
        &self,
        _: &Connection,
        _: &Config,
        _: &QueueItem,
        workflow: &str,
        _: &Repo,
    ) -> Result<AdmissionDecision> {
        self.admit_calls.set(self.admit_calls.get() + 1);
        self.admitted_workflows.borrow_mut().push(workflow.into());
        match *self.refuse.borrow() {
            Some(resets_at) => Err(ConductorError::UsageAdmissionRefused(Box::new(refusal(
                resets_at,
            )))),
            None => {
                let mut d = refusal(None);
                d.admitted = true;
                d.workflow = workflow.into();
                Ok(d)
            }
        }
    }

    fn create_worktree(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
    ) -> Result<Worktree> {
        let seen: Option<String> = conn
            .query_row(
                "SELECT heartbeat_at FROM queue_runner WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        self.heartbeats_seen.borrow_mut().push(seen);
        self.advance(self.worktree_secs.get());
        if self.steal_claim.replace(false) {
            conn.execute("UPDATE queue_runner SET pid = 2000 WHERE id = 1", [])
                .unwrap();
        }
        let id = format!("w-{}", item.ticket_source_id);
        let manager = WorktreeManager::new(conn, config);
        if let Ok(wt) = manager.get_by_id(&id) {
            return Ok(wt);
        }
        insert_test_worktree(
            conn,
            &id,
            &item.repo_id,
            &format!("feat-{}", item.ticket_source_id),
            &format!("/tmp/queue-runner-test/{id}"),
        );
        manager.get_by_id(&id)
    }

    fn launch(
        &self,
        conn: &Connection,
        _: &Config,
        request: &LaunchRequest<'_>,
        _: &Repo,
        worktree: &Worktree,
        _: &AdmissionDecision,
    ) -> Result<String> {
        if self.launch_fails.get() {
            return Err(ConductorError::Workflow("spawn failed".into()));
        }
        if request.workflow == MERGE_WORKFLOW {
            self.merge_launches
                .borrow_mut()
                .push((request.item.id.clone(), request.inputs.clone()));
        } else {
            self.launches.borrow_mut().push(request.item.id.clone());
        }
        Ok(seed_workflow_run_on_worktree(
            conn,
            &worktree.id,
            request.workflow,
            WorkflowRunStatus::Running,
            None,
            None,
        ))
    }

    fn pr_number(&self, _: &Repo, _: &str) -> Option<i64> {
        Some(42)
    }

    fn notify_parked(
        &self,
        _: &Connection,
        _: &Config,
        item: &QueueItem,
        reason: &str,
        sign_off_needed: bool,
    ) {
        self.parked.borrow_mut().push((
            item.label(),
            reason.to_string(),
            sign_off_needed,
            item.pr_number,
        ));
    }
}

struct Fixture {
    conn: Connection,
    config: Config,
    /// Holds alpha's checkout, with a `verify-and-merge` that has the `sign_off` input.
    _alpha_dir: tempfile::TempDir,
    host: FakeHost,
    state: RefCell<RunnerState>,
}

impl Fixture {
    /// A queue of `n` tickets in `alpha`, with the runner already claimed by [`RUNNER`].
    fn new(n: usize) -> Self {
        let conn = create_test_conn();
        let alpha_dir = tempfile::tempdir().unwrap();
        crate::test_helpers::write_merge_def(alpha_dir.path(), true);
        insert_test_repo(&conn, "r1", "alpha", alpha_dir.path().to_str().unwrap());
        let config = Config::default();
        let repo = find_repo(&conn, &config, "alpha").unwrap();
        let syncer = TicketSyncer::new(&conn);
        let mut tickets = Vec::new();
        for i in 1..=n {
            let src = i.to_string();
            syncer
                .upsert_tickets(&repo.id, &[make_ticket(&src, &format!("ticket {src}"))])
                .unwrap();
            tickets.push(syncer.get_by_source_id(&repo.id, &src).unwrap());
        }
        add_items(&conn, &repo, &tickets, "main", DEFAULT_WORKFLOW).unwrap();
        let f = Fixture {
            conn,
            config,
            _alpha_dir: alpha_dir,
            host: FakeHost::new(),
            state: RefCell::default(),
        };
        assert_eq!(f.claim(RUNNER), Claim::Claimed);
        f
    }

    fn claim(&self, pid: u32) -> Claim {
        claim(&self.conn, &self.host, &self.config, pid, "test build").unwrap()
    }

    fn tick(&self) -> TickReport {
        tick(
            &self.conn,
            &self.config,
            &self.host,
            RUNNER,
            &mut self.state.borrow_mut(),
        )
        .unwrap()
    }

    fn item(&self, n: usize) -> QueueItem {
        resolve_item(&self.conn, &format!("alpha#{n}")).unwrap()
    }

    fn launches(&self) -> usize {
        self.host.launches.borrow().len()
    }

    fn set_run_status(&self, run_id: &str, status: &str) {
        self.conn
            .execute(
                "UPDATE workflow_runs SET status = :s WHERE id = :id",
                named_params! { ":s": status, ":id": run_id },
            )
            .unwrap();
    }

    /// Give `run_id` a completed `review-pr` child whose aggregator says `approved`.
    fn review(&self, run_id: &str, approved: bool) {
        let wt: String = self
            .conn
            .query_row(
                "SELECT worktree_id FROM workflow_runs WHERE id = ?1",
                [run_id],
                |r| r.get(0),
            )
            .unwrap();
        let review = seed_workflow_run_on_worktree(
            &self.conn,
            &wt,
            "review-pr",
            WorkflowRunStatus::Completed,
            Some(run_id),
            None,
        );
        self.conn
            .execute(
                "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
                 position, started_at, iteration, structured_output) \
                 VALUES (?1, ?2, 'review-aggregator', 'actor', 'completed', 0, \
                 '2026-01-01T00:00:00Z', 0, ?3)",
                rusqlite::params![
                    format!("{review}-agg"),
                    review,
                    format!(r#"{{"markers":[],"context":"c","overall_approved":{approved}}}"#)
                ],
            )
            .unwrap();
    }

    /// A human gate in `run_id`'s tree: waiting, or approved when `waiting` is false.
    fn gate(&self, run_id: &str, waiting: bool) {
        self.conn
            .execute(
                "DELETE FROM workflow_run_steps WHERE id = ?1",
                [format!("{run_id}-gate")],
            )
            .unwrap();
        self.conn
            .execute(
                "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
                 position, started_at, iteration, gate_type, gate_approved_at) \
                 VALUES (?1, ?2, 'plan-approval', 'gate', ?3, 0, '2026-01-01T00:00:00Z', 0, \
                 'human_approval', ?4)",
                rusqlite::params![
                    format!("{run_id}-gate"),
                    run_id,
                    if waiting { "waiting" } else { "completed" },
                    (!waiting).then_some("2026-01-01T00:05:00Z"),
                ],
            )
            .unwrap();
    }

    fn runner(&self) -> runner::RunnerStatus {
        runner_status_with(&self.conn, self.host.now(), 60, &|p| self.host.pid_alive(p)).unwrap()
    }
}

#[test]
fn one_run_at_a_time_and_the_next_starts_when_it_finishes() {
    let f = Fixture::new(3);
    assert_eq!(f.tick().started, vec![f.item(1).id]);
    assert_eq!(f.launches(), 1);
    assert_eq!(f.item(1).state, QueueState::Running);
    assert_eq!(f.item(2).state, QueueState::Ready);
    assert_eq!(f.item(3).state, QueueState::Ready);

    // While the first run is live, polling starts nothing.
    for _ in 0..3 {
        assert!(f.tick().started.is_empty());
    }
    assert_eq!(f.launches(), 1);

    let run = f.item(1).workflow_run_id.unwrap();
    f.set_run_status(&run, "completed");
    f.review(&run, true);
    let report = f.tick();
    // Approved, and the merge lane takes it on in the same tick.
    let first = f.item(1);
    assert_eq!(first.state, QueueState::Merging);
    assert_eq!(first.pr_number, Some(42));
    assert_eq!(report.merges_started, vec![first.id.clone()]);
    assert_eq!(report.started, vec![f.item(2).id]);
    assert_eq!(f.item(2).state, QueueState::Running);
    assert_eq!(f.item(3).state, QueueState::Ready);
    assert_eq!(f.launches(), 2);
}

#[test]
fn max_concurrent_raises_the_cap() {
    let mut f = Fixture::new(3);
    f.config.queue.max_concurrent = 2;
    assert_eq!(f.tick().started.len(), 2);
    assert_eq!(f.item(3).state, QueueState::Ready);
}

#[test]
fn a_run_at_a_plan_gate_frees_the_slot() {
    let f = Fixture::new(2);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.gate(&run, true);

    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Gated);
    assert_eq!(report.started, vec![f.item(2).id]);
    assert_eq!(f.item(2).state, QueueState::Running);

    // Once the gate is approved the item runs again, over the cap for now: nothing starts.
    f.gate(&run, false);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    assert_eq!(f.launches(), 2);
}

#[test]
fn a_restarted_runner_attaches_to_a_live_run_instead_of_starting_it_again() {
    let f = Fixture::new(2);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();

    // The runner dies; a new one takes over with a fresh state and no memory of the launch.
    f.host.alive.borrow_mut().clear();
    f.host.alive.borrow_mut().insert(2000);
    assert_eq!(f.claim(2000), Claim::Claimed);
    *f.state.borrow_mut() = RunnerState::default();
    let report = tick(&f.conn, &f.config, &f.host, 2000, &mut f.state.borrow_mut()).unwrap();
    assert!(report.started.is_empty());
    assert_eq!(f.launches(), 1);
    assert_eq!(f.item(1).workflow_run_id.as_deref(), Some(run.as_str()));
    assert_eq!(f.item(1).state, QueueState::Running);
}

#[test]
fn an_item_with_no_recorded_run_is_matched_to_the_run_in_its_worktree() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    // The runner died after the launch but before recording the run.
    f.conn
        .execute("UPDATE queue_items SET workflow_run_id = NULL", [])
        .unwrap();

    let report = f.tick();
    assert!(report.started.is_empty());
    assert_eq!(f.launches(), 1);
    assert_eq!(f.item(1).workflow_run_id.as_deref(), Some(run.as_str()));
}

#[test]
fn an_item_whose_launch_never_happened_goes_back_to_ready_after_the_grace_period() {
    let f = Fixture::new(1);
    f.tick();
    f.conn
        .execute("UPDATE queue_items SET workflow_run_id = NULL", [])
        .unwrap();
    f.conn.execute("DELETE FROM workflow_runs", []).unwrap();

    // Within the grace period the launch may still be starting: wait.
    f.tick();
    assert_eq!(f.launches(), 1);
    assert!(f.item(1).workflow_run_id.is_none());
    assert_eq!(f.item(1).state, QueueState::Running);

    f.host.advance(120);
    f.tick();
    // Back to ready, then started again in the same tick.
    assert_eq!(f.launches(), 2);
    assert!(f.item(1).workflow_run_id.is_some());
}

#[test]
fn only_one_live_runner_holds_the_claim() {
    let f = Fixture::new(0);
    f.host.alive.borrow_mut().insert(2000);

    assert_eq!(
        f.claim(2000),
        Claim::AlreadyRunning {
            pid: RUNNER,
            heartbeat_at: Some(f.host.now().to_rfc3339()),
        }
    );
    assert!(f.runner().running);
    assert_eq!(f.runner().pid, Some(RUNNER));

    // A dead process's claim is taken over, even with a fresh heartbeat.
    f.host.alive.borrow_mut().remove(&RUNNER);
    assert_eq!(f.claim(2000), Claim::Claimed);
    assert_eq!(f.runner().pid, Some(2000));

    // The old runner finds out at its next tick and does nothing.
    let report = f.tick();
    assert!(report.lost);

    // A live process with a stale heartbeat is taken over too.
    f.host.alive.borrow_mut().insert(RUNNER);
    f.host.advance(3600);
    assert!(!f.runner().running);
    assert_eq!(f.claim(RUNNER), Claim::Claimed);
    assert_eq!(f.runner().pid, Some(RUNNER));

    release(&f.conn, RUNNER).unwrap();
    assert_eq!(f.runner().pid, None);
    assert!(!f.runner().running);
}

#[test]
fn run_loop_does_nothing_while_another_runner_is_live() {
    let f = Fixture::new(1);
    f.host.alive.borrow_mut().insert(2000);
    let end = run_loop(&f.conn, &f.config, &f.host, 2000, "b").unwrap();
    assert_eq!(end, LoopEnd::AlreadyRunning { pid: RUNNER });
    assert_eq!(f.launches(), 0);
}

#[test]
fn admission_refusal_holds_starts_until_the_window_resets() {
    let f = Fixture::new(2);
    let resets = f.host.now() + chrono::Duration::seconds(600);
    *f.host.refuse.borrow_mut() = Some(Some(resets));

    let report = f.tick();
    assert!(report.started.is_empty());
    assert_eq!(f.item(1).state, QueueState::Ready);
    assert_eq!(f.host.admit_calls.get(), 1);
    let status = f.runner();
    assert_eq!(status.admission_hold_until, Some(resets.to_rfc3339()));
    assert_eq!(
        status.admission_message.as_deref(),
        Some("over the 5-hour threshold")
    );

    // Held: no further admission checks before the reset.
    f.host.advance(300);
    f.tick();
    assert_eq!(f.host.admit_calls.get(), 1);

    // After the reset, admission is asked again; admitted, the item starts and the hold goes.
    f.host.advance(301);
    *f.host.refuse.borrow_mut() = None;
    let report = f.tick();
    assert_eq!(report.started, vec![f.item(1).id]);
    assert_eq!(f.host.admit_calls.get(), 2);
    assert_eq!(f.runner().admission_hold_until, None);
}

#[test]
fn admission_refusal_without_a_reset_time_holds_for_fifteen_minutes() {
    let f = Fixture::new(1);
    let now = f.host.now();
    *f.host.refuse.borrow_mut() = Some(None);
    f.tick();
    assert_eq!(
        f.runner().admission_hold_until,
        Some((now + chrono::Duration::seconds(15 * 60)).to_rfc3339())
    );
    assert_eq!(f.item(1).state, QueueState::Ready);
}

#[test]
fn a_run_that_ends_without_approval_fails_the_item_with_a_reason() {
    let mut f = Fixture::new(4);
    f.config.queue.max_concurrent = 2;
    f.tick();
    let run1 = f.item(1).workflow_run_id.unwrap();
    let run2 = f.item(2).workflow_run_id.unwrap();

    // Completed, but no review approved it.
    f.set_run_status(&run1, "completed");
    f.review(&run1, false);
    // Failed with an error.
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'failed', error = 'step build failed' WHERE id = ?1",
            [&run2],
        )
        .unwrap();
    f.tick();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Failed);
    assert!(one.parked_reason.unwrap().contains("approved review"));
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Failed);
    assert!(two.parked_reason.unwrap().contains("step build failed"));
    // Their slots are free: the next two items started.
    assert_eq!(f.item(3).state, QueueState::Running);
    assert_eq!(f.item(4).state, QueueState::Running);
}

#[test]
fn a_cancelled_run_fails_the_item() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.set_run_status(&run, "cancelled");
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Failed);
    assert!(item.parked_reason.unwrap().contains("cancelled"));
}

#[test]
fn a_usage_limit_failure_with_a_resume_pending_keeps_its_slot() {
    let f = Fixture::new(2);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'failed', error = 'usage limit', \
             resume_after = '2099-01-01T00:00:00Z' WHERE id = ?1",
            [&run],
        )
        .unwrap();
    let report = f.tick();
    assert!(report.started.is_empty());
    assert_eq!(f.item(1).state, QueueState::Running);
    assert_eq!(f.launches(), 1);
}

#[test]
fn a_stop_request_ends_the_runner_without_starting_anything() {
    let f = Fixture::new(2);
    // `request_stop` checks the real process table, so claim as this process.
    let me = std::process::id();
    f.host.alive.borrow_mut().remove(&RUNNER);
    f.host.alive.borrow_mut().insert(me);
    assert_eq!(f.claim(me), Claim::Claimed);
    assert_eq!(request_stop(&f.conn, &f.config).unwrap(), Some(me));
    assert!(f.runner().stop_requested_at.is_some());

    let report = tick(&f.conn, &f.config, &f.host, me, &mut f.state.borrow_mut()).unwrap();
    assert!(report.stop);
    assert_eq!(f.launches(), 0);

    // With no runner live there is nothing to stop.
    release(&f.conn, me).unwrap();
    assert_eq!(request_stop(&f.conn, &f.config).unwrap(), None);
}

#[test]
fn a_launch_failure_puts_the_item_back_and_is_reported() {
    let f = Fixture::new(1);
    f.host.launch_fails.set(true);
    let report = f.tick();
    assert!(report.started.is_empty());
    assert!(report.error.unwrap().contains("spawn failed"));
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Ready);
    assert!(item.worktree_id.is_some(), "a retry reuses the worktree");
    assert!(f.runner().last_error.unwrap().contains("spawn failed"));

    f.host.launch_fails.set(false);
    assert_eq!(f.tick().started.len(), 1);
    assert_eq!(f.runner().last_error, None);
}

#[test]
fn heartbeat_advances_between_starts_within_one_tick() {
    let mut f = Fixture::new(2);
    f.config.queue.max_concurrent = 2;
    f.host.worktree_secs.set(100);

    let report = f.tick();
    assert_eq!(report.started.len(), 2);
    let seen = f.host.heartbeats_seen.borrow();
    assert_eq!(seen.len(), 2);
    let first = DateTime::parse_from_rfc3339(seen[0].as_deref().unwrap()).unwrap();
    let second = DateTime::parse_from_rfc3339(seen[1].as_deref().unwrap()).unwrap();
    assert_eq!((second - first).num_seconds(), 100);
}

#[test]
fn claim_taken_mid_tick_stops_further_starts() {
    let mut f = Fixture::new(2);
    f.config.queue.max_concurrent = 2;
    f.host.steal_claim.set(true);

    let report = f.tick();
    assert!(report.lost);
    assert_eq!(report.started, vec![f.item(1).id]);
    assert_eq!(f.launches(), 1);
    assert_eq!(f.item(2).state, QueueState::Ready);
}

// ---------------------------------------------------------------------------------------
// The merge lane (#3496)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// Run item `n` through its ticket run to `approved`, and let the tick that notices it
    /// launch the merge. Returns the merge run's id.
    fn to_merging(&self, n: usize) -> String {
        if self.item(n).workflow_run_id.is_none() {
            self.tick();
        }
        let run = self.item(n).workflow_run_id.unwrap();
        self.set_run_status(&run, "completed");
        self.review(&run, true);
        self.tick();
        let item = self.item(n);
        assert_eq!(item.state, QueueState::Merging, "{item:?}");
        item.merge_run_id.unwrap()
    }

    /// End a merge run as failed, with the failed step's text.
    fn fail_merge(&self, run_id: &str, text: &str) {
        self.conn
            .execute(
                "UPDATE workflow_runs SET status = 'failed', error = 'Step failed after 1 attempts' \
                 WHERE id = ?1",
                [run_id],
            )
            .unwrap();
        crate::test_helpers::insert_test_wf_step(
            &self.conn,
            &format!("{run_id}-step"),
            run_id,
            "check-pr-ready",
            "script",
            "failed",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some(text),
        );
    }
}

#[test]
fn an_approved_item_is_merged_and_its_dependent_starts() {
    let f = Fixture::new(2);
    // #1 blocks #2.
    let (a, b) = (f.item(1).ticket_id, f.item(2).ticket_id);
    f.conn
        .execute(
            "INSERT INTO ticket_dependencies (from_ticket_id, to_ticket_id, dep_type) \
             VALUES (?1, ?2, 'blocks')",
            [&a, &b],
        )
        .unwrap();

    let merge_run = f.to_merging(1);
    assert_eq!(
        *f.host.admitted_workflows.borrow().last().unwrap(),
        MERGE_WORKFLOW
    );
    let launches = f.host.merge_launches.borrow().clone();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].0, f.item(1).id);
    assert!(launches[0].1.is_empty(), "no sign-off was given");
    // The dependent waits while the merge is live.
    assert_eq!(f.item(2).state, QueueState::Pending);
    assert!(f.tick().started.is_empty());

    f.set_run_status(&merge_run, "completed");
    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Merged);
    assert_eq!(f.item(1).parked_reason, None);
    // The same tick's readiness pass unblocks the dependent and starts it.
    assert_eq!(report.started, vec![f.item(2).id]);
    assert_eq!(f.item(2).state, QueueState::Running);
}

#[test]
fn only_one_merge_runs_at_a_time_and_it_is_outside_max_concurrent() {
    let mut f = Fixture::new(2);
    f.config.queue.max_concurrent = 2;
    f.tick();
    for n in [1, 2] {
        let run = f.item(n).workflow_run_id.unwrap();
        f.set_run_status(&run, "completed");
        f.review(&run, true);
    }
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert_eq!(f.item(2).state, QueueState::Approved);
    assert_eq!(f.host.merge_launches.borrow().len(), 1);
    f.tick();
    assert_eq!(f.host.merge_launches.borrow().len(), 1);

    let run = f.item(1).merge_run_id.unwrap();
    f.set_run_status(&run, "completed");
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merged);
    assert_eq!(f.item(2).state, QueueState::Merging);
    assert_eq!(f.host.merge_launches.borrow().len(), 2);
}

#[test]
fn a_live_merge_run_at_a_gate_keeps_the_lane() {
    let f = Fixture::new(2);
    let merge_run = f.to_merging(1);
    f.gate(&merge_run, true);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
}

#[test]
fn a_refused_merge_parks_the_item_with_the_refusal_and_notifies() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.fail_merge(
        &run,
        "Script 'check-pr-ready' exited with code 1\nverify-and-merge: required checks failing: Test",
    );
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert_eq!(
        item.parked_reason.as_deref(),
        Some("verify-and-merge: required checks failing: Test")
    );
    assert_eq!(item.sign_off, None);
    let parked = f.host.parked.borrow();
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].0, "alpha#1");
    assert!(!parked[0].2);
    assert_eq!(parked[0].3, Some(42));
}

#[test]
fn a_refusal_without_the_verify_and_merge_prefix_gets_one() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.fail_merge(&run, "acceptance not met: criterion 2");
    f.tick();
    assert_eq!(
        f.item(1).parked_reason.as_deref(),
        Some("verify-and-merge: acceptance not met: criterion 2")
    );
}

#[test]
fn a_comment_review_parks_for_sign_off_and_approve_merges_it() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.fail_merge(
        &run,
        "Script 'check-pr-ready' exited with code 1\nverify-and-merge: review pipeline changed; a person must approve the PR on GitHub, or re-run with confirm=true",
    );
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert_eq!(item.sign_off, Some(SignOff::Needed));
    assert!(item
        .parked_reason
        .as_deref()
        .unwrap()
        .contains("conductor queue approve alpha#1"));
    {
        let parked = f.host.parked.borrow();
        assert_eq!(parked.len(), 1);
        assert!(parked[0].2, "the notification flags the sign-off");
    }
    // Parked items are left alone.
    f.tick();
    assert_eq!(f.host.merge_launches.borrow().len(), 1);

    let approved = approve_item(&f.conn, &f.config, "alpha#1").unwrap();
    assert_eq!(approved.state, QueueState::Approved);
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Merging);
    let launches = f.host.merge_launches.borrow().clone();
    assert_eq!(launches.len(), 2);
    assert_eq!(
        launches[1].1.get("sign_off").map(String::as_str),
        Some("true")
    );

    let run = item.merge_run_id.unwrap();
    f.set_run_status(&run, "completed");
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merged);
}

#[test]
fn a_cancelled_merge_run_parks_the_item() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.set_run_status(&run, "cancelled");
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert!(item.parked_reason.unwrap().contains("cancelled"));
    assert_eq!(f.host.parked.borrow().len(), 1);
}

#[test]
fn a_merge_run_with_a_usage_limit_resume_pending_stays_merging() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'failed', error = 'usage limit', \
             resume_after = '2099-01-01T00:00:00Z' WHERE id = ?1",
            [&run],
        )
        .unwrap();
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert!(f.host.parked.borrow().is_empty());
}

#[test]
fn an_admission_refusal_holds_the_merge_and_leaves_the_item_approved() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.set_run_status(&run, "completed");
    f.review(&run, true);
    let resets = f.host.now() + chrono::Duration::seconds(600);
    *f.host.refuse.borrow_mut() = Some(Some(resets));

    f.tick();
    assert_eq!(f.item(1).state, QueueState::Approved);
    assert!(f.host.merge_launches.borrow().is_empty());
    assert_eq!(f.runner().admission_hold_until, Some(resets.to_rfc3339()));

    *f.host.refuse.borrow_mut() = None;
    f.host.advance(601);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
}

#[test]
fn a_merge_launch_failure_puts_the_item_back_to_approved() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.set_run_status(&run, "completed");
    f.review(&run, true);
    f.host.launch_fails.set(true);

    let report = f.tick();
    assert!(report.error.unwrap().contains("spawn failed"));
    assert_eq!(f.item(1).state, QueueState::Approved);

    f.host.launch_fails.set(false);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
}

#[test]
fn a_merging_item_with_no_recorded_run_attaches_or_falls_back_to_approved() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.conn
        .execute("UPDATE queue_items SET merge_run_id = NULL", [])
        .unwrap();
    f.tick();
    assert_eq!(f.item(1).merge_run_id.as_deref(), Some(run.as_str()));
    assert_eq!(f.host.merge_launches.borrow().len(), 1);

    // The launch never happened: after the grace period the item goes back and starts again.
    f.conn
        .execute("UPDATE queue_items SET merge_run_id = NULL", [])
        .unwrap();
    f.conn
        .execute(
            "DELETE FROM workflow_runs WHERE workflow_name = 'verify-and-merge'",
            [],
        )
        .unwrap();
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert_eq!(f.host.merge_launches.borrow().len(), 1);
    f.host.advance(120);
    f.tick();
    assert_eq!(f.host.merge_launches.borrow().len(), 2);
    assert!(f.item(1).merge_run_id.is_some());
}

#[test]
fn an_approved_item_without_a_worktree_is_parked() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.set_run_status(&run, "completed");
    f.review(&run, true);
    f.conn
        .execute("UPDATE queue_items SET worktree_id = NULL", [])
        .unwrap();
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert!(item.parked_reason.unwrap().contains("no worktree"));
    assert!(f.host.merge_launches.borrow().is_empty());
}

#[test]
fn a_stop_request_starts_no_merge() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.set_run_status(&run, "completed");
    f.review(&run, true);
    f.conn
        .execute(
            "UPDATE queue_runner SET stop_requested_at = ?1",
            [f.host.now().to_rfc3339()],
        )
        .unwrap();
    let report = f.tick();
    assert!(report.stop);
    assert_eq!(f.item(1).state, QueueState::Approved);
    assert!(f.host.merge_launches.borrow().is_empty());
}
