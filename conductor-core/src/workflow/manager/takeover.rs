//! Claiming a run whose engine died, so that the caller can resume it (#3855).
//!
//! The other claims (`claim_expired_lease_runs`, `claim_stuck_workflows`) take only `running`
//! roots with no active step. [`claim_dead_run`] also takes a run that died while a step ran or
//! while it waited at a gate, its own or a child's. The milestone queue runner uses it for the
//! runs of its own items.
//!
//! A claim marks the root `failed` with a takeover message, because `resume_workflow` refuses
//! a `running` run. A short unowned lease keeps every other process away until the resume marks
//! the run `running`. While that lease lasts, [`takeover_in_progress`] tells a watcher that the
//! run isn't over.

use chrono::Utc;
use rusqlite::{named_params, Connection, OptionalExtension};

use super::lease::ExpiredLeases;
use super::queries::find_waiting_gates_for_runs;
use super::recovery::gate_time_is_up;
use super::wait::RUN_TREE_CTE;
use crate::db::{immediate, query_collect};
use crate::error::Result;
use crate::workflow::constants::TERMINAL_RUN_STATUSES_SQL;
use crate::workflow::helpers::{person_gate_sql, takes_answer_sql};

/// `error` of a run that the dead-parent reaper failed: its driver is gone, the run itself
/// didn't fail.
pub(crate) const DEAD_PARENT_MSG: &str =
    "parent agent run reached terminal state without completing the workflow";

/// `error` of a run that [`claim_dead_run`] claimed.
const TAKEOVER_MSG: &str = "Orphaned: executor died \u{2014} resumed by the queue runner";
/// `error` of a run claimed between two steps.
pub(super) const ORPHAN_BETWEEN_STEPS_MSG: &str =
    "Orphaned: executor died between steps \u{2014} auto-resumed by watchdog";
/// `error` of a claimed `needs_resume` run.
pub(super) const ORPHAN_NEEDS_RESUME_MSG: &str =
    "Orphaned: parent agent run died \u{2014} auto-resumed by watchdog";

/// How long a claim holds its run before the resume has to have marked it `running`.
pub(super) const TAKEOVER_GRACE_SECS: i64 = 60;
/// A run with no lease counts as dead only once it is this old: it is `running` for a moment
/// before its engine takes the lease.
const UNLEASED_GRACE_SECS: i64 = 60;

fn is_takeover_msg(error: &str) -> bool {
    [
        TAKEOVER_MSG,
        ORPHAN_BETWEEN_STEPS_MSG,
        ORPHAN_NEEDS_RESUME_MSG,
    ]
    .contains(&error)
}

/// What [`claim_dead_run`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Takeover {
    /// The run is the caller's to resume.
    Claimed,
    /// An engine or another claim may hold the run, or the caller's `may_claim` said no.
    Held,
    /// The run is over, or it waits for a usage-limit reset.
    NotResumable,
    /// Its gate's time ran out while no engine was there. The run is now cancelled.
    GateTimedOut,
    /// It was resumed `auto_resume_limit` times already. The run is now failed.
    Exhausted,
}

/// Is the failed run `run_id` claimed, with its resume about to mark it `running`?
pub(super) fn takeover_in_progress(conn: &Connection, run_id: &str) -> Result<bool> {
    let error: Option<Option<String>> = conn
        .query_row(
            "SELECT error FROM workflow_runs WHERE id = :id AND status = 'failed' \
             AND owner_token IS NULL AND datetime(lease_until) > datetime('now')",
            named_params! { ":id": run_id },
            |r| r.get(0),
        )
        .optional()?;
    Ok(error.flatten().is_some_and(|e| is_takeover_msg(&e)))
}

/// Did `run_id` end only because its engine died? It is `failed`, but [`claim_dead_run`] can
/// still bring it back.
pub(crate) fn failed_by_dead_engine(conn: &Connection, run_id: &str) -> Result<bool> {
    Ok(root_row(conn, run_id)?.is_some_and(|r| r.status == "failed" && r.is_resumable()))
}

