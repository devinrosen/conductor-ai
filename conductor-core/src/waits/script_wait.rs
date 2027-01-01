//! [`ScriptWaitSource`]: the script steps outside the queue that wait for a person (#4616).
//!
//! A running script step whose `script_wait` is of the kind `person` asks a person to do
//! something only they can, such as allow access in a dialog on the machine. In the tree of a
//! live queue item's run it belongs to the item, whose own request reports it
//! ([`crate::queue::person_request`]), so this source skips it, as [`super::GateSource`] skips
//! the item's gates.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;

use crate::error::Result;
use crate::queue::list_live_items;
use crate::workflow::script_wait::person_script_waits;
use crate::workflow::{ConductorWorkflowRun, PersonScriptWait, WorkflowRunStatus};

use super::source::WaitSource;
use super::types::{PersonRequest, PersonRequestKind, Subject, Wait};

/// Every running script step outside the queue that waits for a person, as a
/// [`PersonRequestKind::ScriptWait`] request whose subject is the root run of the step's tree
/// and whose asker is the step's run.
pub struct ScriptWaitSource;

impl WaitSource for ScriptWaitSource {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        let live: Vec<String> = list_live_items(conn)?
            .into_iter()
            .flat_map(|item| [item.workflow_run_id, item.prepare_run_id, item.merge_run_id])
            .flatten()
            .collect();
        script_waits_outside(conn, &live)
    }
}

/// [`ScriptWaitSource`]'s waits, given the ticket, preparation and merge runs of the live queue
/// items, whose trees are the queue's: a wait in one of them is the item's. One query when no script waits; then one more for the runs of the waits
/// and their ancestors.
pub(crate) fn script_waits_outside(
    conn: &Connection,
    live_runs: &[String],
) -> Result<Vec<(Subject, Wait)>> {
    let waits = person_script_waits(conn)?;
    if waits.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<&str> = waits.iter().map(|w| w.run_id.as_str()).collect();
    let runs = crate::workflow::get_runs_with_ancestors(conn, &ids)?;
    let live: HashSet<&str> = live_runs.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for wait in &waits {
        // A step left `running` in a run that ended waits for nothing.
        if runs
            .get(&wait.run_id)
            .is_none_or(|run| run.status != WorkflowRunStatus::Running)
        {
            continue;
        }
        let chain = chain_of(&runs, &wait.run_id);
        // The queue item's own request reports a wait in its runs' trees.
        if chain.iter().any(|id| live.contains(id.as_str())) {
            continue;
        }
        let root = chain.last().cloned().unwrap_or_else(|| wait.run_id.clone());
        // A paused tree waits for the resume, and asks nobody (#3911).
        if runs
            .get(&root)
            .is_some_and(|run| crate::queue::paused_wait(run).is_some())
        {
            continue;
        }
        let subject = Subject::Run { id: root };
        out.push((
            subject.clone(),
            Wait::Person(script_wait_request(wait, subject)),
        ));
    }
    Ok(out)
}

/// `run_id` and its ancestors in `runs`, the run first and its root last, at most 64 parents.
fn chain_of(runs: &HashMap<String, ConductorWorkflowRun>, run_id: &str) -> Vec<String> {
    let mut chain = vec![run_id.to_string()];
    let mut at = run_id;
    for _ in 0..64 {
        match runs
            .get(at)
            .and_then(|run| run.parent_workflow_run_id.as_deref())
        {
            Some(parent) if runs.contains_key(parent) => {
                chain.push(parent.to_string());
                at = parent;
            }
            _ => break,
        }
    }
    chain
}

/// The request of the script wait `wait`, asked of `subject`: the script's message, with no
/// actions, since nothing in conductor answers it. The step's run asks.
pub(crate) fn script_wait_request(wait: &PersonScriptWait, subject: Subject) -> PersonRequest {
    PersonRequest::new(
        PersonRequestKind::ScriptWait,
        subject,
        Some(Subject::Run {
            id: wait.run_id.clone(),
        }),
        wait.since(),
        Vec::new(),
        None,
    )
    .with_asks(crate::workflow::script_wait_message(&wait.message))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_helpers::{
        create_test_conn_fk_off, insert_test_wf_run, insert_test_wf_step, place_test_wf_run,
    };

    const PERSON: &str = r#"{"kind":"person","message":"Allow access in the dialog on this Mac","since_at":"2026-12-31T18:02:11Z"}"#;

    /// Run `root` with the child run `child`, whose running script step `s` waits for a person.
    fn waiting_tree() -> Connection {
        let conn = create_test_conn_fk_off();
        insert_test_wf_run(&conn, "root", "ticket-to-pr", "running", None);
        insert_test_wf_run(&conn, "child", "verify", "running", None);
        place_test_wf_run(&conn, "child", Some("root"), "w1");
        let started = "2026-12-31T18:00:00Z";
        insert_test_wf_step(
            &conn, "s", "child", "verify", "script", "running", 0, started, None, None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET script_wait = ?1 WHERE id = 's'",
            [PERSON],
        )
        .unwrap();
        conn
    }

    #[test]
    fn a_run_outside_the_queue_asks_for_its_script_wait() {
        let conn = waiting_tree();
        let waits = script_waits_outside(&conn, &[]).unwrap();
        assert_eq!(waits.len(), 1, "{waits:?}");
        let (subject, Wait::Person(request)) = &waits[0] else {
            panic!("{waits:?}");
        };
        assert_eq!(*subject, Subject::Run { id: "root".into() });
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            json!({
                "kind": "script_wait",
                "asks": "Allow access in the dialog on this Mac",
                "who": "person",
                "subject": {"type": "run", "id": "root"},
                "asker": {"type": "run", "id": "child"},
                "since": "2026-12-31T18:02:11Z",
                "actions": [],
                "claim": null,
                "gate": null,
            })
        );
    }

    #[test]
    fn a_wait_in_a_queue_items_tree_is_the_items() {
        let conn = waiting_tree();
        assert!(script_waits_outside(&conn, &["root".into()])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn the_request_is_gone_once_the_script_clears_the_wait_or_the_step_ends() {
        let conn = waiting_tree();
        conn.execute(
            "UPDATE workflow_run_steps SET script_wait = NULL WHERE id = 's'",
            [],
        )
        .unwrap();
        assert!(script_waits_outside(&conn, &[]).unwrap().is_empty());

        let conn = waiting_tree();
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'completed' WHERE id = 's'",
            [],
        )
        .unwrap();
        assert!(script_waits_outside(&conn, &[]).unwrap().is_empty());

        // A step left running in a run that ended waits for nothing.
        let conn = waiting_tree();
        conn.execute(
            "UPDATE workflow_runs SET status = 'failed' WHERE id = 'child'",
            [],
        )
        .unwrap();
        assert!(script_waits_outside(&conn, &[]).unwrap().is_empty());
    }
}
