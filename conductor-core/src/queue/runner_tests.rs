use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection};

use super::follow_up::{CheckOutcome, PendingCheck};
use super::runner::{
    claim, release, request_stop, run_loop, runner_status_with, tick, Claim, LaunchRequest,
    LoopEnd, ParkNotice, QueueEmptySummary, QueueHost, RunnerState, TickReport, MAX_START_FAILURES,
    MERGE_WORKFLOW,
};
use super::slots::{answer_gate_with, mark_gated};
use super::*;
use crate::test_helpers::{
    create_test_conn, insert_test_acceptance_record, insert_test_approval_gate,
    insert_test_pushback_gate, insert_test_pushback_record, insert_test_pushback_stop,
    insert_test_repo, insert_test_review_stop, insert_test_worktree, make_ticket,
    seed_workflow_run_on_worktree, test_review_stop_output,
};
use crate::usage::admission::{
    AdmissionDecision, AdmissionReason, RunSize, RunSizeSource, WindowCheck,
};
use crate::workflow::WorkflowRunStatus;
use crate::worktree::{Worktree, WorktreeManager};

const RUNNER: u32 = 1000;

/// An [`IssueCloser`] for retries that never close an issue.
struct NoClose;

impl IssueCloser for NoClose {
    fn close_issue(&self, _: &str, issue: &str, _: &str) -> Result<()> {
        panic!("closed issue {issue} unexpectedly")
    }
}

/// An [`IssueCloser`] that records each close, or fails it when `fail` is set.
#[derive(Default)]
struct FakeCloser {
    /// `(remote url, issue, comment)` of each close.
    calls: RefCell<Vec<(String, String, String)>>,
    fail: Cell<bool>,
}

impl IssueCloser for FakeCloser {
    fn close_issue(&self, remote_url: &str, issue: &str, comment: &str) -> Result<()> {
        if self.fail.get() {
            return Err(ConductorError::TicketSync("HTTP 403".into()));
        }
        self.calls
            .borrow_mut()
            .push((remote_url.into(), issue.into(), comment.into()));
        Ok(())
    }
}

/// `conductor queue retry <spec> [--from-step <step>]`, which closes no issue.
fn retry_spec(conn: &Connection, spec: &str, from_step: Option<&str>) -> Result<RetryOutcome> {
    let request = RetryRequest::new(None, from_step.map(str::to_string))
        .map_err(ConductorError::InvalidInput)?;
    retry_item(conn, spec, &request, &NoClose)
}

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
    fn merged_pr_of(
        &self,
        _: &Repo,
        _: Option<i64>,
        _: Option<&str>,
        _: &str,
    ) -> Result<Option<i64>> {
        Ok(None)
    }
}

/// One `merged_pr_of` call: `(pr, branch, base)`.
type AskedMerge = (Option<i64>, Option<String>, String);

/// The runner's lookup: nothing closes an issue, and a PR counts as merged outside the queue
/// when its number or branch is in `merged_prs` / `merged_branches` (#3880).
#[derive(Default)]
struct HostLookup {
    merged_prs: RefCell<HashSet<i64>>,
    merged_branches: RefCell<HashSet<String>>,
    fail: Cell<bool>,
    /// `(pr, branch, base)` of each `merged_pr_of` call.
    asked: RefCell<Vec<AskedMerge>>,
    forgets: Cell<u32>,
    /// PRs closed without merging (#3920).
    closed_prs: RefCell<HashSet<i64>>,
}

impl MergeLookup for HostLookup {
    fn merged_pr_into(&self, _: &Repo, _: &str, _: &str) -> Result<Option<i64>> {
        Ok(None)
    }
    fn closed_as_completed(&self, _: &Repo, _: &str) -> Result<bool> {
        Ok(false)
    }
    fn merged_pr_of(
        &self,
        _: &Repo,
        pr: Option<i64>,
        branch: Option<&str>,
        base: &str,
    ) -> Result<Option<i64>> {
        self.asked
            .borrow_mut()
            .push((pr, branch.map(str::to_string), base.to_string()));
        if self.fail.get() {
            return Err(ConductorError::TicketSync("gh unavailable".into()));
        }
        if let Some(n) = pr.filter(|n| self.merged_prs.borrow().contains(n)) {
            return Ok(Some(n));
        }
        if branch.is_some_and(|b| self.merged_branches.borrow().contains(b)) {
            return Ok(Some(pr.unwrap_or(99)));
        }
        Ok(None)
    }
    fn closed_unmerged_pr(&self, _: &Repo, pr: i64) -> Result<bool> {
        Ok(self.closed_prs.borrow().contains(&pr))
    }
    fn forget(&self) {
        self.forgets.set(self.forgets.get() + 1);
    }
}

/// One `notify_parked` call: label, reason, sign-off needed, PR number.
type ParkedCall = (String, String, bool, Option<i64>);

/// What a `notify_parked` call said besides [`ParkedCall`]: run, failed step, dependents.
type ParkDetail = (Option<String>, Option<String>, Vec<String>);

/// Makes the queue runner count as gone.
type StopRunner = fn(&Fixture);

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
    park_details: RefCell<Vec<ParkDetail>>,
    /// Each `resume` call: run id and step (`None`: where the run stopped).
    resumes: RefCell<Vec<(String, Option<String>)>>,
    /// Each `queue.empty` announcement.
    empties: RefCell<Vec<QueueEmptySummary>>,
    /// `admit_resume` refuses, naming this reset time.
    refuse_resume: RefCell<Option<Option<DateTime<Utc>>>>,
    resume_fails: Cell<bool>,
    /// The workflow names `admit` was asked about.
    admitted_workflows: RefCell<Vec<String>>,
    admit_calls: Cell<u32>,
    /// `Some(resets_at)`: admission refuses, naming that reset time.
    refuse: RefCell<Option<Option<DateTime<Utc>>>>,
    /// Admission of these workflows refuses, naming the reset time; asked before `refuse`.
    refuse_workflows: RefCell<HashMap<String, Option<DateTime<Utc>>>>,
    launch_fails: Cell<bool>,
    /// Workflows `admit` reports as not found.
    missing_workflows: RefCell<HashSet<String>>,
    /// The next this-many `create_worktree` calls fail transiently.
    worktree_failures: Cell<u32>,
    /// The runner's heartbeat as `create_worktree` saw it, one entry per call.
    heartbeats_seen: RefCell<Vec<Option<String>>>,
    /// Seconds the (slow) `create_worktree` takes, as the fake clock sees it.
    worktree_secs: Cell<i64>,
    /// Another runner takes the claim during the first `create_worktree`.
    steal_claim: Cell<bool>,
    /// A person approves this run's gate during the next `create_worktree`.
    answer_during_worktree: RefCell<Option<String>>,
    /// The person request kind of each `notify_parked` call (#3891, #3928).
    park_kinds: RefCell<Vec<crate::waits::PersonRequestKind>>,
    /// Ids of the items whose worktree got the new base before a retry after another (#3877).
    base_syncs: RefCell<Vec<String>>,
    /// `sync_worktree_base` fails with this message.
    base_sync_fails: RefCell<Option<String>>,
    /// Ticket fingerprints by source id; a ticket not here is `fp-<source id>` (#3872).
    fingerprints: RefCell<HashMap<String, String>>,
    /// `ticket_fingerprint` fails.
    fingerprint_fails: Cell<bool>,
    /// How many times `ticket_fingerprint` was asked.
    fingerprint_calls: Cell<u32>,
    /// Each check launch: the item's id and the run's id.
    check_launches: RefCell<Vec<(String, String)>>,
    /// The inputs of each `launch_check` call, besides `ticket_id` (#3921).
    check_inputs: RefCell<Vec<HashMap<String, String>>>,
    /// `launch_check` fails.
    check_launch_fails: Cell<bool>,
    /// Each `queue.items_not_ready` announcement: the labels and the dedup key.
    not_ready: RefCell<Vec<(Vec<String>, String)>>,
    /// Each `sync_checkout` call: the repo's id and how many checks had launched before it
    /// (#3979).
    checkout_syncs: RefCell<Vec<(String, usize)>>,
    /// Each `fetch_base` call: the branch and how many fingerprints had been read before it
    /// (#4011).
    base_fetches: RefCell<Vec<(String, u32)>>,
    /// `fetch_base` returns a warning.
    base_fetch_fails: Cell<bool>,
    /// Ids of the items whose base check started (#3934).
    base_checks: RefCell<Vec<String>>,
    /// What every base check gives when polled; `None` keeps it running.
    base_check_outcome: Rc<RefCell<Option<CheckOutcome>>>,
    /// Starting a base check also asks the runner to stop.
    stop_on_base_check: Cell<bool>,
    /// The sleeps left until the base check ends with this outcome.
    base_check_ends_after: RefCell<Option<(u32, CheckOutcome)>>,
    lookup: HostLookup,
}

/// A base check whose outcome the test sets through the host (#3934).
struct FakeBaseCheck(Rc<RefCell<Option<CheckOutcome>>>);

impl PendingCheck for FakeBaseCheck {
    fn poll(&mut self) -> Option<CheckOutcome> {
        self.0.borrow().clone()
    }
}

impl FakeHost {
    fn new() -> Self {
        FakeHost {
            now: Cell::new(Utc::now()),
            alive: RefCell::new(HashSet::from([RUNNER])),
            launches: RefCell::default(),
            merge_launches: RefCell::default(),
            parked: RefCell::default(),
            park_details: RefCell::default(),
            resumes: RefCell::default(),
            empties: RefCell::default(),
            refuse_resume: RefCell::new(None),
            resume_fails: Cell::new(false),
            admitted_workflows: RefCell::default(),
            admit_calls: Cell::new(0),
            refuse: RefCell::new(None),
            refuse_workflows: RefCell::default(),
            launch_fails: Cell::new(false),
            missing_workflows: RefCell::default(),
            worktree_failures: Cell::new(0),
            heartbeats_seen: RefCell::default(),
            worktree_secs: Cell::new(0),
            steal_claim: Cell::new(false),
            answer_during_worktree: RefCell::default(),
            park_kinds: RefCell::default(),
            base_syncs: RefCell::default(),
            base_sync_fails: RefCell::default(),
            fingerprints: RefCell::default(),
            fingerprint_fails: Cell::new(false),
            fingerprint_calls: Cell::new(0),
            check_launches: RefCell::default(),
            check_inputs: RefCell::default(),
            check_launch_fails: Cell::new(false),
            not_ready: RefCell::default(),
            checkout_syncs: RefCell::default(),
            base_fetches: RefCell::default(),
            base_fetch_fails: Cell::new(false),
            base_checks: RefCell::default(),
            base_check_outcome: Rc::new(RefCell::new(Some(CheckOutcome::Passed { note: None }))),
            stop_on_base_check: Cell::new(false),
            base_check_ends_after: RefCell::default(),
            lookup: HostLookup::default(),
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
        let mut ends = self.base_check_ends_after.borrow_mut();
        if let Some((left, outcome)) = ends.as_mut() {
            *left = left.saturating_sub(1);
            if *left == 0 {
                *self.base_check_outcome.borrow_mut() = Some(outcome.clone());
                *ends = None;
            }
        }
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
        if self.missing_workflows.borrow().contains(workflow) {
            return Err(ConductorError::Workflow(format!(
                "Workflow '{workflow}' not found in any of the configured workflow directories"
            )));
        }
        let refused = self
            .refuse_workflows
            .borrow()
            .get(workflow)
            .copied()
            .or(*self.refuse.borrow());
        match refused {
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
        if self.worktree_failures.get() > 0 {
            self.worktree_failures.set(self.worktree_failures.get() - 1);
            return Err(ConductorError::Io(std::io::Error::other("transient")));
        }
        if self.steal_claim.replace(false) {
            conn.execute("UPDATE queue_runner SET pid = 2000 WHERE id = 1", [])
                .unwrap();
        }
        if let Some(run_id) = self.answer_during_worktree.take() {
            let after = answer(conn, config, self, &run_id, true);
            assert_eq!(after, AfterAnswer::Continues);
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

    fn admit_resume(
        &self,
        _: &Connection,
        _: &Config,
        _: &QueueItem,
        _: &crate::workflow::ConductorWorkflowRun,
    ) -> Result<Option<AdmissionDecision>> {
        match *self.refuse_resume.borrow() {
            Some(resets_at) => Err(ConductorError::UsageAdmissionRefused(Box::new(refusal(
                resets_at,
            )))),
            None => Ok(None),
        }
    }

    fn resume(
        &self,
        _: &Connection,
        _: &Config,
        run_id: &str,
        from_step: Option<&str>,
        _: Option<&AdmissionDecision>,
    ) -> Result<()> {
        if self.resume_fails.get() {
            return Err(ConductorError::Workflow("spawn failed".into()));
        }
        self.resumes
            .borrow_mut()
            .push((run_id.to_string(), from_step.map(str::to_string)));
        Ok(())
    }

    fn notify_parked(&self, _: &Connection, _: &Config, item: &QueueItem, notice: &ParkNotice<'_>) {
        self.parked.borrow_mut().push((
            item.label(),
            notice.reason.to_string(),
            matches!(
                notice.kind,
                crate::waits::PersonRequestKind::MergeSignOff { .. }
            ),
            item.pr_number,
        ));
        self.park_details.borrow_mut().push((
            notice.run_id.map(str::to_string),
            notice.failed_step.map(str::to_string),
            notice.dependents.to_vec(),
        ));
        self.park_kinds.borrow_mut().push(notice.kind.clone());
    }

    fn notify_queue_empty(&self, _: &Connection, _: &Config, summary: &QueueEmptySummary) {
        self.empties.borrow_mut().push(summary.clone());
    }

    fn ticket_fingerprint(&self, _: &Connection, _: &Repo, item: &QueueItem) -> Result<String> {
        self.fingerprint_calls.set(self.fingerprint_calls.get() + 1);
        if self.fingerprint_fails.get() {
            return Err(ConductorError::TicketSync("gh unavailable".into()));
        }
        Ok(self
            .fingerprints
            .borrow()
            .get(&item.ticket_source_id)
            .cloned()
            .unwrap_or_else(|| format!("fp-{}", item.ticket_source_id)))
    }

    fn launch_check(
        &self,
        conn: &Connection,
        _: &Config,
        item: &QueueItem,
        repo: &Repo,
        _: &AdmissionDecision,
        inputs: &HashMap<String, String>,
    ) -> Result<String> {
        self.check_inputs.borrow_mut().push(inputs.clone());
        if self.check_launch_fails.get() {
            return Err(ConductorError::Workflow(
                "Workflow 'qualify-ticket-comment' not found".into(),
            ));
        }
        let agent = crate::agent::AgentManager::new(conn)
            .create_run(None, "workflow", None)
            .unwrap();
        let run = crate::workflow::create_workflow_run_with_targets(
            conn,
            CHECK_WORKFLOW,
            None,
            Some(&item.ticket_id),
            Some(&repo.id),
            &agent.id,
            false,
            "manual",
            None,
            None,
            None,
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_runs SET status = 'running' WHERE id = ?1",
            [&run.id],
        )
        .unwrap();
        self.check_launches
            .borrow_mut()
            .push((item.id.clone(), run.id.clone()));
        Ok(run.id.clone())
    }

    fn notify_not_ready(&self, _: &Connection, _: &Config, held: &[QueueItem], dedup_key: &str) {
        self.not_ready.borrow_mut().push((
            held.iter().map(QueueItem::label).collect(),
            dedup_key.to_string(),
        ));
    }

    fn sync_worktree_base(
        &self,
        _: &Connection,
        _: &Config,
        item: &QueueItem,
        _: &Worktree,
    ) -> Result<()> {
        if let Some(message) = self.base_sync_fails.borrow().clone() {
            return Err(ConductorError::InvalidInput(message));
        }
        self.base_syncs.borrow_mut().push(item.id.clone());
        Ok(())
    }

    fn start_base_check(
        &self,
        conn: &Connection,
        _: &Config,
        item: &QueueItem,
        _: &Worktree,
    ) -> Result<Box<dyn PendingCheck>> {
        self.base_checks.borrow_mut().push(item.id.clone());
        if self.stop_on_base_check.get() {
            conn.execute(
                "UPDATE queue_runner SET stop_requested_at = ?1 WHERE id = 1",
                [self.now().to_rfc3339()],
            )?;
        }
        Ok(Box::new(FakeBaseCheck(self.base_check_outcome.clone())))
    }

    fn sync_checkout(&self, _: &Connection, _: &Config, repo: &Repo) -> Vec<String> {
        let launched = self.check_launches.borrow().len();
        self.checkout_syncs
            .borrow_mut()
            .push((repo.id.clone(), launched));
        Vec::new()
    }

    fn fetch_base(&self, _: &Repo, branch: &str) -> Option<String> {
        self.base_fetches
            .borrow_mut()
            .push((branch.to_string(), self.fingerprint_calls.get()));
        self.base_fetch_fails
            .get()
            .then(|| format!("could not fetch '{branch}' from origin: offline"))
    }
}

struct Fixture {
    conn: Connection,
    config: Config,
    /// Holds alpha's checkout, with a `verify-and-merge` that has the `sign_off` input.
    alpha_dir: tempfile::TempDir,
    host: FakeHost,
    state: RefCell<RunnerState>,
}

impl Fixture {
    /// A queue of `n` tickets in `alpha`, with the runner already claimed by [`RUNNER`].
    fn new(n: usize) -> Self {
        Self::with_conn(create_test_conn(), n)
    }

    /// [`Fixture::new`] on an empty database of the test's choice.
    fn with_conn(conn: Connection, n: usize) -> Self {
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
            alpha_dir,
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
fn one_run_at_a_time_and_the_next_starts_when_it_has_merged() {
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
    // The next item waits for that merge: its worktree would lack the PR.
    assert!(report.started.is_empty());
    assert!(f.tick().started.is_empty());
    assert_eq!(f.item(2).state, QueueState::Ready);
    assert_eq!(f.launches(), 1);

    f.set_run_status(&first.merge_run_id.unwrap(), "completed");
    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Merged);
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

    // This run went on without waiting for a slot (its engine doesn't hold it), so the runner
    // only records that it is live again. Nothing more starts.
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
fn a_run_that_ends_without_approval_parks_the_item_with_a_reason() {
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
    assert_eq!(one.state, QueueState::Parked);
    assert_eq!(one.parked_from, Some(ParkedFrom::Run));
    assert!(one.parked_reason.unwrap().contains("approved review"));
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Parked);
    assert!(two.parked_reason.unwrap().contains("step build failed"));
    // Their slots are free: the next two items started.
    assert_eq!(f.item(3).state, QueueState::Running);
    assert_eq!(f.item(4).state, QueueState::Running);
}

impl Fixture {
    /// End item 1's run as `iterate-pr` does after a person answered its review stop: a
    /// blocking review, then an `iterate-pr` child with the stop, the gate and the step that
    /// posts the acceptance. Returns the ticket run.
    fn finish_at_review_stop(&self) -> String {
        self.finish_at_gate(false)
    }

    /// The same at the pushback gate (#3865).
    fn finish_at_pushback_gate(&self) -> String {
        self.finish_at_gate(true)
    }

    fn finish_at_gate(&self, pushback: bool) -> String {
        self.tick();
        let item = self.item(1);
        let run = item.workflow_run_id.unwrap();
        self.review(&run, false);
        let iterate = seed_workflow_run_on_worktree(
            &self.conn,
            &item.worktree_id.unwrap(),
            "iterate-pr",
            WorkflowRunStatus::Completed,
            Some(&run),
            None,
        );
        let output = test_review_stop_output(42, &"a".repeat(40), "false");
        // After the review: it started just now.
        let at = (Utc::now() + chrono::Duration::seconds(5)).to_rfc3339();
        let id = |step: &str| format!("{iterate}-{step}");
        if pushback {
            insert_test_pushback_stop(&self.conn, &id("stop"), &iterate, 1, &at, &output);
            insert_test_pushback_gate(
                &self.conn,
                &id("gate"),
                &iterate,
                2,
                &at,
                "completed",
                Some("devin"),
                Some(&at),
                None,
            );
        } else {
            insert_test_review_stop(&self.conn, &id("stop"), &iterate, 1, &at, &output);
            insert_test_approval_gate(
                &self.conn,
                &id("gate"),
                &iterate,
                2,
                &at,
                "completed",
                Some("devin"),
                Some(&at),
                None,
            );
        }
        let record = if pushback {
            insert_test_pushback_record
        } else {
            insert_test_acceptance_record
        };
        record(&self.conn, &id("record"), &iterate, 3, &at);
        self.set_run_status(&run, "completed");
        run
    }

    /// Item 1 was parked by its run, with no merge started. Returns the reason.
    fn parked_without_a_merge(&self) -> String {
        let item = self.item(1);
        assert_eq!(item.state, QueueState::Parked, "{item:?}");
        assert_eq!(item.parked_from, Some(ParkedFrom::Run));
        assert!(self.host.merge_launches.borrow().is_empty());
        let reason = item.parked_reason.unwrap();
        assert!(
            reason.starts_with("the run completed without an approved review"),
            "{reason}"
        );
        reason
    }
}

#[test]
fn an_approved_review_stop_goes_on_to_the_merge() {
    let f = Fixture::new(1);
    f.finish_at_review_stop();
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Merging, "{item:?}");
    assert_eq!(item.pr_number, Some(42));
    let launches = f.host.merge_launches.borrow().clone();
    assert_eq!(launches.len(), 1);
    assert!(launches[0].1.is_empty(), "it is not a sign-off");
    assert!(f.host.parked.borrow().is_empty());
}

#[test]
fn a_review_stop_that_is_no_acceptance_parks_the_item() {
    // (change to the gate or the steps around it, what the reason names)
    for (sql, cause) in [
        // Rejected (on_reject = continue completes the row).
        (
            "UPDATE workflow_run_steps SET gate_approved_at = NULL \
             WHERE step_name = 'human_approval'",
            None,
        ),
        (
            "UPDATE workflow_run_steps SET gate_approved_by = 'gate_resolver:human_approval' \
             WHERE step_name = 'human_approval'",
            Some("not approved by a person"),
        ),
        (
            "UPDATE workflow_run_steps SET structured_output = \
             json_set(structured_output, '$.review_stop_incomplete', 'true') \
             WHERE step_name = 'review-stop'",
            Some("incomplete review"),
        ),
        (
            "UPDATE workflow_run_steps SET status = 'failed' \
             WHERE step_name = 'record-review-acceptance'",
            Some("not posted on the PR"),
        ),
    ] {
        let f = Fixture::new(1);
        f.finish_at_review_stop();
        f.conn.execute(sql, []).unwrap();
        f.tick();
        let reason = f.parked_without_a_merge();
        match cause {
            Some(cause) => assert!(reason.contains(cause), "{reason}"),
            None => assert_eq!(reason, "the run completed without an approved review"),
        }
    }
}

#[test]
fn a_newer_review_after_an_approved_review_stop_decides() {
    for approved in [false, true] {
        let f = Fixture::new(1);
        let run = f.finish_at_review_stop();
        f.review(&run, approved);
        let later = (Utc::now() + chrono::Duration::seconds(60)).to_rfc3339();
        f.conn
            .execute(
                "UPDATE workflow_runs SET started_at = ?1 WHERE id = \
                 (SELECT id FROM workflow_runs WHERE workflow_name = 'review-pr' \
                  ORDER BY rowid DESC LIMIT 1)",
                [later],
            )
            .unwrap();
        f.tick();
        if approved {
            assert_eq!(f.item(1).state, QueueState::Merging);
        } else {
            assert!(f.parked_without_a_merge().contains("a newer review"));
        }
    }
}

#[test]
fn an_approved_pushback_gate_goes_on_to_the_merge() {
    let f = Fixture::new(1);
    f.finish_at_pushback_gate();
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Merging, "{item:?}");
    assert_eq!(item.pr_number, Some(42));
    let launches = f.host.merge_launches.borrow().clone();
    assert_eq!(launches.len(), 1);
    assert!(launches[0].1.is_empty(), "it is not a sign-off");
}

#[test]
fn a_pushback_gate_that_is_no_acceptance_parks_the_item() {
    for (sql, cause) in [
        (
            "UPDATE workflow_run_steps SET structured_output = \
             json_set(structured_output, '$.review_stop_incomplete', 'true') \
             WHERE step_name = 'pushback-disputed'",
            "incomplete review",
        ),
        (
            "UPDATE workflow_run_steps SET status = 'failed' \
             WHERE step_name = 'record-pushback-acceptance'",
            "not posted on the PR",
        ),
        (
            "UPDATE workflow_runs SET started_at = '2100-01-01T00:00:00Z' \
             WHERE workflow_name = 'review-pr'",
            "a newer review",
        ),
    ] {
        let f = Fixture::new(1);
        f.finish_at_pushback_gate();
        f.conn.execute(sql, []).unwrap();
        f.tick();
        let reason = f.parked_without_a_merge();
        assert!(reason.contains(cause), "{reason}");
    }
}

#[test]
fn a_cancelled_run_parks_the_item() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.set_run_status(&run, "cancelled");
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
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
fn repeated_launch_failures_park_the_item() {
    let f = Fixture::new(1);
    f.host.launch_fails.set(true);
    for _ in 0..MAX_START_FAILURES - 1 {
        f.tick();
        assert_eq!(f.item(1).state, QueueState::Ready);
    }
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert_eq!(item.parked_from, Some(ParkedFrom::Run));
    assert!(item
        .parked_reason
        .unwrap()
        .contains("couldn't start after 5 attempts"));
}

impl Fixture {
    /// Make item `n`'s workflow one the host can't find.
    fn lose_workflow(&self, n: usize) {
        self.conn
            .execute(
                "UPDATE queue_items SET workflow = 'nope' WHERE id = ?1",
                [self.item(n).id],
            )
            .unwrap();
        self.host
            .missing_workflows
            .borrow_mut()
            .insert("nope".into());
    }
}

#[test]
fn an_item_whose_workflow_is_missing_is_parked_and_the_next_item_starts() {
    let f = Fixture::new(2);
    f.lose_workflow(1);
    let report = f.tick();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    assert_eq!(one.parked_from, Some(ParkedFrom::Run));
    let reason = one.parked_reason.unwrap();
    assert!(reason.starts_with("couldn't start: "), "{reason}");
    assert!(reason.contains("Workflow 'nope' not found"), "{reason}");
    assert_eq!(f.host.parked.borrow().len(), 1);
    assert_eq!(f.host.park_details.borrow()[0].0, None);
    assert_eq!(f.item(2).state, QueueState::Running);
    assert_eq!(report.started, vec![f.item(2).id]);
}

#[test]
fn a_parked_start_failure_parks_its_dependents() {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    f.lose_workflow(1);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Parked);
    assert_eq!(two.parked_from, Some(ParkedFrom::Dependency));
    assert_eq!(
        f.host.park_details.borrow()[0].2,
        vec!["alpha#2".to_string()]
    );
}

#[test]
fn a_transient_start_failure_is_retried_then_parked_after_n_failures() {
    let mut f = Fixture::new(2);
    f.config.queue.max_concurrent = 1;
    f.host.worktree_failures.set(u32::MAX);
    let report = f.tick();
    assert!(report.error.is_some());
    assert_eq!(f.item(1).state, QueueState::Ready);
    assert!(f.runner().last_error.is_some());
    // The loop didn't break: item 2 was tried too.
    assert_eq!(f.host.heartbeats_seen.borrow().len(), 2);

    for _ in 1..MAX_START_FAILURES {
        f.tick();
    }
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    assert!(one
        .parked_reason
        .unwrap()
        .contains("couldn't start after 5 attempts"));
    assert_eq!(f.host.parked.borrow().len(), 2, "both items parked");
}

#[test]
fn a_transient_failure_does_not_stop_the_next_item_starting() {
    let mut f = Fixture::new(2);
    f.config.queue.max_concurrent = 1;
    f.host.worktree_failures.set(1);
    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Ready);
    assert_eq!(report.started, vec![f.item(2).id]);
}

#[test]
fn a_start_that_succeeds_resets_the_failure_count() {
    let f = Fixture::new(1);
    f.host.worktree_failures.set(MAX_START_FAILURES - 1);
    for _ in 0..MAX_START_FAILURES - 1 {
        f.tick();
    }
    assert_eq!(f.item(1).state, QueueState::Ready);
    assert_eq!(f.tick().started.len(), 1);
    assert_eq!(f.item(1).state, QueueState::Running);
    assert!(f.host.parked.borrow().is_empty());
    assert!(f.state.borrow().start_failures_is_empty());
}

#[test]
fn retry_requeues_an_item_parked_before_its_run_started() {
    let f = Fixture::new(1);
    f.lose_workflow(1);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);