/// Was `run_id` claimed, with its resume not `running` yet? Unlike [`takeover_in_progress`] it
/// stays true when that resume never came.
pub(crate) fn claimed_by_takeover(conn: &Connection, run_id: &str) -> Result<bool> {
    Ok(root_row(conn, run_id)?.is_some_and(|r| r.was_claimed() && r.is_resumable()))
}

struct RunRow {
    id: String,
    status: String,
    error: Option<String>,
    iteration: i64,
    resume_after: Option<String>,
}

impl RunRow {
    fn read(r: &rusqlite::Row) -> rusqlite::Result<Self> {
        Ok(RunRow {
            id: r.get(0)?,
            status: r.get(1)?,
            error: r.get(2)?,
            iteration: r.get(3)?,
            resume_after: r.get(4)?,
        })
    }

    fn was_claimed(&self) -> bool {
        self.status == "failed" && self.error.as_deref().is_some_and(is_takeover_msg)
    }

    /// Not finished, or failed only because its engine died.
    fn is_resumable(&self) -> bool {
        match self.status.as_str() {
            "running" | "waiting" | "pending" | "needs_resume" => true,
            "failed" => {
                self.resume_after.is_none()
                    && self
                        .error
                        .as_deref()
                        .is_some_and(|e| e == DEAD_PARENT_MSG || is_takeover_msg(e))
            }
            _ => false,
        }
    }
}

const RUN_ROW_COLUMNS: &str = "id, status, error, iteration, resume_after";

fn root_row(conn: &Connection, run_id: &str) -> Result<Option<RunRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {RUN_ROW_COLUMNS} FROM workflow_runs WHERE id = :id"),
            named_params! { ":id": run_id },
            RunRow::read,
        )
        .optional()?)
}

/// SQL condition on `workflow_runs r`: nobody holds the run's lease. NULL-safe, so a lease that
/// can't be read counts as held.
fn unheld_sql(leases: ExpiredLeases) -> String {
    format!(
        "COALESCE({expired} AND (r.lease_until IS NOT NULL \
           OR datetime(r.started_at) <= datetime('now', '-{UNLEASED_GRACE_SECS} seconds')), 0)",
        expired = leases.sql_for("r"),
    )
}

fn tree_is_held(conn: &Connection, run_id: &str, leases: ExpiredLeases) -> Result<bool> {
    let held: i64 = conn.query_row(
        &format!(
            "{RUN_TREE_CTE} SELECT COUNT(*) FROM workflow_runs r \
             WHERE r.id IN (SELECT id FROM tree) AND NOT {}",
            unheld_sql(leases)
        ),
        named_params! { ":root": run_id },
        |r| r.get(0),
    )?;
    Ok(held > 0)
}

/// Is `run_id` a run that [`claim_dead_run`] would look at: not over, with no live lease in its
/// tree? A cheap read, so that a poll takes no write lock for a live run.
pub(crate) fn looks_dead(conn: &Connection, run_id: &str, leases: ExpiredLeases) -> Result<bool> {
    Ok(root_row(conn, run_id)?.is_some_and(|r| r.is_resumable())
        && !tree_is_held(conn, run_id, leases)?)
}

