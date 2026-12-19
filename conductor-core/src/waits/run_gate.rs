//! [`GateSource`]: the gates on workflow runs that wait for a person (#3925).
//!
//! A gate that waits for a person is the shared predicate `waits_for_person_sql`: a person
//! gate (`human_approval`, `human_review`), `waiting`, not answered, in a run that hasn't ended.
//! A run's gate counts once: a gate in the tree of a live queue item's run (its
//! `workflow_run_id` or `merge_run_id`) belongs to the queue item, whose own source reports it
//! (#3924), so this source skips it.

use std::sync::LazyLock;

use rusqlite::{named_params, Connection, OptionalExtension};

use crate::error::Result;
use crate::queue::QueueState;
use crate::workflow::{person_gates_outside, WorkflowRunStep, ANCESTORS_CTE};

use super::gate_kind::person_kind_of_gate;
use super::source::WaitSource;
use super::types::{ActionKind, PersonRequest, RequestAction, Subject, Wait};

/// Every gate on a run outside the queue that waits for a person, as a person request whose
/// subject is the root run of the gate's tree.
pub struct GateSource;

impl WaitSource for GateSource {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        let mut out = Vec::new();
        for (step, workflow_name) in person_gates_outside(conn, &LIVE_QUEUE_RUNS_SQL)? {
            let subject = Subject::Run {
                id: root_run_id(conn, &step.workflow_run_id)?,
            };
            if let Some(request) = gate_request(conn, &step, &workflow_name, subject.clone())? {
                out.push((subject, Wait::Person(request)));
            }
        }
        Ok(out)
    }
}

