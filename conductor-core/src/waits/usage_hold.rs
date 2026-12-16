//! The usage hold: work held by the Claude usage limit until the window resets (#3929).
//!
//! Two rules, shared by the queue and the run code:
//!
//! - [`admission_hold`]: the queue runner's admission hold (`queue_runner.admission_hold_until`)
//!   holds the items it would start. The queue items report it themselves
//!   ([`crate::queue::QueueItemSource`]), so an item never gets two waits.
//! - [`run_usage_limit`]: a run that failed on a usage limit and can resume later (#3492).
//!
//! [`UsageHoldSource`] reports the usage-limited runs outside the queue. A run in the tree of a
//! live queue item's run belongs to the item, whose own wait says so.

use chrono::{DateTime, Utc};
use rusqlite::Connection;

use crate::db::query_collect;
use crate::error::Result;
use crate::usage::parse_time;
use crate::workflow::ConductorWorkflowRun;

use super::run_gate::root_run_id;
use super::run_request::live_queue_item_of;
use super::source::WaitSource;
use super::types::{ResourceWait, Subject, Wait};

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

/// Usage-limited runs outside the queue, each as the root of its run tree.
pub struct UsageHoldSource;

impl WaitSource for UsageHoldSource {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        let limited = query_collect(
            conn,
            "SELECT id, resume_after FROM workflow_runs WHERE resume_after IS NOT NULL \
             ORDER BY started_at, id",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )?;
        let mut out: Vec<(Subject, Wait)> = Vec::new();
        for (run_id, resets_at) in limited {
            if live_queue_item_of(conn, &run_id)?.is_some() {
                continue;
            }
            let subject = Subject::Run {
                id: root_run_id(conn, &run_id)?,
            };
            if out.iter().any(|(s, _)| *s == subject) {
                continue;
            }
            out.push((subject, Wait::Resource(ResourceWait::Usage { resets_at })));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::setup_db;
    use crate::waits::run_gate::test_support::{queue_item, run};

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

    #[test]
    fn the_source_reports_limited_runs_outside_the_queue_by_their_root() {
        let conn = setup_db();
        run(&conn, "root", "ticket-to-pr", "running", None);
        run(&conn, "child", "iterate-pr", "failed", Some("root"));
        limit(&conn, "child", "2026-12-16T13:00:00Z");
        run(&conn, "queued", "ticket-to-pr", "failed", None);
        limit(&conn, "queued", "2026-12-16T13:00:00Z");
        queue_item(&conn, "item1", "running", Some("queued"), None);
        run(&conn, "plain", "ticket-to-pr", "running", None);

        let got = UsageHoldSource.waits(&conn).unwrap();
        assert_eq!(
            got,
            [(
                Subject::Run { id: "root".into() },
                Wait::Resource(usage("2026-12-16T13:00:00Z"))
            )]
        );

        // Once the item is finished, its run is reported like any other.
        conn.execute(
            "UPDATE queue_items SET state = 'merged' WHERE id = 'item1'",
            [],
        )
        .unwrap();
        let got = UsageHoldSource.waits(&conn).unwrap();
        assert_eq!(got.len(), 2);
        assert!(got.iter().any(|(s, _)| *s
            == Subject::Run {
                id: "queued".into()
            }));
    }
}
