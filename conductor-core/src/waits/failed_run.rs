//! [`FailedRunSource`]: the runs outside the queue that failed and that nobody has dealt with
//! (#4637).
//!
//! The one rule for which failed runs a person is told of in the list. A top-level run is listed
//! when it failed, stopped or needs a resume, and ended in the last [`LISTED_DAYS`] days, unless:
//!
//! - a newer top-level run exists in its worktree, whatever that one's status: someone has seen
//!   the work since;
//! - a newer run of its queue item replaced it, also when the item is done (#4799): its resume
//!   would be refused;
//! - it was dismissed;
//! - it ended because a person rejected its gate;
//! - it refused on purpose (`refused: …`), or waits for a usage limit to reset;
//! - it is a run of an open queue item or of a base branch's device suites, which have requests
//!   of their own.
//!
//! A cancelled run is never listed, and neither is a dry run.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Duration, Utc};
use rusqlite::Connection;

use crate::error::Result;
use crate::queue::{
    branch_suites, list_live_items, replaced::replacements, resume_points, run_ops::cannot_resume,
    QueueItem, RetryAction, CHECK_WORKFLOW,
};
use crate::workflow::{
    recent_failed_root_runs, refusal_in, run_errors, runs_stopped_by_a_rejection,
    ConductorWorkflowRun, RecentFailedRun, WorkflowRunStatus,
};

use super::source::WaitSource;
use super::types::{ActionKind, PersonRequest, PersonRequestKind, RequestAction, Subject, Wait};

/// How many days after its end a failed run is listed.
const LISTED_DAYS: i64 = 2;

/// Every failed run outside the queue that waits for a person, as a [`PersonRequestKind::Failed`]
/// request whose subject is the run. The number of queries doesn't depend on how many there are.
pub struct FailedRunSource<'a> {
    now: DateTime<Utc>,
    items: Option<Vec<&'a QueueItem>>,
}

impl<'a> FailedRunSource<'a> {
    /// The failed runs at `now`. The queue's open items are read when a run has to be compared
    /// with them.
    pub fn new(now: DateTime<Utc>) -> Self {
        Self { now, items: None }
    }

    /// [`Self::new`] with the queue's open items, which the caller read already.
    pub(crate) fn with_open_items(now: DateTime<Utc>, items: Vec<&'a QueueItem>) -> Self {
        Self {
            now,
            items: Some(items),
        }
    }
}

impl WaitSource for FailedRunSource<'_> {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        let since = (self.now - Duration::days(LISTED_DAYS)).to_rfc3339();
        let mut failed = recent_failed_root_runs(conn, &since, branch_suites::WORKFLOW)?;
        failed.retain(|f| {
            !(f.by_queue && f.run.workflow_name == CHECK_WORKFLOW)
                && !waits_for_usage(&f.run, self.now)
        });
        if failed.is_empty() {
            return Ok(Vec::new());
        }

        let read;
        let items = match &self.items {
            Some(items) => QueueRuns::of(items.iter().copied()),
            None => {
                read = list_live_items(conn)?;
                QueueRuns::of(&read)
            }
        };
        failed.retain(|f| !items.have(f));
        let runs: Vec<&ConductorWorkflowRun> = failed.iter().map(|f| &f.run).collect();
        let replaced = replacements(conn, &runs)?;
        failed.retain(|f| !replaced.contains_key(&f.run.id));
        let refused = refused_runs(conn, &failed)?;
        failed.retain(|f| !refused.contains(&f.run.id));
        let ids: Vec<String> = failed.iter().map(|f| f.run.id.clone()).collect();
        let rejected = runs_stopped_by_a_rejection(conn, &ids)?;
        failed.retain(|f| !rejected.contains(&f.run.id));

        let resumable: Vec<&ConductorWorkflowRun> = failed
            .iter()
            .map(|f| &f.run)
            .filter(|run| cannot_resume(run).is_none())
            .collect();
        let mut steps: HashMap<String, Option<String>> =
            resumable.iter().map(|run| (run.id.clone(), None)).collect();
        for (run_id, point) in resume_points(conn, &resumable)? {
            steps.insert(run_id, point.into_step());
        }
        Ok(failed
            .into_iter()
            .map(|f| {
                let subject = Subject::Run {
                    id: f.run.id.clone(),
                };
                let retry = match steps.remove(&f.run.id) {
                    Some(step) => resume_or_start_over(step.as_deref()),
                    None => start_over(),
                };
                let request = PersonRequest::new(
                    PersonRequestKind::Failed,
                    subject.clone(),
                    None,
                    f.failed_at,
                    vec![retry, dismiss()],
                    None,
                );
                (subject, Wait::Person(request))
            })
            .collect())
    }
}

