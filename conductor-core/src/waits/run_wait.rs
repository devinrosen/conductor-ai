//! What holds a run when nobody has to act (#3929): a free queue slot, another merge, or the
//! usage limit.
//!
//! The run's own `blocked_on` can't say so. After a person answers the gate of a queued run, the
//! run blocks until the queue lets it go on (`SlotHoldPersistence::get_gate_approval`), and the
//! engine clears `blocked_on` only after that returns: the run shows `waiting` at the answered
//! gate for the whole hold. So the hold is read from conductor's side, from the queue lanes,
//! with the same rules the queue item uses ([`crate::queue::slots::held_answer`] and
//! [`crate::queue::lane::held_merge`]), so a run and its item agree.

use rusqlite::Connection;

use crate::error::Result;
use crate::queue::lane::{held_merge, Lanes};
use crate::queue::slots::held_answer;
use crate::queue::{list_items, QueueItem, QueueState};
use crate::workflow::ConductorWorkflowRun;

use super::run_request::live_queue_item_of;
use super::types::{PersonRequest, ResourceWait, Wait};
use super::usage_hold::run_usage_limit;

/// The queue as the run waits need it: the live items and their merge lanes, read once for a
/// list of runs.
#[derive(Debug, Default)]
pub struct RunWaits {
    items: Vec<QueueItem>,
    lanes: Lanes,
}

impl RunWaits {
    /// Read the live queue items and their lanes. A failed read is logged and gives an empty
    /// queue, so runs show no queue hold rather than fail.
    pub fn load(conn: &Connection) -> Self {
        Self::try_load(conn).unwrap_or_else(|e| {
            tracing::warn!("queue lookup for run waits failed: {e}");
            Self::default()
        })
    }

    fn try_load(conn: &Connection) -> Result<Self> {
        let mut items = list_items(conn)?;
        items.retain(|i| !i.state.is_finished());
        let lanes = Lanes::read(conn, &items, false)?;
        Ok(Self { items, lanes })
    }

    /// The resource that holds `run`, if any. A run that ended can only wait for its usage
    /// limit (a failed run that resumes later). A live run in the tree of a queue item's run
    /// waits for a slot when the item is `gated` and its answered gate waits for one, or for
    /// another merge when the item is a held `merging` one; otherwise for its usage limit, if it
    /// has one. A failed lookup is logged, and the queue hold left out.
    pub fn resource_wait(
        &self,
        conn: &Connection,
        run: &ConductorWorkflowRun,
    ) -> Option<ResourceWait> {
        if run.status.is_terminal() {
            return run_usage_limit(run);
        }
        match self.queue_hold(conn, &run.id) {
            Ok(Some(hold)) => return Some(hold),
            Ok(None) => {}
            Err(e) => tracing::warn!(run_id = run.id.as_str(), "queue hold lookup failed: {e}"),
        }
        run_usage_limit(run)
    }

    /// The slot or merge the queue holds `run_id` for.
    fn queue_hold(&self, conn: &Connection, run_id: &str) -> Result<Option<ResourceWait>> {
        let Some((item_id, item_run)) = live_queue_item_of(conn, run_id)? else {
            return Ok(None);
        };
        let Some(item) = self.items.iter().find(|i| i.id == item_id) else {
            return Ok(None);
        };
        match item.state {
            QueueState::Gated if item.workflow_run_id.as_deref() == Some(item_run.as_str()) => Ok(
                held_answer(conn, &item_run)?.map(|answer| ResourceWait::Slot {
                    after_step: answer.step_name,
                }),
            ),
            QueueState::Merging if item.merge_run_id.as_deref() == Some(item_run.as_str()) => Ok(
                held_merge(&self.lanes, &item.id).map(|(_, ahead)| ResourceWait::Merge {
                    ticket: ahead.label(),
                    pr: ahead.pr_number.and_then(|n| u64::try_from(n).ok()),
                }),
            ),
            _ => Ok(None),
        }
    }
}

/// A run's one wait: the `person` request if there is one, else the `resource` that holds it.
pub fn run_wait(person: Option<PersonRequest>, resource: Option<ResourceWait>) -> Option<Wait> {
    match person {
        Some(request) => Some(Wait::Person(request)),
        None => resource.map(Wait::Resource),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::test_helpers::{make_ticket, setup_db};
    use crate::tickets::TicketSyncer;
    use crate::waits::person_request_for_run;
    use crate::waits::run_gate::test_support::{gate, queue_item, run};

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
        let run = get(conn, id);
        let person = person_request_for_run(conn, id).unwrap();
        run_wait(person, RunWaits::load(conn).resource_wait(conn, &run))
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

    #[test]
    fn the_person_request_wins() {
        let slot = ResourceWait::Slot {
            after_step: "x".into(),
        };
        assert_eq!(run_wait(None, None), None);
        assert_eq!(
            run_wait(None, Some(slot.clone())),
            Some(Wait::Resource(slot))
        );
    }
}
