//! The usage-limit resume state on `workflow_runs` (`resume_after`,
//! `resume_waiter_pid`, `usage_limit_resumes`, #3492). Every write and read of
//! those columns lives here, so the record / claim / hand-off / clear
//! semantics stay together; `usage::limit` and `usage::waiter` call these.

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;

/// `SET` fragment that clears a run's pending usage resume. Used by resume and
/// cancel in `lifecycle`.
pub(super) const CLEAR_USAGE_LIMIT_SET: &str = "resume_after = NULL, resume_waiter_pid = NULL";

/// A run's usage-resume columns, with its status.
pub struct UsageResumeState {
    pub status: String,
    pub resume_after: Option<String>,
    pub waiter_pid: Option<i64>,
}

/// Reads a run's usage-resume state; `None` when the run does not exist.
pub fn get_usage_resume_state(conn: &Connection, run_id: &str) -> Result<Option<UsageResumeState>> {
    Ok(conn
        .query_row(
            "SELECT status, resume_after, resume_waiter_pid FROM workflow_runs WHERE id = ?1",
            [run_id],
            |r| {
                Ok(UsageResumeState {
                    status: r.get(0)?,
                    resume_after: r.get(1)?,
                    waiter_pid: r.get(2)?,
                })
            },
        )
        .optional()?)
}

/// Records `resume_after` on a run failed by a usage limit, dropping any old
/// waiter pid. Returns how many times the run has already auto-resumed.
pub fn record_usage_limit(conn: &Connection, run_id: &str, resume_after: &str) -> Result<i64> {
    conn.execute(
        "UPDATE workflow_runs SET resume_after = ?1, resume_waiter_pid = NULL WHERE id = ?2",
        params![resume_after, run_id],
    )?;
    Ok(conn.query_row(
        "SELECT usage_limit_resumes FROM workflow_runs WHERE id = ?1",
        [run_id],
        |r| r.get(0),
    )?)
}

/// A waiter claims a failed run whose `resume_after` is `stored`. False when
/// another waiter holds it or the run changed.
pub fn claim_usage_waiter(conn: &Connection, run_id: &str, stored: &str, pid: u32) -> Result<bool> {
    let n = conn.execute(
        "UPDATE workflow_runs SET resume_waiter_pid = ?1 \
         WHERE id = ?2 AND status = 'failed' AND resume_after = ?3 \
         AND (resume_waiter_pid IS NULL OR resume_waiter_pid = ?1)",
        params![i64::from(pid), run_id, stored],
    )?;
    Ok(n > 0)
}

/// Drops what is left of the lease of the engine that failed `run_id` on a usage limit. That
/// engine is done, but its lease runs on for a while, and a cancel refuses a run that an engine
/// holds. Does nothing once a waiter handed the run to a resume, whose engine may hold it.
pub(super) fn release_ended_lease(conn: &Connection, run_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE workflow_runs SET owner_token = NULL, lease_until = NULL \
         WHERE id = ?1 AND status = 'failed' AND resume_after IS NOT NULL",
        [run_id],
    )?;
    Ok(())
}

/// The waiter hands the run to the resume: clears `resume_after` and counts the
/// auto-resume. False when the run was resumed or cancelled meanwhile.
///
/// The waiter's pid stays on the run until the resume marks it running
/// ([`CLEAR_USAGE_LIMIT_SET`]) or the waiter gives up ([`restore_usage_resume`]). Between the
/// hand-off and that mark the run is still `failed` with no `resume_after`, and a live
/// waiter pid is what tells a watcher (the queue runner, via `classify_run`) that a resume
/// is under way rather than that the run is over.
pub fn hand_off_usage_resume(conn: &Connection, run_id: &str, pid: u32) -> Result<bool> {
    let n = conn.execute(
        "UPDATE workflow_runs SET resume_after = NULL, \
         usage_limit_resumes = usage_limit_resumes + 1 \
         WHERE id = ?1 AND status = 'failed' AND resume_waiter_pid = ?2",
        params![run_id, i64::from(pid)],
    )?;
    Ok(n > 0)
}

/// Undoes a hand-off after an admission refusal: back to waiting for `target`,
/// held by `waiter_pid` (`None` when the waiter gives up).
pub fn restore_usage_resume(
    conn: &Connection,
    run_id: &str,
    target: &str,
    waiter_pid: Option<u32>,
) -> Result<()> {
    crate::db::with_savepoint(conn, "restore_usage_resume", || {
        let changed = conn.execute(
            "UPDATE workflow_runs SET resume_after = ?1, resume_waiter_pid = ?2, \
             usage_limit_resumes = MAX(usage_limit_resumes - 1, 0) \
             WHERE id = ?3 AND status = 'failed' AND resume_after IS NULL",
            params![target, waiter_pid.map(i64::from), run_id],
        )?;
        // A waiter that gives up leaves a plainly failed run, so its queue item can move on
        // (#4130).
        if changed > 0 && waiter_pid.is_none() {
            crate::db::raise_wake(conn)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers;

    use crate::test_helpers::wake_count;

    fn failed_run(conn: &Connection) -> String {
        test_helpers::insert_test_wf_run(conn, "run-1", "ticket-to-pr", "failed", None);
        conn.execute(
            "UPDATE workflow_runs SET resume_after = NULL, resume_waiter_pid = 42 WHERE id = 'run-1'",
            [],
        )
        .unwrap();
        "run-1".to_string()
    }

    #[test]
    fn a_waiter_that_gives_up_raises_the_wake_counter() {
        let conn = test_helpers::create_test_conn();
        let run_id = failed_run(&conn);
        let before = wake_count(&conn);
        restore_usage_resume(&conn, &run_id, "2026-12-20T10:00:00Z", None).unwrap();
        assert_eq!(wake_count(&conn), before + 1);

        // Nothing to restore now: no raise.
        restore_usage_resume(&conn, &run_id, "2026-12-20T10:00:00Z", None).unwrap();
        assert_eq!(wake_count(&conn), before + 1);
    }

    #[test]
    fn a_waiter_that_waits_again_raises_nothing() {
        let conn = test_helpers::create_test_conn();
        let run_id = failed_run(&conn);
        let before = wake_count(&conn);
        restore_usage_resume(&conn, &run_id, "2026-12-20T10:00:00Z", Some(42)).unwrap();
        assert_eq!(wake_count(&conn), before);
    }
}