/// What the queue's open items say of their runs.
struct QueueRuns<'a> {
    /// The runs the items record.
    runs: HashSet<String>,
    worktrees: HashSet<&'a str>,
    tickets: HashSet<&'a str>,
}

impl<'a> QueueRuns<'a> {
    fn of(items: impl IntoIterator<Item = &'a QueueItem>) -> Self {
        let mut of = Self {
            runs: HashSet::new(),
            worktrees: HashSet::new(),
            tickets: HashSet::new(),
        };
        for item in items {
            of.runs.extend(item.run_ids());
            let check = item.check.as_ref().and_then(|check| check.run_id.clone());
            of.runs.extend(check);
            of.worktrees.extend(item.worktree_id.as_deref());
            of.tickets.insert(&item.ticket_id);
        }
        of
    }

    /// Whether `failed` is a run of one of the items: one the item records, or one the queue
    /// started for it. A retry that starts over forgets the run it replaced.
    fn have(&self, failed: &RecentFailedRun) -> bool {
        let run = &failed.run;
        let names = |ids: &HashSet<&str>, id: &Option<String>| {
            id.as_deref().is_some_and(|id| ids.contains(id))
        };
        self.runs.contains(&run.id)
            || (failed.by_queue
                && (names(&self.worktrees, &run.worktree_id)
                    || names(&self.tickets, &run.ticket_id)))
    }
}

/// Whether `run` failed on a usage limit that hasn't reset at `now`, or a waiter resumes it after
/// the reset: nobody has to decide anything yet.
fn waits_for_usage(run: &ConductorWorkflowRun, now: DateTime<Utc>) -> bool {
    run.usage_limit.as_ref().is_some_and(|limit| {
        crate::usage::parse_time(&limit.resume_after).is_some_and(|at| at > now)
            || crate::usage::limit::waiter_is_alive(limit)
    })
}

/// The runs of `failed` that refused on purpose (#4077): they would refuse again.
fn refused_runs(conn: &Connection, failed: &[RecentFailedRun]) -> Result<HashSet<String>> {
    let stopped: Vec<&ConductorWorkflowRun> = failed
        .iter()
        .map(|f| &f.run)
        .filter(|run| run.status == WorkflowRunStatus::Stopped)
        .collect();
    Ok(run_errors(conn, &stopped)?
        .into_iter()
        .filter(|(_, error)| refusal_in(error).is_some())
        .map(|(id, _)| id)
        .collect())
}

fn retry(options: &[RetryAction], does: String) -> RequestAction {
    RequestAction {
        action: ActionKind::Retry {
            options: options.iter().map(|o| o.as_str().to_string()).collect(),
        },
        does,
    }
}

/// The retry of a run that can be resumed, from `step` when that is known.
fn resume_or_start_over(step: Option<&str>) -> RequestAction {
    let does = match step {
        Some(step) => format!("Resumes the run from {step}."),
        None => "Resumes the run.".to_string(),
    };
    retry(&[RetryAction::Resume, RetryAction::StartOver], does)
}

/// The retry of a run that can't be resumed.
fn start_over() -> RequestAction {
    retry(
        &[RetryAction::StartOver],
        "Starts the workflow over with a new run.".to_string(),
    )
}

