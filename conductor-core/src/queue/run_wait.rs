//! What holds a run when nobody has to act (#3929): a free queue slot, another merge, or the
//! usage limit.
//!
//! The run's own `waiting_on` can't say so. After a person answers the gate of a queued run, the
//! run blocks until the queue lets it go on (`SlotHoldPersistence::get_gate_approval`), and the
//! engine clears `waiting_on` only after that returns: the run shows `waiting` at the answered
//! gate for the whole hold. So the hold is read from conductor's side, from the queue lanes,
//! with the same rules the queue item uses ([`super::slots::held_answer`] and
//! [`super::lane::held_merge`]), so a run and its item agree.
//!
//! [`RunWaits::wait`] is the one entry point for a run's wait. The web API and the MCP server
//! call it (or [`run_wait_for`] for one run) and assemble nothing themselves.

use std::cell::OnceCell;
use std::collections::HashMap;

use rusqlite::Connection;

use super::lane::{held_merge, Lanes};
use super::slots::held_answer;
use super::{list_live_items, QueueItem, QueueState};
use crate::db::query_collect;
use crate::error::Result;
use crate::waits::{
    live_queue_item_sql, person_request_for_run, run_usage_limit, run_wait, ResourceWait, Wait,
};
use crate::workflow::{ConductorWorkflowRun, GateKind, WaitingOn, WorkflowRunStatus};

/// The live queue items, their merge lanes, and the item each run in their trees belongs to.
#[derive(Debug, Default)]
struct QueueHolds {
    items: Vec<QueueItem>,
    lanes: Lanes,
    /// Run id to `(item id, the item's run it descends from)`, for every run in the tree of a
    /// live item's ticket run or merge run. The nearest such ancestor wins, then queue order,
    /// as in [`crate::waits::person_request_for_run`].
    owners: HashMap<String, (String, String)>,
}

impl QueueHolds {
    fn read(conn: &Connection) -> Result<Self> {
        let items = list_live_items(conn)?;
        let lanes = Lanes::read(conn, &items, false)?;
        let live = live_queue_item_sql("q");
        let sql = format!(
            "WITH RECURSIVE roots(item_id, run_id, position) AS (
               SELECT q.id, q.workflow_run_id, q.position FROM queue_items q
                 WHERE q.workflow_run_id IS NOT NULL AND {live}
               UNION ALL
               SELECT q.id, q.merge_run_id, q.position FROM queue_items q
                 WHERE q.merge_run_id IS NOT NULL AND {live}
             ), down(item_id, item_run, run_id, depth, position) AS (
               SELECT item_id, run_id, run_id, 0, position FROM roots
               UNION ALL
               SELECT d.item_id, d.item_run, r.id, d.depth + 1, d.position
               FROM workflow_runs r JOIN down d ON r.parent_workflow_run_id = d.run_id
               WHERE d.depth < 64
             )
             SELECT run_id, item_id, item_run FROM down ORDER BY depth, position, item_id"
        );
        let rows = query_collect(conn, &sql, [], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut owners = HashMap::new();
        for (run_id, item_id, item_run) in rows {
            owners.entry(run_id).or_insert((item_id, item_run));
        }
        Ok(Self {
            items,
            lanes,
            owners,
        })
    }

    /// The slot or merge the queue holds `run_id` for.
    fn hold(&self, conn: &Connection, run_id: &str) -> Result<Option<ResourceWait>> {
        let Some((item_id, item_run)) = self.owners.get(run_id) else {
            return Ok(None);
        };
        let Some(item) = self.items.iter().find(|i| i.id == *item_id) else {
            return Ok(None);
        };
        match item.state {
            QueueState::Gated if item.workflow_run_id.as_deref() == Some(item_run.as_str()) => Ok(
                held_answer(conn, item_run)?.map(|answer| ResourceWait::Slot {
                    after_step: answer.step_name,
                }),
            ),
            QueueState::Merging if item.merge_run_id.as_deref() == Some(item_run.as_str()) => {
                Ok(held_merge(&self.lanes, &item.id)
                    .map(|(_, ahead)| ResourceWait::merge_of(ahead.label(), ahead.pr_number)))
            }
            _ => Ok(None),
        }
    }
}

