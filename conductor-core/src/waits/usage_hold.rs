//! The usage hold: work held by the Claude usage limit until the window resets (#3929).
//!
//! Two rules, shared by the queue and the run code:
//!
//! - [`admission_hold`]: the queue runner's admission hold
//!   ([`RunnerStatus::admission_hold_until`](crate::queue::RunnerStatus)) holds the items it would start.
//! - [`run_usage_limit`]: a run that failed on a usage limit and can resume later (#3492).
//!
//! Both are read where the wait is built: [`crate::queue::QueueItemSource`] for an item and
//! [`crate::queue::RunWaits`] for a run, so each thing gets one wait.

use chrono::{DateTime, Utc};

use crate::usage::parse_time;
use crate::workflow::ConductorWorkflowRun;

use super::types::ResourceWait;

/// The runner's admission hold at `now`: `Usage` while `runner_hold_until` is a time after
/// `now`. A past or unreadable time holds nothing, as the runner itself decides.
pub fn admission_hold(runner_hold_until: Option<&str>, now: DateTime<Utc>) -> Option<ResourceWait> {
    let until = runner_hold_until?;
    parse_time(until)
        .is_some_and(|t| t > now)
        .then(|| ResourceWait::Usage {
            resets_at: until.to_string(),
        })
}

/// The usage limit of `run`: `Usage` until it resumes. The limit is set only while the run can
/// resume (#3492), so a `resume_after` in the past still holds it: it hasn't resumed yet.
pub fn run_usage_limit(run: &ConductorWorkflowRun) -> Option<ResourceWait> {
    run.usage_limit.as_ref().map(|limit| ResourceWait::Usage {
        resets_at: limit.resume_after.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::setup_db;
    use crate::waits::run_gate::test_support::run;
    use rusqlite::Connection;

    fn now() -> DateTime<Utc> {
        "2026-12-16T12:00:00Z".parse().unwrap()
    }

    fn usage(resets_at: &str) -> ResourceWait {
        ResourceWait::Usage {
            resets_at: resets_at.into(),
        }
    }

    fn limit(conn: &Connection, run_id: &str, resume_after: &str) {
        conn.execute(
            "UPDATE workflow_runs SET resume_after = ?2 WHERE id = ?1",
            [run_id, resume_after],
        )
        .unwrap();
    }

    #[test]
    fn an_admission_hold_holds_until_it_passes() {
        assert_eq!(
            admission_hold(Some("2026-12-16T13:00:00Z"), now()),
            Some(usage("2026-12-16T13:00:00Z"))
        );
        assert_eq!(admission_hold(Some("2026-12-16T11:00:00Z"), now()), None);
        assert_eq!(admission_hold(Some("2026-12-16T12:00:00Z"), now()), None);
        assert_eq!(admission_hold(Some("soon"), now()), None);
        assert_eq!(admission_hold(None, now()), None);
    }

    #[test]
    fn a_runs_usage_limit_holds_it_even_past_its_reset() {
        let conn = setup_db();
        run(&conn, "plain", "ticket-to-pr", "running", None);
        run(&conn, "limited", "ticket-to-pr", "failed", None);
        limit(&conn, "limited", "2026-12-16T11:00:00Z");
        let get = |id| {
            crate::workflow::get_workflow_run(&conn, id)
                .unwrap()
                .unwrap()
        };
        assert_eq!(run_usage_limit(&get("plain")), None);
        assert_eq!(
            run_usage_limit(&get("limited")),
            Some(usage("2026-12-16T11:00:00Z"))
        );
    }
}