    f.host.missing_workflows.borrow_mut().clear();
    retry_spec(&f.conn, "alpha#1", None).unwrap();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Pending);
    assert_eq!(one.parked_reason, None);

    f.host.advance(61);
    assert_eq!(f.tick().started, vec![one.id]);
    assert_eq!(f.launches(), 1);
}

#[test]
fn start_failures_are_classified() {
    use super::runner::start_failure_is_transient as t;
    use std::io::{Error, ErrorKind};
    assert!(t(&ConductorError::Database(
        rusqlite::Error::QueryReturnedNoRows
    )));
    assert!(t(&ConductorError::Io(Error::new(ErrorKind::TimedOut, "x"))));
    assert!(!t(&ConductorError::Io(Error::new(
        ErrorKind::NotFound,
        "x"
    ))));
    assert!(!t(&ConductorError::Workflow("missing".into())));
    assert!(!t(&ConductorError::RepoNotFound { slug: "x".into() }));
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
// Answered gates and slots (#3801)
// ---------------------------------------------------------------------------------------

/// Answer the [`Fixture::gate`] of `run_id` as a person would, with a note.
fn answer(
    conn: &Connection,
    config: &Config,
    host: &FakeHost,
    run_id: &str,
    approve: bool,
) -> AfterAnswer {
    let feedback = Some("the note");
    let answer = if approve {
        GateAnswer::Approve {
            feedback,
            selections: None,
        }
    } else {
        GateAnswer::Reject { feedback }
    };
    answer_gate_with(
        conn,
        config,
        run_id,
        Some(&format!("{run_id}-gate")),
        "alice",
        answer,
        host.now(),
        &|p| host.pid_alive(p),
    )
    .unwrap()
    .after
}

impl Fixture {
    fn run_of(&self, n: usize) -> String {
        self.item(n).workflow_run_id.unwrap()
    }

    /// `run_id` stops at a human gate, as the engine records it.
    fn open_gate(&self, run_id: &str) {
        self.gate(run_id, true);
        self.set_run_status(run_id, "waiting");
    }

    fn approve(&self, run_id: &str) -> AfterAnswer {
        answer(&self.conn, &self.config, &self.host, run_id, true)
    }

    /// Start items `1..=n` in turn, each stopping at a gate, and leave item `n + 1` running.
    fn gate_items(&self, n: usize) {
        self.tick();
        for i in 1..=n {
            self.open_gate(&self.run_of(i));
            self.tick();
            assert_eq!(self.item(i).state, QueueState::Gated);
            assert_eq!(self.item(i + 1).state, QueueState::Running);
        }
    }

    fn waiting_for_slot(&self, n: usize) -> Option<WaitingForSlot> {
        let id = self.item(n).id;
        refresh(&self.conn, &self.config, &NoLookup)
            .unwrap()
            .into_iter()
            .find(|e| e.item.id == id)
            .unwrap()
            .waiting_for_slot
    }
}

#[test]
fn an_answered_run_waits_for_a_slot_and_goes_before_ready_items() {
    // How the running item frees its slot.
    for (approve, end) in [
        (true, "cancelled"),
        (false, "cancelled"),
        (true, "gate"),
        (false, "gate"),
        (true, "completed"),
    ] {
        let case = format!("approve {approve}, the other run ends with {end}");
        let f = Fixture::new(3);
        f.gate_items(1);
        let (run1, run2) = (f.run_of(1), f.run_of(2));
        assert_eq!(f.waiting_for_slot(1), None, "{case}");

        let after = answer(&f.conn, &f.config, &f.host, &run1, approve);
        assert_eq!(after, AfterAnswer::WaitsForSlot, "{case}");
        assert!(after.message().unwrap().contains("free queue slot"));
        let (feedback, by): (String, String) = f
            .conn
            .query_row(
                "SELECT gate_feedback, gate_approved_by FROM workflow_run_steps WHERE id = ?1",
                [format!("{run1}-gate")],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((feedback.as_str(), by.as_str()), ("the note", "alice"));

        for _ in 0..2 {
            let report = f.tick();
            assert!(report.started.is_empty(), "{case}");
            assert_eq!(f.item(1).state, QueueState::Gated, "{case}");
            assert_eq!(f.item(2).state, QueueState::Running, "{case}");
        }
        let held = f.waiting_for_slot(1).unwrap();
        assert_eq!(held.run_id, run1, "{case}");
        assert_eq!(held.step_name, "plan-approval", "{case}");

        match end {
            "gate" => f.open_gate(&run2),
            "completed" => {
                f.set_run_status(&run2, "completed");
                f.review(&run2, true);
            }
            status => f.set_run_status(&run2, status),
        }
        let report = f.tick();
        assert_eq!(f.item(1).state, QueueState::Running, "{case}");
        assert!(report.started.is_empty(), "{case}");
        assert_eq!(f.item(3).state, QueueState::Ready, "{case}");
        assert_eq!(f.waiting_for_slot(1), None, "{case}");

        // Granted, but the engine hasn't picked the answer up yet: it keeps the slot.
        assert!(f.tick().started.is_empty(), "{case}");
        assert_eq!(f.item(1).state, QueueState::Running, "{case}");
        assert_eq!(f.launches(), 2, "{case}");
    }
}

#[test]
fn of_two_answered_runs_the_one_answered_first_goes_first() {
    let f = Fixture::new(4);
    f.gate_items(2);
    let (run1, run2, run3) = (f.run_of(1), f.run_of(2), f.run_of(3));
    // The later one in the queue is answered first.
    assert_eq!(f.approve(&run2), AfterAnswer::WaitsForSlot);
    assert_eq!(f.approve(&run1), AfterAnswer::WaitsForSlot);

    f.set_run_status(&run3, "cancelled");
    f.tick();
    assert_eq!(f.item(2).state, QueueState::Running);
    assert_eq!(f.item(1).state, QueueState::Gated);

    f.set_run_status(&run2, "cancelled");
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    assert_eq!(f.item(4).state, QueueState::Ready);
    assert_eq!(f.launches(), 3);
}

#[test]
fn an_answer_does_not_overtake_a_run_answered_earlier() {
    let f = Fixture::new(3);
    f.gate_items(2);
    let (run1, run2, run3) = (f.run_of(1), f.run_of(2), f.run_of(3));
    assert_eq!(f.approve(&run2), AfterAnswer::WaitsForSlot);
    // The slot is free, but the runner hasn't given it to the run that waits for it yet.
    f.set_run_status(&run3, "cancelled");
    set_state(&f.conn, &f.item(3).id, QueueState::Parked, Some("x")).unwrap();
    assert_eq!(f.approve(&run1), AfterAnswer::WaitsForSlot);
    f.tick();
    assert_eq!(f.item(2).state, QueueState::Running);
    assert_eq!(f.item(1).state, QueueState::Gated);
}

#[test]
fn an_answered_run_continues_at_once_with_a_free_slot() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.run_of(1);
    f.open_gate(&run);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Gated);
    assert_eq!(f.approve(&run), AfterAnswer::Continues);
    assert_eq!(AfterAnswer::Continues.message(), None);
    assert_eq!(f.item(1).state, QueueState::Running);
}

#[test]
fn an_answer_the_runner_has_not_seen_the_gate_of_keeps_the_slot() {
    let f = Fixture::new(2);
    f.tick();
    let run = f.run_of(1);
    f.open_gate(&run);
    assert_eq!(f.approve(&run), AfterAnswer::Continues);
    // Nor does a watch pass that saw the gate just before the answer park it behind itself.
    assert!(!mark_gated(&f.conn, &f.item(1).id, &run).unwrap());
    assert!(f.tick().started.is_empty());
    assert_eq!(f.item(1).state, QueueState::Running);
    assert_eq!(f.item(2).state, QueueState::Ready);
}

#[test]
fn an_answered_run_continues_at_once_without_a_runner() {
    let gone: [(&str, StopRunner); 3] = [
        ("released", |f| release(&f.conn, RUNNER).unwrap()),
        ("dead", |f| f.host.alive.borrow_mut().clear()),
        ("stopping", |f| {
            f.conn
                .execute("UPDATE queue_runner SET stop_requested_at = 'now'", [])
                .unwrap();
        }),
    ];
    for (case, go) in gone {
        let f = Fixture::new(2);
        f.gate_items(1);
        go(&f);
        assert_eq!(f.approve(&f.run_of(1)), AfterAnswer::Continues, "{case}");
        assert_eq!(f.item(1).state, QueueState::Running, "{case}");
        assert_eq!(f.item(2).state, QueueState::Running, "{case}");
    }
}

#[test]
fn an_old_heartbeat_alone_does_not_mean_the_runner_is_gone() {
    let f = Fixture::new(2);
    f.gate_items(1);
    f.host.advance(3600);
    assert_eq!(f.approve(&f.run_of(1)), AfterAnswer::WaitsForSlot);
    assert_eq!(f.item(1).state, QueueState::Gated);
}

#[test]
fn an_answer_during_a_worktree_setup_takes_the_slot() {
    let f = Fixture::new(2);
    f.tick();
    let run = f.run_of(1);
    f.open_gate(&run);
    f.host.answer_during_worktree.replace(Some(run));

    let report = f.tick();
    assert!(report.started.is_empty());
    assert_eq!(report.error, None);
    assert_eq!(f.item(1).state, QueueState::Running);
    assert_eq!(f.item(2).state, QueueState::Ready);
    assert_eq!(f.launches(), 1);
    assert!(f.state.borrow().start_failures_is_empty());
}

#[test]
fn an_admission_hold_does_not_stop_an_answered_run() {
    let f = Fixture::new(3);
    f.gate_items(1);
    assert_eq!(f.approve(&f.run_of(1)), AfterAnswer::WaitsForSlot);
    f.conn
        .execute(
            "UPDATE queue_runner SET admission_hold_until = '2099-01-01T00:00:00Z'",
            [],
        )
        .unwrap();
    f.set_run_status(&f.run_of(2), "cancelled");
    assert!(f.tick().started.is_empty());
    assert_eq!(f.item(1).state, QueueState::Running);
    assert_eq!(f.item(3).state, QueueState::Ready);
}

#[test]
fn a_gate_in_a_child_run_is_held_like_the_items_own() {
    let f = Fixture::new(2);
    f.tick();
    let child = seed_workflow_run_on_worktree(
        &f.conn,
        "w-1",
        "iterate-pr",
        WorkflowRunStatus::Running,
        Some(&f.run_of(1)),
        None,
    );
    f.open_gate(&child);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Gated);
    assert_eq!(f.approve(&child), AfterAnswer::WaitsForSlot);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Gated);
    assert_eq!(f.waiting_for_slot(1).unwrap().run_id, child);

    f.set_run_status(&f.run_of(2), "cancelled");
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
}

#[test]
fn gates_of_runs_outside_the_queue_are_not_held() {
    let f = Fixture::new(2);
    f.gate_items(1);
    let other = seed_workflow_run_on_worktree(
        &f.conn,
        "w-1",
        "iterate-pr",
        WorkflowRunStatus::Running,
        None,
        None,
    );
    f.open_gate(&other);
    assert_eq!(f.approve(&other), AfterAnswer::Continues);
    assert_eq!(f.item(1).state, QueueState::Gated);
}

#[test]
fn a_gate_conductor_decided_itself_is_not_held() {
    let f = Fixture::new(2);
    f.gate_items(1);
    let step = format!("{}-gate", f.run_of(1));
    crate::workflow::approve_gate(&f.conn, &step, "gate_resolver:pr_checks", None, None).unwrap();
    assert_eq!(f.waiting_for_slot(1), None);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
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

    /// End a run as `stopped` on purpose (#3747): the run's `error` and the stopping script
    /// step's error are the reason, as runkon records a `FLOW_STOP:` line.
    fn stop_run(&self, run_id: &str, step: &str, reason: &str) {
        self.conn
            .execute(
                "UPDATE workflow_runs SET status = 'stopped', error = ?2, ended_at = ?3 \
                 WHERE id = ?1",
                rusqlite::params![run_id, reason, Utc::now().to_rfc3339()],
            )
            .unwrap();
        crate::test_helpers::insert_test_wf_step(
            &self.conn,
            &format!("{run_id}-{step}"),
            run_id,
            step,
            "script",
            "stopped",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some(reason),
        );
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
    crate::test_helpers::insert_blocks_edge(&f.conn, &a, &b);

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
fn a_merge_whose_workflow_does_not_sync_the_base_keeps_the_lane_at_a_gate() {
    let f = Fixture::new(2);
    let (first, _) = f.merging_and_approved();
    f.open_gate(&first);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert_eq!(f.item(2).state, QueueState::Approved);

    // It never gave the lane up, so its answer has nothing to wait for.
    assert_eq!(f.approve(&first), AfterAnswer::Continues);
    f.tick();
    assert_eq!(f.item(2).state, QueueState::Approved);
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
    assert_eq!(
        *f.host.park_kinds.borrow(),
        vec![crate::waits::PersonRequestKind::Failed]
    );
}

#[test]
fn a_stopped_merge_run_parks_with_its_stop_reason() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.stop_run(
        &run,
        "check-pr-ready",
        "not merged: required checks failing: Test",
    );
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert_eq!(
        item.parked_reason.as_deref(),
        Some("verify-and-merge: not merged: required checks failing: Test")
    );
    assert_eq!(item.sign_off, None);
}

#[test]
fn a_stopped_sign_off_refusal_still_asks_for_sign_off() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.stop_run(
        &run,
        "check-pr-ready",
        "not merged: review pipeline changed; a person must approve the PR on GitHub",
    );
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);
    assert_eq!(f.item(1).sign_off, Some(SignOff::Needed));
}

#[test]
fn a_rejected_gate_parks_the_item_with_the_note_and_never_asks_for_a_sign_off() {
    for note in [
        "the button is cut off on a phone",
        "a person must approve the new colours first",
    ] {
        let f = Fixture::new(1);
        let run = f.to_merging(1);
        f.gate(&run, true);
        f.tick();
        assert_eq!(f.item(1).state, QueueState::Merging);

        f.gate(&run, false);
        f.stop_run(
            &run,
            "record-rejection",
            &format!("not merged: rejected at human_review: {note}"),
        );
        f.tick();
        let item = f.item(1);
        assert_eq!(item.state, QueueState::Parked);
        assert_eq!(item.parked_from, Some(ParkedFrom::Merge));
        assert_eq!(item.sign_off, None, "{note}");
        assert_eq!(
            item.parked_reason,
            Some(format!(
                "verify-and-merge: not merged: rejected at human_review: {note}"
            ))
        );
        assert!(!f.host.parked.borrow()[0].2);
    }
}

#[test]
fn a_stopped_start_run_parks_its_item_with_the_reason() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.stop_run(&run, "check-ready", "nothing to do");
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert_eq!(item.parked_from, Some(ParkedFrom::Run));
    assert_eq!(
        item.parked_reason.as_deref(),
        Some("stopped at check-ready: nothing to do")
    );
    // Parked, never retried on its own: another tick leaves it parked.
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);
    assert_eq!(f.item(1).workflow_run_id.as_deref(), Some(run.as_str()));
}

#[test]
fn a_legacy_stopped_merge_run_parks_with_its_stop_reason() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.fail_merge(
        &run,
        "Script 'check-pr-ready' exited with code 1\nconductor-stop: not merged: required checks failing: Test",
    );
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert_eq!(
        item.parked_reason.as_deref(),
        Some("verify-and-merge: not merged: required checks failing: Test")
    );
    assert_eq!(item.sign_off, None);
}

#[test]
fn a_legacy_stopped_sign_off_refusal_still_asks_for_sign_off() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.fail_merge(
        &run,
        "Script 'check-pr-ready' exited with code 1\nconductor-stop: not merged: review pipeline changed; a person must approve the PR on GitHub",
    );
    f.tick();
    assert_eq!(f.item(1).sign_off, Some(SignOff::Needed));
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
        assert!(matches!(
            f.host.park_kinds.borrow()[0],
            crate::waits::PersonRequestKind::MergeSignOff { .. }
        ));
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
    assert_eq!(launches[1].1.get("ask_sign_off"), None);

    let run = item.merge_run_id.unwrap();
    f.set_run_status(&run, "completed");
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merged);
}

/// The value an input had in the `n`th merge launch (from 0).
fn merge_input(f: &Fixture, n: usize, name: &str) -> Option<String> {
    f.host.merge_launches.borrow()[n].1.get(name).cloned()
}

#[test]
fn a_merge_asks_for_the_sign_off_at_its_gate_when_the_workflow_can() {
    let f = Fixture::new(1);
    crate::test_helpers::write_merge_def_that_asks(f.alpha_dir.path());
    let run = f.to_merging(1);
    assert_eq!(merge_input(&f, 0, "ask_sign_off").as_deref(), Some("true"));
    assert_eq!(merge_input(&f, 0, "sign_off"), None);

    // The gate doesn't park it, and an approval needs no further step.
    f.gate(&run, true);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert!(f.host.parked.borrow().is_empty());
    f.gate(&run, false);
    f.set_run_status(&run, "completed");
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merged);
}

#[test]
fn a_rejected_sign_off_fails_the_item_and_a_retry_asks_again() {
    let f = Fixture::new(1);
    crate::test_helpers::write_merge_def_that_asks(f.alpha_dir.path());
    let run = f.to_merging(1);
    f.stop_run(
        &run,
        "record-rejection",
        "not merged: rejected at human_review: drop the new reviewer",
    );
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert_eq!(item.sign_off, None);
    assert!(item
        .parked_reason
        .unwrap()
        .contains("rejected at human_review: drop the new reviewer"));

    retry_spec(&f.conn, "alpha#1", None).unwrap();
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert_eq!(merge_input(&f, 1, "ask_sign_off").as_deref(), Some("true"));
}

#[test]
fn a_merge_never_passes_ask_sign_off_to_a_workflow_without_it() {
    let f = Fixture::new(1);
    f.to_merging(1);
    assert_eq!(merge_input(&f, 0, "ask_sign_off"), None);

    // Nor when the definition can't be read: the merge is still launched.
    let f = Fixture::new(1);
    std::fs::remove_dir_all(f.alpha_dir.path().join(".conductor")).unwrap();
    f.to_merging(1);
    assert_eq!(merge_input(&f, 0, "ask_sign_off"), None);
}

/// Scripts older than the workflow still refuse: `queue approve` then works as before, and its
/// merge may ask too, for what the sign-off doesn't cover.
#[test]
fn approving_an_item_whose_workflow_asks_passes_both_inputs() {
    let f = Fixture::new(1);
    crate::test_helpers::write_merge_def_that_asks(f.alpha_dir.path());
    let run = f.to_merging(1);
    f.stop_run(
        &run,
        "check-pr-ready",
        "not merged: review pipeline changed; a person must approve, or re-run with confirm=true",
    );
    f.tick();
    assert_eq!(f.item(1).sign_off, Some(SignOff::Needed));
    approve_item(&f.conn, &f.config, "alpha#1").unwrap();
    f.tick();
    assert_eq!(merge_input(&f, 1, "sign_off").as_deref(), Some("true"));
    assert_eq!(merge_input(&f, 1, "ask_sign_off").as_deref(), Some("true"));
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
    assert_eq!(f.state.borrow().merge_hold_until(), Some(resets));

    *f.host.refuse.borrow_mut() = None;
    f.host.advance(601);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert_eq!(f.state.borrow().merge_hold_until(), None);
    assert_eq!(f.runner().admission_hold_until, None);
}

// ---------------------------------------------------------------------------------------
// A hold per kind of launch (#3875)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// How many times admission was asked about `workflow`.
    fn admits_of(&self, workflow: &str) -> usize {
        self.host
            .admitted_workflows
            .borrow()
            .iter()
            .filter(|w| *w == workflow)
            .count()
    }

    /// Item 1 running, then item 2's ticket run refused until `resets` (two slots, so the
    /// refusal comes while item 1 still runs, as in #3875).
    fn refuse_second_ticket(&mut self, resets: DateTime<Utc>) {
        assert_eq!(self.tick().started, vec![self.item(1).id]);
        self.config.queue.max_concurrent = 2;
        self.host
            .refuse_workflows
            .borrow_mut()
            .insert(DEFAULT_WORKFLOW.to_string(), Some(resets));
        assert!(self.tick().started.is_empty());
        assert_eq!(self.item(2).state, QueueState::Ready);
        assert_eq!(self.admits_of(DEFAULT_WORKFLOW), 2);
        assert_eq!(
            self.runner().admission_hold_until,
            Some(resets.to_rfc3339())
        );
    }
}

#[test]
fn a_refused_ticket_run_does_not_hold_a_merge_that_fits() {
    let mut f = Fixture::new(2);
    let resets = f.host.now() + chrono::Duration::seconds(3600);
    f.refuse_second_ticket(resets);

    f.host.advance(120);
    f.finish_approved(1);
    let report = f.tick();
    assert_eq!(report.merges_started, vec![f.item(1).id]);
    assert_eq!(f.item(1).state, QueueState::Merging);
    // The admitted merge leaves the ticket hold in place: item 2 still waits for its reset.
    assert_eq!(f.runner().admission_hold_until, Some(resets.to_rfc3339()));
    assert_eq!(f.state.borrow().merge_hold_until(), None);
    assert_eq!(f.item(2).state, QueueState::Ready);
    assert_eq!(f.admits_of(DEFAULT_WORKFLOW), 2);
}

#[test]
fn a_held_ticket_run_is_not_checked_again_at_every_poll() {
    let mut f = Fixture::new(2);
    let resets = f.host.now() + chrono::Duration::seconds(600);
    f.refuse_second_ticket(resets);

    for _ in 0..5 {
        f.host.advance(100);
        assert!(f.tick().started.is_empty());
    }
    assert_eq!(f.admits_of(DEFAULT_WORKFLOW), 2);

    // After the reset the usual check decides again.
    f.host.refuse_workflows.borrow_mut().clear();
    f.host.advance(101);
    assert_eq!(f.tick().started, vec![f.item(2).id]);
    assert_eq!(f.admits_of(DEFAULT_WORKFLOW), 3);
    assert_eq!(f.runner().admission_hold_until, None);
}

#[test]
fn a_merge_that_does_not_fit_is_refused_and_waits_for_the_reset() {
    let f = Fixture::new(2);
    f.tick();
    f.finish_approved(1);
    let resets = f.host.now() + chrono::Duration::seconds(600);
    f.host
        .refuse_workflows
        .borrow_mut()
        .insert(MERGE_WORKFLOW.to_string(), Some(resets));

    f.tick();
    assert_eq!(f.item(1).state, QueueState::Approved);
    assert!(f.host.merge_launches.borrow().is_empty());
    assert_eq!(f.admits_of(MERGE_WORKFLOW), 1);
    // A refused merge holds merges, and ticket runs too: a ticket run is bigger.
    assert_eq!(f.state.borrow().merge_hold_until(), Some(resets));
    assert_eq!(f.runner().admission_hold_until, Some(resets.to_rfc3339()));

    let calls = f.host.admit_calls.get();
    for _ in 0..5 {
        f.host.advance(100);
        f.tick();
    }
    assert_eq!(
        f.host.admit_calls.get(),
        calls,
        "nothing is checked before the reset"
    );
    assert_eq!(f.item(1).state, QueueState::Approved);

    f.host.refuse_workflows.borrow_mut().clear();
    f.host.advance(101);
    let report = f.tick();
    assert_eq!(report.merges_started, vec![f.item(1).id]);
    assert_eq!(f.state.borrow().merge_hold_until(), None);
    assert_eq!(f.runner().admission_hold_until, None);
}

#[test]
fn a_merge_refusal_keeps_a_later_ticket_hold() {
    let mut f = Fixture::new(2);
    let ticket_resets = f.host.now() + chrono::Duration::seconds(3600);
    f.refuse_second_ticket(ticket_resets);

    f.finish_approved(1);
    let merge_resets = f.host.now() + chrono::Duration::seconds(600);
    f.host
        .refuse_workflows
        .borrow_mut()
        .insert(MERGE_WORKFLOW.to_string(), Some(merge_resets));
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Approved);
    assert_eq!(f.state.borrow().merge_hold_until(), Some(merge_resets));
    assert_eq!(
        f.runner().admission_hold_until,
        Some(ticket_resets.to_rfc3339())
    );

    // The merge's reset ends the merge hold only; the ticket run still waits for its own.
    f.host.refuse_workflows.borrow_mut().remove(MERGE_WORKFLOW);
    f.host.advance(601);
    assert_eq!(f.tick().merges_started, vec![f.item(1).id]);
    assert_eq!(
        f.runner().admission_hold_until,
        Some(ticket_resets.to_rfc3339())
    );
    assert_eq!(f.admits_of(DEFAULT_WORKFLOW), 2);
}

#[test]
fn clearing_the_holds_makes_the_next_launch_checked_again() {
    let mut f = Fixture::new(2);
    let resets = f.host.now() + chrono::Duration::seconds(3600);
    f.refuse_second_ticket(resets);

    // Cleared, the next tick checks again; still refused, it holds again.
    assert!(runner::clear_holds(&f.conn).unwrap());
    assert!(
        !runner::clear_holds(&f.conn).unwrap(),
        "nothing left to clear"
    );
    assert_eq!(f.runner().admission_hold_until, None);
    assert!(f.tick().started.is_empty());
    assert_eq!(f.admits_of(DEFAULT_WORKFLOW), 3);
    assert_eq!(f.runner().admission_hold_until, Some(resets.to_rfc3339()));

    // Cleared once it fits, it starts.
    runner::clear_holds(&f.conn).unwrap();
    f.host.refuse_workflows.borrow_mut().clear();
    assert_eq!(f.tick().started, vec![f.item(2).id]);
}

#[test]
fn clearing_the_holds_ends_a_live_runners_merge_hold() {
    let f = Fixture::new(1);
    f.tick();
    f.finish_approved(1);
    let resets = f.host.now() + chrono::Duration::seconds(3600);
    f.host
        .refuse_workflows
        .borrow_mut()
        .insert(MERGE_WORKFLOW.to_string(), Some(resets));
    f.tick();
    assert_eq!(f.state.borrow().merge_hold_until(), Some(resets));

    assert!(runner::clear_holds(&f.conn).unwrap());
    f.host.refuse_workflows.borrow_mut().clear();
    assert_eq!(f.tick().merges_started, vec![f.item(1).id]);
    assert_eq!(f.admits_of(MERGE_WORKFLOW), 2);
    assert_eq!(f.state.borrow().merge_hold_until(), None);
}

#[test]
fn a_new_claim_clears_the_hold() {
    let f = Fixture::new(1);
    let resets = f.host.now() + chrono::Duration::seconds(3600);
    *f.host.refuse.borrow_mut() = Some(Some(resets));
    f.tick();
    assert_eq!(f.runner().admission_hold_until, Some(resets.to_rfc3339()));

    assert_eq!(f.claim(RUNNER), Claim::Claimed);
    let status = f.runner();
    assert_eq!(status.admission_hold_until, None);
    assert_eq!(status.admission_message, None);
    *f.host.refuse.borrow_mut() = None;
    assert_eq!(f.tick().started, vec![f.item(1).id]);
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

// ---------------------------------------------------------------------------------------
// Holding ready items while a PR merges into their base (#3806)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// End item `n`'s ticket run as completed with an approved review.
    fn finish_approved(&self, n: usize) {
        let run = self.item(n).workflow_run_id.unwrap();
        self.set_run_status(&run, "completed");
        self.review(&run, true);
    }
}

#[test]
fn the_end_of_a_usage_hold_releases_the_merge_but_not_the_next_item() {
    let f = Fixture::new(2);
    f.tick();
    f.finish_approved(1);
    let resets = f.host.now() + chrono::Duration::seconds(600);
    *f.host.refuse.borrow_mut() = Some(Some(resets));
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Approved);
    assert_eq!(f.item(2).state, QueueState::Ready);

    *f.host.refuse.borrow_mut() = None;
    f.host.advance(601);
    let report = f.tick();
    assert_eq!(report.merges_started, vec![f.item(1).id]);
    assert!(report.started.is_empty());
    for _ in 0..3 {
        assert!(f.tick().started.is_empty());
    }
    assert_eq!(f.item(2).state, QueueState::Ready);

    f.set_run_status(&f.item(1).merge_run_id.unwrap(), "completed");
    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Merged);
    assert_eq!(report.started, vec![f.item(2).id]);
}