/// Claim the root run `run_id` for a resume, when no run in its tree has a live lease. One
/// immediate transaction, so of two claimers one wins.
///
/// `may_claim` is asked inside the transaction, so a gate answer can't slip in between it and
/// the claim. The gates still open in the tree are superseded by the claim: the resumed engine
/// asks again at a new one, and an answer to the old one would let the run continue unseen.
///
/// A run that died at a human gate may be brought back any number of times (a person can take
/// days, with restarts in between). Any other run counts against `auto_resume_limit`.
pub(crate) fn claim_dead_run(
    conn: &Connection,
    run_id: &str,
    auto_resume_limit: u32,
    leases: ExpiredLeases,
    may_claim: &dyn Fn(&Connection) -> Result<bool>,
) -> Result<Takeover> {
    let tx = immediate(conn)?;
    let Some(root) = root_row(&tx, run_id)?.filter(RunRow::is_resumable) else {
        return Ok(Takeover::NotResumable);
    };
    if tree_is_held(&tx, run_id, leases)? || !may_claim(&tx)? {
        return Ok(Takeover::Held);
    }

    let unfinished: Vec<String> = query_collect(
        &tx,
        &format!(
            "{RUN_TREE_CTE} SELECT {RUN_ROW_COLUMNS} FROM workflow_runs \
             WHERE id IN (SELECT id FROM tree)"
        ),
        named_params! { ":root": run_id },
        RunRow::read,
    )?
    .into_iter()
    .filter(RunRow::is_resumable)
    .map(|r| r.id)
    .collect();

    if cancel_if_gate_time_is_up(&tx, &unfinished)? {
        tx.commit()?;
        tracing::info!(run_id, "dead run cancelled: its gate's time is up");
        return Ok(Takeover::GateTimedOut);
    }

    let mut at_human_gate = false;
    for id in &unfinished {
        at_human_gate |= last_step_is_human_gate(&tx, id)?;
    }
    for id in &unfinished {
        clear_recycled_pids(&tx, id)?;
        super::steps::supersede_waiting_gates(&tx, id)?;
        if id != run_id {
            // `find_resumable_child_run` doesn't find a `running` child: the resume would
            // start it over. A `waiting` or `failed` one it continues.
            tx.execute(
                "UPDATE workflow_runs SET status = 'failed', error = :msg, ended_at = :now \
                 WHERE id = :id AND status IN ('running', 'needs_resume')",
                named_params! {
                    ":msg": TAKEOVER_MSG, ":now": Utc::now().to_rfc3339(), ":id": id,
                },
            )?;
        }
    }

    let exhausted = !at_human_gate && root.iteration >= i64::from(auto_resume_limit);
    let error = if exhausted {
        super::recovery::auto_resume_limit_msg(auto_resume_limit)
    } else {
        TAKEOVER_MSG.to_string()
    };
    let claimed = tx.execute(
        &format!(
            "UPDATE workflow_runs AS r SET status = 'failed', error = :error, ended_at = :now, \
               blocked_on = NULL, owner_token = NULL, iteration = iteration + :bump, \
               lease_until = CASE WHEN :exhausted THEN NULL \
                 ELSE datetime('now', '+{TAKEOVER_GRACE_SECS} seconds') END \
             WHERE r.id = :id AND r.status = :from AND {}",
            unheld_sql(leases)
        ),
        named_params! {
            ":error": error,
            ":now": Utc::now().to_rfc3339(),
            ":bump": i64::from(!at_human_gate && !exhausted),
            ":exhausted": exhausted,
            ":id": run_id,
            ":from": root.status,
        },
    )?;
    if claimed == 0 {
        return Ok(Takeover::Held);
    }
    tx.commit()?;
    if exhausted {
        tracing::warn!(run_id, auto_resume_limit, "dead run not resumed again");
        return Ok(Takeover::Exhausted);
    }
    tracing::info!(run_id, "claimed a run whose engine died");
    Ok(Takeover::Claimed)
}

/// Cancel the `unfinished` runs of a tree when the time of a gate one of them waits at is up,
/// as `reap_orphaned_workflow_runs` does: the resumed engine would give it the whole time again.
fn cancel_if_gate_time_is_up(conn: &Connection, unfinished: &[String]) -> Result<bool> {
    let ids: Vec<&str> = unfinished.iter().map(String::as_str).collect();
    let now = Utc::now();
    let gates = find_waiting_gates_for_runs(conn, &ids)?;
    if !gates
        .iter()
        .any(|(run_id, gate)| gate_time_is_up(run_id, gate, now))
    {
        return Ok(false);
    }
    for id in unfinished {
        super::recovery::time_out_and_cancel(conn, id, gates.get(id))?;
        clear_recycled_pids(conn, id)?;
        super::recovery::mark_interrupted_steps_failed(conn, id)?;
    }
    Ok(true)
}

