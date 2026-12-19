//! Reading what a dead engine left behind (#3855).
//!
//! The queue runner resumes a run whose engine died: it marks the run `needs_resume` and resumes
//! the root of its tree. Nothing here does. A run that a reaper failed only because its engine or
//! its driver was gone didn't fail itself, and readers tell it apart with
//! [`failed_by_dead_engine`].

use rusqlite::{named_params, Connection, OptionalExtension};

use crate::error::Result;
use crate::workflow::constants::TERMINAL_RUN_STATUSES_SQL;

/// `error` of a run that the dead-parent reaper failed: its driver is gone, the run itself
/// didn't fail.
pub(crate) const DEAD_PARENT_MSG: &str =
    "parent agent run reached terminal state without completing the workflow";

/// `error` of a run that conductor up to 0.34 marked `failed` to resume it, and whose resume
/// never came.
const OLD_CLAIM_MSGS: [&str; 3] = [
    "Orphaned: executor died \u{2014} resumed by the queue runner",
    "Orphaned: executor died between steps \u{2014} auto-resumed by watchdog",
    "Orphaned: parent agent run died \u{2014} auto-resumed by watchdog",
];

/// Did `run_id` end only because its engine died? It is `failed`, but a resume can still bring it
/// back. A run that waits for a usage-limit reset belongs to its waiter, whatever its error says.
pub(crate) fn failed_by_dead_engine(conn: &Connection, run_id: &str) -> Result<bool> {
    let error: Option<Option<String>> = conn
        .query_row(
            "SELECT error FROM workflow_runs \
             WHERE id = :id AND status = 'failed' AND resume_after IS NULL",
            named_params! { ":id": run_id },
            |r| r.get(0),
        )
        .optional()?;
    Ok(error
        .flatten()
        .is_some_and(|e| e == DEAD_PARENT_MSG || OLD_CLAIM_MSGS.contains(&e.as_str())))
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
    use super::*;
    use crate::test_helpers::{
        create_test_conn, insert_test_repo, insert_test_worktree, seed_workflow_run_on_worktree,
    };
    use crate::workflow::WorkflowRunStatus;

    #[test]
    fn only_a_run_a_dead_engine_failed_counts() {
        let conn = create_test_conn();
        insert_test_repo(&conn, "r1", "alpha", "/tmp/takeover-test");
        insert_test_worktree(&conn, "w1", "r1", "feat-1", "/tmp/takeover-test/w1");
        let run = |status, error: Option<&str>, resume_after: Option<&str>| {
            let id = seed_workflow_run_on_worktree(&conn, "w1", "wf", status, None, None);
            conn.execute(
                "UPDATE workflow_runs SET error = ?2, resume_after = ?3 WHERE id = ?1",
                rusqlite::params![id, error, resume_after],
            )
            .unwrap();
            failed_by_dead_engine(&conn, &id).unwrap()
        };
        use WorkflowRunStatus::{Cancelled, Failed, Running};
        assert!(run(Failed, Some(DEAD_PARENT_MSG), None));
        for msg in OLD_CLAIM_MSGS {
            assert!(run(Failed, Some(msg), None), "{msg}");
        }
        assert!(!run(Failed, Some("step 'build' failed"), None));
        assert!(!run(Failed, None, None));
        assert!(!run(Running, Some(DEAD_PARENT_MSG), None));
        assert!(!run(Cancelled, Some(DEAD_PARENT_MSG), None));
        // A usage-limit wait belongs to its waiter.
        assert!(!run(
            Failed,
            Some(DEAD_PARENT_MSG),
            Some("2099-01-01T00:00:00Z")
        ));
    }
}