#[test]
fn a_merge_that_parks_stops_holding_the_next_item() {
    let f = Fixture::new(2);
    let run = f.to_merging(1);
    assert_eq!(f.item(2).state, QueueState::Ready);

    f.fail_merge(&run, "verify-and-merge: required checks failing: Test");
    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);
    assert_eq!(report.started, vec![f.item(2).id]);
}

#[test]
fn a_merge_holds_only_items_with_its_repo_and_base() {
    let mut f = Fixture::new(3);
    f.add_beta(1);
    f.conn
        .execute(
            "UPDATE queue_items SET base_branch = 'release/1.0' WHERE id = ?1",
            [f.item(3).id],
        )
        .unwrap();
    f.tick();
    assert_eq!(f.launches(), 1);
    f.config.queue.max_concurrent = 2;
    f.finish_approved(1);

    // alpha#2 is held; the items queued behind it start.
    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert_eq!(f.item(2).state, QueueState::Ready);
    assert_eq!(report.started, vec![f.item(3).id, f.item_of("beta#1").id]);
    // Three starts and the merge: the held item cost no admission check.
    assert_eq!(f.host.admit_calls.get(), 4);
}

#[test]
fn a_merge_waiting_at_a_gate_lets_the_next_item_start_until_it_is_answered() {
    let f = Fixture::new(3);
    let run = f.to_merging(1);
    f.syncs_base(&run);
    assert!(f.tick().started.is_empty());

    f.open_gate(&run);
    assert_eq!(f.tick().started, vec![f.item(2).id]);
    assert_eq!(f.item(1).state, QueueState::Merging);

    // Answered: the merge goes on, so the next item waits for it again.
    assert_eq!(f.approve(&run), AfterAnswer::Continues);
    f.set_run_status(&f.run_of(2), "cancelled");
    assert!(f.tick().started.is_empty());
    assert_eq!(f.waiting_for_merge(3).unwrap().item_id, f.item(1).id);
}

#[test]
fn a_resume_from_a_step_waits_for_the_merge_too() {
    let mut f = Fixture::new(2);
    f.config.queue.max_concurrent = 2;
    f.tick();
    let run = f.item(2).workflow_run_id.unwrap();
    f.fail_step(&run, "verify", "checks failed", 0);
    let merge_run = f.to_merging(1);
    assert_eq!(f.item(2).state, QueueState::Parked);

    retry_spec(&f.conn, "alpha#2", Some("verify")).unwrap();
    assert!(f.tick().started.is_empty());
    assert!(f.host.resumes.borrow().is_empty());
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Ready);
    assert_eq!(two.resume_from_step.as_deref(), Some("verify"));

    f.set_run_status(&merge_run, "completed");
    assert_eq!(f.tick().started, vec![two.id]);
    assert_eq!(*f.host.resumes.borrow(), vec![(run, Some("verify".into()))]);
}

#[test]
fn a_merge_whose_workflow_is_missing_parks_at_once_and_the_next_item_starts() {
    let f = Fixture::new(2);
    f.tick();
    f.finish_approved(1);
    // Left from a refused merge that `queue approve` signed off on.
    let old_run = f.item(1).workflow_run_id;
    set_merge_run(&f.conn, &f.item(1).id, old_run.as_deref()).unwrap();
    f.host
        .missing_workflows
        .borrow_mut()
        .insert(MERGE_WORKFLOW.into());

    let report = f.tick();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    assert_eq!(one.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(one.sign_off, None);
    let reason = one.parked_reason.unwrap();
    assert!(
        reason.starts_with("couldn't start the merge: ") && reason.contains("not found"),
        "{reason}"
    );
    assert!(report.moved.contains(&one.id));
    assert_eq!(f.host.parked.borrow().len(), 1);
    assert_eq!(f.host.park_details.borrow()[0].0, None, "no run to name");
    assert_eq!(report.started, vec![f.item(2).id]);
}

#[test]
fn a_merge_that_keeps_failing_to_launch_parks_after_the_limit() {
    let f = Fixture::new(2);
    f.tick();
    f.finish_approved(1);
    f.host.launch_fails.set(true);
    for _ in 0..MAX_START_FAILURES - 1 {
        f.tick();
        assert_eq!(f.item(1).state, QueueState::Approved);
        assert_eq!(f.item(2).state, QueueState::Ready);
    }
    f.tick();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    assert_eq!(one.parked_from, Some(ParkedFrom::Merge));
    assert!(one
        .parked_reason
        .unwrap()
        .contains("couldn't start the merge after 5 attempts"));
    assert_eq!(f.host.parked.borrow().len(), 1);

    f.host.launch_fails.set(false);
    assert_eq!(f.tick().started, vec![f.item(2).id]);
    assert!(f.state.borrow().start_failures_is_empty());
}

// ---------------------------------------------------------------------------------------
// Parking, usage-limit windows and retry (#3497)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// `from` blocks `to`: queue items named by label.
    fn block(&self, from: &str, to: &str) {
        let (a, b) = (
            resolve_item(&self.conn, from).unwrap().ticket_id,
            resolve_item(&self.conn, to).unwrap().ticket_id,
        );
        crate::test_helpers::insert_blocks_edge(&self.conn, &a, &b);
    }

    /// Queue `n` more tickets in a second repo, `beta`.
    fn add_beta(&self, n: usize) {
        insert_test_repo(&self.conn, "r2", "beta", "/tmp/queue-beta");
        let repo = find_repo(&self.conn, &self.config, "beta").unwrap();
        let syncer = TicketSyncer::new(&self.conn);
        let mut tickets = Vec::new();
        for i in 1..=n {
            let src = i.to_string();
            syncer
                .upsert_tickets(&repo.id, &[make_ticket(&src, &format!("beta {src}"))])
                .unwrap();
            tickets.push(syncer.get_by_source_id(&repo.id, &src).unwrap());
        }
        add_items(&self.conn, &repo, &tickets, "main", DEFAULT_WORKFLOW).unwrap();
    }

    /// End `run_id` as failed at step `step` with `text`, `ago_secs` seconds ago.
    fn fail_step(&self, run_id: &str, step: &str, text: &str, ago_secs: i64) {
        let ended = Utc::now() - chrono::Duration::seconds(ago_secs);
        self.conn
            .execute(
                "UPDATE workflow_runs SET status = 'failed', error = 'Step failed', \
                 ended_at = ?2 WHERE id = ?1",
                rusqlite::params![run_id, ended.to_rfc3339()],
            )
            .unwrap();
        crate::test_helpers::insert_test_wf_step(
            &self.conn,
            &format!("{run_id}-{step}"),
            run_id,
            step,
            "script",
            "failed",
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some(text),
        );
    }

    fn item_of(&self, label: &str) -> QueueItem {
        resolve_item(&self.conn, label).unwrap()
    }
}

#[test]
fn a_failed_run_parks_its_item_and_dependents_while_an_independent_item_starts() {
    let f = Fixture::new(3);
    f.add_beta(1);
    // alpha#1 blocks alpha#2, which blocks beta#1; alpha#3 is independent.
    f.block("alpha#1", "alpha#2");
    f.block("alpha#2", "beta#1");
    assert_eq!(f.tick().started, vec![f.item(1).id]);
    let run = f.item(1).workflow_run_id.unwrap();
    assert_eq!(f.item(2).state, QueueState::Pending);

    f.fail_step(
        &run,
        "verify",
        "Script 'verify' exited with code 1\nlint failed",
        0,
    );
    let report = f.tick();

    let root = f.item(1);
    assert_eq!(root.state, QueueState::Parked);
    assert_eq!(root.parked_from, Some(ParkedFrom::Run));
    assert_eq!(
        root.parked_reason.as_deref(),
        Some("failed at verify: lint failed")
    );
    for label in ["alpha#2", "beta#1"] {
        let dep = f.item_of(label);
        assert_eq!(dep.state, QueueState::Parked, "{label}");
        assert_eq!(dep.parked_from, Some(ParkedFrom::Dependency), "{label}");
        assert_eq!(dep.parked_on.as_deref(), Some(root.id.as_str()), "{label}");
        assert_eq!(
            dep.parked_reason.as_deref(),
            Some("waiting on alpha#1"),
            "{label}"
        );
    }
    // The independent item took the freed slot in the same tick.
    assert_eq!(report.started, vec![f.item(3).id]);
    assert_eq!(f.item(3).state, QueueState::Running);

    // One notification: the root's, naming the run, the step and its dependents.
    let parked = f.host.parked.borrow();
    assert_eq!(parked.len(), 1, "{parked:?}");
    assert_eq!(parked[0].0, "alpha#1");
    assert_eq!(parked[0].3, Some(42));
    let details = f.host.park_details.borrow();
    assert_eq!(details[0].0.as_deref(), Some(run.as_str()));
    assert_eq!(details[0].1.as_deref(), Some("verify"));
    assert_eq!(
        details[0].2,
        vec!["alpha#2".to_string(), "beta#1".to_string()]
    );
}

#[test]
fn a_usage_limit_failure_stays_running_in_every_window() {
    // 1. `resume_after` recorded.
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.fail_step(&run, "implement", "You've hit your 5-hour limit", 0);
    f.conn
        .execute(
            "UPDATE workflow_runs SET resume_after = '2099-01-01T00:00:00Z' WHERE id = ?1",
            [&run],
        )
        .unwrap();
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    assert_eq!(f.item(2).state, QueueState::Pending);
    assert!(f.host.parked.borrow().is_empty());

    // 2. The hand-off window: `resume_after` cleared, the waiter's pid still on the run.
    f.conn
        .execute(
            "UPDATE workflow_runs SET resume_after = NULL, resume_waiter_pid = ?2 WHERE id = ?1",
            rusqlite::params![run, i64::from(std::process::id())],
        )
        .unwrap();
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    assert!(f.host.parked.borrow().is_empty());

    // 3. The resumed run comes back, completes with an approved review and goes on.
    f.set_run_status(&run, "running");
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    f.set_run_status(&run, "completed");
    f.review(&run, true);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert!(f.host.parked.borrow().is_empty());
}

#[test]
fn a_fresh_usage_limit_failure_with_no_resume_recorded_yet_stays_running_briefly() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    let (parent, started): (String, String) = f
        .conn
        .query_row(
            "SELECT parent_run_id, started_at FROM workflow_runs WHERE id = ?1",
            [&run],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    // The failed agent run that carries the limit text, with a reset an hour away.
    let reset = (Utc::now() + chrono::Duration::hours(1)).timestamp();
    let at = DateTime::parse_from_rfc3339(&started).unwrap() + chrono::Duration::seconds(1);
    crate::test_helpers::insert_test_agent_run_with(
        &f.conn,
        &crate::test_helpers::TestAgentRun {
            id: "limit-agent",
            worktree_id: None,
            session_id: None,
            status: "failed",
            runtime: "claude",
            parent_run_id: Some(&parent),
            started_at: &at.to_rfc3339(),
        },
    );
    f.conn
        .execute(
            "UPDATE agent_runs SET result_text = ?1 WHERE id = 'limit-agent'",
            [format!("Claude AI usage limit reached|{reset}")],
        )
        .unwrap();

    // Failed a moment ago: the engine hasn't recorded `resume_after` yet.
    f.fail_step(&run, "implement", "usage limit", 5);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    assert!(f.host.parked.borrow().is_empty());

    // Ten minutes on with still nothing recorded, it is an ordinary failure.
    f.fail_step(&run, "implement2", "usage limit", 600);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);
    assert_eq!(f.host.parked.borrow().len(), 1);
}

/// Park alpha#1 (failed at `verify`), with alpha#2 and beta#1 parked behind it.
fn parked_chain() -> Fixture {
    let f = Fixture::new(2);
    f.add_beta(1);
    f.block("alpha#1", "alpha#2");
    f.block("alpha#2", "beta#1");
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.fail_step(&run, "verify", "checks failed", 0);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);
    assert_eq!(f.item(2).state, QueueState::Parked);
    f
}

#[test]
fn retry_from_a_step_resumes_the_parked_run_and_the_dependents_follow_the_merge() {
    let f = parked_chain();
    let run = f.item(1).workflow_run_id.unwrap();

    let outcome = retry_spec(&f.conn, "alpha#1", Some("verify")).unwrap();
    assert_eq!(
        outcome.unparked,
        vec!["alpha#2".to_string(), "beta#1".to_string()]
    );
    assert_eq!(outcome.resume_from_step.as_deref(), Some("verify"));
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Ready);
    assert_eq!(one.resume_from_step.as_deref(), Some("verify"));
    assert_eq!(one.parked_reason, None);
    assert_eq!(f.item_of("alpha#2").state, QueueState::Pending);
    assert_eq!(f.item_of("beta#1").state, QueueState::Pending);

    // The runner resumes the same run (not a new one) from the step.
    let report = f.tick();
    assert_eq!(report.started, vec![one.id.clone()]);
    assert_eq!(
        *f.host.resumes.borrow(),
        vec![(run.clone(), Some("verify".into()))]
    );
    assert_eq!(f.launches(), 1, "no new run was launched");
    let running = f.item(1);
    assert_eq!(running.state, QueueState::Running);
    assert_eq!(running.workflow_run_id.as_deref(), Some(run.as_str()));

    // The run still shows the old failure: wait, don't park again.
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    assert_eq!(f.item(1).resume_from_step.as_deref(), Some("verify"));
    assert_eq!(f.host.parked.borrow().len(), 1);

    // The resume marks the run running again (clearing its end time).
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'running', ended_at = NULL WHERE id = ?1",
            [&run],
        )
        .unwrap();
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    assert_eq!(f.item(1).resume_from_step, None);

    f.set_run_status(&run, "completed");
    f.review(&run, true);
    f.tick();
    let merge_run = f.item(1).merge_run_id.unwrap();
    assert_eq!(f.item(2).state, QueueState::Pending);

    f.set_run_status(&merge_run, "completed");
    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Merged);
    // The dependent became ready with the merge, and started.
    assert_eq!(report.started, vec![f.item(2).id]);
    assert_eq!(f.item(2).state, QueueState::Running);
    assert_eq!(f.item_of("beta#1").state, QueueState::Pending);
}

#[test]
fn a_resume_that_fails_again_parks_the_item_again() {
    let f = parked_chain();
    let run = f.item(1).workflow_run_id.unwrap();
    retry_spec(&f.conn, "alpha#1", Some("verify")).unwrap();
    f.tick();
    // The resumed run went live and failed again, later than the retry.
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'running', ended_at = NULL WHERE id = ?1",
            [&run],
        )
        .unwrap();
    f.tick();
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'failed', ended_at = ?2 WHERE id = ?1",
            rusqlite::params![
                run,
                (Utc::now() + chrono::Duration::seconds(5)).to_rfc3339()
            ],
        )
        .unwrap();
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);
    assert_eq!(f.item(1).resume_from_step, None);
    assert_eq!(f.item(2).state, QueueState::Parked);
    assert_eq!(f.host.parked.borrow().len(), 2, "each park is announced");
}

#[test]
fn a_resume_that_never_starts_parks_after_the_grace_period() {
    let f = parked_chain();
    retry_spec(&f.conn, "alpha#1", Some("verify")).unwrap();
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);

    f.host.advance(30);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);

    f.host.advance(120);
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert!(
        item.parked_reason
            .as_deref()
            .unwrap()
            .contains("from step verify didn't start"),
        "{item:?}"
    );
    assert_eq!(f.item(2).state, QueueState::Parked);
}

#[test]
fn a_resume_launch_error_parks_the_item_instead_of_looping() {
    let f = parked_chain();
    retry_spec(&f.conn, "alpha#1", Some("verify")).unwrap();
    f.host.resume_fails.set(true);
    let report = f.tick();
    assert!(report.started.is_empty());
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert!(
        item.parked_reason
            .as_deref()
            .unwrap()
            .contains("resuming from step verify failed: "),
        "{item:?}"
    );
    assert_eq!(f.item(2).state, QueueState::Parked);
    f.tick();
    assert!(f.host.resumes.borrow().is_empty());
}

#[test]
fn a_resume_is_held_by_the_admission_check_and_keeps_its_retry() {
    let f = parked_chain();
    retry_spec(&f.conn, "alpha#1", Some("verify")).unwrap();
    let resets = f.host.now() + chrono::Duration::seconds(600);
    *f.host.refuse_resume.borrow_mut() = Some(Some(resets));

    let report = f.tick();
    assert!(report.started.is_empty());
    assert!(f.host.resumes.borrow().is_empty());
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Ready);
    assert_eq!(item.resume_from_step.as_deref(), Some("verify"));
    assert_eq!(f.runner().admission_hold_until, Some(resets.to_rfc3339()));

    *f.host.refuse_resume.borrow_mut() = None;
    f.host.advance(601);
    f.tick();
    assert_eq!(f.host.resumes.borrow().len(), 1);
}

#[test]
fn retry_without_a_step_starts_a_new_run() {
    let f = parked_chain();
    let old_run = f.item(1).workflow_run_id.unwrap();
    retry_spec(&f.conn, "alpha#1", None).unwrap();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Pending);
    assert_eq!(one.workflow_run_id, None);
    assert!(one.worktree_id.is_some(), "the worktree is reused");
    assert_eq!(f.item(2).state, QueueState::Pending);

    // Readiness decides `ready`, at its next poll.
    f.host.advance(61);
    let report = f.tick();
    assert_eq!(report.started, vec![one.id]);
    assert_eq!(f.launches(), 2);
    assert_ne!(f.item(1).workflow_run_id.unwrap(), old_run);
    assert!(f.host.resumes.borrow().is_empty());
}

#[test]
fn retry_of_a_merge_park_runs_verify_and_merge_again() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.fail_merge(&run, "verify-and-merge: required checks failing: Test");
    f.tick();
    assert_eq!(f.item(1).parked_from, Some(ParkedFrom::Merge));

    let err = retry_spec(&f.conn, "alpha#1", Some("verify"))
        .unwrap_err()
        .to_string();
    assert!(err.contains("reruns from the start"), "{err}");

    retry_spec(&f.conn, "alpha#1", None).unwrap();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Approved);
    assert_eq!(item.merge_run_id, None);
    assert_eq!(item.parked_reason, None);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert_eq!(f.host.merge_launches.borrow().len(), 2);
}

#[test]
fn retry_refuses_what_it_cannot_retry() {
    let f = parked_chain();
    let msg =
        |spec: &str, step: Option<&str>| retry_spec(&f.conn, spec, step).unwrap_err().to_string();

    // A dependency park names its root.
    assert!(msg("alpha#2", None).contains("waits on alpha#1; retry that instead"));
    // A dependent further down names the same root.
    f.tick();
    assert!(msg("beta#1", None).contains("waits on alpha#1"));
    // An unknown step.
    assert!(msg("alpha#1", Some("nope")).contains("step 'nope' not found"));
    // A sign-off park.
    f.conn
        .execute(
            "UPDATE queue_items SET sign_off = 'needed' WHERE ticket_id = ?1",
            [&f.item(1).ticket_id],
        )
        .unwrap();
    assert!(msg("alpha#1", None).contains("conductor queue approve alpha#1"));
    f.conn
        .execute("UPDATE queue_items SET sign_off = NULL", [])
        .unwrap();
    // No run to resume.
    f.conn
        .execute(
            "UPDATE queue_items SET workflow_run_id = NULL WHERE id = ?1",
            [&f.item(1).id],
        )
        .unwrap();
    assert!(msg("alpha#1", Some("verify")).contains("has no run to resume"));
    // A pending item.
    retry_spec(&f.conn, "alpha#1", None).unwrap();
    assert!(msg("alpha#1", None).contains("is pending, not failed"));
}

#[test]
fn reconcile_releases_dependents_when_the_root_is_removed_or_approved() {
    let f = parked_chain();
    remove_item(&f.conn, &f.item(1).id).unwrap();
    let report = parking::reconcile_parked(&f.conn).unwrap();
    assert_eq!(report.unparked, vec![f.item(2).id, f.item_of("beta#1").id]);
    assert_eq!(f.item(2).state, QueueState::Pending);
    assert_eq!(f.item(2).parked_on, None);
    // beta#1 hangs off alpha#2, which is pending again.
    assert_eq!(f.item_of("beta#1").state, QueueState::Pending);
}

#[test]
fn a_dependent_of_two_parked_roots_waits_on_the_other_when_one_is_retried() {
    let f = Fixture::new(3);
    f.block("alpha#1", "alpha#3");
    f.block("alpha#2", "alpha#3");
    for n in [1, 2] {
        crate::queue::park_item(
            &f.conn,
            &f.item(n).id,
            "failed at verify: x",
            ParkedFrom::Run,
            None,
            None,
            None,
        )
        .unwrap();
    }
    parking::reconcile_parked(&f.conn).unwrap();
    assert_eq!(f.item(3).parked_on, Some(f.item(1).id));

    // Re-running the pass changes nothing.
    assert!(parking::reconcile_parked(&f.conn).unwrap().is_empty());

    crate::queue::set_state(&f.conn, &f.item(1).id, QueueState::Pending, None).unwrap();
    parking::reconcile_parked(&f.conn).unwrap();
    let three = f.item(3);
    assert_eq!(three.state, QueueState::Parked);
    assert_eq!(three.parked_on, Some(f.item(2).id));
    assert_eq!(three.parked_reason.as_deref(), Some("waiting on alpha#2"));
}

#[test]
fn reconcile_ends_on_a_dependency_cycle_walks_unqueued_tickets_and_spares_started_items() {
    let f = Fixture::new(4);
    // A cycle between 1 and 2, and 1 -> (unqueued 99) -> 3, and 1 -> 4 which already runs.
    f.block("alpha#1", "alpha#2");
    f.block("alpha#2", "alpha#1");
    let repo = find_repo(&f.conn, &f.config, "alpha").unwrap();
    TicketSyncer::new(&f.conn)
        .upsert_tickets(&repo.id, &[make_ticket("99", "unqueued")])
        .unwrap();
    let mid = TicketSyncer::new(&f.conn)
        .get_by_source_id(&repo.id, "99")
        .unwrap()
        .id;
    for (from, to) in [
        (f.item(1).ticket_id, mid.clone()),
        (mid, f.item(3).ticket_id),
        (f.item(1).ticket_id, f.item(4).ticket_id),
    ] {
        crate::test_helpers::insert_blocks_edge(&f.conn, &from, &to);
    }
    crate::queue::set_state(&f.conn, &f.item(4).id, QueueState::Running, None).unwrap();
    crate::queue::park_item(
        &f.conn,
        &f.item(1).id,
        "failed",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();

    parking::reconcile_parked(&f.conn).unwrap();
    assert_eq!(f.item(2).state, QueueState::Parked);
    assert_eq!(
        f.item(3).state,
        QueueState::Parked,
        "through the unqueued ticket"
    );
    assert_eq!(
        f.item(4).state,
        QueueState::Running,
        "a started item is never parked"
    );
    assert_eq!(f.item(1).parked_from, Some(ParkedFrom::Run));
}

#[test]
fn approving_a_sign_off_park_releases_its_dependents() {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    let run = f.to_merging(1);
    f.fail_merge(
        &run,
        "Script 'check-pr-ready' exited with code 1\nverify-and-merge: review pipeline changed; a person must approve the PR on GitHub",
    );
    f.tick();
    assert_eq!(f.item(2).state, QueueState::Parked);
    assert_eq!(f.item(2).parked_on, Some(f.item(1).id));
    let details = f.host.park_details.borrow().clone();
    assert_eq!(details[0].2, vec!["alpha#2".to_string()]);

    approve_item(&f.conn, &f.config, "alpha#1").unwrap();
    assert_eq!(f.item(2).state, QueueState::Pending);
}

#[test]
fn queue_empty_fires_once_when_the_last_item_is_done() {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    let merge_run = f.to_merging(1);
    f.set_run_status(&merge_run, "completed");
    f.tick();
    assert!(f.host.empties.borrow().is_empty(), "alpha#2 still runs");

    let run = f.item(2).workflow_run_id.unwrap();
    f.fail_step(&run, "verify", "boom", 0);
    f.tick();
    {
        let empties = f.host.empties.borrow();
        assert_eq!(empties.len(), 1, "{empties:?}");
        assert_eq!(empties[0].merged, 1);
        assert_eq!(empties[0].parked, 1);
        assert_eq!(empties[0].parked_tickets, vec!["alpha#2".to_string()]);
        assert_eq!(empties[0].buckets.failed, vec!["alpha#2".to_string()]);
        assert!(
            empties[0].buckets.needs_sign_off.is_empty() && empties[0].buckets.waiting.is_empty()
        );
        // The failure needs a person, so its park was announced too.
        let parked = f.host.parked.borrow();
        assert_eq!(parked.len(), 1, "{parked:?}");
        assert_eq!(parked[0].0, "alpha#2");
    }
    f.tick();
    f.tick();
    assert_eq!(f.host.empties.borrow().len(), 1);

    // A runner started on an idle queue says nothing.
    *f.state.borrow_mut() = RunnerState::default();
    f.tick();
    f.tick();
    assert_eq!(f.host.empties.borrow().len(), 1);

    // Retrying the parked item makes the queue busy again, and empty once more.
    retry_spec(&f.conn, "alpha#2", None).unwrap();
    f.host.advance(61);
    f.tick();
    let run = f.item(2).workflow_run_id.unwrap();
    assert_eq!(f.item(2).state, QueueState::Running);
    f.fail_step(&run, "verify", "boom again", 0);
    f.tick();
    assert_eq!(f.host.empties.borrow().len(), 2);
}

// ---------------------------------------------------------------------------------------
// The merge lane at a gate (#3855)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// Give the merge run `run_id` a workflow that merges a moved base in after its gate.
    fn syncs_base(&self, run_id: &str) {
        self.conn
            .execute(
                "UPDATE workflow_runs SET definition_snapshot = ?2 WHERE id = ?1",
                [run_id, r#"{"body":[{"Script":{"name":"sync-base"}}]}"#],
            )
            .unwrap();
    }

    /// alpha#1 is merging (its run's id is returned first) and alpha#2 is approved behind it.
    fn merging_and_approved(&self) -> (String, String) {
        self.tick();
        // Started by hand: the merge of alpha#1 would hold it.
        let wt = "w-2";
        insert_test_worktree(&self.conn, wt, "r1", "feat-2", "/tmp/queue-runner-test/w-2");
        let run = seed_workflow_run_on_worktree(
            &self.conn,
            wt,
            DEFAULT_WORKFLOW,
            WorkflowRunStatus::Completed,
            None,
            None,
        );
        self.review(&run, true);
        let two = self.item(2).id;
        set_worktree(&self.conn, &two, wt).unwrap();
        set_run(&self.conn, &two, &run).unwrap();
        let first = self.to_merging(1);
        set_state(&self.conn, &two, QueueState::Approved, None).unwrap();
        self.tick();
        assert_eq!(self.item(2).state, QueueState::Approved);
        (first, two)
    }

    /// alpha#1 merges and waits at a gate, and alpha#2 merges past it. Both merge runs.
    fn passed_at_a_gate(&self) -> (String, String) {
        let (first, _) = self.merging_and_approved();
        self.syncs_base(&first);
        self.open_gate(&first);
        self.tick();
        assert_eq!(self.item(2).state, QueueState::Merging);
        let second = self.item(2).merge_run_id.unwrap();
        self.syncs_base(&second);
        (first, second)
    }

    fn waiting_for_merge(&self, n: usize) -> Option<WaitingForMerge> {
        let id = self.item(n).id;
        snapshot(&self.conn, &self.config)
            .unwrap()
            .into_iter()
            .find(|e| e.item.id == id)
            .unwrap()
            .waiting_for_merge
    }

    fn is_held(&self, run_id: &str) -> bool {
        // The hold asks the operating system about the runner, not the fake host; no case here
        // depends on the answer.
        slots::gate_hold(&self.conn, &self.config, &format!("{run_id}-gate")).unwrap()
            != slots::GateHold::Free
    }

    /// The engine acts on the answer.
    fn goes_on(&self, run_id: &str) {
        self.set_run_status(run_id, "running");
    }
}

#[test]
fn another_approved_item_merges_while_a_merge_waits_at_a_gate() {
    let f = Fixture::new(2);
    let (first, second) = f.passed_at_a_gate();
    assert_ne!(first, second);
    assert_eq!(f.item(1).state, QueueState::Merging);
    f.set_run_status(&second, "completed");
    f.tick();
    assert_eq!(f.item(2).state, QueueState::Merged);
    assert_eq!(f.item(1).state, QueueState::Merging);
}

#[test]
fn a_gate_in_a_child_of_the_merge_run_releases_the_lane_too() {
    let f = Fixture::new(2);
    let (first, _) = f.merging_and_approved();
    f.syncs_base(&first);
    let child = seed_workflow_run_on_worktree(
        &f.conn,
        "w-1",
        "iterate-pr",
        WorkflowRunStatus::Running,
        Some(&first),
        None,
    );
    f.open_gate(&child);
    f.tick();
    assert_eq!(f.item(2).state, QueueState::Merging);
    assert_eq!(f.approve(&child), AfterAnswer::WaitsForMerge);
    assert!(f.is_held(&child));
}

#[test]
fn a_gate_that_conductor_decides_keeps_the_lane() {
    let f = Fixture::new(2);
    let (first, _) = f.merging_and_approved();
    f.syncs_base(&first);
    f.open_gate(&first);
    f.conn
        .execute(
            "UPDATE workflow_run_steps SET gate_type = 'pr_approval' WHERE workflow_run_id = ?1",
            [&first],
        )
        .unwrap();
    f.tick();
    assert_eq!(f.item(2).state, QueueState::Approved);
}

#[test]
fn an_answered_merge_is_held_while_another_one_runs() {
    let f = Fixture::new(2);
    let (first, second) = f.passed_at_a_gate();
    assert_eq!(f.waiting_for_merge(1), None);

    assert_eq!(f.approve(&first), AfterAnswer::WaitsForMerge);
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert!(f.is_held(&first));
    let ahead = f.waiting_for_merge(1).unwrap();
    assert_eq!(ahead.item_id, f.item(2).id);
    assert_eq!(ahead.answered_step.as_deref(), Some("plan-approval"));
    f.tick();
    assert!(f.is_held(&first));

    f.set_run_status(&second, "completed");
    assert!(!f.is_held(&first));
    assert_eq!(f.waiting_for_merge(1), None);
}

#[test]
fn a_rejected_merge_waits_for_its_turn_like_an_approved_one() {
    let f = Fixture::new(2);
    let (first, _) = f.passed_at_a_gate();
    let after = answer(&f.conn, &f.config, &f.host, &first, false);
    assert_eq!(after, AfterAnswer::WaitsForMerge);
    assert!(f.is_held(&first));
}

#[test]
fn of_two_answered_merges_the_one_answered_first_goes_first() {
    let f = Fixture::new(2);
    let (first, second) = f.passed_at_a_gate();
    f.open_gate(&second);
    // The second in the queue is answered first.
    assert_eq!(f.approve(&second), AfterAnswer::Continues);
    assert_eq!(f.approve(&first), AfterAnswer::WaitsForMerge);
    assert!(!f.is_held(&second));
    assert!(f.is_held(&first));

    // No gap between the answer, the running engine and the end of the merge.
    f.goes_on(&second);
    assert!(f.is_held(&first));
    f.set_run_status(&second, "completed");
    assert!(!f.is_held(&first));
}

#[test]
fn an_answered_merge_goes_before_a_new_one() {
    let f = Fixture::new(2);
    let (first, _) = f.merging_and_approved();
    f.syncs_base(&first);
    f.open_gate(&first);
    // Answered before the runner's next poll, so the new merge has lost its turn.
    assert_eq!(f.approve(&first), AfterAnswer::Continues);
    let two = f.item(2).id;
    assert!(!lane::claim_merge(&f.conn, &two).unwrap());
    let report = f.tick();
    assert!(report.merges_started.is_empty());
    assert_eq!(report.error, None);
    assert_eq!(f.item(2).state, QueueState::Approved);
    assert!(f.state.borrow().start_failures_is_empty());
}

#[test]
fn a_merge_is_claimed_only_while_its_item_is_approved() {
    let f = Fixture::new(1);
    f.tick();
    let id = f.item(1).id;
    assert!(!lane::claim_merge(&f.conn, &id).unwrap());
    assert_eq!(f.item(1).state, QueueState::Running);
}

// ---------------------------------------------------------------------------------------
// Runs whose engine died (#3855)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// The engine of `run_id` is gone: it started long ago and nobody holds its lease.
    fn kill_engine(&self, run_id: &str) {
        self.conn
            .execute(
                "UPDATE workflow_runs SET lease_until = NULL, owner_token = NULL, \
                 started_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-10 minutes') WHERE id = ?1",
                [run_id],
            )
            .unwrap();
    }

    /// The resumed engine marks `run_id` running and renews its lease.
    fn engine_is_back(&self, run_id: &str) {
        self.conn
            .execute(
                "UPDATE workflow_runs SET status = 'running', error = NULL, ended_at = NULL, \
                 owner_token = 'new', lease_until = datetime('now', '+1 hour') WHERE id = ?1",
                [run_id],
            )
            .unwrap();
    }

    fn resumes(&self) -> Vec<String> {
        self.host
            .resumes
            .borrow()
            .iter()
            .map(|(run, step)| {
                assert_eq!(*step, None);
                run.clone()
            })
            .collect()
    }

    fn gate_status(&self, run_id: &str) -> String {
        self.conn
            .query_row(
                "SELECT status FROM workflow_run_steps WHERE id = ?1",
                [format!("{run_id}-gate")],
                |r| r.get(0),
            )
            .unwrap()
    }
}