fn dismiss() -> RequestAction {
    RequestAction {
        action: ActionKind::Dismiss,
        does: "Takes the run off this list. It stays in the history.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{self, insert_queue_run};
    use crate::test_helpers::{
        insert_test_approval_gate, insert_test_wf_run, insert_test_wf_step,
        make_test_wf_run_resumable, place_test_wf_run, set_test_wf_run_times, setup_db,
    };
    use crate::workflow::manager::usage_resume::record_usage_limit;

    const STARTED: &str = "2026-12-31T08:00:00Z";
    const ENDED: &str = "2026-12-31T09:00:00Z";
    const LATER: &str = "2026-12-31T10:00:00Z";

    fn now() -> DateTime<Utc> {
        at("2026-12-31T12:00:00Z")
    }

    fn at(time: &str) -> DateTime<Utc> {
        time.parse().unwrap()
    }

    /// A `release` run `id` with `status` in worktree `w1`, from [`STARTED`] to [`ENDED`].
    fn ended_run(conn: &Connection, id: &str, status: &str) {
        insert_test_wf_run(conn, id, "release", status, Some("boom"));
        place_test_wf_run(conn, id, None, "w1");
        set_test_wf_run_times(conn, id, STARTED, Some(ENDED));
    }

    /// A step `id` of `run_id` at `position` with `status` and `error`.
    fn step(conn: &Connection, id: &str, run_id: &str, position: i64, status: &str, error: &str) {
        let started = format!("2026-12-31T08:{position:02}:00Z");
        insert_test_wf_step(
            conn,
            id,
            run_id,
            id,
            "script",
            status,
            position,
            &started,
            None,
            Some(error),
        );
    }

    /// The gate `g` of run `r` with `status`, answered by `by`, and approved when `approved`.
    fn gate(conn: &Connection, status: &str, by: &str, approved: bool) {
        let started = "2026-12-31T08:05:00Z";
        insert_test_approval_gate(
            conn,
            "g",
            "r",
            5,
            started,
            status,
            Some(by),
            approved.then_some("2026-12-31T08:06:00Z"),
            None,
        );
    }

    fn requests(conn: &Connection, now: DateTime<Utc>) -> Vec<PersonRequest> {
        FailedRunSource::new(now)
            .waits(conn)
            .unwrap()
            .into_iter()
            .map(|(_, wait)| match wait {
                Wait::Person(request) => request,
                Wait::Resource(wait) => panic!("{wait:?}"),
            })
            .collect()
    }

    /// The IDs of the runs listed at `now`.
    fn listed_at(conn: &Connection, now: DateTime<Utc>) -> Vec<String> {
        requests(conn, now)
            .into_iter()
            .map(|request| match request.subject {
                Subject::Run { id } => id,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    fn listed(conn: &Connection) -> Vec<String> {
        listed_at(conn, now())
    }

    #[test]
    fn a_failed_stopped_or_interrupted_run_is_listed_and_a_cancelled_one_is_not() {
        for (status, want) in [
            ("failed", true),
            ("stopped", true),
            ("needs_resume", true),
            ("cancelled", false),
            ("completed", false),
            ("running", false),
        ] {
            let conn = setup_db();
            ended_run(&conn, "r", status);
            assert_eq!(!listed(&conn).is_empty(), want, "{status}");
        }
    }

    #[test]
    fn a_newer_run_in_the_worktree_takes_the_run_off_whatever_its_status() {
        for status in ["running", "completed", "cancelled", "waiting"] {
            let conn = setup_db();
            ended_run(&conn, "r", "failed");
            assert_eq!(listed(&conn), ["r"]);
            insert_test_wf_run(&conn, "newer", "iterate-pr", status, None);
            place_test_wf_run(&conn, "newer", None, "w1");
            set_test_wf_run_times(&conn, "newer", LATER, None);
            assert!(listed(&conn).is_empty(), "{status}");
        }
    }

    #[test]
    fn of_two_failed_runs_in_a_worktree_the_newer_is_listed() {
        let conn = setup_db();
        ended_run(&conn, "old", "failed");
        ended_run(&conn, "new", "failed");
        set_test_wf_run_times(&conn, "new", LATER, Some(LATER));
        assert_eq!(listed(&conn), ["new"]);
    }

    #[test]
    fn a_newer_run_elsewhere_or_a_child_run_is_no_newer_run() {
        let conn = setup_db();
        ended_run(&conn, "r", "failed");
        insert_test_wf_run(&conn, "elsewhere", "release", "completed", None);
        place_test_wf_run(&conn, "elsewhere", None, "w2");
        set_test_wf_run_times(&conn, "elsewhere", LATER, None);
        insert_test_wf_run(&conn, "child", "verify", "completed", None);
        place_test_wf_run(&conn, "child", Some("r"), "w1");
        set_test_wf_run_times(&conn, "child", LATER, None);
        assert_eq!(listed(&conn), ["r"]);
    }

    #[test]
    fn runs_without_a_worktree_dont_replace_each_other() {
        let conn = setup_db();
        for (id, started) in [("r1", STARTED), ("r2", LATER)] {
            insert_test_wf_run(&conn, id, "release", "failed", None);
            set_test_wf_run_times(&conn, id, started, Some(LATER));
        }
        assert_eq!(listed(&conn), ["r1", "r2"]);
    }

    #[test]
    fn a_dismissed_run_is_not_listed() {
        let conn = setup_db();
        ended_run(&conn, "r", "failed");
        crate::workflow::dismiss_run(&conn, "r", true).unwrap();
        assert!(listed(&conn).is_empty());
    }

    #[test]
    fn a_run_whose_gate_a_person_rejected_is_not_listed() {
        let listed_after = |by: &str| {
            let conn = setup_db();
            ended_run(&conn, "r", "failed");
            gate(&conn, "failed", by, false);
            listed(&conn)
        };
        assert!(listed_after("devin").is_empty());
        // A resolver's rejection, such as red checks, is a failure.
        assert_eq!(listed_after("gate_resolver:pr_checks"), ["r"]);
    }

    /// With `on_reject = continue` the gate completes, without an approval time, and a script
    /// records the rejection and stops the run.
    #[test]
    fn a_run_stopped_by_the_script_after_a_rejected_gate_is_not_listed() {
        let listed_after = |approved: bool| {
            let conn = setup_db();
            ended_run(&conn, "r", "stopped");
            gate(&conn, "completed", "devin", approved);
            step(&conn, "other", "r", 6, "skipped", "");
            step(&conn, "record", "r", 7, "stopped", "not released");
            listed(&conn)
        };
        assert!(listed_after(false).is_empty());
        // After an approval the same stop has another cause.
        assert_eq!(listed_after(true), ["r"]);
    }

    #[test]
    fn a_run_that_failed_in_other_work_after_a_rejection_is_listed() {
        let conn = setup_db();
        ended_run(&conn, "r", "failed");
        gate(&conn, "completed", "devin", false);
        step(&conn, "implement", "r", 6, "completed", "");
        step(&conn, "verify", "r", 7, "failed", "tests failed");
        assert_eq!(listed(&conn), ["r"]);

        // So is one whose recording script broke.
        let conn = setup_db();
        ended_run(&conn, "r", "failed");
        gate(&conn, "completed", "devin", false);
        step(&conn, "record", "r", 6, "failed", "gh: not found");
        assert_eq!(listed(&conn), ["r"]);
    }

    /// Ticket `7` queued in worktree `w1` with the ticket run `run_id`. Returns the item's ID.
    fn item(conn: &Connection, run_id: &str) -> String {
        let id = queue::insert_item(conn, "r1", "7");
        queue::set_worktree(conn, &id, "w1").unwrap();
        queue::set_run(conn, &id, run_id).unwrap();
        id
    }

    #[test]
    fn a_run_of_an_open_queue_item_is_not_listed() {
        let conn = setup_db();
        ended_run(&conn, "r", "failed");
        assert_eq!(listed(&conn), ["r"]);
        item(&conn, "r");
        assert!(listed(&conn).is_empty());
        // Given the open items, the source doesn't read them, and says the same.
        let items = list_live_items(&conn).unwrap();
        let given = FailedRunSource::with_open_items(now(), items.iter().collect());
        assert!(given.waits(&conn).unwrap().is_empty());
    }

    #[test]
    fn a_run_that_an_open_items_retry_replaced_is_not_listed() {
        let conn = setup_db();
        let id = item(&conn, "other");
        let ticket = queue::find_item(&conn, &id).unwrap().unwrap().ticket_id;
        let (from, to) = (at(STARTED), Some(at(ENDED)));
        insert_queue_run(
            &conn,
            "by-worktree",
            "w1",
            "t-other",
            "ticket-to-pr",
            "failed",
            from,
            to,
        );
        insert_queue_run(
            &conn,
            "by-ticket",
            "w-other",
            &ticket,
            "ticket-to-pr",
            "failed",
            from,
            to,
        );
        assert!(listed(&conn).is_empty());
        // One started by hand in the item's worktree isn't the queue's.
        ended_run(&conn, "by-hand", "failed");
        set_test_wf_run_times(&conn, "by-hand", LATER, Some(LATER));
        assert_eq!(listed(&conn), ["by-hand"]);
    }

    #[test]
    fn a_removed_items_run_is_listed_until_something_newer_ran() {
        let conn = setup_db();
        let id = item(&conn, "r");
        let ticket = queue::find_item(&conn, &id).unwrap().unwrap().ticket_id;
        let run = |id: &str, status: &str, from: &str| {
            let to = Some(at(LATER));
            insert_queue_run(
                &conn,
                id,
                "w1",
                &ticket,
                "ticket-to-pr",
                status,
                at(from),
                to,
            );
        };
        run("r", "failed", STARTED);
        assert!(listed(&conn).is_empty());
        queue::remove_item(&conn, &id).unwrap();
        assert_eq!(listed(&conn), ["r"]);
        // Its retry was cancelled: someone decided.
        run("retry", "cancelled", ENDED);
        assert!(listed(&conn).is_empty());
    }

    #[test]
    fn runs_of_the_device_suites_and_the_ready_check_are_not_listed() {
        let conn = setup_db();
        insert_test_wf_run(&conn, "suites", branch_suites::WORKFLOW, "failed", None);
        set_test_wf_run_times(&conn, "suites", STARTED, Some(ENDED));
        insert_queue_run(
            &conn,
            "check",
            "w-check",
            "t-check",
            CHECK_WORKFLOW,
            "failed",
            at(STARTED),
            Some(at(ENDED)),
        );
        assert!(listed(&conn).is_empty());
        // A check a person started is like any other run.
        insert_test_wf_run(&conn, "by-hand", CHECK_WORKFLOW, "failed", None);
        set_test_wf_run_times(&conn, "by-hand", STARTED, Some(ENDED));
        assert_eq!(listed(&conn), ["by-hand"]);
    }

    #[test]
    fn a_child_run_is_not_listed() {
        let conn = setup_db();
        insert_test_wf_run(&conn, "root", "ticket-to-pr", "running", None);
        ended_run(&conn, "child", "failed");
        place_test_wf_run(&conn, "child", Some("root"), "w1");
        assert!(listed(&conn).is_empty());
    }

    #[test]
    fn a_run_that_ended_more_than_two_days_ago_is_not_listed() {
        let conn = setup_db();
        ended_run(&conn, "r", "failed");
        assert_eq!(listed_at(&conn, at("2027-01-02T08:59:00Z")), ["r"]);
        assert!(listed_at(&conn, at("2027-01-02T09:01:00Z")).is_empty());
    }

    /// An interrupted run has no end: its newest step's end counts, else its start.
    #[test]
    fn an_interrupted_run_counts_from_its_last_step() {
        let conn = setup_db();
        ended_run(&conn, "r", "needs_resume");
        set_test_wf_run_times(&conn, "r", STARTED, None);
        assert_eq!(requests(&conn, now())[0].since, STARTED);
        step(&conn, "s", "r", 1, "completed", "");
        crate::test_helpers::end_test_wf_step(&conn, "s", ENDED);
        assert_eq!(requests(&conn, now())[0].since, ENDED);
        assert!(listed_at(&conn, at("2027-01-02T09:01:00Z")).is_empty());
    }

    #[test]
    fn a_refused_run_is_not_listed() {
        let conn = setup_db();
        insert_test_wf_run(
            &conn,
            "r",
            "verify-and-merge",
            "stopped",
            Some("refused: QA merges release PRs"),
        );
        set_test_wf_run_times(&conn, "r", STARTED, Some(ENDED));
        assert!(listed(&conn).is_empty());
    }

    #[test]
    fn a_run_that_waits_for_a_usage_reset_is_listed_after_it() {
        let conn = setup_db();
        ended_run(&conn, "r", "failed");
        record_usage_limit(&conn, "r", "2026-12-31T13:00:00Z").unwrap();
        assert!(listed(&conn).is_empty());
        assert_eq!(listed_at(&conn, at("2026-12-31T13:01:00Z")), ["r"]);
    }

    #[test]
    fn the_retry_names_the_step_or_only_starts_over() {
        let does = |conn: &Connection| {
            let request = requests(conn, now()).remove(0);
            let [retry, dismiss] = request.actions.as_slice() else {
                panic!("{request:?}");
            };
            assert_eq!(dismiss.action, ActionKind::Dismiss);
            let ActionKind::Retry { options } = &retry.action else {
                panic!("{retry:?}");
            };
            (options.join(","), retry.does.clone())
        };
        let conn = setup_db();
        ended_run(&conn, "r", "failed");
        assert_eq!(
            does(&conn),
            (
                "start_over".to_string(),
                "Starts the workflow over with a new run.".to_string()
            )
        );
        make_test_wf_run_resumable(&conn, "r");
        assert_eq!(
            does(&conn),
            (
                "resume,start_over".to_string(),
                "Resumes the run.".to_string()
            )
        );
        step(&conn, "check-release-ready", "r", 1, "failed", "not ready");
        assert_eq!(does(&conn).1, "Resumes the run from check-release-ready.");
    }
}