/// Was the last thing `run_id` started a gate that a person decides and that can still take
/// an answer? A gate already answered doesn't hold the run, so the takeover counts it as an
/// auto-resume. A gate an earlier takeover superseded still counts: the resume asks it again,
/// and no person has answered it.
fn last_step_is_human_gate(conn: &Connection, run_id: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {person} AND ({open} \
                   OR (s.status = 'skipped' AND s.step_error = :superseded)) \
                 FROM workflow_run_steps s WHERE s.workflow_run_id = :id \
                 ORDER BY datetime(s.started_at) DESC, s.position DESC, s.id DESC LIMIT 1",
                open = takes_answer_sql("s"),
                person = person_gate_sql("s"),
            ),
            named_params! { ":id": run_id, ":superseded": super::steps::SUPERSEDED_GATE_MSG },
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Forget the PIDs of `run_id`'s running steps that now belong to another program, as they can
/// after a reboot. The resume signals every PID it finds on such a step.
fn clear_recycled_pids(conn: &Connection, run_id: &str) -> Result<()> {
    let recycled = |pid: i64, started: Option<&str>| {
        u32::try_from(pid).is_ok_and(|pid| {
            started.is_some_and(|at| crate::process_utils::pid_was_recycled(pid, at))
        })
    };
    // The PIDs a script step records itself, and those of the agent runs of the other steps.
    let candidates: Vec<(bool, String, i64, Option<String>)> = query_collect(
        conn,
        "SELECT 0, id, subprocess_pid, started_at FROM workflow_run_steps \
         WHERE workflow_run_id = :id AND status = 'running' AND subprocess_pid IS NOT NULL \
         UNION ALL \
         SELECT 1, a.id, a.subprocess_pid, COALESCE(a.subprocess_started_at, a.started_at) \
         FROM workflow_run_steps s JOIN agent_runs a ON a.id = s.child_run_id \
         WHERE s.workflow_run_id = :id AND s.status = 'running' \
           AND a.subprocess_pid IS NOT NULL",
        named_params! { ":id": run_id },
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    for (is_agent, row_id, pid, started) in candidates {
        if !recycled(pid, started.as_deref()) {
            continue;
        }
        tracing::info!(run_id, pid, is_agent, "PID recycled; not signalling it");
        if is_agent {
            conn.execute(
                "UPDATE agent_runs SET subprocess_pid = NULL WHERE id = :id",
                named_params! { ":id": row_id },
            )?;
        } else {
            super::steps::set_step_subprocess_pid(conn, &row_id, None)?;
        }
    }
    Ok(())
}

/// SQL condition on a run aliased `r`: it isn't over, or the dead-parent reaper failed it.
/// `:dead_parent` is [`DEAD_PARENT_MSG`].
pub(crate) fn unfinished_sql() -> String {
    format!(
        "(r.status NOT IN ({TERMINAL_RUN_STATUSES_SQL}) \
          OR (r.status = 'failed' AND r.error = :dead_parent))"
    )
}

#[cfg(test)]
mod tests {
    use super::super::lease::test_support::{
        assert_lease_lasts, get_run_status, just_woke, long_awake, set_lease, SLEPT_LEASE,
    };
    use super::*;
    #[cfg(target_os = "macos")]
    use crate::test_helpers::insert_test_agent_run;
    use crate::test_helpers::{create_test_conn, insert_test_repo, insert_test_worktree};
    use crate::test_helpers::{open_test_db_file, seed_workflow_run_on_worktree};
    use crate::workflow::{classify_run, RunClass, WorkflowRunStatus, WorkflowStepStatus};

    const LIMIT: u32 = 3;

    fn seed_worktree(conn: &Connection) {
        insert_test_repo(conn, "r1", "alpha", "/tmp/takeover-test");
        insert_test_worktree(conn, "w1", "r1", "feat-1", "/tmp/takeover-test/w1");
    }

    /// A run that started ten minutes ago, with the lease `lease_expr`.
    fn old_run(conn: &Connection, status: WorkflowRunStatus, parent: Option<&str>) -> String {
        let id = seed_workflow_run_on_worktree(conn, "w1", "wf", status, parent, None);
        conn.execute(
            "UPDATE workflow_runs SET lease_until = NULL, \
             started_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-10 minutes') WHERE id = ?1",
            [&id],
        )
        .unwrap();
        id
    }

    fn setup() -> (Connection, String) {
        let conn = create_test_conn();
        seed_worktree(&conn);
        let run = old_run(&conn, WorkflowRunStatus::Running, None);
        (conn, run)
    }

    fn step(conn: &Connection, run_id: &str, gate_type: Option<&str>, status: &str) -> String {
        let id = crate::new_id();
        conn.execute(
            "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
             position, started_at, iteration, gate_type) \
             VALUES (?1, ?2, 'step', ?3, ?4, 0, ?5, 0, ?6)",
            rusqlite::params![
                id,
                run_id,
                if gate_type.is_some() {
                    "gate"
                } else {
                    "script"
                },
                status,
                Utc::now().to_rfc3339(),
                gate_type
            ],
        )
        .unwrap();
        id
    }

    fn claim_with(conn: &Connection, run_id: &str, leases: ExpiredLeases) -> Takeover {
        claim_dead_run(conn, run_id, LIMIT, leases, &|_| Ok(true)).unwrap()
    }

    fn claim(conn: &Connection, run_id: &str) -> Takeover {
        claim_with(conn, run_id, long_awake())
    }

    fn iteration(conn: &Connection, run_id: &str) -> i64 {
        conn.query_row(
            "SELECT iteration FROM workflow_runs WHERE id = ?1",
            [run_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn a_dead_run_is_claimed_once_and_stays_pending_for_watchers() {
        let (conn, run) = setup();
        assert!(looks_dead(&conn, &run, long_awake()).unwrap());
        assert_eq!(claim(&conn, &run), Takeover::Claimed);
        assert_lease_lasts(&conn, &run, TAKEOVER_GRACE_SECS);
        assert_eq!(get_run_status(&conn, &run), "failed");
        assert_eq!(iteration(&conn, &run), 1);
        assert!(matches!(
            classify_run(&conn, &run).unwrap(),
            RunClass::Failed {
                pending_resume: true,
                ..
            }
        ));
        assert_eq!(claim(&conn, &run), Takeover::Held);

        // The resume never came: the claim can be made again.
        set_lease(&conn, &run, SLEPT_LEASE);
        assert!(failed_by_dead_engine(&conn, &run).unwrap());
        assert_eq!(claim(&conn, &run), Takeover::Claimed);
    }

    #[test]
    fn a_run_that_may_still_have_an_engine_is_left_alone() {
        let (conn, run) = setup();
        set_lease(&conn, &run, "datetime('now', '+20 seconds')");
        assert_eq!(claim(&conn, &run), Takeover::Held);

        // Just after a wake an expired lease proves nothing.
        set_lease(&conn, &run, SLEPT_LEASE);
        assert_eq!(claim_with(&conn, &run, just_woke()), Takeover::Held);
        assert_eq!(get_run_status(&conn, &run), "running");

        // Only a child is alive.
        let child = old_run(&conn, WorkflowRunStatus::Running, Some(&run));
        set_lease(&conn, &child, "datetime('now', '+20 seconds')");
        assert_eq!(claim(&conn, &run), Takeover::Held);

        // A run that just started has no lease yet.
        let young = seed_workflow_run_on_worktree(
            &conn,
            "w1",
            "wf",
            WorkflowRunStatus::Running,
            None,
            None,
        );
        assert_eq!(claim(&conn, &young), Takeover::Held);
    }

    #[test]
    fn a_run_that_is_over_is_never_claimed() {
        for status in [
            WorkflowRunStatus::Completed,
            WorkflowRunStatus::Failed,
            WorkflowRunStatus::Stopped,
            WorkflowRunStatus::Cancelled,
        ] {
            let (conn, _) = setup();
            let run = old_run(&conn, status, None);
            assert!(!looks_dead(&conn, &run, long_awake()).unwrap());
            assert_eq!(claim(&conn, &run), Takeover::NotResumable);
        }
        // A usage-limit wait belongs to its waiter, whatever the error says.
        let (conn, run) = setup();
        conn.execute(
            "UPDATE workflow_runs SET status = 'failed', error = ?2, \
             resume_after = '2099-01-01T00:00:00Z' WHERE id = ?1",
            [run.as_str(), DEAD_PARENT_MSG],
        )
        .unwrap();
        assert_eq!(claim(&conn, &run), Takeover::NotResumable);
    }

    #[test]
    fn a_failure_of_the_dead_parent_reaper_is_claimed() {
        let (conn, run) = setup();
        conn.execute(
            "UPDATE workflow_runs SET status = 'failed', error = ?2 WHERE id = ?1",
            [run.as_str(), DEAD_PARENT_MSG],
        )
        .unwrap();
        assert!(failed_by_dead_engine(&conn, &run).unwrap());
        assert_eq!(claim(&conn, &run), Takeover::Claimed);
    }

    #[test]
    fn a_gate_in_a_dead_tree_is_closed_and_its_claims_are_not_counted() {
        let (conn, run) = setup();
        let child = old_run(&conn, WorkflowRunStatus::Waiting, Some(&run));
        let gate = step(&conn, &child, Some("human_review"), "waiting");
        for _ in 0..LIMIT + 2 {
            assert_eq!(claim(&conn, &run), Takeover::Claimed);
            set_lease(&conn, &run, SLEPT_LEASE);
        }
        assert_eq!(iteration(&conn, &run), 0);
        let row = crate::workflow::get_step_by_id(&conn, &gate)
            .unwrap()
            .unwrap();
        assert_eq!(row.status, WorkflowStepStatus::Skipped);
        // `find_resumable_child_run` continues a waiting child.
        assert_eq!(get_run_status(&conn, &child), "waiting");
    }

    /// `last_step_is_human_gate` uses the shared "can still take an answer" and person-gate
    /// predicates (#3925).
    #[test]
    fn the_last_step_is_a_human_gate_only_while_it_can_take_an_answer() {
        let check = |gate_type: Option<&str>, status: &str, update: Option<&str>| {
            let (conn, run) = setup();
            let id = step(&conn, &run, gate_type, status);
            if let Some(sql) = update {
                conn.execute(sql, [&id]).unwrap();
            }
            last_step_is_human_gate(&conn, &run).unwrap()
        };
        const APPROVE: &str =
            "UPDATE workflow_run_steps SET gate_approved_at = '2026-12-16T10:00:00Z' WHERE id = ?1";
        assert!(check(Some("human_review"), "waiting", None));
        assert!(check(Some("human_approval"), "running", None));
        // A gate an earlier takeover superseded hasn't been answered.
        let superseded = format!(
            "UPDATE workflow_run_steps SET step_error = '{}' WHERE id = ?1",
            super::super::steps::SUPERSEDED_GATE_MSG
        );
        assert!(check(
            Some("human_review"),
            "skipped",
            Some(superseded.as_str())
        ));
        // Answered: approved, or rejected.
        assert!(!check(Some("human_review"), "completed", Some(APPROVE)));
        assert!(!check(Some("human_review"), "waiting", Some(APPROVE)));
        assert!(!check(Some("human_review"), "failed", None));
        // Not a person gate, or not a gate.
        assert!(!check(Some("pr_checks"), "waiting", None));
        assert!(!check(None, "running", None));
    }

    #[test]
    fn an_answered_human_gate_counts_as_an_auto_resume() {
        let (conn, run) = setup();
        let gate = step(&conn, &run, Some("human_review"), "completed");
        conn.execute(
            "UPDATE workflow_run_steps SET gate_approved_at = '2026-12-16T10:00:00Z' WHERE id = ?1",
            [&gate],
        )
        .unwrap();
        assert_eq!(claim(&conn, &run), Takeover::Claimed);
        assert_eq!(iteration(&conn, &run), 1);
    }

    #[test]
    fn a_running_child_becomes_resumable() {
        let (conn, run) = setup();
        let child = old_run(&conn, WorkflowRunStatus::Running, Some(&run));
        assert_eq!(claim(&conn, &run), Takeover::Claimed);
        assert_eq!(get_run_status(&conn, &child), "failed");
    }

    #[test]
    fn the_limit_on_automatic_resumes_ends_the_run() {
        let (conn, run) = setup();
        for _ in 0..LIMIT {
            assert_eq!(claim(&conn, &run), Takeover::Claimed);
            set_lease(&conn, &run, SLEPT_LEASE);
        }
        assert_eq!(claim(&conn, &run), Takeover::Exhausted);
        assert!(!failed_by_dead_engine(&conn, &run).unwrap());
    }

    #[test]
    fn the_caller_can_refuse_the_claim() {
        let (conn, run) = setup();
        let claimed = claim_dead_run(&conn, &run, LIMIT, long_awake(), &|_| Ok(false)).unwrap();
        assert_eq!(claimed, Takeover::Held);
        assert_eq!(get_run_status(&conn, &run), "running");
    }

    #[test]
    fn of_two_claimers_one_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("conductor.db");
        let first = open_test_db_file(&path);
        seed_worktree(&first);
        let run = old_run(&first, WorkflowRunStatus::Running, None);
        let second = crate::db::open_database(&path).unwrap();
        assert_eq!(claim(&first, &run), Takeover::Claimed);
        assert_eq!(claim(&second, &run), Takeover::Held);
    }

    /// After a reboot the PID a step recorded can belong to another program: this test.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_recycled_pid_is_forgotten() {
        let (conn, run) = setup();
        let script = step(&conn, &run, None, "running");
        conn.execute(
            "UPDATE workflow_run_steps SET subprocess_pid = ?2, \
             started_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
            rusqlite::params![script, std::process::id()],
        )
        .unwrap();
        assert_eq!(claim(&conn, &run), Takeover::Claimed);
        let pid: Option<i64> = conn
            .query_row(
                "SELECT subprocess_pid FROM workflow_run_steps WHERE id = ?1",
                [&script],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pid, None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_recycled_agent_pid_is_forgotten() {
        let (conn, run) = setup();
        let actor = step(&conn, &run, None, "running");
        insert_test_agent_run(&conn, "agent", "w1");
        conn.execute(
            "UPDATE agent_runs SET subprocess_pid = ?1, subprocess_started_at = NULL, \
             started_at = '2020-01-01T00:00:00Z' WHERE id = 'agent'",
            [std::process::id()],
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_run_steps SET child_run_id = 'agent' WHERE id = ?1",
            [&actor],
        )
        .unwrap();
        assert_eq!(claim(&conn, &run), Takeover::Claimed);
        let pid: Option<i64> = conn
            .query_row(
                "SELECT subprocess_pid FROM agent_runs WHERE id = 'agent'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pid, None);
    }
}