#[test]
fn a_ticket_run_that_died_at_its_gate_is_resumed_and_stays_gated() {
    let f = Fixture::new(2);
    f.gate_items(1);
    let run = f.run_of(1);
    f.kill_engine(&run);
    f.tick();
    assert_eq!(f.resumes(), vec![run.clone()]);
    assert_eq!(f.gate_status(&run), "skipped");

    // While the gate opens again the item takes no slot, and nobody claims the run twice.
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Gated);
    f.engine_is_back(&run);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Gated);
    f.open_gate(&run);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Gated);
    assert_eq!(f.resumes().len(), 1);
    assert!(f.host.parked.borrow().is_empty());
}

#[test]
fn a_running_item_whose_engine_died_is_resumed() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.run_of(1);
    f.tick();
    assert!(f.resumes().is_empty(), "a young run without a lease");
    f.kill_engine(&run);
    f.tick();
    f.tick();
    assert_eq!(f.resumes(), vec![run]);
    assert_eq!(f.item(1).state, QueueState::Running);
}

#[test]
fn a_merge_that_died_at_its_gate_is_resumed() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.syncs_base(&run);
    f.open_gate(&run);
    f.kill_engine(&run);
    f.tick();
    f.tick();
    assert_eq!(f.resumes(), vec![run]);
    assert_eq!(f.item(1).state, QueueState::Merging);
}

#[test]
fn a_dead_answered_merge_waits_for_its_turn_before_it_is_resumed() {
    let f = Fixture::new(2);
    let (first, second) = f.passed_at_a_gate();
    f.kill_engine(&first);
    assert_eq!(f.approve(&first), AfterAnswer::WaitsForMerge);
    f.tick();
    assert!(f.resumes().is_empty());

    f.set_run_status(&second, "completed");
    f.tick();
    assert_eq!(f.resumes(), vec![first.clone()]);
    // The answer is kept: the resumed run skips the gate.
    assert_eq!(f.gate_status(&first), "completed");
}

#[test]
fn a_dead_answered_run_waits_for_a_slot_before_it_is_resumed() {
    let f = Fixture::new(2);
    f.gate_items(1);
    let run = f.run_of(1);
    f.kill_engine(&run);
    assert_eq!(f.approve(&run), AfterAnswer::WaitsForSlot);
    f.tick();
    assert!(f.resumes().is_empty());
    f.set_run_status(&f.run_of(2), "cancelled");
    f.tick();
    assert_eq!(f.resumes(), vec![run]);
    assert_eq!(f.item(1).state, QueueState::Running);
}

#[test]
fn a_run_the_dead_parent_reaper_failed_is_resumed_and_not_parked() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.syncs_base(&run);
    f.open_gate(&run);
    f.kill_engine(&run);
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'failed', error = ?2, ended_at = ?3 WHERE id = ?1",
            [
                run.as_str(),
                crate::workflow::manager::takeover::DEAD_PARENT_MSG,
                &Utc::now().to_rfc3339(),
            ],
        )
        .unwrap();
    f.tick();
    assert_eq!(f.resumes(), vec![run]);
    assert_eq!(f.item(1).state, QueueState::Merging);
}

#[test]
fn a_resume_that_never_starts_is_tried_again_and_then_parks_the_item() {
    for launch_fails in [true, false] {
        let f = Fixture::new(1);
        f.tick();
        let run = f.run_of(1);
        f.host.resume_fails.set(launch_fails);
        f.kill_engine(&run);
        // At a gate, so that the limit on automatic resumes doesn't come first.
        f.open_gate(&run);
        for _ in 0..MAX_START_FAILURES {
            let report = f.tick();
            assert_eq!(report.error.is_some(), launch_fails);
            assert_ne!(f.item(1).state, QueueState::Parked);
            // The claim's grace lease ends.
            f.kill_engine(&run);
        }
        f.tick();
        let item = f.item(1);
        assert_eq!(item.state, QueueState::Parked, "{launch_fails}");
        let reason = item.parked_reason.unwrap();
        assert!(reason.contains("didn't start it"), "{reason}");
    }
}

#[test]
fn a_run_resumed_too_often_parks_its_item() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.run_of(1);
    f.conn
        .execute(
            "UPDATE workflow_runs SET iteration = ?2 WHERE id = ?1",
            rusqlite::params![run, f.config.general.auto_resume_limit],
        )
        .unwrap();
    f.kill_engine(&run);
    f.tick();
    assert!(f.resumes().is_empty());
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert!(item.parked_reason.unwrap().contains("automatic resumes"));
}

#[test]
fn a_gate_whose_time_ran_out_while_no_engine_ran_is_not_asked_again() {
    let f = Fixture::new(2);
    f.gate_items(1);
    let run = f.run_of(1);
    f.conn
        .execute(
            "UPDATE workflow_run_steps SET gate_timeout = '72h' WHERE workflow_run_id = ?1",
            [&run],
        )
        .unwrap();
    f.conn
        .execute(
            "UPDATE workflow_run_steps SET started_at = '2020-01-01T00:00:00Z' \
             WHERE workflow_run_id = ?1",
            [&run],
        )
        .unwrap();
    f.kill_engine(&run);
    f.tick();
    assert!(f.resumes().is_empty());
    assert_eq!(f.gate_status(&run), "timed_out");
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Parked);
    assert!(item.parked_reason.unwrap().contains("ran out"));
}

#[test]
fn a_claim_by_another_process_does_not_park_the_item() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.run_of(1);
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'needs_resume' WHERE id = ?1",
            [&run],
        )
        .unwrap();
    let claimed = crate::workflow::claim_needs_resume_runs(&f.conn, &f.config).unwrap();
    assert_eq!(claimed, vec![run]);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    assert!(f.resumes().is_empty());
}

#[test]
fn an_answer_to_a_replaced_gate_is_refused() {
    let f = Fixture::new(2);
    f.gate_items(1);
    let run = f.run_of(1);
    f.kill_engine(&run);
    f.tick();
    let err = answer_gate_with(
        &f.conn,
        &f.config,
        &run,
        Some(&format!("{run}-gate")),
        "alice",
        GateAnswer::Reject { feedback: None },
        f.host.now(),
        &|p| f.host.pid_alive(p),
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("asks again"), "{err}");
    assert_eq!(f.gate_status(&run), "skipped");
}

#[test]
fn an_answer_to_a_dead_run_is_still_held() {
    for (status, error) in [
        ("needs_resume", None),
        (
            "failed",
            Some(crate::workflow::manager::takeover::DEAD_PARENT_MSG),
        ),
    ] {
        let f = Fixture::new(2);
        f.gate_items(1);
        let run = f.run_of(1);
        assert_eq!(f.approve(&run), AfterAnswer::WaitsForSlot);
        f.conn
            .execute(
                "UPDATE workflow_runs SET status = ?2, error = ?3 WHERE id = ?1",
                rusqlite::params![run, status, error],
            )
            .unwrap();
        let held = slots::held_answer(&f.conn, &run).unwrap().unwrap();
        assert_eq!(held.step_name, "plan-approval", "{status}");

        // A step after the gate: the run already acted on the answer.
        f.conn
            .execute(
                "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
                 position, started_at, iteration) \
                 VALUES ('later', ?1, 'implement', 'actor', 'completed', 1, \
                 '2026-01-01T00:10:00Z', 0)",
                [&run],
            )
            .unwrap();
        assert_eq!(slots::held_answer(&f.conn, &run).unwrap(), None, "{status}");
    }
}

#[test]
fn without_a_runner_a_merge_with_no_run_holds_the_lane_only_for_a_moment() {
    for (stale, expected) in [
        (true, AfterAnswer::Continues),
        (false, AfterAnswer::WaitsForMerge),
    ] {
        let f = Fixture::new(2);
        let (first, _) = f.passed_at_a_gate();
        let two = f.item(2).id;
        set_merge_run(&f.conn, &two, None).unwrap();
        if stale {
            f.conn
                .execute(
                    "UPDATE queue_items SET updated_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
                    [&two],
                )
                .unwrap();
        }
        f.host.alive.borrow_mut().clear();
        assert_eq!(f.approve(&first), expected, "stale: {stale}");
    }
}

#[test]
fn a_resumed_run_that_never_reopens_its_gate_is_running_again() {
    let f = Fixture::new(2);
    f.gate_items(1);
    let run = f.run_of(1);
    f.kill_engine(&run);
    f.tick();
    f.engine_is_back(&run);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Gated);
    f.host.advance(121);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
}

// ---------------------------------------------------------------------------------------
// What a retry can do, its refusals and two retries at once (#3848)
// ---------------------------------------------------------------------------------------

/// The actions a retry of alpha#1 offers, with the step of each.
fn retry_options(f: &Fixture) -> Vec<(RetryAction, Option<String>)> {
    retry_plan(&f.conn, &f.item(1))
        .unwrap()
        .expect("alpha#1 failed")
        .options
        .into_iter()
        .map(|o| (o.action, o.from_step))
        .collect()
}

/// alpha#1 failed, with its run failed at no recorded step.
fn failed_without_a_step() -> (Fixture, String) {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'failed', error = 'Not logged in', ended_at = ?2 \
             WHERE id = ?1",
            rusqlite::params![run, Utc::now().to_rfc3339()],
        )
        .unwrap();
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);
    (f, run)
}

fn refusal_code(err: ConductorError) -> &'static str {
    match err {
        ConductorError::QueueRetryRefused(r) => {
            assert!(!r.message.is_empty());
            r.reason.code()
        }
        other => panic!("not a retry refusal: {other:?}"),
    }
}

/// Assert that `request` for `item_id` is refused with `code` and leaves the row as it was.
#[track_caller]
fn assert_refused(f: &Fixture, item_id: &str, request: &RetryRequest, code: &str) {
    let before = format!("{:?}", get_item(&f.conn, item_id).unwrap());
    let err = retry_item_by_id(&f.conn, item_id, request, &NoClose).unwrap_err();
    assert_eq!(refusal_code(err), code, "{request:?}");
    let after = format!("{:?}", get_item(&f.conn, item_id).unwrap());
    assert_eq!(after, before, "{request:?}");
}

#[test]
fn a_retry_recommends_resuming_at_the_failed_step() {
    let f = parked_chain();
    let plan = retry_plan(&f.conn, &f.item(1)).unwrap().unwrap();
    assert_eq!(
        retry_options(&f),
        [
            (RetryAction::Resume, Some("verify".to_string())),
            (RetryAction::StartOver, None),
        ]
    );
    assert_eq!(
        plan.options[0].description,
        "Resumes the run from step verify. Earlier finished steps are kept."
    );
    assert_eq!(
        plan.options[1].description,
        "Starts the ticket over with a new run in the same worktree."
    );
    assert_eq!(
        plan.command("alpha#1"),
        "conductor queue retry alpha#1 --from-step verify"
    );
}

#[test]
fn a_failure_in_a_child_run_resumes_at_the_step_that_called_it() {
    let f = Fixture::new(1);
    f.tick();
    let item = f.item(1);
    let run = item.workflow_run_id.unwrap();
    let child = seed_workflow_run_on_worktree(
        &f.conn,
        &item.worktree_id.unwrap(),
        "iterate-pr",
        WorkflowRunStatus::Failed,
        Some(run.as_str()),
        None,
    );
    f.fail_step(&child, "address-reviews", "boom", 0);
    f.fail_step(&run, "workflow:iterate-pr", "child failed", 0);
    f.tick();
    let reason = f.item(1).parked_reason.unwrap();
    assert!(reason.contains("address-reviews"), "{reason}");
    let step = Some("workflow:iterate-pr".to_string());
    assert_eq!(retry_options(&f)[0], (RetryAction::Resume, step.clone()));

    // The recommended step is one the resume takes.
    let outcome = retry_item_by_id(
        &f.conn,
        &f.item(1).id,
        &RetryRequest::Resume(None),
        &NoClose,
    )
    .unwrap();
    assert_eq!(outcome.resume_from_step, step);
}

#[test]
fn a_run_that_died_without_a_failed_step_resumes_at_its_newest_unfinished_one() {
    let (f, run) = failed_without_a_step();
    assert_eq!(retry_options(&f), [(RetryAction::StartOver, None)]);

    for (i, (step, status)) in [
        ("plan", "completed"),
        ("implement", "running"),
        ("lint", "skipped"),
    ]
    .into_iter()
    .enumerate()
    {
        crate::test_helpers::insert_test_wf_step(
            &f.conn,
            &format!("{run}-{step}"),
            &run,
            step,
            "actor",
            status,
            i as i64,
            &format!("2026-01-01T00:00:0{i}Z"),
            None,
            None,
        );
    }
    assert_eq!(
        retry_options(&f)[0],
        (RetryAction::Resume, Some("implement".to_string()))
    );
}

#[test]
fn a_run_that_cannot_be_resumed_only_starts_over() {
    let only_start_over: [(RetryAction, Option<String>); 1] = [(RetryAction::StartOver, None)];
    let resume = RetryRequest::Resume(Some("verify".to_string()));
    for status in ["completed", "cancelled", "running"] {
        let f = parked_chain();
        let item = f.item(1);
        f.set_run_status(item.workflow_run_id.as_deref().unwrap(), status);
        assert_eq!(retry_options(&f), only_start_over, "{status}");
        assert_refused(&f, &item.id, &resume, "queue_retry_unavailable");
        assert_refused(
            &f,
            &item.id,
            &RetryRequest::Resume(None),
            "queue_retry_unavailable",
        );
    }

    for lost in [
        "DELETE FROM workflow_runs",
        "UPDATE queue_items SET workflow_run_id = NULL",
        "DELETE FROM worktrees",
        "UPDATE queue_items SET worktree_id = NULL",
    ] {
        let f = parked_chain();
        f.conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        f.conn.execute(lost, []).unwrap();
        assert_eq!(retry_options(&f), only_start_over, "{lost}");
        assert_refused(&f, &f.item(1).id, &resume, "queue_retry_unavailable");
    }

    // A legacy `failed` row.
    let f = parked_chain();
    f.conn
        .execute(
            "UPDATE queue_items SET state = 'failed', parked_from = NULL WHERE id = ?1",
            [&f.item(1).id],
        )
        .unwrap();
    assert_eq!(retry_options(&f), only_start_over);
}

#[test]
fn a_failed_merge_only_runs_the_merge_checks_again() {
    let f = Fixture::new(1);
    let run = f.to_merging(1);
    f.fail_merge(&run, "verify-and-merge: required checks failing: Test");
    f.tick();
    assert_eq!(retry_options(&f), [(RetryAction::MergeAgain, None)]);

    let id = f.item(1).id;
    for request in [
        RetryRequest::StartOver,
        RetryRequest::Resume(None),
        RetryRequest::Resume(Some("verify".to_string())),
    ] {
        assert_refused(&f, &id, &request, "queue_retry_unavailable");
    }
    let outcome = retry_item_by_id(&f.conn, &id, &RetryRequest::MergeAgain, &NoClose).unwrap();
    assert_eq!(outcome.item.state, QueueState::Approved);
    assert_eq!(outcome.action, RetryAction::MergeAgain);
    let message = outcome.message(false);
    assert!(
        message.contains("verify-and-merge runs again")
            && message.contains("The queue runner isn't running"),
        "{message}"
    );
}

#[test]
fn a_retry_is_refused_with_a_code_in_every_other_state() {
    let f = parked_chain();
    let all = [
        RetryRequest::Default,
        RetryRequest::MergeAgain,
        RetryRequest::StartOver,
        RetryRequest::Resume(None),
    ];
    let root = f.item(1);
    let dependent = f.item(2);
    assert_eq!(retry_plan(&f.conn, &dependent).unwrap(), None);
    for request in &all {
        assert_refused(&f, &dependent.id, request, "queue_item_waiting");
    }
    let err =
        retry_item_by_id(&f.conn, &dependent.id, &RetryRequest::Default, &NoClose).unwrap_err();
    assert!(err.to_string().contains("alpha#1"), "{err}");

    assert_refused(
        &f,
        &root.id,
        &RetryRequest::MergeAgain,
        "queue_retry_unavailable",
    );
    assert_refused(
        &f,
        &root.id,
        &RetryRequest::Resume(Some("nope".to_string())),
        "queue_retry_unavailable",
    );

    set_sign_off(&f.conn, &root.id, Some(SignOff::Needed)).unwrap();
    assert_eq!(retry_plan(&f.conn, &f.item(1)).unwrap(), None);
    for request in &all {
        assert_refused(&f, &root.id, request, "queue_item_needs_sign_off");
        assert_refused(&f, &dependent.id, request, "queue_item_waiting");
    }
    // A retry of the root would be refused too, so the dependent is told to approve it.
    let err =
        retry_item_by_id(&f.conn, &dependent.id, &RetryRequest::Default, &NoClose).unwrap_err();
    assert!(
        err.to_string()
            .contains("`conductor queue approve alpha#1`"),
        "{err}"
    );
    set_sign_off(&f.conn, &root.id, None).unwrap();

    for state in QueueState::ALL {
        if matches!(state, QueueState::Parked | QueueState::Failed) {
            continue;
        }
        set_state(&f.conn, &root.id, state, None).unwrap();
        let item = get_item(&f.conn, &root.id).unwrap();
        assert_eq!(retry_plan(&f.conn, &item).unwrap(), None, "{state}");
        for request in &all {
            assert_refused(&f, &root.id, request, "queue_item_not_failed");
        }
    }

    // Only an item's own ID names it: "1" is a ticket here.
    for id in ["nope", "1", "alpha#1"] {
        let err = retry_item_by_id(&f.conn, id, &RetryRequest::Default, &NoClose).unwrap_err();
        assert_eq!(refusal_code(err), "queue_item_not_found");
    }
}

#[test]
fn a_retry_request_refuses_a_step_that_does_not_fit_the_action() {
    let step = || Some("verify".to_string());
    assert_eq!(RetryRequest::new(None, None), Ok(RetryRequest::Default));
    for action in [None, Some(RetryAction::Resume)] {
        assert_eq!(
            RetryRequest::new(action, step()),
            Ok(RetryRequest::Resume(step()))
        );
        assert!(RetryRequest::new(action, Some(" ".to_string())).is_err());
    }
    assert_eq!(
        RetryRequest::new(Some(RetryAction::Resume), None),
        Ok(RetryRequest::Resume(None))
    );
    for action in [RetryAction::MergeAgain, RetryAction::StartOver] {
        assert!(RetryRequest::new(Some(action), None).is_ok());
        let err = RetryRequest::new(Some(action), step()).unwrap_err();
        assert!(err.contains(action.as_str()), "{err}");
    }
}

#[test]
fn a_retry_of_an_item_that_failed_again_since_is_refused() {
    let f = parked_chain();
    let seen = f.item(1);
    retry_spec(&f.conn, "alpha#1", None).unwrap();
    park_item(
        &f.conn,
        &seen.id,
        "failed at plan: other",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
    let before = format!("{:?}", f.item(1));
    let err = retry::retry_loaded(&f.conn, &seen, &RetryRequest::Default, &NoClose).unwrap_err();
    assert_eq!(refusal_code(err), "queue_item_changed");
    assert_eq!(format!("{:?}", f.item(1)), before);
}

#[test]
fn two_retries_at_once_start_one_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("conductor.db");
    let f = Fixture::with_conn(crate::test_helpers::open_test_db_file(&db), 1);
    let id = f.item(1).id;
    park_item(&f.conn, &id, "failed", ParkedFrom::Run, None, None, None).unwrap();

    let start = std::sync::Barrier::new(2);
    let results: Vec<Result<RetryOutcome>> = std::thread::scope(|s| {
        let retries: Vec<_> = (0..2)
            .map(|_| {
                s.spawn(|| {
                    let conn = crate::db::open_database(&db).unwrap();
                    start.wait();
                    retry_item_by_id(&conn, &id, &RetryRequest::Default, &NoClose)
                })
            })
            .collect();
        retries.into_iter().map(|t| t.join().unwrap()).collect()
    });

    let mut refused: Vec<&str> = Vec::new();
    for result in results {
        if let Err(e) = result {
            refused.push(refusal_code(e));
        }
    }
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(
        ["queue_item_changed", "queue_item_not_failed"].contains(&refused[0]),
        "{refused:?}"
    );
    assert_eq!(f.tick().started, vec![id]);
    f.tick();
    assert_eq!(f.launches(), 1);
}

#[test]
fn an_older_versions_waiting_reason_is_rewritten_without_a_new_park() {
    let f = parked_chain();
    f.conn
        .execute(
            "UPDATE queue_items SET parked_reason = 'waiting on parked alpha#1' \
             WHERE parked_from = 'dependency'",
            [],
        )
        .unwrap();
    let report = parking::reconcile_parked(&f.conn).unwrap();
    assert!(report.is_empty(), "{report:?}");
    for label in ["alpha#2", "beta#1"] {
        let item = f.item_of(label);
        assert_eq!(item.parked_reason.as_deref(), Some("waiting on alpha#1"));
        assert_eq!(item.shown_state(), "waiting");
        assert_eq!(item.state, QueueState::Parked);
    }
}

// ---------------------------------------------------------------------------------------
// A run that found its ticket already fixed (#3891)
// ---------------------------------------------------------------------------------------

const FIXED_BY: &str = "d0e341df (#3624)";
const EVIDENCE: &str = "https://github.com/test/repo/issues/1#issuecomment-9";

impl Fixture {
    /// End item `n`'s run as `ticket-to-pr` does when its plan finds the ticket already fixed:
    /// a plan with `already_fixed` and `fixed_by`, then (with `report`) `report-already-fixed`
    /// with its marker and `comment_url`. Returns the run.
    fn finish_already_fixed(&self, n: usize, report: bool) -> String {
        let run = self.item(n).workflow_run_id.unwrap();
        let step = |name: &str, role: &str, position: i64, markers: &str, output: String| {
            self.conn
                .execute(
                    "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
                     position, started_at, iteration, markers_out, structured_output) \
                     VALUES (?1, ?2, ?3, ?4, 'completed', ?5, '2026-01-01T00:00:00Z', 0, ?6, ?7)",
                    rusqlite::params![
                        format!("{run}-{name}"),
                        run,
                        name,
                        role,
                        position,
                        markers,
                        output
                    ],
                )
                .unwrap();
        };
        step(
            "plan",
            "actor",
            0,
            r#"["already_fixed"]"#,
            serde_json::json!({
                "tasks": [],
                "summary": "Already fixed",
                "already_fixed": "- Item one: `src/a.rs:12` does it",
                "fixed_by": FIXED_BY,
            })
            .to_string(),
        );
        if report {
            step(
                "report-already-fixed",
                "script",
                1,
                r#"["already_fixed"]"#,
                serde_json::json!({
                    "markers": ["already_fixed"],
                    "context": "No change needed",
                    "comment_url": EVIDENCE,
                })
                .to_string(),
            );
        }
        self.set_run_status(&run, "completed");
        run
    }

    /// alpha#1's run found it already fixed, with alpha#2 waiting on it.
    fn already_fixed_with_a_dependent() -> (Self, String) {
        let f = Fixture::new(2);
        f.block("alpha#1", "alpha#2");
        f.tick();
        assert_eq!(f.item(1).state, QueueState::Running);
        let run = f.finish_already_fixed(1, true);
        f.tick();
        (f, run)
    }
}

