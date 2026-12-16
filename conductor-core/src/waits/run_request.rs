//! [`person_request_for_run`]: what a person is asked about a run, if anything (#3925).

use rusqlite::{named_params, Connection, OptionalExtension};

use crate::error::Result;
use crate::workflow::person_gates_in_tree;

use super::agent_question::pending_questions;
use super::run_gate::{gate_request, root_run_id, FINISHED_QUEUE_STATES_SQL};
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
    if let Some((item_id, item_run)) = live_queue_item_of(conn, run_id)? {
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
fn live_queue_item_of(conn: &Connection, run_id: &str) -> Result<Option<(String, String)>> {
    let sql = format!(
        "WITH RECURSIVE up(id, parent, depth) AS (
           SELECT id, parent_workflow_run_id, 0 FROM workflow_runs WHERE id = :id
           UNION ALL
           SELECT r.id, r.parent_workflow_run_id, u.depth + 1
           FROM workflow_runs r JOIN up u ON r.id = u.parent
           WHERE u.depth < 64
         )
         SELECT q.id, up.id FROM queue_items q
         JOIN up ON q.workflow_run_id = up.id OR q.merge_run_id = up.id
         WHERE q.state NOT IN ({finished})
         ORDER BY up.depth, q.position, q.id
         LIMIT 1",
        finished = FINISHED_QUEUE_STATES_SQL.as_str(),
    );
    Ok(conn
        .query_row(&sql, named_params! { ":id": run_id }, |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?)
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
        queue_item(&conn, "item1", "gated", Some("queued"), None);
        for id in ["queued", "queued-child"] {
            let got = person_request_for_run(&conn, id).unwrap().unwrap();
            assert_eq!(got.subject, Subject::QueueItem { id: "item1".into() });
            assert_eq!(got.asker, Some(run_subject("queued-child")));
        }

        // A merging item's merge run.
        run(&conn, "merge", "verify-and-merge", "waiting", None);
        gate(&conn, "m-gate", "merge", "human_review", "waiting");
        queue_item(&conn, "item2", "merging", Some("old-run"), Some("merge"));
        let got = person_request_for_run(&conn, "merge").unwrap().unwrap();
        assert_eq!(got.subject, Subject::QueueItem { id: "item2".into() });
        assert_eq!(got.asker, Some(run_subject("merge")));

        // Once the item is finished, the run's gate is the run's own.
        conn.execute(
            "UPDATE queue_items SET state = 'merged' WHERE id = 'item2'",
            [],
        )
        .unwrap();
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
