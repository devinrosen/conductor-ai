//! [`person_request_for_run`]: what a person is asked about a run, if anything (#3925).

use rusqlite::{named_params, Connection};

use crate::error::Result;
use crate::queue::{list_live_items, QueueItem, QueueReads};
use crate::workflow::{person_gates_in_tree, ANCESTORS_CTE};

use super::agent_question::pending_questions;
use super::run_gate::{gate_request, root_run_id};
use super::types::{PersonRequest, Subject};

/// The person request for `run_id`, found from the root of its run tree:
///
/// - A run in the tree of a live queue item's run (its ticket run or merge run): the oldest
///   gate waiting for a person, with the queue item as subject and the gate's run as `asker`.
///   That is the same request the queue item reports.
/// - Otherwise the oldest gate waiting for a person in the tree, with the root run as subject,
///   as [`super::GateSource`] reports it; with no gate, the oldest pending agent question in
///   the tree.
/// - `None` when nobody has to answer anything.
pub fn person_request_for_run(conn: &Connection, run_id: &str) -> Result<Option<PersonRequest>> {
    let items = list_live_items(conn)?;
    person_request_among(conn, &items, run_id)
}

/// [`person_request_for_run`] with the live items of `reads`, shared with the other readers of
/// one request.
pub fn person_request_for_run_with(
    conn: &Connection,
    reads: &QueueReads<'_>,
    run_id: &str,
) -> Result<Option<PersonRequest>> {
    person_request_among(conn, reads.items()?, run_id)
}

/// [`person_request_for_run`], given the live queue items.
fn person_request_among(
    conn: &Connection,
    items: &[QueueItem],
    run_id: &str,
) -> Result<Option<PersonRequest>> {
    if let Some((item_id, item_run)) = live_queue_item_among(conn, items, run_id)? {
        // TODO(#3924): defer to the queue item's own request, so a parked item's request
        // (failed, sign-off) comes back here too.
        let subject = Subject::QueueItem { id: item_id };
        return oldest_gate_request(conn, &item_run, subject);
    }
    let root = root_run_id(conn, run_id)?;
    let subject = Subject::Run { id: root.clone() };
    if let Some(request) = oldest_gate_request(conn, &root, subject)? {
        return Ok(Some(request));
    }
    Ok(pending_questions(conn, Some(&root))?.into_iter().next())
}

/// The request for the oldest gate waiting for a person in `tree_root`'s tree, asked of
/// `subject`.
fn oldest_gate_request(
    conn: &Connection,
    tree_root: &str,
    subject: Subject,
) -> Result<Option<PersonRequest>> {
    for (step, workflow_name) in person_gates_in_tree(conn, tree_root)? {
        if let Some(request) = gate_request(conn, &step, &workflow_name, subject.clone())? {
            return Ok(Some(request));
        }
    }
    Ok(None)
}

/// The live queue item whose ticket run or merge run is `run_id` or one of its ancestors, with
/// that run. The nearest ancestor wins.
#[cfg(test)]
pub(crate) fn live_queue_item_of(
    conn: &Connection,
    run_id: &str,
) -> Result<Option<(String, String)>> {
    live_queue_item_among(conn, &list_live_items(conn)?, run_id)
}