/// Check that the item's person request in a snapshot agrees with `needs_person` (#3924): it
/// needs a person exactly when `needs_person` says so, and is set exactly then unless a claim
/// holds it.
fn request_agrees(f: &Fixture, item: &QueueItem) {
    let needs = needs_person(item, None);
    let request = snapshot(&f.conn, &f.config)
        .unwrap()
        .into_iter()
        .find(|e| e.item.id == item.id)
        .and_then(|e| e.person_request);
    let label = item.label();
    assert_eq!(
        request.as_ref().is_some_and(|r| r.needs_person()),
        needs,
        "{label}: {request:?}"
    );
    if request.as_ref().is_none_or(|r| r.claim.is_none()) {
        assert_eq!(request.is_some(), needs, "{label}: {request:?}");
    }
}

#[test]
fn an_already_fixed_run_parks_the_item_for_a_person_to_confirm_not_as_failed() {
    let (f, run) = Fixture::already_fixed_with_a_dependent();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    assert_eq!(one.parked_from, Some(ParkedFrom::Run));
    assert_eq!(park_kind(&one), Some(ParkKind::AlreadyFixed));
    assert_eq!(one.shown_state(), "already-fixed");
    assert!(needs_person(&one, None));
    request_agrees(&f, &one);
    assert_eq!(
        needs_person_reason(&one, None),
        Some(NeedsPerson::AlreadyFixed)
    );
    let reason = format!(
        "already fixed on main by {FIXED_BY}: confirm and close the issue (evidence: {EVIDENCE})"
    );
    assert_eq!(one.parked_reason.as_deref(), Some(reason.as_str()));
    assert_eq!(
        one.already_fixed,
        Some(AlreadyFixed {
            run_id: run.clone(),
            base: "main".into(),
            fixed_by: Some(FIXED_BY.into()),
            comment_url: Some(EVIDENCE.into()),
        })
    );
    // No review and no merge: nothing failed.
    assert!(f.host.merge_launches.borrow().is_empty());
    let parked = f.host.parked.borrow();
    assert_eq!(parked.len(), 1);
    assert_eq!(
        (parked[0].0.as_str(), parked[0].1.as_str()),
        ("alpha#1", reason.as_str())
    );
    assert_eq!(
        *f.host.park_kinds.borrow(),
        vec![crate::waits::PersonRequestKind::AlreadyFixed]
    );
    assert_eq!(
        f.host.park_details.borrow()[0].2,
        vec!["alpha#2".to_string()]
    );

    // The item waiting on it is held back, as behind a failure.
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Parked);
    assert_eq!(two.parked_on.as_deref(), Some(one.id.as_str()));

    let plan = retry_plan(&f.conn, &one).unwrap().unwrap();
    let actions: Vec<RetryAction> = plan.options.iter().map(|o| o.action).collect();
    assert_eq!(actions, [RetryAction::CloseAsFixed, RetryAction::StartOver]);
    assert_eq!(
        plan.command("alpha#1"),
        "conductor queue retry alpha#1 --close-as-fixed"
    );
}

#[test]
fn an_already_fixed_plan_without_its_report_step_parks_as_already_fixed() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.finish_already_fixed(1, false);
    f.tick();
    let one = f.item(1);
    assert_eq!(park_kind(&one), Some(ParkKind::AlreadyFixed));
    // No comment URL: the evidence is named by the run.
    assert_eq!(
        one.parked_reason.unwrap(),
        format!("already fixed on main by {FIXED_BY}: confirm and close the issue (evidence: run {run})")
    );
    assert_eq!(one.already_fixed.unwrap().comment_url, None);
}

#[test]
fn an_already_fixed_plan_followed_by_a_later_step_parks_as_failed() {
    let f = Fixture::new(1);
    f.tick();
    // The plan says already fixed, but the run went on to implement and left no report step.
    let run = f.finish_already_fixed(1, false);
    f.conn
        .execute(
            "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
             position, started_at, iteration) \
             VALUES (?1, ?2, 'implement', 'actor', 'completed', 1, '2026-01-01T00:00:00Z', 0)",
            rusqlite::params![format!("{run}-implement"), run],
        )
        .unwrap();
    f.review(&run, false);
    f.tick();
    let one = f.item(1);
    assert_eq!(park_kind(&one), Some(ParkKind::Failed));
    assert_eq!(one.already_fixed, None);
}

#[test]
fn a_completed_run_whose_plan_was_not_already_fixed_still_parks_as_failed() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.conn
        .execute(
            "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
             position, started_at, iteration, structured_output) \
             VALUES (?1, ?2, 'plan', 'actor', 'completed', 0, '2026-01-01T00:00:00Z', 0, \
             '{\"tasks\":[],\"already_fixed\":\"\"}')",
            rusqlite::params![format!("{run}-plan"), run],
        )
        .unwrap();
    f.set_run_status(&run, "completed");
    f.review(&run, false);
    f.tick();
    let one = f.item(1);
    assert_eq!(park_kind(&one), Some(ParkKind::Failed));
    assert_eq!(one.already_fixed, None);
    assert!(one
        .parked_reason
        .unwrap()
        .starts_with("the run completed without an approved review"));
    assert_eq!(
        *f.host.park_kinds.borrow(),
        vec![crate::waits::PersonRequestKind::Failed]
    );
}

#[test]
fn closing_as_fixed_closes_the_issue_finishes_the_item_and_its_dependent_starts() {
    let (f, _run) = Fixture::already_fixed_with_a_dependent();
    let closer = FakeCloser::default();
    let outcome = retry_item(&f.conn, "alpha#1", &RetryRequest::CloseAsFixed, &closer).unwrap();
    assert_eq!(outcome.action, RetryAction::CloseAsFixed);
    assert!(outcome.issue_closed);
    assert_eq!(outcome.unparked, vec!["alpha#2".to_string()]);
    let message = outcome.message(true);
    assert!(
        message.starts_with("Closed alpha#1 as already fixed: its issue is closed as completed"),
        "{message}"
    );
    assert!(message.contains("alpha#2 go back to pending"), "{message}");

    let calls = closer.calls.borrow();
    assert_eq!(calls.len(), 1);
    let (remote, issue, comment) = &calls[0];
    assert_eq!(remote, "https://github.com/test/repo.git");
    assert_eq!(issue, "1");
    assert!(comment.contains(EVIDENCE), "{comment}");

    let one = f.item(1);
    assert_eq!(one.state, QueueState::Closed);
    assert!(one.state.is_finished() && one.state.is_done());
    assert_eq!(one.parked_reason, None);
    assert_eq!(one.parked_from, None);
    assert_eq!(park_kind(&one), None);
    assert!(!needs_person(&one, None));
    request_agrees(&f, &one);
    // The record of why stays with the closed item.
    assert_eq!(
        one.already_fixed
            .as_ref()
            .and_then(|a| a.comment_url.as_deref()),
        Some(EVIDENCE)
    );
    assert_eq!(retry_plan(&f.conn, &one).unwrap(), None);

    // The dependent is released and ready: a closed blocker counts as done, as a merged one.
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Pending);
    assert_eq!(two.parked_on, None);
    assert!(evaluate(&f.conn, &f.config, &two, &NoLookup).unwrap().ready);
    // The runner's next readiness pass makes it ready and starts it.
    f.host.advance(120);
    assert_eq!(f.tick().started, vec![two.id]);
    assert_eq!(f.item(2).state, QueueState::Running);
}

#[test]
fn closing_a_non_github_ticket_as_fixed_leaves_the_ticket_to_a_person() {
    let (f, _run) = Fixture::already_fixed_with_a_dependent();
    f.conn
        .execute(
            "UPDATE tickets SET source_type = 'jira' WHERE id = ?1",
            [f.item(1).ticket_id],
        )
        .unwrap();
    let plan = retry_plan(&f.conn, &f.item(1)).unwrap().unwrap();
    let close = plan.recommended().unwrap();
    assert_eq!(close.action, RetryAction::CloseAsFixed);
    assert!(
        close
            .description
            .contains("close the ticket in its tracker"),
        "{}",
        close.description
    );

    // `NoClose` panics if an issue is closed.
    let outcome = retry_item(&f.conn, "alpha#1", &RetryRequest::CloseAsFixed, &NoClose).unwrap();
    assert!(!outcome.issue_closed);
    let message = outcome.message(true);
    assert!(
        message.contains("its ticket isn't on GitHub, so close it in its tracker"),
        "{message}"
    );
    assert_eq!(f.item(1).state, QueueState::Closed);
    assert_eq!(outcome.unparked, vec!["alpha#2".to_string()]);
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Pending);
    assert_eq!(two.parked_on, None);
    assert!(evaluate(&f.conn, &f.config, &two, &NoLookup).unwrap().ready);
}

#[test]
fn a_failed_close_writes_nothing() {
    let (f, _run) = Fixture::already_fixed_with_a_dependent();
    let closer = FakeCloser::default();
    closer.fail.set(true);
    let before = (format!("{:?}", f.item(1)), format!("{:?}", f.item(2)));
    let err = retry_item(&f.conn, "alpha#1", &RetryRequest::CloseAsFixed, &closer).unwrap_err();
    assert!(err.to_string().contains("HTTP 403"), "{err}");
    assert_eq!(
        (format!("{:?}", f.item(1)), format!("{:?}", f.item(2))),
        before
    );
}

#[test]
fn close_as_fixed_is_refused_for_a_plain_failure() {
    let f = parked_chain();
    assert!(!retry_options(&f)
        .iter()
        .any(|(a, _)| *a == RetryAction::CloseAsFixed));
    let id = f.item(1).id;
    assert_refused(
        &f,
        &id,
        &RetryRequest::CloseAsFixed,
        "queue_retry_unavailable",
    );
    assert_eq!(
        RetryRequest::new(Some(RetryAction::CloseAsFixed), None),
        Ok(RetryRequest::CloseAsFixed)
    );
    assert!(RetryRequest::new(Some(RetryAction::CloseAsFixed), Some("verify".into())).is_err());
}

#[test]
fn starting_an_already_fixed_item_over_clears_its_marker() {
    let (f, _run) = Fixture::already_fixed_with_a_dependent();
    // A retry without options starts over: closing an issue needs the explicit action.
    let outcome = retry_spec(&f.conn, "alpha#1", None).unwrap();
    assert_eq!(outcome.action, RetryAction::StartOver);
    assert!(!outcome.issue_closed);
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Pending);
    assert_eq!(one.already_fixed, None);
    assert_eq!(one.workflow_run_id, None);
    assert_eq!(park_kind(&one), None);
}

#[test]
fn the_queue_empty_summary_counts_closed_and_lists_already_fixed_items() {
    let f = Fixture::new(2);
    f.tick();
    f.finish_already_fixed(1, true);
    // alpha#1 parks, and alpha#2 takes its slot: nothing is announced yet.
    f.tick();
    assert_eq!(f.item(2).state, QueueState::Running);
    assert!(f.host.empties.borrow().is_empty());
    f.finish_already_fixed(2, true);
    f.tick();
    let empties = f.host.empties.borrow();
    assert_eq!(empties.len(), 1);
    assert_eq!(empties[0].buckets.already_fixed, vec!["alpha#1", "alpha#2"]);
    assert_eq!(empties[0].closed, 0);
    assert!(empties[0].buckets.failed.is_empty());
}

/// `queue.empty`'s buckets come from each parked item's person request and say what they
/// said when they came from its park kind (#3928): failed, sign-off, already fixed, being
/// fixed and dependency-parked items, and a not-ready one in no bucket.
#[test]
fn the_queue_empty_buckets_come_from_each_items_person_request() {
    use super::runner::ParkedBuckets;
    let f = Fixture::new(6);
    let id = |n: usize| f.item(n).id;
    park_item(&f.conn, &id(1), "failed", ParkedFrom::Run, None, None, None).unwrap();
    park_item(
        &f.conn,
        &id(2),
        "needs sign-off",
        ParkedFrom::Merge,
        None,
        Some(SignOff::Needed),
        None,
    )
    .unwrap();
    let found = AlreadyFixed {
        run_id: "run3".into(),
        base: "main".into(),
        fixed_by: Some(FIXED_BY.into()),
        comment_url: None,
    };
    park_item(
        &f.conn,
        &id(3),
        "already fixed",
        ParkedFrom::Run,
        None,
        None,
        Some(&found),
    )
    .unwrap();
    park_item(
        &f.conn,
        &id(4),
        "waiting on alpha#1",
        ParkedFrom::Dependency,
        Some(&id(1)),
        None,
        None,
    )
    .unwrap();
    park_item(
        &f.conn,
        &id(5),
        "not ready",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
    f.conn
        .execute(
            "UPDATE queue_items SET check_state = 'held' WHERE id = ?1",
            [id(5)],
        )
        .unwrap();
    park_item(
        &f.conn,
        &id(6),
        "failed too",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
    let now = Utc::now();
    f.mark("alpha#6", "on it", now).unwrap();

    let items: Vec<QueueItem> = (1..=6).map(|n| f.item(n)).collect();
    let parked: Vec<&QueueItem> = items.iter().collect();
    assert_eq!(park_kind_at(&items[4], now), Some(ParkKind::NotReady));
    assert_eq!(
        ParkedBuckets::of(&parked, now),
        ParkedBuckets {
            failed: vec!["alpha#1".into()],
            needs_sign_off: vec!["alpha#2".into()],
            waiting: vec!["alpha#4".into(), "alpha#6".into()],
            already_fixed: vec!["alpha#3".into()],
        }
    );
}

// ---------------------------------------------------------------------------------------
// Retry after another item, and being fixed (#3877)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// Park the item `label` as failed by hand, with no run.
    fn fail(&self, label: &str) {
        park_item(
            &self.conn,
            &self.item_of(label).id,
            "failed at verify: boom",
            ParkedFrom::Run,
            None,
            None,
            None,
        )
        .unwrap();
    }

    /// `queue retry <label> [--from-step] --after <after>`.
    fn retry_after(&self, label: &str, request: RetryRequest, after: &str) -> Result<RetryOutcome> {
        retry_item_after(&self.conn, label, &request, &NoClose, Some(after))
    }

    /// Start alpha#1 and fail its run at step `verify`; alpha#2 then takes the slot.
    fn first_run_fails(&self) -> String {
        self.tick();
        let run = self.item(1).workflow_run_id.unwrap();
        self.fail_step(&run, "verify", "boom", 0);
        self.tick();
        assert_eq!(self.item(1).state, QueueState::Parked);
        assert_eq!(self.item(2).state, QueueState::Running);
        run
    }

    /// Take alpha#2 through its review and merge.
    fn second_merges(&self) {
        self.finish_approved(2);
        self.tick();
        let merge = self.item(2).merge_run_id.unwrap();
        self.set_run_status(&merge, "completed");
    }

    fn mark(&self, label: &str, note: &str, now: DateTime<Utc>) -> Result<QueueItem> {
        mark_fixing(&self.conn, label, note, None, now)
    }
}

#[test]
fn retry_after_waits_for_the_other_item_then_starts_over_on_the_new_base() {
    let f = Fixture::new(2);
    f.first_run_fails();
    let one = f.item(1);
    assert!(needs_person(&one, None));
    request_agrees(&f, &one);

    let outcome = f
        .retry_after("alpha#1", RetryRequest::Default, "alpha#2")
        .unwrap();
    assert_eq!(outcome.action, RetryAction::StartOver);
    assert_eq!(outcome.after.as_deref(), Some("alpha#2"));
    assert!(!outcome.after_done);
    let message = outcome.message(true);
    assert!(
        message.contains("waits for alpha#2 to merge, then it starts a new run"),
        "{message}"
    );
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Pending);
    assert!(!needs_person(&one, None));
    request_agrees(&f, &one);
    assert_eq!(one.parked_reason, None);
    // Its run is kept until the release, so a failed wait still offers a resume.
    assert!(one.workflow_run_id.is_some());

    // It waits while alpha#2 runs and merges.
    f.tick();
    f.second_merges();
    assert_eq!(f.item(1).state, QueueState::Pending);
    assert_eq!(f.launches(), 2);
    assert!(f.host.base_syncs.borrow().is_empty());

    // alpha#2 merged: alpha#1 gets the new base, then starts over.
    let report = f.tick();
    assert_eq!(f.item(2).state, QueueState::Merged);
    assert_eq!(*f.host.base_syncs.borrow(), vec![one.id.clone()]);
    assert_eq!(report.started, vec![one.id.clone()]);
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Running);
    assert_eq!(one.after, None);
    assert_eq!(f.launches(), 3);
}

#[test]
fn retry_after_with_a_step_resumes_the_run_once_the_other_item_merged() {
    let f = Fixture::new(2);
    let run = f.first_run_fails();
    let outcome = f
        .retry_after(
            "alpha#1",
            RetryRequest::Resume(Some("verify".into())),
            "alpha#2",
        )
        .unwrap();
    assert_eq!(outcome.action, RetryAction::Resume);
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Pending);
    assert_eq!(one.resume_from_step.as_deref(), Some("verify"));
    let entries = readiness::refresh(&f.conn, &f.config, &NoLookup).unwrap();
    let after = entries[0].waiting_after.clone().unwrap();
    assert_eq!(after.label(), "alpha#2");
    assert_eq!(after.then(), "resume from step verify");

    f.tick();
    f.second_merges();
    f.tick();
    assert_eq!(*f.host.base_syncs.borrow(), vec![one.id.clone()]);
    assert_eq!(
        *f.host.resumes.borrow(),
        vec![(run.clone(), Some("verify".to_string()))]
    );
    assert_eq!(f.item(1).state, QueueState::Running);
    // No new run: it resumed.
    assert_eq!(f.launches(), 2);
}

#[test]
fn retry_after_of_a_failed_merge_runs_the_merge_only_after_the_other_item_merged() {
    let f = Fixture::new(2);
    f.tick();
    f.finish_approved(1);
    f.tick();
    let merge = f.item(1).merge_run_id.unwrap();
    f.fail_merge(&merge, "verify-and-merge: CI failed on main");
    f.tick();
    let one = f.item(1);
    assert_eq!(one.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(f.item(2).state, QueueState::Running);

    let outcome = f
        .retry_after("alpha#1", RetryRequest::Default, "alpha#2")
        .unwrap();
    assert_eq!(outcome.action, RetryAction::MergeAgain);
    assert_eq!(f.host.merge_launches.borrow().len(), 1);

    f.tick();
    f.finish_approved(2);
    f.tick();
    // alpha#2's merge runs; alpha#1's waits for it.
    assert_eq!(f.host.merge_launches.borrow().len(), 2);
    assert_eq!(f.item(1).state, QueueState::Pending);
    let merge = f.item(2).merge_run_id.unwrap();
    f.set_run_status(&merge, "completed");

    let report = f.tick();
    assert_eq!(f.item(2).state, QueueState::Merged);
    // verify-and-merge brings the new base in itself: no sync from the runner.
    assert!(f.host.base_syncs.borrow().is_empty());
    assert_eq!(report.merges_started, vec![one.id.clone()]);
    let launches = f.host.merge_launches.borrow();
    assert_eq!(launches.len(), 3);
    assert_eq!(launches[2].0, one.id);
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Merging);
    assert_ne!(one.merge_run_id.as_deref(), Some(merge.as_str()));
}

#[test]
fn a_waiting_retry_is_failed_again_when_the_other_item_fails() {
    let f = Fixture::new(2);
    f.first_run_fails();
    f.retry_after("alpha#1", RetryRequest::Default, "alpha#2")
        .unwrap();
    let parked_before = f.host.parked.borrow().len();

    let run = f.item(2).workflow_run_id.unwrap();
    f.fail_step(&run, "verify", "tests failed", 0);
    f.tick();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    assert_eq!(one.parked_from, Some(ParkedFrom::Run));
    assert_eq!(one.after, None);
    assert!(needs_person(&one, None));
    request_agrees(&f, &one);
    let reason = one.parked_reason.unwrap();
    assert!(
        reason.starts_with("alpha#2, which it waited on, failed: ") && reason.contains("tests"),
        "{reason}"
    );
    let parked = f.host.parked.borrow();
    assert_eq!(parked.len(), parked_before + 2, "{parked:?}");
    assert!(parked
        .iter()
        .any(|(label, r, _, _)| label == "alpha#1" && *r == reason));
}

#[test]
fn a_waiting_retry_is_failed_again_when_the_other_item_needs_a_sign_off_or_leaves() {
    for case in ["sign-off", "removed", "cancelled"] {
        let f = Fixture::new(3);
        f.fail("alpha#1");
        f.retry_after("alpha#1", RetryRequest::Default, "alpha#3")
            .unwrap();
        let three = f.item(3).id;
        match case {
            "sign-off" => park_item(
                &f.conn,
                &three,
                "needs sign-off",
                ParkedFrom::Merge,
                None,
                Some(SignOff::Needed),
                None,
            )
            .unwrap(),
            "removed" => {
                remove_item(&f.conn, &three).unwrap();
            }
            _ => set_state(&f.conn, &three, QueueState::Cancelled, None).unwrap(),
        }
        f.tick();
        let one = f.item(1);
        assert_eq!(one.state, QueueState::Parked, "{case}");
        let reason = one.parked_reason.unwrap();
        let want = if case == "sign-off" {
            "alpha#3, which it waited on, needs a sign-off"
        } else {
            "alpha#3 left the queue before it merged; retry alpha#1 again"
        };
        assert_eq!(reason, want, "{case}");
        assert!(
            f.host
                .parked
                .borrow()
                .iter()
                .any(|(label, r, _, _)| label == "alpha#1" && r == want),
            "{case}"
        );
    }
}

#[test]
fn a_base_that_does_not_merge_into_the_worktree_fails_the_retry_with_the_reason() {
    let f = Fixture::new(2);
    f.first_run_fails();
    f.retry_after("alpha#1", RetryRequest::Default, "alpha#2")
        .unwrap();
    f.tick();
    f.second_merges();
    *f.host.base_sync_fails.borrow_mut() = Some("merging origin/main conflicts in a.rs".into());
    f.tick();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    let reason = one.parked_reason.unwrap();
    assert!(
        reason.starts_with("couldn't merge main into its worktree after alpha#2 merged: ")
            && reason.contains("a.rs"),
        "{reason}"
    );
    assert_eq!(f.launches(), 2);
}

#[test]
fn retry_after_an_item_that_already_merged_retries_at_the_next_poll() {
    let f = Fixture::new(2);
    f.first_run_fails();
    set_state(&f.conn, &f.item(2).id, QueueState::Merged, None).unwrap();
    let outcome = f
        .retry_after("alpha#1", RetryRequest::Default, "alpha#2")
        .unwrap();
    assert!(outcome.after_done);
    assert!(
        outcome.message(true).contains("alpha#2 already merged"),
        "{}",
        outcome.message(true)
    );
    let report = f.tick();
    assert_eq!(report.started, vec![f.item(1).id]);
    assert_eq!(f.host.base_syncs.borrow().len(), 1);
}

#[test]
fn retry_after_refuses_what_it_cannot_wait_for() {
    let f = Fixture::new(4);
    f.fail("alpha#1");
    let refused = |after: &str, request: RetryRequest| -> String {
        match f.retry_after("alpha#1", request, after) {
            Err(ConductorError::QueueRetryRefused(r)) => r.message,
            other => panic!("expected a refusal for {after}, got {other:?}"),
        }
    };
    assert!(refused("alpha#9", RetryRequest::Default).contains("queue it first"));
    assert!(refused("alpha#1", RetryRequest::Default).contains("itself"));
    set_state(&f.conn, &f.item(4).id, QueueState::Cancelled, None).unwrap();
    assert!(refused("alpha#4", RetryRequest::Default).contains("isn't queued"));

    // A target that needs a person: retry or mark it first.
    f.fail("alpha#2");
    let message = refused("alpha#2", RetryRequest::Default);
    assert!(
        message.contains("conductor queue fixing alpha#2"),
        "{message}"
    );
    // ... but one being fixed is fine.
    f.mark("alpha#2", "fixing CI", Utc::now()).unwrap();
    f.retry_after("alpha#1", RetryRequest::Default, "alpha#2")
        .unwrap();
    assert_eq!(f.item(1).state, QueueState::Pending);

    // A cycle through another wait: alpha#2 can't wait for alpha#1, which waits for it.
    let message = match f.retry_after("alpha#2", RetryRequest::Default, "alpha#1") {
        Err(ConductorError::QueueRetryRefused(r)) => r.message,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(
        message.contains("alpha#1 can't merge before alpha#2 (alpha#2 -> alpha#1)"),
        "{message}"
    );
    // Nothing changed.
    assert_eq!(park_kind(&f.item(2)), Some(ParkKind::BeingFixed));
}

#[test]
fn retry_after_refuses_a_cycle_through_blocks_and_close_as_fixed() {
    let f = Fixture::new(3);
    // alpha#1 blocks alpha#2, which blocks alpha#3: alpha#3 can't merge before alpha#1.
    f.block("alpha#1", "alpha#2");
    f.block("alpha#2", "alpha#3");
    f.fail("alpha#1");
    parking::reconcile_parked(&f.conn).unwrap();
    let message = match f.retry_after("alpha#1", RetryRequest::Default, "alpha#3") {
        Err(ConductorError::QueueRetryRefused(r)) => r.message,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(
        message.contains("(alpha#1 -> alpha#2 -> alpha#3)"),
        "{message}"
    );
    assert_eq!(f.item(1).state, QueueState::Parked);

    // close_as_fixed finishes the item now, so it can't wait.
    let f = Fixture::new(2);
    f.tick();
    f.finish_already_fixed(1, true);
    f.tick();
    let message = match f.retry_after("alpha#1", RetryRequest::CloseAsFixed, "alpha#2") {
        Err(ConductorError::QueueRetryRefused(r)) => r.message,
        other => panic!("expected a refusal, got {other:?}"),
    };
    assert!(message.contains("--after"), "{message}");
}

#[test]
fn a_waiting_retry_stays_pending_and_lets_its_dependents_wait_on_its_merge() {
    let f = Fixture::new(3);
    f.block("alpha#1", "alpha#3");
    f.fail("alpha#1");
    parking::reconcile_parked(&f.conn).unwrap();
    assert_eq!(f.item(3).parked_from, Some(ParkedFrom::Dependency));

    let outcome = f
        .retry_after("alpha#1", RetryRequest::Default, "alpha#2")
        .unwrap();
    assert_eq!(outcome.unparked, vec!["alpha#3".to_string()]);
    let three = f.item(3);
    assert_eq!(three.state, QueueState::Pending);
    assert_eq!(three.parked_reason, None);

    for entries in [
        readiness::refresh(&f.conn, &f.config, &NoLookup).unwrap(),
        readiness::snapshot(&f.conn, &f.config).unwrap(),
    ] {
        let one = &entries[0];
        assert_eq!(one.item.state, QueueState::Pending);
        assert!(!one.needs_person());
        assert_eq!(one.waiting_after.as_ref().unwrap().label(), "alpha#2");
        // alpha#3 waits for alpha#1 to merge, and nothing says it failed.
        let three = &entries[2];
        assert_eq!(three.item.state, QueueState::Pending);
        assert_eq!(three.waiting_on[0].reason, "not_merged");
        assert!(!three.needs_person());
    }
    // A retry of the waiting item is refused and names what it waits for.
    let err = retry_spec(&f.conn, "alpha#1", None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("already waits for alpha#2"), "{err}");
}

#[test]
fn an_item_being_fixed_waits_needs_no_person_and_holds_its_dependents() {
    let f = Fixture::new(2);
    f.block("alpha#1", "alpha#2");
    f.fail("alpha#1");
    let marked = f
        .mark("alpha#1", "  fixing the test on the PR ", Utc::now())
        .unwrap();
    let mark = marked.being_fixed.clone().unwrap();
    assert_eq!(mark.note, "fixing the test on the PR");
    assert_eq!(park_kind(&marked), Some(ParkKind::BeingFixed));
    assert_eq!(marked.shown_state(), "waiting");
    assert!(!needs_person(&marked, None));
    request_agrees(&f, &marked);
    let request = snapshot(&f.conn, &f.config)
        .unwrap()
        .into_iter()
        .find(|e| e.item.id == marked.id)
        .and_then(|e| e.person_request)
        .unwrap();
    assert_eq!(request.kind, crate::waits::PersonRequestKind::Failed);
    assert_eq!(
        request.claim.as_ref().and_then(|c| c.note.as_deref()),
        Some("fixing the test on the PR")
    );
    assert!(marked.being_fixed_now().is_some());

    f.tick();
    let two = f.item(2);
    assert_eq!(two.parked_from, Some(ParkedFrom::Dependency));
    assert_eq!(two.parked_reason.as_deref(), Some("waiting on alpha#1"));
    assert_eq!(f.launches(), 0);
    assert!(f.host.parked.borrow().is_empty());
    // A retry of the dependent names the root as being fixed, not as failed.
    let err = retry_spec(&f.conn, "alpha#2", None)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("waits on alpha#1, which is being fixed (fixing the test on the PR)"),
        "{err}"
    );

    // Marking again replaces the note and restarts the clock.
    let later = Utc::now() + chrono::Duration::minutes(30);
    let again = f.mark("alpha#1", "now on main", later).unwrap();
    let again_mark = again.being_fixed.unwrap();
    assert_eq!(again_mark.note, "now on main");
    assert!(again_mark.until > mark.until);

    // A retry ends the mark.
    retry_spec(&f.conn, "alpha#1", None).unwrap();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Pending);
    assert_eq!(one.being_fixed, None);
}