/// SQL list of the queue states of a finished item. Interpolate inside `IN ( … )`.
static FINISHED_QUEUE_STATES_SQL: LazyLock<String> = LazyLock::new(|| {
    QueueState::ALL
        .iter()
        .filter(|s| s.is_finished())
        .map(|s| format!("'{}'", s.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
});

/// The condition that a `queue_items` row (aliased `alias`) is live: not finished. The one
/// definition of a live queue item; [`LIVE_QUEUE_RUNS_SQL`] and the run-to-item lookup both use it.
pub(crate) fn live_queue_item_sql(alias: &str) -> String {
    format!(
        "{alias}.state NOT IN ({})",
        FINISHED_QUEUE_STATES_SQL.as_str()
    )
}

/// A `SELECT` of the runs of live (not finished) queue items: each item's ticket run and its
/// merge run.
pub(super) static LIVE_QUEUE_RUNS_SQL: LazyLock<String> = LazyLock::new(|| {
    let live = live_queue_item_sql("q");
    format!(
        "SELECT q.workflow_run_id FROM queue_items q \
           WHERE q.workflow_run_id IS NOT NULL AND {live} \
         UNION \
         SELECT q.merge_run_id FROM queue_items q \
           WHERE q.merge_run_id IS NOT NULL AND {live}"
    )
});

/// The root of `run_id`'s tree: the run reached by following `parent_workflow_run_id` up. A run
/// that isn't found is its own root.
pub(super) fn root_run_id(conn: &Connection, run_id: &str) -> Result<String> {
    let root: Option<String> = conn
        .query_row(
            &format!("{ANCESTORS_CTE} SELECT id FROM up ORDER BY depth DESC LIMIT 1"),
            named_params! { ":id": run_id },
            |r| r.get(0),
        )
        .optional()?;
    Ok(root.unwrap_or_else(|| run_id.to_string()))
}

/// The person request for the gate `step`, in a run of `workflow_name`, asked of `subject`.
/// The gate's own run is the `asker` when it isn't the subject. `None` for a gate that waits
/// on a resource. A classification that fails is logged and gives
/// [`super::PersonRequestKind::Gate`], so one broken gate can't fail the source.
pub(super) fn gate_request(
    conn: &Connection,
    step: &WorkflowRunStep,
    workflow_name: &str,
    subject: Subject,
) -> Result<Option<PersonRequest>> {
    // A person gate is never a resource wait; skip one rather than report it wrongly.
    let Some(kind) = person_kind_of_gate(conn, step, workflow_name) else {
        return Ok(None);
    };
    let asker = match &subject {
        Subject::Run { id } if *id == step.workflow_run_id => None,
        _ => Some(Subject::Run {
            id: step.workflow_run_id.clone(),
        }),
    };
    let since = match &step.started_at {
        Some(at) => at.clone(),
        None => run_started_at(conn, &step.workflow_run_id)?.unwrap_or_default(),
    };
    Ok(Some(PersonRequest::new(
        kind,
        subject,
        asker,
        since,
        gate_actions(&step.workflow_run_id, &step.id),
        None,
    )))
}

fn run_started_at(conn: &Connection, run_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT started_at FROM workflow_runs WHERE id = :id",
            named_params! { ":id": run_id },
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

/// The answers to the gate `step_id` of run `run_id`: approve or reject.
pub(crate) fn gate_actions(run_id: &str, step_id: &str) -> Vec<RequestAction> {
    vec![
        RequestAction {
            action: ActionKind::Approve,
            does: format!(
                "Approves the gate, and the run goes on: \
                 `conductor workflow gate-approve {run_id} --step-id {step_id}`."
            ),
        },
        RequestAction {
            action: ActionKind::Reject,
            does: format!(
                "Rejects the gate, which fails the run unless the gate goes on after a \
                 rejection: `conductor workflow gate-reject {run_id} --step-id {step_id}`."
            ),
        },
    ]
}

#[cfg(test)]
pub(crate) mod test_support {
    use rusqlite::Connection;

    use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step};
    use crate::waits::PersonRequestKind;

    /// One of each kind. The match has no catch-all, so a new kind fails to compile here
    /// until it is added to the list.
    pub fn every_kind() -> Vec<PersonRequestKind> {
        use PersonRequestKind::*;
        let kinds = vec![
            PlanDecisions,
            ReviewStopped,
            ReviewPushback,
            Release,
            MergeSignOff { criteria_count: 0 },
            MergeSignOff { criteria_count: 2 },
            MergeCheck { criteria_count: 1 },
            MergeConfirm,
            Gate,
            NotReady,
            Failed,
            AlreadyFixed,
            Question,
        ];
        for kind in &kinds {
            match kind {
                PlanDecisions
                | ReviewStopped
                | ReviewPushback
                | Release
                | MergeSignOff { .. }
                | MergeCheck { .. }
                | MergeConfirm
                | Gate
                | NotReady
                | Failed
                | AlreadyFixed
                | Question => {}
            }
        }
        kinds
    }

    /// A `workflow_runs` row of `workflow` with `status`, under `parent` when given.
    pub fn run(conn: &Connection, id: &str, workflow: &str, status: &str, parent: Option<&str>) {
        insert_test_wf_run(conn, id, workflow, status, None);
        conn.execute(
            "UPDATE workflow_runs SET parent_workflow_run_id = ?2 WHERE id = ?1",
            rusqlite::params![id, parent],
        )
        .unwrap();
    }

    /// A gate step `id` of `gate_type` in `run_id`, at position 2, with `status`.
    pub fn gate(conn: &Connection, id: &str, run_id: &str, gate_type: &str, status: &str) {
        insert_test_wf_step(
            conn,
            id,
            run_id,
            gate_type,
            "gate",
            status,
            2,
            "2026-12-16T10:00:00Z",
            None,
            None,
        );
        conn.execute(
            "UPDATE workflow_run_steps SET gate_type = ?2 WHERE id = ?1",
            [id, gate_type],
        )
        .unwrap();
    }

    /// A completed `show-plan-decisions` step before the gates of `run_id`.
    pub fn plan_step(conn: &Connection, run_id: &str) {
        insert_test_wf_step(
            conn,
            &format!("{run_id}-show-plan"),
            run_id,
            "show-plan-decisions",
            "script",
            "completed",
            1,
            "2026-12-16T09:59:00Z",
            None,
            None,
        );
    }

    /// A queue item in `state` whose ticket run is `run_id` and merge run `merge_run_id`.
    pub fn queue_item(
        conn: &Connection,
        id: &str,
        state: &str,
        run_id: Option<&str>,
        merge_run_id: Option<&str>,
    ) {
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        conn.execute(
            "INSERT INTO queue_items (id, repo_id, ticket_id, base_branch, position, state, \
             workflow_run_id, merge_run_id, created_at, updated_at) \
             VALUES (?1, 'r1', ?1, 'main', 0, ?2, ?3, ?4, '2026-12-16T09:00:00Z', \
             '2026-12-16T09:00:00Z')",
            rusqlite::params![id, state, run_id, merge_run_id],
        )
        .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{gate, plan_step, queue_item, run};
    use super::*;
    use crate::test_helpers::create_test_conn;
    use crate::waits::PersonRequestKind;

    fn requests(conn: &Connection) -> Vec<PersonRequest> {
        GateSource
            .waits(conn)
            .unwrap()
            .into_iter()
            .map(|(subject, wait)| match wait {
                Wait::Person(r) => {
                    assert_eq!(r.subject, subject);
                    r
                }
                Wait::Resource(w) => panic!("a gate source gave a resource wait: {w:?}"),
            })
            .collect()
    }

    fn subject(id: &str) -> Subject {
        Subject::Run { id: id.into() }
    }

    #[test]
    fn a_plan_gate_on_a_hand_started_ticket_to_pr_is_plan_decisions() {
        let conn = create_test_conn();
        run(&conn, "t2p", "ticket-to-pr", "waiting", None);
        plan_step(&conn, "t2p");
        gate(&conn, "plan", "t2p", "human_review", "waiting");
        let got = requests(&conn);
        assert_eq!(got.len(), 1);
        let r = &got[0];
        assert_eq!(r.kind, PersonRequestKind::PlanDecisions);
        assert_eq!(r.asks, PersonRequestKind::PlanDecisions.asks());
        assert_eq!(r.subject, subject("t2p"));
        assert_eq!(r.asker, None);
        assert_eq!(r.since, "2026-12-16T10:00:00Z");
        assert_eq!(r.claim, None);
        let actions: Vec<_> = r.actions.iter().map(|a| a.action.clone()).collect();
        assert_eq!(actions, [ActionKind::Approve, ActionKind::Reject]);
        assert!(r.actions[0]
            .does
            .contains("conductor workflow gate-approve t2p --step-id plan"));
    }

    #[test]
    fn a_gate_in_a_child_run_is_the_root_runs_request() {
        let conn = create_test_conn();
        run(&conn, "root", "ticket-to-pr", "running", None);
        run(&conn, "child", "iterate-pr", "waiting", Some("root"));
        gate(&conn, "stop", "child", "human_approval", "waiting");
        let got = requests(&conn);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].kind, PersonRequestKind::ReviewStopped);
        assert_eq!(got[0].subject, subject("root"));
        assert_eq!(got[0].asker, Some(subject("child")));
    }

    /// runkon 0.16+ shows a child's wait on its ancestors: the parent is `waiting` too, with
    /// the child's `WaitingOn` (#3982). The gate is still one person request, and one waiting
    /// gate of the run tree, because both come from gate rows, not from the runs' waits.
    #[test]
    fn a_childs_wait_inherited_by_its_parent_is_one_request() {
        let conn = create_test_conn();
        run(&conn, "root", "ticket-to-pr", "waiting", None);
        run(&conn, "child", "iterate-pr", "waiting", Some("root"));
        gate(&conn, "stop", "child", "human_approval", "waiting");
        let wait = crate::workflow::WaitingOn::Person(crate::workflow::GateWait {
            run_id: "child".into(),
            step_id: None,
            gate_name: "human_approval".into(),
            kind: crate::workflow::GateKind::HumanApproval,
            prompt: None,
            options: vec![],
            approvals_needed: None,
            since: "2026-12-16T10:00:00Z".into(),
        });
        for id in ["root", "child"] {
            crate::workflow::set_waiting_on(&conn, id, &wait).unwrap();
        }

        let got = requests(&conn);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].subject, subject("root"));
        assert_eq!(got[0].asker, Some(subject("child")));

        let gates = crate::workflow::waiting_gates_in_tree(&conn, "root").unwrap();
        assert_eq!(gates.len(), 1, "{gates:?}");
        assert_eq!(gates[0].step_id, "stop");

        let root = crate::workflow::get_workflow_run(&conn, "root")
            .unwrap()
            .unwrap();
        assert_eq!(root.waiting_on.as_ref().map(|w| w.run_id()), Some("child"));
        assert!(matches!(
            crate::queue::run_wait_for(&conn, &root),
            Some(Wait::Person(_))
        ));
    }

    #[test]
    fn a_live_queue_items_gates_are_left_to_the_queue_item() {
        let conn = create_test_conn();
        // A gated ticket run, with a gate in a child run too.
        run(&conn, "queued", "ticket-to-pr", "waiting", None);
        gate(&conn, "q-plan", "queued", "human_review", "waiting");
        run(
            &conn,
            "queued-child",
            "iterate-pr",
            "waiting",
            Some("queued"),
        );
        gate(&conn, "q-stop", "queued-child", "human_approval", "waiting");
        queue_item(&conn, "item1", "gated", Some("queued"), None);
        // A merging item's merge run.
        run(&conn, "merge", "verify-and-merge", "waiting", None);
        gate(&conn, "m-gate", "merge", "human_review", "waiting");
        queue_item(&conn, "item2", "merging", Some("old-run"), Some("merge"));
        assert!(requests(&conn).is_empty());

        // A finished item's run isn't the queue's any more.
        for (i, state) in ["merged", "cancelled", "closed"].iter().enumerate() {
            let run_id = format!("done-{i}");
            run(&conn, &run_id, "ticket-to-pr", "waiting", None);
            gate(
                &conn,
                &format!("{run_id}-gate"),
                &run_id,
                "human_review",
                "waiting",
            );
            queue_item(&conn, &format!("done-item-{i}"), state, Some(&run_id), None);
        }
        let mut subjects: Vec<String> = requests(&conn)
            .into_iter()
            .map(|r| match r.subject {
                Subject::Run { id } => id,
                other => panic!("not a run: {other:?}"),
            })
            .collect();
        subjects.sort();
        assert_eq!(subjects, ["done-0", "done-1", "done-2"]);
    }

    #[test]
    fn answered_resource_and_ended_gates_make_no_request() {
        let conn = create_test_conn();
        run(&conn, "live", "ticket-to-pr", "running", None);
        gate(&conn, "answered", "live", "human_review", "waiting");
        conn.execute(
            "UPDATE workflow_run_steps SET gate_approved_at = '2026-12-16T11:00:00Z' \
             WHERE id = 'answered'",
            [],
        )
        .unwrap();
        gate(&conn, "ci", "live", "pr_checks", "waiting");
        gate(&conn, "pr", "live", "pr_approval", "waiting");
        gate(&conn, "opening", "live", "human_review", "running");
        for status in ["completed", "failed", "cancelled", "stopped"] {
            let id = format!("ended-{status}");
            run(&conn, &id, "ticket-to-pr", status, None);
            gate(&conn, &format!("{id}-gate"), &id, "human_review", "waiting");
        }
        assert!(requests(&conn).is_empty());
    }

    #[test]
    fn root_run_id_walks_up_the_tree() {
        let conn = create_test_conn();
        run(&conn, "a", "wf", "running", None);
        run(&conn, "b", "wf", "running", Some("a"));
        run(&conn, "c", "wf", "running", Some("b"));
        assert_eq!(root_run_id(&conn, "c").unwrap(), "a");
        assert_eq!(root_run_id(&conn, "a").unwrap(), "a");
        assert_eq!(root_run_id(&conn, "missing").unwrap(), "missing");
    }

    #[test]
    fn finished_queue_states_are_the_finished_ones() {
        assert_eq!(
            FINISHED_QUEUE_STATES_SQL.as_str(),
            "'merged', 'closed', 'cancelled'"
        );
    }
}