/// What holds runs, for a list of them. The live queue is read once, on the first run that
/// needs it: a list of finished runs never reads it.
#[derive(Debug, Default)]
pub struct RunWaits {
    holds: OnceCell<QueueHolds>,
}

impl RunWaits {
    pub fn new() -> Self {
        Self::default()
    }

    /// The queue, read once. A failed read is logged and gives an empty queue, so runs show no
    /// queue hold rather than fail.
    fn holds(&self, conn: &Connection) -> &QueueHolds {
        self.holds.get_or_init(|| {
            QueueHolds::read(conn).unwrap_or_else(|e| {
                tracing::warn!("queue lookup for run waits failed: {e}");
                QueueHolds::default()
            })
        })
    }

    /// `run`'s one wait. A finished run can only wait for its usage limit (a failed run that
    /// resumes later). A live run waits for a person if one has to answer something about it;
    /// else for a slot when it is in the tree of a `gated` item whose answered gate waits for
    /// one, or for another merge when the item is a held `merging` one; else for its usage
    /// limit, if it has one. A failed lookup is logged and leaves that part out.
    pub fn wait(&self, conn: &Connection, run: &ConductorWorkflowRun) -> Option<Wait> {
        if run.status.is_terminal() {
            return run_wait(None, run_usage_limit(run));
        }
        let person = person_request_for_run(conn, &run.id).unwrap_or_else(|e| {
            tracing::warn!(
                run_id = run.id.as_str(),
                "person_request_for_run failed: {e}"
            );
            None
        });
        if person.is_some() {
            return run_wait(person, None);
        }
        let hold = match self.holds(conn).hold(conn, &run.id) {
            Ok(hold) => hold,
            Err(e) => {
                tracing::warn!(run_id = run.id.as_str(), "queue hold lookup failed: {e}");
                None
            }
        };
        run_wait(
            None,
            hold.or_else(|| automatic_wait(run))
                .or_else(|| run_usage_limit(run)),
        )
    }
}

/// The wait a `waiting` run's own `waiting_on` gives when nothing above applies: a PR gate,
/// which a resolver decides (`Automatic`), waits for the PR's checks or approvals. A child's
/// wait shows on its ancestors (runkon 0.16+), so a parent waits on the same PR.
///
/// A `Person` wait gives nothing here: the person request above comes from the gate rows,
/// which have the step ids an answer needs. A `Resource` wait gives nothing yet: conductor
/// doesn't use runkon's resource pools (#3915), and a new `ResourceWait` would change `/api`.
fn automatic_wait(run: &ConductorWorkflowRun) -> Option<ResourceWait> {
    if run.status != WorkflowRunStatus::Waiting {
        return None;
    }
    match run.waiting_on.as_ref()? {
        WaitingOn::Automatic(wait)
            if matches!(wait.kind, GateKind::PrChecks | GateKind::PrApproval) =>
        {
            Some(ResourceWait::PrChecks)
        }
        WaitingOn::Automatic(_) | WaitingOn::Person(_) | WaitingOn::Resource { .. } => None,
    }
}