#[test]
fn a_being_fixed_mark_that_runs_out_needs_a_person_again_and_is_announced_once() {
    let f = Fixture::new(1);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.fail_step(&run, "verify", "boom", 0);
    f.tick();
    assert_eq!(f.host.parked.borrow().len(), 1);
    assert_eq!(f.host.empties.borrow().len(), 1);

    f.mark("alpha#1", "fixing it", f.host.now()).unwrap();
    f.tick();
    assert_eq!(f.host.parked.borrow().len(), 1);
    assert_eq!(f.launches(), 1);

    // Four hours later the mark has run out.
    f.host.advance(4 * 3600 + 60);
    let report = f.tick();
    let one = f.item(1);
    assert!(report.moved.contains(&one.id));
    assert_eq!(one.being_fixed, None);
    assert_eq!(one.state, QueueState::Parked);
    assert!(needs_person(&one, None));
    request_agrees(&f, &one);
    {
        let parked = f.host.parked.borrow();
        assert_eq!(parked.len(), 2);
        let reason = &parked[1].1;
        assert!(
            reason.starts_with(
                "marked as being fixed (\"fixing it\") 4h ago, and the mark ran out: "
            ) && reason.contains("boom"),
            "{reason}"
        );
    }
    // The queue was busy while the fix was under way, and is empty again now.
    let empties = f.host.empties.borrow().clone();
    assert_eq!(empties.len(), 2);
    assert_eq!(empties[1].buckets.failed, vec!["alpha#1".to_string()]);

    f.tick();
    assert_eq!(f.host.parked.borrow().len(), 2, "announced once");
}

#[test]
fn a_mark_is_cleared_by_hand_and_refused_for_items_that_are_not_failed() {
    let f = Fixture::new(4);
    f.fail("alpha#1");
    f.mark("alpha#1", "fixing", Utc::now()).unwrap();
    let cleared = clear_fixing(&f.conn, "alpha#1").unwrap();
    assert_eq!(cleared.being_fixed, None);
    assert_eq!(park_kind(&cleared), Some(ParkKind::Failed));
    assert!(clear_fixing(&f.conn, "alpha#1")
        .unwrap_err()
        .to_string()
        .contains("isn't marked"));

    // Validation.
    let now = Utc::now();
    let err = |r: Result<QueueItem>| r.unwrap_err().to_string();
    assert!(err(f.mark("alpha#1", "   ", now)).contains("empty"));
    assert!(err(f.mark("alpha#1", &"x".repeat(201), now)).contains("200"));
    assert!(err(mark_fixing(&f.conn, "alpha#1", "x", Some(0), now)).contains("1 to 24"));
    assert!(err(mark_fixing(&f.conn, "alpha#1", "x", Some(25), now)).contains("1 to 24"));
    let marked = mark_fixing(&f.conn, "alpha#1", "x", Some(24), now).unwrap();
    assert!(marked
        .being_fixed
        .unwrap()
        .counts_at(now + chrono::Duration::hours(23)));

    // A sign-off, an already-fixed item, one waiting behind another and a pending one.
    let two = f.item(2).id;
    park_item(
        &f.conn,
        &two,
        "needs sign-off",
        ParkedFrom::Merge,
        None,
        Some(SignOff::Needed),
        None,
    )
    .unwrap();
    assert!(err(f.mark("alpha#2", "x", now)).contains("conductor queue approve alpha#2"));
    let three = f.item(3).id;
    park_item(
        &f.conn,
        &three,
        "waiting on alpha#1",
        ParkedFrom::Dependency,
        Some(&f.item(1).id),
        None,
        None,
    )
    .unwrap();
    assert!(err(f.mark("alpha#3", "x", now)).contains("only waits on another item"));
    assert!(err(f.mark("alpha#4", "x", now)).contains("not failed"));
}

// ---------------------------------------------------------------------------------------
// A merge-parked item whose PR a person merged outside the queue (#3880)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// `alpha#1` blocks `alpha#2`; `alpha#1` is parked at merge (needing a sign-off when
    /// `sign_off`) with PR #5, and `alpha#2` waits behind it.
    fn merge_parked_blocker(&self, sign_off: bool) {
        self.block("alpha#1", "alpha#2");
        let one = self.item(1).id;
        set_pr_number(&self.conn, &one, 5).unwrap();
        park_item(
            &self.conn,
            &one,
            "verify-and-merge refused",
            ParkedFrom::Merge,
            None,
            sign_off.then_some(SignOff::Needed),
            None,
        )
        .unwrap();
        park_item(
            &self.conn,
            &self.item(2).id,
            "waiting on alpha#1",
            ParkedFrom::Dependency,
            Some(&one),
            None,
            None,
        )
        .unwrap();
    }
}

#[test]
fn a_merge_parked_item_merged_outside_the_queue_becomes_merged_and_releases_its_dependent() {
    for sign_off in [false, true] {
        let f = Fixture::new(2);
        f.merge_parked_blocker(sign_off);

        // Not merged yet: both stay parked.
        f.tick();
        assert_eq!(f.item(1).state, QueueState::Parked, "sign_off={sign_off}");
        assert_eq!(f.item(2).state, QueueState::Parked, "sign_off={sign_off}");

        f.host.lookup.merged_prs.borrow_mut().insert(5);
        f.host.advance(runner::READINESS_EVERY.as_secs() as i64);
        let report = f.tick();
        let one = f.item(1);
        assert_eq!(one.state, QueueState::Merged, "sign_off={sign_off}");
        assert_eq!(one.parked_from, None);
        assert!(report.moved.contains(&one.id));
        let two = f.item(2);
        assert_ne!(two.state, QueueState::Parked, "sign_off={sign_off}");
        assert_eq!(two.parked_from, None);
        assert!(f.host.lookup.forgets.get() >= 2, "each tick forgets");
    }
}

#[test]
fn a_merge_parked_item_is_matched_by_its_worktree_branch() {
    let f = Fixture::new(1);
    let one = f.item(1).id;
    insert_test_worktree(&f.conn, "wt-a", "r1", "wt-a", "/tmp/wt-a");
    f.conn
        .execute(
            "UPDATE queue_items SET worktree_id = 'wt-a' WHERE id = ?1",
            [&one],
        )
        .unwrap();
    park_item(
        &f.conn,
        &one,
        "verify-and-merge refused",
        ParkedFrom::Merge,
        None,
        None,
        None,
    )
    .unwrap();
    f.host
        .lookup
        .merged_branches
        .borrow_mut()
        .insert("feat/test".into());
    f.tick();
    let item = f.item(1);
    assert_eq!(item.state, QueueState::Merged);
    assert_eq!(
        item.pr_number,
        Some(99),
        "the merged PR's number is recorded"
    );
    assert_eq!(
        f.host.lookup.asked.borrow()[0],
        (None, Some("feat/test".to_string()), "main".to_string())
    );
}

#[test]
fn a_run_parked_item_is_not_asked_about_an_outside_merge() {
    let f = Fixture::new(1);
    let one = f.item(1).id;
    set_pr_number(&f.conn, &one, 5).unwrap();
    park_item(
        &f.conn,
        &one,
        "run failed",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
    f.host.lookup.merged_prs.borrow_mut().insert(5);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);
    assert!(f.host.lookup.asked.borrow().is_empty());
}

#[test]
fn a_merge_parked_item_in_a_repo_without_a_github_remote_is_not_asked() {
    let f = Fixture::new(2);
    f.merge_parked_blocker(false);
    f.conn
        .execute("UPDATE repos SET remote_url = '/tmp/not-github'", [])
        .unwrap();
    f.host.lookup.merged_prs.borrow_mut().insert(5);
    f.host.lookup.fail.set(true);
    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);
    assert!(f.host.lookup.asked.borrow().is_empty());
    assert!(report.error.is_none(), "{:?}", report.error);
}

#[test]
fn a_failed_outside_merge_lookup_keeps_the_item_parked() {
    let f = Fixture::new(2);
    f.merge_parked_blocker(false);
    f.host.lookup.fail.set(true);
    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Parked);
    assert_eq!(f.item(2).state, QueueState::Parked);
    let error = report.error.unwrap();
    assert!(
        error.contains("checking whether alpha#1's PR merged"),
        "{error}"
    );
}

// ---------------------------------------------------------------------------------------
// Checking tickets before they start (#3872)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// Queue tickets `sources` of `alpha` with the check on, after the items already queued.
    fn add_checked(&self, sources: &[&str]) -> AddReport {
        let repo = find_repo(&self.conn, &self.config, "alpha").unwrap();
        let syncer = TicketSyncer::new(&self.conn);
        let tickets: Vec<_> = sources
            .iter()
            .map(|src| {
                syncer
                    .upsert_tickets(&repo.id, &[make_ticket(src, &format!("ticket {src}"))])
                    .unwrap();
                syncer.get_by_source_id(&repo.id, src).unwrap()
            })
            .collect();
        add_items_checked(&self.conn, &repo, &tickets, "main", DEFAULT_WORKFLOW, true).unwrap()
    }

    fn check_launches(&self) -> usize {
        self.host.check_launches.borrow().len()
    }

    /// The run of the newest check launch.
    fn last_check_run(&self) -> String {
        self.host.check_launches.borrow().last().unwrap().1.clone()
    }

    /// End check run `run_id` as completed, its assess step with `markers` and `context`.
    fn finish_check(&self, run_id: &str, markers: &[&str], context: &str) {
        self.conn
            .execute(
                "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
                 position, started_at, iteration, markers_out, context_out) \
                 VALUES (?1, ?2, ?3, 'actor', 'completed', 1, '2026-01-01T00:00:00Z', 0, ?4, ?5)",
                rusqlite::params![
                    format!("{run_id}-assess"),
                    run_id,
                    check::ASSESS_STEP,
                    serde_json::to_string(markers).unwrap(),
                    context
                ],
            )
            .unwrap();
        self.set_run_status(run_id, "completed");
    }

    fn check_state(&self, n: usize) -> Option<CheckState> {
        self.item(n).check_state()
    }
}

#[test]
fn checks_run_one_at_a_time_before_any_new_ticket_starts() {
    let f = Fixture::new(0);
    let report = f.add_checked(&["1", "2"]);
    assert_eq!(report.checking, ["alpha#1", "alpha#2"]);

    f.tick();
    assert_eq!(f.check_launches(), 1);
    assert_eq!(f.check_state(1), Some(CheckState::Checking));
    assert_eq!(f.check_state(2), Some(CheckState::Due));
    assert_eq!(f.launches(), 0);
    assert_eq!(f.item(1).state, QueueState::Pending);
    assert_eq!(
        f.host.admitted_workflows.borrow().as_slice(),
        [CHECK_WORKFLOW]
    );

    // The check is in flight: no second check, and nothing starts.
    f.tick();
    assert_eq!(f.check_launches(), 1);
    assert_eq!(f.launches(), 0);

    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    assert_eq!(f.check_state(1), Some(CheckState::Passed));
    assert_eq!(f.check_launches(), 2);
    assert_eq!(f.launches(), 0, "ticket 2 is still being checked");

    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    assert_eq!(f.check_state(2), Some(CheckState::Passed));
    assert_eq!(f.launches(), 1);
    assert_eq!(f.item(1).state, QueueState::Running);
    assert!(f.host.not_ready.borrow().is_empty());
}

#[test]
fn a_check_waits_while_a_queue_run_is_in_flight() {
    let f = Fixture::new(1);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    f.add_checked(&["2"]);
    f.tick();
    assert_eq!(f.check_launches(), 0);
    assert_eq!(f.check_state(2), Some(CheckState::Due));
}

#[test]
fn a_ticket_that_isnt_ready_is_held_and_the_others_go_on() {
    let f = Fixture::new(0);
    f.add_checked(&["1", "2", "3"]);
    let t1 = f.item(1).ticket_id;
    let t2 = f.item(2).ticket_id;
    crate::test_helpers::insert_blocks_edge(&f.conn, &t1, &t2);

    f.tick();
    f.finish_check(
        &f.last_check_run(),
        &["has_open_questions"],
        "- Which endpoint should the export call?\n- Is CSV enough?",
    );
    f.tick();
    let held = f.item(1);
    assert_eq!(held.state, QueueState::Parked);
    assert_eq!(held.shown_state(), "not-ready");
    assert_eq!(
        held.parked_reason.as_deref(),
        Some("not ready: Which endpoint should the export call?")
    );
    assert_eq!(
        needs_person_reason(&held, None),
        Some(NeedsPerson::NotReady)
    );
    request_agrees(&f, &held);
    assert_eq!(f.item(2).shown_state(), "waiting");
    assert!(
        f.host.parked.borrow().is_empty(),
        "a held ticket is announced with the others, not alone"
    );
    // The dependent is checked even while it waits.
    assert_eq!(f.check_state(2), Some(CheckState::Checking));
    assert!(f.host.not_ready.borrow().is_empty());

    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    assert_eq!(f.item(3).state, QueueState::Running);
    assert_eq!(f.item(2).shown_state(), "waiting");
    let announced = f.host.not_ready.borrow().clone();
    assert_eq!(announced.len(), 1);
    assert_eq!(announced[0].0, ["alpha#1"]);

    // Announced once.
    f.tick();
    assert_eq!(f.host.not_ready.borrow().len(), 1);

    let entries = snapshot(&f.conn, &f.config).unwrap();
    let json = status_json(&entries, &RunnerStatus::default());
    let one = &json["items"][0];
    assert_eq!(one["check"]["state"], "held");
    assert_eq!(one["check"]["verdict"], "not_ready");
    assert!(one["check"]["questions"]
        .as_str()
        .unwrap()
        .contains("Is CSV enough?"));
    assert_eq!(one["needs_person"], true);
    assert_eq!(one["retry"]["options"][0]["action"], "check_again");
}

#[test]
fn should_close_holds_the_ticket_too() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    f.finish_check(
        &f.last_check_run(),
        &["should_close", "ticket_ready"],
        "Already done.",
    );
    f.tick();
    assert_eq!(f.item(1).shown_state(), "not-ready");
}

impl Fixture {
    /// Write a minimal `qualify-ticket-comment` into alpha's checkout that declares `inputs`
    /// besides `ticket_id` (#3921, #4011).
    fn write_check_def(&self, inputs: &[&str]) {
        let wf_dir = self.alpha_dir.path().join(".conductor").join("workflows");
        std::fs::create_dir_all(&wf_dir).unwrap();
        let extra: String = inputs
            .iter()
            .map(|name| format!("\n    {name} default = \"\""))
            .collect();
        std::fs::write(
            wf_dir.join(format!("{CHECK_WORKFLOW}.wf")),
            format!(
                "workflow {CHECK_WORKFLOW} {{\n  meta {{\n    description = \"test\"\n    trigger = \"manual\"\n    targets = [\"ticket\"]\n  }}\n  inputs {{\n    ticket_id required{extra}\n  }}\n  script check {{\n    run = \"true.sh\"\n  }}\n}}\n"
            ),
        )
        .unwrap();
    }

    /// The `queue_blockers` input of the newest check launch, if it had one.
    fn last_check_blockers(&self) -> Option<String> {
        self.host
            .check_inputs
            .borrow()
            .last()
            .unwrap()
            .get(check::BLOCKERS_INPUT)
            .cloned()
    }
}

#[test]
fn the_check_is_told_about_a_queued_blocker_the_queue_waits_for() {
    let f = Fixture::new(0);
    f.write_check_def(&[check::BLOCKERS_INPUT]);
    f.add_checked(&["1", "2"]);
    let t1 = f.item(1).ticket_id;
    let t2 = f.item(2).ticket_id;
    crate::test_helpers::insert_blocks_edge(&f.conn, &t1, &t2);

    f.tick();
    let first = f.last_check_blockers().unwrap();
    assert!(first.contains("no unmerged blocker"), "{first}");

    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    assert_eq!(f.check_launches(), 2);
    let second = f.last_check_blockers().unwrap();
    assert!(second.contains("alpha#1 \"ticket 1\""), "{second}");
    assert!(second.contains("open; queued"), "{second}");
    assert!(
        second.contains("the queue waits for it to merge into main"),
        "{second}"
    );
    assert!(!second.contains("can't resolve"), "{second}");
}

#[test]
fn the_check_is_told_a_blocker_that_isnt_queued_cant_be_resolved() {
    let f = Fixture::new(0);
    f.write_check_def(&[check::BLOCKERS_INPUT]);
    f.add_checked(&["1"]);
    let repo = find_repo(&f.conn, &f.config, "alpha").unwrap();
    let syncer = TicketSyncer::new(&f.conn);
    syncer
        .upsert_tickets(&repo.id, &[make_ticket("9", "ticket 9")])
        .unwrap();
    let t9 = syncer.get_by_source_id(&repo.id, "9").unwrap().id;
    crate::test_helpers::insert_blocks_edge(&f.conn, &t9, &f.item(1).ticket_id);

    f.tick();
    assert_eq!(f.check_launches(), 1);
    let blockers = f.last_check_blockers().unwrap();
    assert!(blockers.contains("alpha#9 \"ticket 9\""), "{blockers}");
    assert!(blockers.contains("not queued"), "{blockers}");
    assert!(
        blockers.contains("the queue can't resolve it"),
        "{blockers}"
    );
}

#[test]
fn a_check_brings_the_checkout_up_to_date_first_once_a_minute() {
    let f = Fixture::new(0);
    f.add_checked(&["1", "2", "3"]);
    let repo = find_repo(&f.conn, &f.config, "alpha").unwrap();

    f.tick();
    assert_eq!(f.check_launches(), 1);
    assert_eq!(
        *f.host.checkout_syncs.borrow(),
        vec![(repo.id.clone(), 0)],
        "synced before the check launched"
    );

    // The next check within the minute doesn't fetch again.
    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    assert_eq!(f.check_launches(), 2);
    assert_eq!(f.host.checkout_syncs.borrow().len(), 1);

    // A check after the window syncs again, before it launches.
    f.host
        .advance(check::CHECKOUT_SYNC_EVERY.as_secs() as i64 + 1);
    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    assert_eq!(f.check_launches(), 3);
    assert_eq!(
        *f.host.checkout_syncs.borrow(),
        vec![(repo.id.clone(), 0), (repo.id.clone(), 2)]
    );
}

#[test]
fn the_base_is_fetched_before_a_fingerprint_once_a_minute_per_base() {
    let f = Fixture::new(0);
    f.add_checked(&["1", "2", "3"]);
    f.conn
        .execute(
            "UPDATE queue_items SET base_branch = 'release/1.0.0' WHERE id = ?1",
            [f.item(2).id],
        )
        .unwrap();

    f.tick();
    assert_eq!(f.check_launches(), 1);
    assert_eq!(*f.host.base_fetches.borrow(), [("main".to_string(), 0)]);

    // Another base within the minute is fetched too; the first one isn't again.
    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    assert_eq!(f.check_launches(), 3);
    let both = [("main".to_string(), 0), ("release/1.0.0".to_string(), 1)];
    assert_eq!(*f.host.base_fetches.borrow(), both);
}

#[test]
fn a_held_tickets_base_is_fetched_before_each_reread() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    f.finish_check(&f.last_check_run(), &["has_open_questions"], "Which API?");
    f.tick();
    assert_eq!(f.item(1).shown_state(), "not-ready");
    f.tick();

    // A failed fetch leaves the ticket held: the fingerprint is read from the old ref.
    f.host.base_fetch_fails.set(true);
    let reads = f.host.fingerprint_calls.get();
    let fetches = f.host.base_fetches.borrow().len();
    f.host.advance(301);
    f.tick();
    assert_eq!(f.host.fingerprint_calls.get(), reads + 1);
    assert_eq!(
        f.host.base_fetches.borrow()[fetches..],
        [("main".to_string(), reads)],
        "fetched before the read"
    );
    assert_eq!(f.item(1).shown_state(), "not-ready");
    assert_eq!(f.check_launches(), 1);
    assert_eq!(f.item(1).check.unwrap().note, None);
}

#[test]
fn the_check_gets_the_base_branch_only_when_it_declares_the_input() {
    let launched_with = |inputs: &[&str]| {
        let f = Fixture::new(0);
        f.write_check_def(inputs);
        f.add_checked(&["1"]);
        f.conn
            .execute("UPDATE queue_items SET base_branch = 'release/1.0.0'", [])
            .unwrap();
        f.tick();
        assert_eq!(f.check_launches(), 1);
        f.host.check_inputs.take().remove(0)
    };
    let base = check::BASE_BRANCH_INPUT;
    let blockers = check::BLOCKERS_INPUT;

    let only_base = launched_with(&[base]);
    assert_eq!(only_base.len(), 1);
    assert_eq!(only_base[base], "release/1.0.0");
    let both = launched_with(&[blockers, base]);
    assert_eq!(both.len(), 2);
    assert_eq!(both[base], "release/1.0.0");
    let only_blockers = launched_with(&[blockers]);
    assert_eq!(only_blockers.len(), 1);
    assert!(only_blockers.contains_key(blockers));
}

#[test]
fn a_check_without_the_blockers_input_is_noted_once_per_repo() {
    let f = Fixture::new(0);
    f.write_check_def(&[]);
    f.add_checked(&["1", "2"]);
    let repo = find_repo(&f.conn, &f.config, "alpha").unwrap();
    f.tick();
    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    assert_eq!(f.check_launches(), 2);
    assert_eq!(
        f.state.borrow().blockers_input_missing_logged,
        HashSet::from([repo.id.clone()])
    );

    // The helper logs the first time only, per repo.
    let mut logged = HashSet::new();
    assert!(check::note_blockers_input_missing(&mut logged, &repo));
    assert!(!check::note_blockers_input_missing(&mut logged, &repo));
    let other = Repo {
        id: "other".into(),
        ..repo.clone()
    };
    assert!(check::note_blockers_input_missing(&mut logged, &other));
}

#[test]
fn a_check_with_the_blockers_input_isnt_noted() {
    let f = Fixture::new(0);
    f.write_check_def(&[check::BLOCKERS_INPUT]);
    f.add_checked(&["1"]);
    f.tick();
    assert_eq!(f.check_launches(), 1);
    assert!(f.state.borrow().blockers_input_missing_logged.is_empty());
}

#[test]
fn a_held_item_shows_the_blockers_it_will_wait_for() {
    let f = Fixture::new(0);
    f.add_checked(&["1", "2"]);
    let t1 = f.item(1).ticket_id;
    let t2 = f.item(2).ticket_id;
    crate::test_helpers::insert_blocks_edge(&f.conn, &t1, &t2);

    f.tick();
    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    f.finish_check(
        &f.last_check_run(),
        &["has_open_questions"],
        "- Which endpoint should the export call?",
    );
    f.tick();
    let held = f.item(2);
    assert_eq!(held.state, QueueState::Parked);
    assert_eq!(held.shown_state(), "not-ready");

    let blocked = |entries: &[StatusEntry]| {
        let entry = entries
            .iter()
            .find(|e| e.item.id == held.id)
            .expect("the held item is listed");
        assert_eq!(
            entry.item.state,
            QueueState::Parked,
            "its state is unchanged"
        );
        entry
            .waiting_on
            .iter()
            .map(|w| format!("{}#{}", w.repo_slug, w.source_id))
            .collect::<Vec<_>>()
    };
    let entries = snapshot(&f.conn, &f.config).unwrap();
    assert_eq!(blocked(&entries), ["alpha#1"]);
    let json = status_json(&entries, &RunnerStatus::default());
    let item = json["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == held.id.as_str())
        .unwrap();
    assert_eq!(item["waiting_on"][0]["ticket"], "1");

    let refreshed = readiness::refresh(&f.conn, &f.config, &f.host.lookup).unwrap();
    assert_eq!(blocked(&refreshed), ["alpha#1"]);
    assert_eq!(
        f.item(2).state,
        QueueState::Parked,
        "refresh leaves it parked"
    );
}

#[test]
fn a_check_without_the_blockers_input_gets_only_the_ticket() {
    let f = Fixture::new(0);
    f.write_check_def(&[]);
    f.add_checked(&["1"]);
    f.tick();
    assert_eq!(f.check_launches(), 1);
    assert!(f.host.check_inputs.borrow()[0].is_empty());

    // Nor when the definition can't be loaded: the check still launches.
    let g = Fixture::new(0);
    g.add_checked(&["1"]);
    g.tick();
    assert_eq!(g.check_launches(), 1);
    assert!(g.host.check_inputs.borrow()[0].is_empty());
}

#[test]
fn a_held_ticket_that_changes_is_checked_again_and_starts_when_ready() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    f.finish_check(&f.last_check_run(), &["has_open_questions"], "Which API?");
    f.tick();
    assert_eq!(f.item(1).shown_state(), "not-ready");
    assert_eq!(f.host.not_ready.borrow().len(), 1);

    // Unchanged: still held, and not re-read again before the next pass.
    f.tick();
    let calls = f.host.fingerprint_calls.get();
    f.host.advance(30);
    f.tick();
    assert_eq!(f.host.fingerprint_calls.get(), calls);
    assert_eq!(f.item(1).shown_state(), "not-ready");

    // A comment answers it: the 5-minute pass sees the change.
    f.host
        .fingerprints
        .borrow_mut()
        .insert("1".into(), "fp-1-answered".into());
    f.host.advance(301);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Pending);
    assert_eq!(f.check_launches(), 2, "checked again in the same poll");

    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready now.");
    f.tick();
    assert_eq!(f.check_state(1), Some(CheckState::Passed));
    assert_eq!(f.item(1).state, QueueState::Running);
}

#[test]
fn a_sync_that_saw_the_held_ticket_rereads_it_before_the_five_minute_pass() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    f.finish_check(&f.last_check_run(), &["has_open_questions"], "Which API?");
    f.tick();
    f.tick();
    let calls = f.host.fingerprint_calls.get();

    f.host
        .fingerprints
        .borrow_mut()
        .insert("1".into(), "fp-1-edited".into());
    f.host.advance(20);
    f.conn
        .execute(
            "UPDATE tickets SET synced_at = ?1 WHERE id = ?2",
            rusqlite::params![f.host.now().to_rfc3339(), f.item(1).ticket_id],
        )
        .unwrap();
    f.host.advance(10);
    f.tick();
    assert!(f.host.fingerprint_calls.get() > calls);
    assert_eq!(f.check_launches(), 2);
}