/// [`live_queue_item_of`], given the live queue items.
fn live_queue_item_among(
    conn: &Connection,
    items: &[QueueItem],
    run_id: &str,
) -> Result<Option<(String, String)>> {
    let mut up = conn.prepare(&format!("{ANCESTORS_CTE} SELECT id FROM up ORDER BY depth"))?;
    let ancestors = up.query_map(named_params! { ":id": run_id }, |r| r.get::<_, String>(0))?;
    for ancestor in ancestors {
        let ancestor = ancestor?;
        let item = items.iter().find(|item| {
            [&item.workflow_run_id, &item.merge_run_id]
                .into_iter()
                .flatten()
                .any(|run| *run == ancestor)
        });
        if let Some(item) = item {
            return Ok(Some((item.id.clone(), ancestor)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentManager;
    use crate::test_helpers::{insert_test_agent_run, insert_test_wf_step, setup_db};
    use crate::waits::run_gate::test_support::{gate, plan_step, queue_item, run};
    use crate::waits::{GateSource, PersonRequestKind, WaitSource};

    fn run_subject(id: &str) -> Subject {
        Subject::Run { id: id.into() }
    }

    #[test]
    fn a_hand_started_runs_gate_matches_the_gate_source() {
        let conn = setup_db();
        run(&conn, "t2p", "ticket-to-pr", "waiting", None);
        plan_step(&conn, "t2p");
        gate(&conn, "plan", "t2p", "human_review", "waiting");
        let got = person_request_for_run(&conn, "t2p").unwrap().unwrap();
        assert_eq!(got.kind, PersonRequestKind::PlanDecisions);
        assert_eq!(got.subject, run_subject("t2p"));
        let from_source = GateSource.waits(&conn).unwrap();
        assert_eq!(from_source.len(), 1);
        assert_eq!(from_source[0].1, crate::waits::Wait::Person(got));
    }

    #[test]
    fn a_child_runs_request_is_the_roots() {
        let conn = setup_db();
        run(&conn, "root", "ticket-to-pr", "running", None);
        run(&conn, "child", "iterate-pr", "waiting", Some("root"));
        gate(&conn, "stop", "child", "human_approval", "waiting");
        for id in ["root", "child"] {
            let got = person_request_for_run(&conn, id).unwrap().unwrap();
            assert_eq!(got.kind, PersonRequestKind::ReviewStopped);
            assert_eq!(got.subject, run_subject("root"));
            assert_eq!(got.asker, Some(run_subject("child")));
        }
    }

    #[test]
    fn a_queued_runs_request_belongs_to_its_queue_item() {
        let conn = setup_db();
        run(&conn, "queued", "ticket-to-pr", "waiting", None);
        run(
            &conn,
            "queued-child",
            "iterate-pr",
            "waiting",
            Some("queued"),
        );
        gate(&conn, "stop", "queued-child", "human_approval", "waiting");
        let item1 = queue_item(&conn, "item1", "gated", Some("queued"), None);
        for id in ["queued", "queued-child"] {
            let got = person_request_for_run(&conn, id).unwrap().unwrap();
            assert_eq!(got.subject, Subject::QueueItem { id: item1.clone() });
            assert_eq!(got.asker, Some(run_subject("queued-child")));
        }

        // A merging item's merge run.
        run(&conn, "merge", "verify-and-merge", "waiting", None);
        gate(&conn, "m-gate", "merge", "human_review", "waiting");
        let item2 = queue_item(&conn, "item2", "merging", Some("old-run"), Some("merge"));
        let got = person_request_for_run(&conn, "merge").unwrap().unwrap();
        assert_eq!(got.subject, Subject::QueueItem { id: item2.clone() });
        assert_eq!(got.asker, Some(run_subject("merge")));

        // Once the item is finished, the run's gate is the run's own.
        let state = crate::queue::QueueState::Merged;
        crate::queue::set_state(&conn, &item2, state, None).unwrap();
        let got = person_request_for_run(&conn, "merge").unwrap().unwrap();
        assert_eq!(got.subject, run_subject("merge"));
        assert_eq!(got.asker, None);
    }

    #[test]
    fn without_a_gate_a_pending_question_in_the_tree_is_the_request() {
        let conn = setup_db();
        run(&conn, "root", "ticket-to-pr", "running", None);
        insert_test_agent_run(&conn, "a1", "w1");
        insert_test_wf_step(
            &conn,
            "s1",
            "root",
            "plan",
            "actor",
            "running",
            0,
            "2026-12-16T10:00:00Z",
            Some("a1"),
            None,
        );
        AgentManager::new(&conn)
            .request_feedback("a1", "Which base?", None)
            .unwrap();
        let got = person_request_for_run(&conn, "root").unwrap().unwrap();
        assert_eq!(got.kind, PersonRequestKind::Question);
        assert_eq!(got.subject, run_subject("root"));
        assert_eq!(got.asker, Some(Subject::AgentRun { id: "a1".into() }));
    }

    #[test]
    fn nobody_asked_gives_none() {
        let conn = setup_db();
        run(&conn, "live", "ticket-to-pr", "running", None);
        gate(&conn, "ci", "live", "pr_checks", "waiting");
        assert_eq!(person_request_for_run(&conn, "live").unwrap(), None);
        run(&conn, "ended", "ticket-to-pr", "completed", None);
        gate(&conn, "plan", "ended", "human_review", "waiting");
        assert_eq!(person_request_for_run(&conn, "ended").unwrap(), None);
        assert_eq!(person_request_for_run(&conn, "missing").unwrap(), None);
    }
}