/// [`RunWaits::wait`] for one run.
pub fn run_wait_for(conn: &Connection, run: &ConductorWorkflowRun) -> Option<Wait> {
    RunWaits::new().wait(conn, run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::test_helpers::{make_ticket, setup_db};
    use crate::tickets::TicketSyncer;
    use crate::waits::test_support::{gate, queue_item, run};

    /// A queue item `id` for ticket `n` of `test-repo`, at `position`, with a PR.
    fn item(
        conn: &Connection,
        id: &str,
        n: &str,
        state: &str,
        run_id: Option<&str>,
        merge_run_id: Option<&str>,
        pr: Option<i64>,
    ) {
        let syncer = TicketSyncer::new(conn);
        syncer.upsert_tickets("r1", &[make_ticket(n, "t")]).unwrap();
        let ticket = syncer.get_by_source_id("r1", n).unwrap();
        queue_item(conn, id, state, run_id, merge_run_id);
        conn.execute(
            "UPDATE queue_items SET ticket_id = ?2, pr_number = ?3, position = ?4 WHERE id = ?1",
            rusqlite::params![id, ticket.id, pr, n.parse::<i64>().unwrap()],
        )
        .unwrap();
    }

    /// Answer the gate `step_id` as a person would, leaving its run waiting.
    fn answer(conn: &Connection, step_id: &str) {
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'completed', \
             gate_approved_at = '2026-12-16T11:00:00Z', gate_approved_by = 'someone', \
             ended_at = '2026-12-16T11:00:00Z' WHERE id = ?1",
            [step_id],
        )
        .unwrap();
    }

    fn get(conn: &Connection, id: &str) -> ConductorWorkflowRun {
        crate::workflow::get_workflow_run(conn, id)
            .unwrap()
            .unwrap()
    }

    fn wait_of(conn: &Connection, id: &str) -> Option<Wait> {
        run_wait_for(conn, &get(conn, id))
    }

    fn item_wait(conn: &Connection, id: &str) -> Option<Wait> {
        crate::queue::snapshot(conn, &Config::default())
            .unwrap()
            .into_iter()
            .find(|e| e.item.id == id)
            .unwrap()
            .wait
    }

    #[test]
    fn a_merge_held_behind_another_merge_waits_for_it_like_its_item() {
        let conn = setup_db();
        // A merge that uses the lane: no run recorded yet.
        item(
            &conn,
            "ahead",
            "9",
            "merging",
            Some("old-9"),
            None,
            Some(77),
        );
        // A merge whose gate was answered: its workflow can give the lane up.
        run(&conn, "m1", "verify-and-merge", "waiting", None);
        conn.execute(
            "UPDATE workflow_runs SET definition_snapshot = '{\"steps\":[\"sync-base\"]}' \
             WHERE id = 'm1'",
            [],
        )
        .unwrap();
        gate(&conn, "g1", "m1", "human_review", "waiting");
        answer(&conn, "g1");
        item(
            &conn,
            "held",
            "5",
            "merging",
            Some("old-5"),
            Some("m1"),
            Some(55),
        );

        let want = Wait::Resource(ResourceWait::Merge {
            ticket: "test-repo#9".into(),
            pr: Some(77),
        });
        assert_eq!(wait_of(&conn, "m1"), Some(want.clone()));
        assert_eq!(item_wait(&conn, "held"), Some(want));
    }

    #[test]
    fn an_answered_gate_waiting_for_a_slot_holds_every_run_in_the_tree() {
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "running", None);
        run(&conn, "t1c", "iterate-pr", "waiting", Some("t1"));
        gate(&conn, "g1", "t1c", "human_approval", "waiting");
        answer(&conn, "g1");
        item(&conn, "gated", "1", "gated", Some("t1"), None, None);

        let want = Wait::Resource(ResourceWait::Slot {
            after_step: "human_approval".into(),
        });
        for id in ["t1", "t1c"] {
            assert_eq!(wait_of(&conn, id), Some(want.clone()), "{id}");
        }
        assert_eq!(item_wait(&conn, "gated"), Some(want));
    }

    #[test]
    fn a_completed_ticket_run_of_a_merging_item_waits_on_nothing() {
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "completed", None);
        item(&conn, "m", "1", "merging", Some("t1"), None, None);
        assert_eq!(wait_of(&conn, "t1"), None);
    }

    #[test]
    fn a_usage_limited_run_waits_for_the_reset() {
        let conn = setup_db();
        run(&conn, "u1", "ticket-to-pr", "failed", None);
        conn.execute(
            "UPDATE workflow_runs SET resume_after = '2026-12-16T13:00:00Z' WHERE id = 'u1'",
            [],
        )
        .unwrap();
        assert_eq!(
            wait_of(&conn, "u1"),
            Some(Wait::Resource(ResourceWait::Usage {
                resets_at: "2026-12-16T13:00:00Z".into()
            }))
        );
    }

    #[test]
    fn an_open_person_gate_is_a_person_wait_and_a_plain_run_waits_on_nothing() {
        let conn = setup_db();
        run(&conn, "g", "ticket-to-pr", "waiting", None);
        gate(&conn, "stop", "g", "human_approval", "waiting");
        assert!(matches!(wait_of(&conn, "g"), Some(Wait::Person(_))));

        run(&conn, "plain", "ticket-to-pr", "running", None);
        assert_eq!(wait_of(&conn, "plain"), None);
    }

    /// A run waiting at a PR gate, which a resolver decides, waits for the PR's checks. A value
    /// stored in the old `BlockedOn` shape reads the same (#3982).
    #[test]
    fn a_run_at_a_pr_gate_waits_for_the_pr() {
        let conn = setup_db();
        for (id, stored) in [
            ("old", r#"{"type":"pr_checks","gate_name":"ci"}"#),
            (
                "new",
                r#"{"type":"automatic","run_id":"new","gate_name":"approve","kind":"pr_approval","prompt":null,"options":[],"approvals_needed":2,"since":"2026-12-16T10:00:00Z"}"#,
            ),
        ] {
            run(&conn, id, "iterate-pr", "waiting", None);
            conn.execute(
                "UPDATE workflow_runs SET blocked_on = ?2 WHERE id = ?1",
                [id, stored],
            )
            .unwrap();
            assert_eq!(
                wait_of(&conn, id),
                Some(Wait::Resource(ResourceWait::PrChecks)),
                "{id}"
            );
        }
    }

    #[test]
    fn the_queue_is_read_once_and_agrees_with_the_per_run_lookup() {
        use crate::waits::live_queue_item_of;
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "running", None);
        run(&conn, "t1c", "iterate-pr", "running", Some("t1"));
        run(&conn, "t1cc", "review-pr", "running", Some("t1c"));
        item(&conn, "live", "1", "gated", Some("t1"), None, None);
        // A finished item's tree belongs to nothing.
        run(&conn, "old", "ticket-to-pr", "completed", None);
        run(&conn, "oldc", "iterate-pr", "completed", Some("old"));
        item(&conn, "done", "2", "merged", Some("old"), None, None);
        // A nested item run: the nearest item run above a run wins.
        run(&conn, "n1", "ticket-to-pr", "running", None);
        run(&conn, "n1c", "ticket-to-pr", "running", Some("n1"));
        run(&conn, "n1cc", "review-pr", "running", Some("n1c"));
        item(&conn, "outer", "3", "running", Some("n1"), None, None);
        item(&conn, "inner", "4", "running", Some("n1c"), None, None);

        let holds = QueueHolds::read(&conn).unwrap();
        assert!(holds.items.iter().all(|i| !i.state.is_finished()));
        for id in ["t1", "t1c", "t1cc", "old", "oldc", "n1", "n1c", "n1cc"] {
            let want = live_queue_item_of(&conn, id).unwrap();
            assert_eq!(holds.owners.get(id).cloned(), want, "{id}");
        }
        assert_eq!(holds.owners["n1cc"].0, "inner");
    }

    #[test]
    fn a_person_request_beats_a_slot_hold_and_a_finished_run_skips_the_queue() {
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "waiting", None);
        gate(&conn, "g1", "t1", "human_approval", "waiting");
        answer(&conn, "g1");
        item(&conn, "gated", "1", "gated", Some("t1"), None, None);
        run(&conn, "t1c", "iterate-pr", "waiting", Some("t1"));
        gate(&conn, "g2", "t1c", "human_approval", "waiting");
        assert!(matches!(wait_of(&conn, "t1c"), Some(Wait::Person(_))));

        let waits = RunWaits::new();
        run(&conn, "fin", "ticket-to-pr", "completed", None);
        assert_eq!(waits.wait(&conn, &get(&conn, "fin")), None);
        assert!(waits.holds.get().is_none(), "a finished run reads no queue");
    }
}