#[test]
fn approve_starts_a_held_ticket_anyway() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    f.finish_check(&f.last_check_run(), &["has_open_questions"], "Which API?");
    f.tick();

    let approved = approve_item(&f.conn, &f.config, "alpha#1").unwrap();
    assert_eq!(approved.state, QueueState::Pending);
    assert_eq!(approved.check_state(), Some(CheckState::Overridden));
    // The next readiness pass makes it ready.
    f.host.advance(61);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    assert_eq!(f.check_launches(), 1, "not checked again");
}

#[test]
fn retry_checks_a_held_ticket_again_and_refuses_the_other_actions() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    f.finish_check(&f.last_check_run(), &["has_open_questions"], "Which API?");
    f.tick();

    let refused = retry_spec(&f.conn, "alpha#1", Some("plan")).unwrap_err();
    assert!(refused.to_string().contains("queue approve"), "{refused}");
    let outcome = retry_spec(&f.conn, "alpha#1", None).unwrap();
    assert_eq!(outcome.action, RetryAction::CheckAgain);
    assert_eq!(f.check_state(1), Some(CheckState::Due));
    assert!(check::get_verdict(&f.conn, &f.item(1).ticket_id)
        .unwrap()
        .is_none());

    f.tick();
    assert_eq!(f.check_launches(), 2);
}

#[test]
fn a_current_verdict_is_reused_after_a_readd_and_a_restart() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    // Stop it, remove it and add it again, then restart the runner.
    f.conn
        .execute(
            "UPDATE queue_items SET state = 'pending' WHERE id = ?1",
            [f.item(1).id],
        )
        .unwrap();
    remove_items(&f.conn, &["alpha#1".to_string()]).unwrap();
    f.add_checked(&["1"]);
    *f.state.borrow_mut() = RunnerState::default();
    f.tick();
    assert_eq!(f.check_launches(), 1, "the verdict still matches");
    assert_eq!(f.check_state(1), Some(CheckState::Passed));

    // A held verdict is reused too, and holds the ticket without a run.
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    f.finish_check(&f.last_check_run(), &["has_open_questions"], "Which API?");
    f.tick();
    remove_items(&f.conn, &["alpha#1".to_string()]).unwrap();
    f.add_checked(&["1"]);
    *f.state.borrow_mut() = RunnerState::default();
    f.tick();
    assert_eq!(f.check_launches(), 1);
    assert_eq!(f.item(1).shown_state(), "not-ready");
}

#[test]
fn a_checking_item_whose_run_was_never_recorded_is_due_again() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.conn
        .execute(
            "UPDATE queue_items SET check_state = 'checking', check_fingerprint = 'fp-1'",
            [],
        )
        .unwrap();
    *f.state.borrow_mut() = RunnerState::default();
    f.tick();
    // Back to due, and checked again in the same poll.
    assert_eq!(f.check_launches(), 1);
    assert_eq!(f.check_state(1), Some(CheckState::Checking));
}

#[test]
fn a_failed_check_doesnt_hold_the_ticket() {
    // The check run fails.
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    let run = f.last_check_run();
    f.conn
        .execute(
            "UPDATE workflow_runs SET status = 'failed', error = 'boom', \
             ended_at = '2026-01-01T00:00:00Z' WHERE id = ?1",
            [&run],
        )
        .unwrap();
    f.tick();
    let item = f.item(1);
    assert_eq!(item.check_state(), Some(CheckState::Failed));
    let note = item.check.unwrap().note.unwrap();
    assert!(
        note.starts_with("not checked:") && note.contains("boom"),
        "{note}"
    );
    assert_eq!(item.state, QueueState::Running);

    // The run ends with no verdict.
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    f.finish_check(&f.last_check_run(), &[], "Hmm.");
    f.tick();
    assert_eq!(f.check_state(1), Some(CheckState::Failed));
    assert_eq!(f.item(1).state, QueueState::Running);

    // The check can't start.
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.host.check_launch_fails.set(true);
    f.tick();
    let item = f.item(1);
    assert_eq!(item.check_state(), Some(CheckState::Failed));
    assert!(item.check.unwrap().note.unwrap().contains("couldn't start"));
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);

    // The ticket can't be read.
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.host.fingerprint_fails.set(true);
    f.tick();
    assert_eq!(f.check_state(1), Some(CheckState::Failed));
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    assert!(f.host.parked.borrow().is_empty());
    assert!(f.host.not_ready.borrow().is_empty());
}

#[test]
fn a_usage_refusal_holds_the_check_without_failing_it() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    let reset = f.host.now() + chrono::Duration::hours(1);
    f.host
        .refuse_workflows
        .borrow_mut()
        .insert(CHECK_WORKFLOW.into(), Some(reset));
    f.tick();
    assert_eq!(f.check_launches(), 0);
    assert_eq!(f.check_state(1), Some(CheckState::Due));
    assert!(read_row_hold(&f).is_some());
    assert_eq!(f.launches(), 0);

    // Held: not even asked again until the reset.
    let asked = f.host.admit_calls.get();
    let reads = f.host.fingerprint_calls.get();
    f.tick();
    assert_eq!(f.host.admit_calls.get(), asked);
    // And the ticket isn't re-read from GitHub on every tick of the hold.
    assert_eq!(f.host.fingerprint_calls.get(), reads);

    f.host.refuse_workflows.borrow_mut().clear();
    f.host.advance(3601);
    f.tick();
    assert_eq!(f.check_launches(), 1);
}

#[test]
fn a_hold_rereads_a_stored_verdict_at_most_once_per_refresh_interval() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    // Add it again with the stored verdict, while usage holds the runs.
    f.conn
        .execute(
            "UPDATE queue_items SET state = 'pending' WHERE id = ?1",
            [f.item(1).id],
        )
        .unwrap();
    remove_items(&f.conn, &["alpha#1".to_string()]).unwrap();
    f.add_checked(&["1"]);
    *f.state.borrow_mut() = RunnerState::default();
    let hold = |hours: i64| {
        f.conn
            .execute(
                "UPDATE queue_runner SET admission_hold_until = ?1",
                [(f.host.now() + chrono::Duration::hours(hours)).to_rfc3339()],
            )
            .unwrap();
    };

    // The ticket changed since its verdict: it can't be applied, and no check starts.
    f.host
        .fingerprints
        .borrow_mut()
        .insert("1".into(), "fp-1-edited".into());
    hold(2);
    let reads = f.host.fingerprint_calls.get();
    f.tick();
    assert_eq!(f.host.fingerprint_calls.get(), reads + 1);
    assert_eq!(f.check_state(1), Some(CheckState::Due));
    assert_eq!(f.check_launches(), 1);
    assert!(f
        .state
        .borrow()
        .check_read_during_hold
        .contains_key(&f.item(1).id));

    // Not read again within the interval, but again after it.
    f.host.advance(30);
    f.tick();
    assert_eq!(f.host.fingerprint_calls.get(), reads + 1);
    f.host.advance(301);
    f.tick();
    assert_eq!(f.host.fingerprint_calls.get(), reads + 2);

    // Back to the verdict's text: it applies without a run, even during the hold.
    f.host.fingerprints.borrow_mut().clear();
    f.host.advance(301);
    f.tick();
    assert_eq!(f.check_state(1), Some(CheckState::Passed));
    assert_eq!(f.check_launches(), 1);
}

#[test]
fn the_hold_read_record_is_dropped_when_the_hold_ends() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.tick();
    f.finish_check(&f.last_check_run(), &["ticket_ready"], "Ready.");
    f.tick();
    f.conn
        .execute(
            "UPDATE queue_items SET state = 'pending' WHERE id = ?1",
            [f.item(1).id],
        )
        .unwrap();
    remove_items(&f.conn, &["alpha#1".to_string()]).unwrap();
    f.add_checked(&["1"]);
    *f.state.borrow_mut() = RunnerState::default();
    f.host
        .fingerprints
        .borrow_mut()
        .insert("1".into(), "fp-1-edited".into());
    f.conn
        .execute(
            "UPDATE queue_runner SET admission_hold_until = ?1",
            [(f.host.now() + chrono::Duration::hours(1)).to_rfc3339()],
        )
        .unwrap();
    f.tick();
    assert_eq!(f.state.borrow().check_read_during_hold.len(), 1);

    f.conn
        .execute("UPDATE queue_runner SET admission_hold_until = NULL", [])
        .unwrap();
    f.tick();
    assert!(f.state.borrow().check_read_during_hold.is_empty());
    assert_eq!(f.check_launches(), 2, "checked again once the hold ended");
}

#[test]
fn held_tickets_are_reread_a_few_per_tick() {
    let f = Fixture::new(0);
    f.add_checked(&["1", "2", "3"]);
    for _ in 0..3 {
        f.tick();
        f.finish_check(&f.last_check_run(), &["has_open_questions"], "Which API?");
    }
    f.tick();
    for n in 1..=3 {
        assert_eq!(f.item(n).shown_state(), "not-ready");
    }
    // A fresh runner: every held ticket is due for a read.
    *f.state.borrow_mut() = RunnerState::default();
    let reads = f.host.fingerprint_calls.get();
    f.tick();
    assert_eq!(f.host.fingerprint_calls.get(), reads + 2, "two in a tick");
    f.tick();
    assert_eq!(f.host.fingerprint_calls.get(), reads + 3, "the third next");
    f.tick();
    assert_eq!(f.host.fingerprint_calls.get(), reads + 3, "none due now");
}

/// The ticket-run hold in the runner row.
fn read_row_hold(f: &Fixture) -> Option<String> {
    runner_status_with(&f.conn, f.host.now(), 60, &|_| true)
        .unwrap()
        .admission_hold_until
}

#[test]
fn a_ticket_with_a_worktree_or_a_pr_isnt_checked() {
    let f = Fixture::new(0);
    let repo = find_repo(&f.conn, &f.config, "alpha").unwrap();
    let syncer = TicketSyncer::new(&f.conn);
    syncer
        .upsert_tickets(&repo.id, &[make_ticket("1", "ticket 1")])
        .unwrap();
    let ticket = syncer.get_by_source_id(&repo.id, "1").unwrap();
    insert_test_worktree(&f.conn, "w-old", &repo.id, "feat-1-old", "/tmp/w-old");
    f.conn
        .execute(
            "UPDATE worktrees SET ticket_id = ?1 WHERE id = 'w-old'",
            [&ticket.id],
        )
        .unwrap();
    let report = f.add_checked(&["1", "2"]);
    assert_eq!(report.checking, ["alpha#2"]);
    assert_eq!(f.check_state(1), Some(CheckState::Skipped));

    // An item that got a PR before its check ran is skipped then.
    set_pr_number(&f.conn, &f.item(2).id, 7).unwrap();
    f.tick();
    assert_eq!(f.check_state(2), Some(CheckState::Skipped));
    assert_eq!(f.check_launches(), 0);
}

#[test]
fn with_the_check_off_the_queue_behaves_as_before() {
    let f = Fixture::new(2);
    assert!(f.item(1).check.is_none());
    f.tick();
    assert_eq!(f.check_launches(), 0);
    assert_eq!(f.host.fingerprint_calls.get(), 0);
    assert_eq!(f.item(1).state, QueueState::Running);
}

// ---------------------------------------------------------------------------------------
// The recommended command for a queue item's request (#3930)
// ---------------------------------------------------------------------------------------

#[test]
fn a_sign_off_recommends_approving_the_item() {
    let f = Fixture::new(1);
    let id = f.item(1).id;
    park_item(
        &f.conn,
        &id,
        "the PR changes the pipeline",
        ParkedFrom::Merge,
        None,
        Some(SignOff::Needed),
        None,
    )
    .unwrap();
    let kind = crate::waits::PersonRequestKind::MergeSignOff { criteria_count: 0 };
    assert_eq!(
        recommended_command(&f.conn, &id, &kind).unwrap().as_deref(),
        Some("conductor queue approve alpha#1")
    );
}

#[test]
fn an_already_fixed_item_recommends_closing_it_as_fixed() {
    let (f, _run) = Fixture::already_fixed_with_a_dependent();
    let id = f.item(1).id;
    let kind = crate::waits::PersonRequestKind::AlreadyFixed;
    assert_eq!(
        recommended_command(&f.conn, &id, &kind).unwrap().as_deref(),
        Some("conductor queue retry alpha#1 --close-as-fixed")
    );
}

#[test]
fn a_failed_item_recommends_resuming_at_the_failed_step() {
    let f = parked_chain();
    let id = f.item(1).id;
    let kind = crate::waits::PersonRequestKind::Failed;
    assert_eq!(
        recommended_command(&f.conn, &id, &kind).unwrap().as_deref(),
        Some("conductor queue retry alpha#1 --from-step verify")
    );
}

#[test]
fn a_kind_the_queue_has_no_command_for_and_a_missing_item_give_none() {
    let f = Fixture::new(1);
    let id = f.item(1).id;
    let gate = crate::waits::PersonRequestKind::Gate;
    assert_eq!(recommended_command(&f.conn, &id, &gate).unwrap(), None);
    let failed = crate::waits::PersonRequestKind::Failed;
    assert_eq!(recommended_command(&f.conn, "nope", &failed).unwrap(), None);
}

// ---------------------------------------------------------------------------------------
// PRs a person merges: `[[queue.hold_merge]]` (#3920)
// ---------------------------------------------------------------------------------------

/// A `pipeline.toml` with one rule that holds every GitHub ticket's PR into `main`.
const HOLD_MAIN: &str = "[[queue.hold_merge]]\nsource_type = \"github\"\nbase = \"ma*\"\n\
                         reason = \"QA merges this PR\"\n";

impl Fixture {
    /// Write alpha's `.conductor/pipeline.toml` in its registered checkout.
    fn pipeline_toml(&self, text: &str) {
        let dir = self.alpha_dir.path().join(".conductor");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pipeline.toml"), text).unwrap();
    }

    fn assert_held(&self, n: usize) {
        let item = self.item(n);
        assert_eq!(item.state, QueueState::Parked);
        assert_eq!(item.shown_state(), "held");
        assert_eq!(park_kind(&item), Some(ParkKind::Held));
        assert_eq!(hold_reason(&item), Some("QA merges this PR"));
        assert_eq!(item.parked_from, Some(ParkedFrom::Merge));
        assert_eq!(item.merge_run_id, None);
        assert_eq!(
            super::person::person_request(&item, None, None, None, self.host.now()),
            None,
            "a held item needs no person"
        );
    }
}

#[test]
fn a_finished_item_whose_pr_a_person_merges_is_held_and_never_merged() {
    let f = Fixture::new(2);
    f.pipeline_toml(HOLD_MAIN);
    assert_eq!(f.tick().started, vec![f.item(1).id]);
    f.finish_approved(1);
    let report = f.tick();

    f.assert_held(1);
    assert_eq!(f.item(1).pr_number, Some(42));
    assert!(report.merges_started.is_empty());
    assert!(f.host.merge_launches.borrow().is_empty());
    assert!(f.host.parked.borrow().is_empty(), "a hold notifies nobody");
    // A held item doesn't hold the next same-base item: it starts in the same tick.
    assert_eq!(report.started, vec![f.item(2).id]);

    // It stays held tick after tick.
    f.host.advance(runner::READINESS_EVERY.as_secs() as i64);
    f.tick();
    f.assert_held(1);
    assert!(f.host.merge_launches.borrow().is_empty());

    // Nothing to retry or approve; it can still be removed.
    let msg = retry_spec(&f.conn, "alpha#1", None).unwrap_err();
    let msg = msg.to_string();
    assert!(msg.contains("held for a person to merge its PR"), "{msg}");
    assert!(msg.contains("QA merges this PR"), "{msg}");
    let msg = approve_item(&f.conn, &f.config, "alpha#1").unwrap_err();
    let msg = msg.to_string();
    assert!(msg.contains("held for a person to merge"), "{msg}");
    remove_item(&f.conn, &f.item(1).id).unwrap();
}

#[test]
fn an_approved_item_whose_pr_a_person_merges_is_held_before_its_merge() {
    // Approved by an older runner, before the rule was read: the merge lane holds it.
    let f = Fixture::new(1);
    f.pipeline_toml(HOLD_MAIN);
    set_state(&f.conn, &f.item(1).id, QueueState::Approved, None).unwrap();
    let report = f.tick();
    f.assert_held(1);
    assert!(report.moved.contains(&f.item(1).id));
    assert!(report.merges_started.is_empty());
    assert!(f.host.merge_launches.borrow().is_empty());
    assert!(f.host.parked.borrow().is_empty());
}

#[test]
fn an_approved_item_whose_hold_check_fails_is_not_merged() {
    let f = Fixture::new(1);
    f.pipeline_toml(HOLD_MAIN);
    set_state(&f.conn, &f.item(1).id, QueueState::Approved, None).unwrap();
    // The rule matches, but the item can't be parked.
    f.conn
        .execute_batch(
            "CREATE TRIGGER refuse_park BEFORE UPDATE ON queue_items
             WHEN NEW.state = 'parked' BEGIN SELECT RAISE(ABORT, 'park refused'); END",
        )
        .unwrap();
    let report = f.tick();
    let error = report.error.unwrap();
    assert!(error.contains("park refused"), "{error}");
    assert_eq!(f.item(1).state, QueueState::Approved);
    assert!(report.merges_started.is_empty());
    assert!(f.host.merge_launches.borrow().is_empty());

    f.conn.execute_batch("DROP TRIGGER refuse_park").unwrap();
    f.tick();
    f.assert_held(1);
    assert!(f.host.merge_launches.borrow().is_empty());
}

#[test]
fn an_item_approved_after_the_hold_check_waits_for_the_next_one() {
    let f = Fixture::new(2);
    f.pipeline_toml(HOLD_MAIN);
    let (one, two) = (f.item(1).id, f.item(2).id);
    set_state(&f.conn, &one, QueueState::Approved, None).unwrap();
    // Item 2 is approved while the check holds item 1, as by `queue approve`.
    f.conn
        .execute_batch(&format!(
            "CREATE TRIGGER approve_late AFTER UPDATE ON queue_items
             WHEN NEW.id = '{one}' AND NEW.state = 'parked'
             BEGIN UPDATE queue_items SET state = 'approved' WHERE id = '{two}'; END"
        ))
        .unwrap();
    let report = f.tick();
    f.assert_held(1);
    assert!(report.merges_started.is_empty());
    assert!(f.host.merge_launches.borrow().is_empty());

    f.conn.execute_batch("DROP TRIGGER approve_late").unwrap();
    f.tick();
    f.assert_held(2);
    assert!(f.host.merge_launches.borrow().is_empty());
}

#[test]
fn an_item_no_hold_rule_matches_merges_as_before() {
    for rules in [
        // Another base.
        "[[queue.hold_merge]]\nbase = \"release/*\"\nreason = \"QA merges this PR\"\n",
        // Another tracker.
        "[[queue.hold_merge]]\nsource_type = \"jira\"\nbase = \"*\"\nreason = \"QA\"\n",
        // No rules at all.
        "[queue]\n",
    ] {
        let f = Fixture::new(1);
        f.pipeline_toml(rules);
        f.tick();
        f.finish_approved(1);
        let report = f.tick();
        assert_eq!(f.item(1).state, QueueState::Merging, "{rules}");
        assert_eq!(report.merges_started, vec![f.item(1).id], "{rules}");
        assert_eq!(f.host.merge_launches.borrow().len(), 1, "{rules}");
    }
}

#[test]
fn an_unreadable_hold_rule_parks_the_item_as_failed_without_a_merge() {
    for text in [
        "[[queue.hold_merge]]\nbase = \"main\"\nreason = \"\"\n",
        "[[queue.hold_merge]]\nbase = \"main\"\nreason = \"QA\"\nmerge = \"never\"\n",
        "not toml [",
    ] {
        let f = Fixture::new(1);
        f.tick();
        f.pipeline_toml(text);
        f.finish_approved(1);
        f.tick();
        let item = f.item(1);
        assert_eq!(item.state, QueueState::Parked, "{text}");
        assert_eq!(park_kind(&item), Some(ParkKind::Failed), "{text}");
        assert_eq!(item.parked_from, Some(ParkedFrom::Merge), "{text}");
        let reason = item.parked_reason.unwrap();
        assert!(reason.contains("merge holds"), "{reason}");
        assert!(f.host.merge_launches.borrow().is_empty(), "{text}");
        let parked = f.host.parked.borrow();
        assert_eq!(parked.len(), 1, "{text}");
        assert_eq!(parked[0].0, "alpha#1");
    }
}

#[test]
fn the_dependent_of_a_held_item_waits_on_its_merge_and_is_released_by_it() {
    use crate::waits::{ResourceWait, Wait};

    let f = Fixture::new(3);
    f.pipeline_toml(HOLD_MAIN);
    f.block("alpha#1", "alpha#2");
    assert_eq!(f.tick().started, vec![f.item(1).id]);
    f.finish_approved(1);
    let report = f.tick();
    f.assert_held(1);
    // The unrelated same-base item starts; the dependent waits, not parked.
    assert_eq!(report.started, vec![f.item(3).id]);
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Pending);
    assert_eq!(two.parked_from, None);
    let entries = super::readiness::snapshot(&f.conn, &f.config).unwrap();
    let wait_of = |id: &str| {
        entries
            .iter()
            .find(|e| e.item.id == id)
            .and_then(|e| e.wait.clone())
    };
    let merge = Some(Wait::Resource(ResourceWait::Merge {
        ticket: "alpha#1".into(),
        pr: Some(42),
    }));
    assert_eq!(wait_of(&two.id), merge);
    assert_eq!(wait_of(&f.item(1).id), merge);

    // The unrelated item's run ends and frees the only slot: readiness is read only with a
    // slot free. The dependent still waits.
    f.finish_approved(3);
    f.tick();
    assert_eq!(f.item(2).state, QueueState::Pending);

    // QA merges the PR: the item is merged and its dependent goes on.
    f.host.lookup.merged_prs.borrow_mut().insert(42);
    f.host.advance(runner::READINESS_EVERY.as_secs() as i64);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Merged);
    f.host.advance(runner::READINESS_EVERY.as_secs() as i64);
    f.tick();
    let two = f.item(2);
    assert!(
        matches!(two.state, QueueState::Ready | QueueState::Running),
        "{}",
        two.state
    );
    assert!(f.host.parked.borrow().is_empty());
}

#[test]
fn a_held_pr_closed_without_merging_fails_the_item_and_parks_its_dependent() {
    let f = Fixture::new(2);
    f.pipeline_toml(HOLD_MAIN);
    f.block("alpha#1", "alpha#2");
    f.tick();
    f.finish_approved(1);
    f.tick();
    f.assert_held(1);

    f.host.lookup.closed_prs.borrow_mut().insert(42);
    f.host.advance(runner::READINESS_EVERY.as_secs() as i64);
    let report = f.tick();
    let one = f.item(1);
    assert!(report.moved.contains(&one.id));
    assert_eq!(park_kind(&one), Some(ParkKind::Failed));
    assert_eq!(one.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(
        one.parked_reason.as_deref(),
        Some("PR #42 was closed without merging")
    );
    let parked = f.host.parked.borrow();
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].0, "alpha#1");
    assert_eq!(
        f.host.park_details.borrow()[0].2,
        vec!["alpha#2".to_string()]
    );
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Parked);
    assert_eq!(two.parked_from, Some(ParkedFrom::Dependency));
    assert!(f.host.merge_launches.borrow().is_empty());
}

// ---------------------------------------------------------------------------------------
// Bringing the new base into the next PRs (#3934)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// Make the item `label` names `approved`, with a worktree, as a finished ticket run leaves it.
    fn approved_with_worktree(&self, label: &str) {
        let item = resolve_item(&self.conn, label).unwrap();
        let wt = format!("w-{}-{}", item.repo_slug, item.ticket_source_id);
        insert_test_worktree(
            &self.conn,
            &wt,
            &item.repo_id,
            &format!("feat-{}-{}", item.repo_slug, item.ticket_source_id),
            &format!("/tmp/queue-runner-test/{wt}"),
        );
        set_worktree(&self.conn, &item.id, &wt).unwrap();
        set_state(&self.conn, &item.id, QueueState::Approved, None).unwrap();
    }

    /// Make alpha#`n` `merging`, with a live `verify-and-merge` run. Returns the run.
    fn merging_now(&self, n: usize) -> String {
        self.approved_with_worktree(&format!("alpha#{n}"));
        let item = self.item(n);
        let run = seed_workflow_run_on_worktree(
            &self.conn,
            item.worktree_id.as_deref().unwrap(),
            MERGE_WORKFLOW,
            WorkflowRunStatus::Running,
            None,
            None,
        );
        set_state(&self.conn, &item.id, QueueState::Merging, None).unwrap();
        set_merge_run(&self.conn, &item.id, Some(&run)).unwrap();
        run
    }

    fn set_base_check(&self, outcome: Option<CheckOutcome>) {
        *self.host.base_check_outcome.borrow_mut() = outcome;
    }

    fn merges_of(&self, id: &str) -> usize {
        self.host
            .merge_launches
            .borrow()
            .iter()
            .filter(|(i, _)| i == id)
            .count()
    }
}

#[test]
fn after_a_merge_the_next_item_on_its_base_is_checked_before_its_merge() {
    let f = Fixture::new(3);
    f.add_beta(1);
    let merge = f.merging_now(1);
    f.approved_with_worktree("alpha#2");
    // Another base, and another repo: not checked.
    f.approved_with_worktree("alpha#3");
    f.conn
        .execute(
            "UPDATE queue_items SET base_branch = 'release/1.0' WHERE id = ?1",
            [f.item(3).id],
        )
        .unwrap();
    f.approved_with_worktree("beta#1");
    f.set_base_check(None);

    let admits = f.host.admit_calls.get();
    f.set_run_status(&merge, "completed");
    let report = f.tick();
    let two = f.item(2).id;
    assert_eq!(f.item(1).state, QueueState::Merged);
    assert_eq!(report.base_checks, vec![two.clone()]);
    assert_eq!(*f.host.base_checks.borrow(), vec![two.clone()]);
    // The check holds the lane: no merge starts, of its base or any other, and it was not
    // admitted.
    assert!(report.merges_started.is_empty(), "{report:?}");
    assert_eq!(f.host.merge_launches.borrow().len(), 0);
    assert_eq!(f.host.admit_calls.get(), admits);
    assert_eq!(f.item(2).state, QueueState::Approved);

    // Still running: nothing changes.
    let report = f.tick();
    assert!(report.merges_started.is_empty());
    assert!(report.base_checks.is_empty());

    f.set_base_check(Some(CheckOutcome::Passed { note: None }));
    let report = f.tick();
    assert_eq!(report.merges_started, vec![two.clone()]);
    assert_eq!(f.item(2).state, QueueState::Merging);
    assert_eq!(*f.host.base_checks.borrow(), vec![two]);
}

#[test]
fn a_merge_checks_no_parked_gated_or_held_item() {
    let f = Fixture::new(4);
    let merge = f.merging_now(1);
    f.approved_with_worktree("alpha#2");
    park_item(
        &f.conn,
        &f.item(2).id,
        "failed at plan",
        ParkedFrom::Run,
        None,
        None,
        None,
    )
    .unwrap();
    f.approved_with_worktree("alpha#3");
    set_state(&f.conn, &f.item(3).id, QueueState::Gated, None).unwrap();
    f.approved_with_worktree("alpha#4");
    f.pipeline_toml(HOLD_MAIN);

    f.set_run_status(&merge, "completed");
    let report = f.tick();
    assert!(report.base_checks.is_empty(), "{report:?}");
    assert!(f.host.base_checks.borrow().is_empty());
    f.assert_held(4);
    assert_eq!(f.item(2).state, QueueState::Parked);
    assert_eq!(f.item(3).state, QueueState::Gated);
}

#[test]
fn a_failed_base_check_parks_the_item_from_the_merge_and_never_merges_it() {
    let f = Fixture::new(3);
    f.block("alpha#2", "alpha#3");
    let merge = f.merging_now(1);
    f.approved_with_worktree("alpha#2");
    let reason = "the build (`cargo test --workspace --no-run`) fails after merging origin/main:\n\
                  error[E0425]: cannot find function `gone`";
    f.set_base_check(Some(CheckOutcome::Failed(reason.to_string())));

    f.set_run_status(&merge, "completed");
    let report = f.tick();
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Parked);
    assert_eq!(two.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(two.merge_run_id, None);
    let expected = format!("after a merge into main: {reason}");
    assert_eq!(two.parked_reason.as_deref(), Some(expected.as_str()));
    assert!(report.moved.contains(&two.id));
    let parked = f.host.parked.borrow().clone();
    assert_eq!(parked.len(), 1, "{parked:?}");
    assert_eq!(parked[0].0, "alpha#2");
    assert_eq!(parked[0].1, expected);
    assert_eq!(
        f.host.park_details.borrow()[0].2,
        vec!["alpha#3".to_string()]
    );
    assert_eq!(f.item(3).state, QueueState::Parked);

    f.tick();
    assert_eq!(f.merges_of(&two.id), 0);
    assert_eq!(f.host.base_checks.borrow().len(), 1);
}

#[test]
fn a_merge_outside_the_queue_checks_the_next_item_on_its_base() {
    let f = Fixture::new(2);
    let one = f.item(1).id;
    set_pr_number(&f.conn, &one, 5).unwrap();
    park_item(
        &f.conn,
        &one,
        "verify-and-merge refused",
        ParkedFrom::Merge,
        None,
        None,
        None,
    )
    .unwrap();
    f.approved_with_worktree("alpha#2");
    f.host.lookup.merged_prs.borrow_mut().insert(5);
    f.set_base_check(None);

    let report = f.tick();
    let two = f.item(2).id;
    assert_eq!(f.item(1).state, QueueState::Merged);
    assert_eq!(report.base_checks, vec![two.clone()]);
    assert_eq!(f.merges_of(&two), 0);

    f.set_base_check(Some(CheckOutcome::Passed { note: None }));
    let report = f.tick();
    assert_eq!(report.merges_started, vec![two]);
}

#[test]
fn the_check_in_flight_is_finished_without_starting_another() {
    let f = Fixture::new(2);
    let merge = f.merging_now(1);
    f.approved_with_worktree("alpha#2");
    f.set_base_check(None);
    f.set_run_status(&merge, "completed");
    f.tick();
    assert!(f.state.borrow().follow_ups.busy());

    // The check ends while a stopping runner waits for it; its failure is still recorded.
    let outcome = f.host.base_check_outcome.clone();
    let mut state = f.state.take();
    *outcome.borrow_mut() = Some(CheckOutcome::Failed("conflicts in a.rs".into()));
    let mut report = TickReport::default();
    super::base_check::finish_in_flight(&f.conn, &f.config, &f.host, &mut state, &mut report);
    assert!(!state.follow_ups.busy());
    assert_eq!(f.item(2).state, QueueState::Parked);
}

#[test]
fn an_item_whose_merge_run_is_live_gets_no_base_check() {
    let f = Fixture::new(2);
    let merge = f.merging_now(1);
    f.approved_with_worktree("alpha#2");
    let two = f.item(2);
    let run = seed_workflow_run_on_worktree(
        &f.conn,
        two.worktree_id.as_deref().unwrap(),
        MERGE_WORKFLOW,
        WorkflowRunStatus::Running,
        None,
        None,
    );
    set_merge_run(&f.conn, &two.id, Some(&run)).unwrap();

    f.set_run_status(&merge, "completed");
    let report = f.tick();
    assert!(report.base_checks.is_empty(), "{report:?}");
    assert!(f.host.base_checks.borrow().is_empty());
}

#[test]
fn a_failed_base_check_does_not_park_an_item_that_moved_on() {
    let f = Fixture::new(2);
    let merge = f.merging_now(1);
    f.approved_with_worktree("alpha#2");
    f.set_base_check(None);
    f.set_run_status(&merge, "completed");
    f.tick();
    let two = f.item(2).id;
    assert_eq!(*f.host.base_checks.borrow(), vec![two.clone()]);

    set_state(&f.conn, &two, QueueState::Cancelled, None).unwrap();
    f.set_base_check(Some(CheckOutcome::Failed("conflicts in a.rs".into())));
    f.tick();
    assert_eq!(f.item(2).state, QueueState::Cancelled);
    assert!(f.host.parked.borrow().is_empty());
}

#[test]
fn a_failed_base_check_drops_the_refused_merge_run_before_parking() {
    let f = Fixture::new(2);
    let merge = f.merging_now(1);
    f.approved_with_worktree("alpha#2");
    let two = f.item(2);
    let refused = seed_workflow_run_on_worktree(
        &f.conn,
        two.worktree_id.as_deref().unwrap(),
        MERGE_WORKFLOW,
        WorkflowRunStatus::Failed,
        None,
        None,
    );
    set_merge_run(&f.conn, &two.id, Some(&refused)).unwrap();
    f.set_base_check(Some(CheckOutcome::Failed("conflicts in a.rs".into())));

    f.set_run_status(&merge, "completed");
    f.tick();
    let two = f.item(2);
    assert_eq!(two.state, QueueState::Parked);
    assert_eq!(two.merge_run_id, None);
}

#[test]
fn a_base_check_that_errored_is_the_runners_error_and_parks_nothing() {
    let f = Fixture::new(2);
    let merge = f.merging_now(1);
    f.approved_with_worktree("alpha#2");
    f.set_base_check(Some(CheckOutcome::Errored("couldn't push".into())));

    f.set_run_status(&merge, "completed");
    let report = f.tick();
    let error = report.error.expect("the error is reported");
    assert!(error.contains("alpha#2"), "{error}");
    assert!(error.contains("couldn't push"), "{error}");
    assert!(f.host.parked.borrow().is_empty());
}

#[test]
fn a_stop_waits_for_the_base_check_in_flight_and_keeps_heartbeating() {
    let f = Fixture::new(2);
    let merge = f.merging_now(1);
    f.approved_with_worktree("alpha#2");
    f.set_run_status(&merge, "completed");
    f.set_base_check(None);
    f.host.stop_on_base_check.set(true);
    // Far longer than the heartbeat's stale threshold.
    *f.host.base_check_ends_after.borrow_mut() =
        Some((600, CheckOutcome::Failed("conflicts in a.rs".into())));

    let end = run_loop(&f.conn, &f.config, &f.host, RUNNER, "b").unwrap();
    assert_eq!(end, LoopEnd::Stopped);
    assert_eq!(f.item(2).state, QueueState::Parked);
    let heartbeat = f.runner().heartbeat_at.expect("a heartbeat");
    let heartbeat = DateTime::parse_from_rfc3339(&heartbeat).unwrap();
    assert!((f.host.now() - heartbeat.with_timezone(&Utc)).num_seconds() <= 1);
}

// ---------------------------------------------------------------------------------------
// Holding an item's merge until another merges (#3933)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// `queue hold <label> --after <after>`.
    fn hold(&self, label: &str, after: &str) -> Result<HoldOutcome> {
        hold_item(&self.conn, label, after)
    }

    /// The message of a refused `queue hold`.
    fn hold_refused(&self, label: &str, after: &str) -> String {
        match self.hold(label, after) {
            Err(ConductorError::InvalidInput(message)) => message,
            other => panic!("expected {label} --after {after} refused, got {other:?}"),
        }
    }

    /// The `verify-and-merge` launches so far, by item id.
    fn merged_items(&self) -> Vec<String> {
        self.host
            .merge_launches
            .borrow()
            .iter()
            .map(|(id, _)| id.clone())
            .collect()
    }
}

#[test]
fn a_held_item_merges_only_after_the_item_it_waits_for_merged() {
    let f = Fixture::new(2);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Running);
    let outcome = f.hold("alpha#1", "alpha#2").unwrap();
    assert_eq!(outcome.after, "alpha#2");
    assert!(!outcome.after_done);
    assert_eq!(outcome.replaced, None);
    // A running item's run isn't touched by the hold.
    f.tick();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Running);
    assert_eq!(
        one.hold.as_ref().map(|h| h.item_id.as_str()),
        Some(f.item(2).id.as_str())
    );
    assert_eq!(f.launches(), 1);

    // alpha#1 is approved but doesn't merge, and doesn't hold alpha#2 back from starting.
    f.finish_approved(1);
    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Approved);
    assert!(report.merges_started.is_empty());
    assert_eq!(report.started, vec![f.item(2).id]);

    // alpha#2 comes after alpha#1 in the queue, and merges first.
    f.finish_approved(2);
    let report = f.tick();
    assert_eq!(report.merges_started, vec![f.item(2).id]);
    assert_eq!(f.item(1).state, QueueState::Approved);
    assert_eq!(f.merged_items(), vec![f.item(2).id]);

    let merge = f.item(2).merge_run_id.unwrap();
    f.set_run_status(&merge, "completed");
    let report = f.tick();
    assert_eq!(f.item(2).state, QueueState::Merged);
    // The hold is released. alpha#1 gets the new base checked first (#3934), then merges.
    assert_eq!(f.item(1).hold, None);
    let mut started = report.merges_started;
    if started.is_empty() {
        started = f.tick().merges_started;
    }
    assert_eq!(started, vec![f.item(1).id]);
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Merging);
    assert_eq!(one.hold, None);
    assert_eq!(f.merged_items(), vec![f.item(2).id, one.id.clone()]);
}

#[test]
fn a_held_approved_item_parks_as_a_failed_merge_when_the_other_fails() {
    let f = Fixture::new(2);
    f.tick();
    f.hold("alpha#1", "alpha#2").unwrap();
    f.finish_approved(1);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Approved);
    assert_eq!(f.item(2).state, QueueState::Running);
    let parked_before = f.host.parked.borrow().len();

    let run = f.item(2).workflow_run_id.unwrap();
    f.fail_step(&run, "verify", "tests failed", 0);
    f.tick();
    assert_eq!(f.item(2).state, QueueState::Parked);
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    assert_eq!(one.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(one.hold, None);
    assert_eq!(one.hold_ended, None);
    assert_eq!(park_kind(&one), Some(ParkKind::Failed));
    assert!(needs_person(&one, None));
    request_agrees(&f, &one);
    let reason = one.parked_reason.clone().unwrap();
    assert!(
        reason.starts_with("alpha#2, which its merge waited on, failed: ")
            && reason.contains("tests"),
        "{reason}"
    );
    let parked = f.host.parked.borrow();
    assert_eq!(parked.len(), parked_before + 2, "{parked:?}");
    assert!(parked
        .iter()
        .any(|(label, r, _, _)| label == "alpha#1" && *r == reason));
    drop(parked);
    // A failed merge: the retry runs the merge again.
    let plan = retry_plan(&f.conn, &one).unwrap().unwrap();
    assert_eq!(
        plan.recommended().map(|o| o.action),
        Some(RetryAction::MergeAgain)
    );
    assert!(f.merged_items().is_empty());

    let outcome = retry_spec(&f.conn, "alpha#1", None).unwrap();
    assert_eq!(outcome.action, RetryAction::MergeAgain);
    let report = f.tick();
    assert_eq!(report.merges_started, vec![one.id]);
}

#[test]
fn a_held_running_item_runs_on_and_parks_once_approved_when_the_other_fails() {
    let f = Fixture::new(2);
    f.tick();
    f.hold("alpha#1", "alpha#2").unwrap();
    f.fail("alpha#2");
    f.tick();
    let one = f.item(1);
    // Its run goes on; the reason waits for it to be approved.
    assert_eq!(one.state, QueueState::Running);
    assert_eq!(one.hold, None);
    let ended = one.hold_ended.clone().unwrap();
    assert!(
        ended.starts_with("alpha#2, which its merge waited on, failed: "),
        "{ended}"
    );
    assert!(!needs_person(&one, None));
    assert!(!f.host.parked.borrow().iter().any(|(l, ..)| l == "alpha#1"));

    f.finish_approved(1);
    let report = f.tick();
    assert!(report.merges_started.is_empty());
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    assert_eq!(one.parked_from, Some(ParkedFrom::Merge));
    assert_eq!(one.parked_reason.as_deref(), Some(ended.as_str()));
    assert_eq!(one.hold_ended, None);
    assert!(f.merged_items().is_empty());
    assert!(f
        .host
        .parked
        .borrow()
        .iter()
        .any(|(l, r, _, _)| l == "alpha#1" && *r == ended));
}

#[test]
fn a_hold_ends_when_the_other_item_needs_a_sign_off_or_leaves() {
    for case in ["sign-off", "removed", "cancelled"] {
        let f = Fixture::new(3);
        let one = f.item(1).id;
        set_state(&f.conn, &one, QueueState::Approved, None).unwrap();
        f.hold("alpha#1", "alpha#3").unwrap();
        f.tick();
        assert_eq!(f.item(1).state, QueueState::Approved, "{case}");
        let three = f.item(3).id;
        match case {
            "sign-off" => park_item(
                &f.conn,
                &three,
                "needs sign-off",
                ParkedFrom::Merge,
                None,
                Some(SignOff::Needed),
                None,
            )
            .unwrap(),
            "removed" => {
                remove_item(&f.conn, &three).unwrap();
            }
            _ => set_state(&f.conn, &three, QueueState::Cancelled, None).unwrap(),
        }
        f.tick();
        let item = f.item(1);
        assert_eq!(item.state, QueueState::Parked, "{case}");
        assert_eq!(item.parked_from, Some(ParkedFrom::Merge), "{case}");
        let want = if case == "sign-off" {
            "alpha#3, which its merge waited on, needs a sign-off"
        } else {
            "alpha#3, which its merge waited on, left the queue before it merged; retry \
             alpha#1 to merge it anyway"
        };
        assert_eq!(item.parked_reason.as_deref(), Some(want), "{case}");
        assert!(f.merged_items().is_empty(), "{case}");
    }
}

#[test]
fn clearing_a_hold_lets_the_merge_start() {
    let f = Fixture::new(2);
    f.tick();
    f.hold("alpha#1", "alpha#2").unwrap();
    f.finish_approved(1);
    f.tick();
    assert_eq!(f.item(1).state, QueueState::Approved);
    assert!(f.merged_items().is_empty());

    let cleared = clear_hold(&f.conn, "alpha#1").unwrap();
    assert_eq!(cleared.hold, None);
    let report = f.tick();
    assert_eq!(report.merges_started, vec![f.item(1).id]);
    // Nothing left to clear.
    let err = clear_hold(&f.conn, "alpha#1").unwrap_err().to_string();
    assert!(err.contains("no hold"), "{err}");
}

#[test]
fn clearing_an_ended_hold_lets_the_item_merge_instead_of_parking() {
    let f = Fixture::new(2);
    f.tick();
    f.hold("alpha#1", "alpha#2").unwrap();
    f.fail("alpha#2");
    f.tick();
    assert!(f.item(1).hold_ended.is_some());
    clear_hold(&f.conn, "alpha#1").unwrap();
    assert_eq!(f.item(1).hold_ended, None);
    f.finish_approved(1);
    let report = f.tick();
    assert_eq!(report.merges_started, vec![f.item(1).id]);
}

#[test]
fn hold_refuses_what_it_cannot_hold_and_changes_nothing() {
    let f = Fixture::new(6);
    f.fail("alpha#1");
    let message = f.hold_refused("alpha#1", "alpha#2");
    assert!(message.contains("retry alpha#1 --after"), "{message}");
    set_state(&f.conn, &f.item(2).id, QueueState::Merging, None).unwrap();
    let message = f.hold_refused("alpha#2", "alpha#3");
    assert!(message.contains("its merge already started"), "{message}");
    set_state(&f.conn, &f.item(3).id, QueueState::Merged, None).unwrap();
    let message = f.hold_refused("alpha#3", "alpha#4");
    assert!(message.contains("no merge left"), "{message}");
    set_state(&f.conn, &f.item(3).id, QueueState::Failed, None).unwrap();
    assert!(f
        .hold_refused("alpha#3", "alpha#4")
        .contains("only an item that hasn't failed"));

    assert!(f.hold_refused("alpha#4", "alpha#4").contains("itself"));
    assert!(f
        .hold_refused("alpha#4", "alpha#9")
        .contains("queue it first"));
    // A target that needs a person now.
    let message = f.hold_refused("alpha#4", "alpha#1");
    assert!(
        message.contains("conductor queue fixing alpha#1"),
        "{message}"
    );
    assert_eq!(f.item(4).hold, None);

    // A cycle through another hold.
    f.hold("alpha#5", "alpha#6").unwrap();
    let message = f.hold_refused("alpha#6", "alpha#5");
    assert!(
        message.contains("alpha#5 can't merge before alpha#6 (alpha#6 -> alpha#5)"),
        "{message}"
    );
    assert_eq!(f.item(6).hold, None);

    // A second hold replaces the first.
    let outcome = f.hold("alpha#5", "alpha#4").unwrap();
    assert_eq!(outcome.replaced.as_deref(), Some("alpha#6"));
    assert_eq!(f.item(5).hold.map(|h| h.item_id), Some(f.item(4).id));
}

#[test]
fn a_hold_after_an_item_that_already_merged_is_released_at_the_next_poll() {
    let f = Fixture::new(2);
    set_state(&f.conn, &f.item(2).id, QueueState::Merged, None).unwrap();
    let outcome = f.hold("alpha#1", "alpha#2").unwrap();
    assert!(outcome.after_done);
    f.tick();
    assert_eq!(f.item(1).hold, None);
}

#[test]
fn remove_takes_out_a_held_approved_item_but_not_an_unheld_or_merging_one() {
    let f = Fixture::new(4);
    for n in [1, 3] {
        set_state(&f.conn, &f.item(n).id, QueueState::Approved, None).unwrap();
    }
    set_state(&f.conn, &f.item(4).id, QueueState::Merging, None).unwrap();
    f.hold("alpha#1", "alpha#2").unwrap();

    let preview = clear(&f.conn, &f.config, None, true).unwrap();
    let removable: Vec<String> = preview.removed.iter().map(|i| i.label()).collect();
    assert!(removable.contains(&"alpha#1".to_string()), "{removable:?}");
    assert!(!removable.contains(&"alpha#3".to_string()), "{removable:?}");

    for n in [3, 4] {
        let err = remove_item(&f.conn, &f.item(n).id).unwrap_err().to_string();
        assert!(err.contains("cancel its run"), "alpha#{n}: {err}");
    }
    let one = f.item(1).id;
    remove_item(&f.conn, &one).unwrap();
    assert!(find_item(&f.conn, &one).unwrap().is_none());
}

#[test]
fn a_held_item_shows_its_hold_and_needs_no_person() {
    let f = Fixture::new(2);
    let one = f.item(1);
    set_state(&f.conn, &one.id, QueueState::Approved, None).unwrap();
    f.hold("alpha#1", "alpha#2").unwrap();
    let one = f.item(1);
    assert!(!needs_person(&one, None));
    request_agrees(&f, &one);
    for entries in [
        readiness::refresh(&f.conn, &f.config, &NoLookup).unwrap(),
        readiness::snapshot(&f.conn, &f.config).unwrap(),
    ] {
        let entry = &entries[0];
        assert!(!entry.needs_person());
        let after = entry.waiting_after.clone().unwrap();
        assert!(after.hold);
        assert_eq!(after.label(), "alpha#2");
        assert_eq!(after.action, RetryAction::MergeAgain);
        assert_eq!(after.then(), "merge");
        // alpha#2 isn't held back by the approved alpha#1: its merge waits for alpha#2's.
        assert!(entries[1].waiting_for_merge.is_none());
    }
    let entries = readiness::snapshot(&f.conn, &f.config).unwrap();
    assert_eq!(
        entries[0].wait,
        Some(crate::waits::Wait::Resource(
            crate::waits::ResourceWait::Merge {
                ticket: "alpha#2".into(),
                pr: None,
            }
        ))
    );
    let status = QueueStatusItem::from(&entries[0]);
    assert!(status.waiting_after.unwrap().hold);
    assert!(!status.needs_person);
    // A retry of a held item that didn't fail doesn't call the hold a retry.
    let err = retry_spec(&f.conn, "alpha#1", None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("not failed"), "{err}");
}

#[test]
fn a_held_item_that_fails_shows_its_failure_not_the_hold() {
    let f = Fixture::new(2);
    f.tick();
    f.hold("alpha#1", "alpha#2").unwrap();
    let run = f.item(1).workflow_run_id.unwrap();
    f.fail_step(&run, "verify", "boom", 0);
    f.tick();
    let one = f.item(1);
    assert_eq!(one.state, QueueState::Parked);
    // The park keeps the hold, which `queue status` leaves out while the item is parked.
    assert!(one.hold.is_some());
    let entries = readiness::snapshot(&f.conn, &f.config).unwrap();
    assert!(entries[0].needs_person());
    assert_eq!(entries[0].waiting_after, None);
    let status = QueueStatusItem::from(&entries[0]);
    assert!(status.needs_person);
    assert_eq!(status.waiting_after, None);

    retry_spec(&f.conn, "alpha#1", None).unwrap();
    let entries = readiness::snapshot(&f.conn, &f.config).unwrap();
    assert!(entries[0].waiting_after.as_ref().is_some_and(|a| a.hold));
}

#[test]
fn a_hold_keeps_waiting_while_the_other_item_is_still_on_its_way() {
    for case in [
        "being fixed",
        "retry after",
        "dependency",
        "held for a person",
    ] {
        let f = Fixture::new(3);
        f.hold("alpha#1", "alpha#2").unwrap();
        let two = f.item(2).id;
        match case {
            "being fixed" => {
                f.fail("alpha#2");
                f.mark("alpha#2", "on it", f.host.now()).unwrap();
            }
            "retry after" => {
                f.fail("alpha#2");
                f.retry_after("alpha#2", RetryRequest::Default, "alpha#3")
                    .unwrap();
            }
            "dependency" => park_item(
                &f.conn,
                &two,
                "waiting on alpha#3",
                ParkedFrom::Dependency,
                Some(&f.item(3).id),
                None,
                None,
            )
            .unwrap(),
            _ => park_item(
                &f.conn,
                &two,
                &format!("{MERGE_HOLD_PREFIX}QA merges this PR"),
                ParkedFrom::Merge,
                None,
                None,
                None,
            )
            .unwrap(),
        }
        // Only the hold pass, so nothing else moves alpha#2 first.
        super::hold::release_holds(&f.conn, &f.config, &f.host, &mut TickReport::default())
            .unwrap();
        let one = f.item(1);
        assert_eq!(one.hold.map(|h| h.item_id), Some(two), "{case}");
        assert_eq!(one.hold_ended, None, "{case}");
    }
}

#[test]
fn a_hold_ends_when_the_other_item_is_already_fixed_or_not_ready() {
    for case in ["already fixed", "not ready"] {
        let f = Fixture::new(2);
        let one = f.item(1).id;
        set_state(&f.conn, &one, QueueState::Approved, None).unwrap();
        f.hold("alpha#1", "alpha#2").unwrap();
        let two = f.item(2).id;
        let found = AlreadyFixed {
            run_id: "run2".into(),
            base: "main".into(),
            fixed_by: None,
            comment_url: None,
        };
        let already_fixed = (case == "already fixed").then_some(&found);
        park_item(
            &f.conn,
            &two,
            case,
            ParkedFrom::Run,
            None,
            None,
            already_fixed,
        )
        .unwrap();
        if already_fixed.is_none() {
            f.conn
                .execute(
                    "UPDATE queue_items SET check_state = 'held' WHERE id = ?1",
                    [&two],
                )
                .unwrap();
        }
        super::hold::release_holds(&f.conn, &f.config, &f.host, &mut TickReport::default())
            .unwrap();
        let item = f.item(1);
        assert_eq!(item.state, QueueState::Parked, "{case}");
        assert_eq!(item.parked_from, Some(ParkedFrom::Merge), "{case}");
        let want = if case == "already fixed" {
            "alpha#2, which its merge waited on, was found already fixed"
        } else {
            "alpha#2, which its merge waited on, isn't ready"
        };
        assert_eq!(item.parked_reason.as_deref(), Some(want), "{case}");
    }
}

#[test]
fn claim_merge_refuses_a_held_item_and_one_whose_hold_ended() {
    let f = Fixture::new(2);
    let one = f.item(1).id;
    set_state(&f.conn, &one, QueueState::Approved, None).unwrap();
    f.hold("alpha#1", "alpha#2").unwrap();
    assert!(!lane::claim_merge(&f.conn, &one).unwrap());

    f.conn
        .execute(
            "UPDATE queue_items SET hold_item_id = NULL, hold_ticket_id = NULL, \
             hold_ended = 'alpha#2 failed' WHERE id = ?1",
            [&one],
        )
        .unwrap();
    assert!(!lane::claim_merge(&f.conn, &one).unwrap());
    assert_eq!(f.item(1).state, QueueState::Approved);

    clear_hold(&f.conn, "alpha#1").unwrap();
    assert!(lane::claim_merge(&f.conn, &one).unwrap());
}

// ---------------------------------------------------------------------------------------
// The queue pause (#4040)
// ---------------------------------------------------------------------------------------

impl Fixture {
    /// `conductor queue pause`, at the host's clock.
    fn pause(&self, for_: Option<&str>, let_merges_finish: bool) -> QueuePause {
        pause_queue(
            &self.conn,
            &PauseRequest {
                reason: Some("cutting a release".into()),
                for_: for_.map(str::to_string),
                let_merges_finish,
            },
            self.host.now(),
        )
        .unwrap()
    }

    fn resume(&self) -> Option<QueuePause> {
        resume_queue(&self.conn, self.host.now()).unwrap()
    }

    /// Whether a pause value is stored at all, expired or not.
    fn pause_stored(&self) -> bool {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM _conductor_meta WHERE key = 'queue_pause'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
            > 0
    }
}

#[test]
fn a_paused_queue_records_ended_runs_and_starts_nothing_until_resumed() {
    let f = Fixture::new(3);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.pause(None, false);

    f.set_run_status(&run, "completed");
    f.review(&run, true);
    let report = f.tick();
    assert!(report.paused);
    // The run that ended is recorded; its merge waits, and nothing new starts.
    assert_eq!(f.item(1).state, QueueState::Approved);
    assert!(report.merges_started.is_empty());
    assert!(report.started.is_empty());
    assert!(f.host.merge_launches.borrow().is_empty());
    assert_eq!(f.launches(), 1);
    assert!(f.tick().merges_started.is_empty());
    assert!(f.runner().running, "the runner keeps its claim");

    assert!(f.resume().is_some());
    let report = f.tick();
    assert!(!report.paused);
    assert_eq!(report.merges_started, vec![f.item(1).id]);
}

#[test]
fn a_pause_that_lets_merges_finish_merges_approved_items_only() {
    let f = Fixture::new(2);
    f.tick();
    let run = f.item(1).workflow_run_id.unwrap();
    f.pause(None, true);

    f.set_run_status(&run, "completed");
    f.review(&run, true);
    let report = f.tick();
    assert!(report.paused);
    assert_eq!(f.item(1).state, QueueState::Merging);
    assert_eq!(report.merges_started, vec![f.item(1).id]);

    f.set_run_status(&f.item(1).merge_run_id.unwrap(), "completed");
    let report = f.tick();
    assert_eq!(f.item(1).state, QueueState::Merged);
    assert!(report.started.is_empty());
    assert_eq!(f.launches(), 1);

    f.resume();
    assert_eq!(f.tick().started, vec![f.item(2).id]);
}

#[test]
fn a_paused_queue_starts_no_ticket_check() {
    let f = Fixture::new(0);
    f.add_checked(&["1"]);
    f.pause(None, true);
    assert!(f.tick().paused);
    assert_eq!(f.check_launches(), 0);
    assert_eq!(f.check_state(1), Some(CheckState::Due));

    f.resume();
    f.tick();
    assert_eq!(f.check_launches(), 1);
}

#[test]
fn the_pause_survives_a_runner_restart() {
    let f = Fixture::new(2);
    let pause = f.pause(None, false);
    release(&f.conn, RUNNER).unwrap();
    assert_eq!(f.claim(RUNNER), Claim::Claimed);
    *f.state.borrow_mut() = RunnerState::default();
    assert_eq!(f.runner().pause, Some(pause));

    let report = f.tick();
    assert!(report.paused);
    assert!(report.started.is_empty());
    assert_eq!(f.launches(), 0);
}

#[test]
fn a_pause_for_a_while_ends_by_itself() {
    let f = Fixture::new(1);
    f.pause(Some("30m"), false);
    assert!(f.tick().started.is_empty());
    assert!(f.runner().pause.is_some());

    f.host.advance(30 * 60);
    assert_eq!(f.runner().pause, None, "an ended pause reads as none");
    let report = f.tick();
    assert!(!report.paused);
    assert_eq!(report.started, vec![f.item(1).id]);
    assert!(!f.pause_stored(), "the runner deletes an ended pause");
}
