//! [`GateSource`]: the gates on workflow runs that wait for a person (#3925).
//!
//! A gate that waits for a person is the shared predicate `waits_for_person_sql`: a person
//! gate (`human_approval`, `human_review`), `waiting`, not answered, in a run that hasn't ended.
//! A run's gate counts once: a gate in the tree of a live queue item's run (its
//! ticket run or its merge run) belongs to the queue item, whose own source reports it
//! (#3924), so this source skips it.

use std::collections::HashMap;

use rusqlite::Connection;

use crate::error::Result;
use crate::queue::live_run_ids;
use crate::workflow::manager::wait::preceding_step_outputs;
use crate::workflow::{person_gates_outside, WorkflowRunStep};

use super::gate_kind::{classify_with_preceding, GateWait};
use super::source::WaitSource;
use super::types::{ActionKind, PersonRequest, PersonRequestKind, RequestAction, Subject, Wait};

/// Every gate on a run outside the queue that waits for a person, as a person request whose
/// subject is the root run of the gate's tree.
pub struct GateSource;

impl WaitSource for GateSource {
    fn waits(&self, conn: &Connection) -> Result<Vec<(Subject, Wait)>> {
        gate_waits(conn, &live_run_ids(conn)?)
    }
}

/// [`GateSource`]'s waits, given the ticket and merge runs of the live queue items, whose trees
/// are the queue's. The roots, the runs and the outputs the gates' kinds read are read once for
/// all the gates.
pub(crate) fn gate_waits(conn: &Connection, live_runs: &[String]) -> Result<Vec<(Subject, Wait)>> {
    let gates = person_gates_outside(conn, live_runs)?;
    if gates.is_empty() {
        return Ok(Vec::new());
    }
    let gate_runs: Vec<&str> = gates
        .iter()
        .map(|(step, _)| step.workflow_run_id.as_str())
        .collect();
    // The gates' runs and their ancestors in one read; a run's root is the top of its parents.
    let runs = crate::workflow::get_runs_with_ancestors(conn, &gate_runs)?;
    let steps: Vec<&WorkflowRunStep> = gates.iter().map(|(step, _)| step).collect();
    let preceding = preceding_step_outputs(conn, &steps);
    let mut out = Vec::new();
    for (step, workflow_name) in &gates {
        let root = root_in(&runs, &step.workflow_run_id);
        // A paused tree's gate waits for the resume, not for a person (#3911): it can
        // still be answered, but nobody is asked to.
        if runs
            .get(&root)
            .is_some_and(|run| crate::queue::paused_wait(run).is_some())
        {
            continue;
        }
        let kind = match &preceding {
            Ok(outputs) => {
                let output = outputs.get(&step.id).cloned().unwrap_or_default();
                match classify_with_preceding(step, workflow_name, &output) {
                    GateWait::Person(kind) => Some(kind),
                    GateWait::Resource(_) => None,
                }
            }
            Err(e) => {
                tracing::warn!("classifying gate {} failed: {e}", step.id);
                Some(PersonRequestKind::Gate)
            }
        };
        let started = runs
            .get(&step.workflow_run_id)
            .map(|run| run.started_at.clone());
        let subject = Subject::Run { id: root };
        if let Some(request) = request_of_gate(step, kind, subject.clone(), started) {
            out.push((subject, Wait::Person(request)));
        }
    }
    Ok(out)
}

/// The root of `run_id`'s tree in `runs`, which hold its ancestors: the run reached by following
/// `parent_workflow_run_id` up, at most 64 parents. A run that isn't there is its own root.
fn root_in(runs: &HashMap<String, crate::workflow::ConductorWorkflowRun>, run_id: &str) -> String {
    let mut root = run_id;
    for _ in 0..64 {
        match runs
            .get(root)
            .and_then(|run| run.parent_workflow_run_id.as_deref())
        {
            Some(parent) if runs.contains_key(parent) => root = parent,
            _ => break,
        }
    }
    root.to_string()
}

/// The root of `run_id`'s tree: the run reached by following `parent_workflow_run_id` up. A run
/// that isn't found is its own root.
pub(crate) fn root_run_id(conn: &Connection, run_id: &str) -> Result<String> {
    Ok(roots_of(conn, &[run_id])?
        .remove(run_id)
        .unwrap_or_else(|| run_id.to_string()))
}

/// [`root_run_id`] of each of `run_ids`, in one query: run ID → its root. A run that isn't
/// found is absent, and is its own root. The one walk up a tree: the runs with their ancestors
/// are read by [`crate::workflow::get_runs_with_ancestors`] and followed by [`root_in`].
pub(crate) fn roots_of(conn: &Connection, run_ids: &[&str]) -> Result<HashMap<String, String>> {
    let runs = crate::workflow::get_runs_with_ancestors(conn, run_ids)?;
    Ok(run_ids
        .iter()
        .filter(|id| runs.contains_key(**id))
        .map(|id| (id.to_string(), root_in(&runs, id)))
        .collect())
}

/// [`roots_of`] for each of `run_ids`, by run ID, with a run that isn't found as its own root.
pub(crate) fn root_run_ids(
    conn: &Connection,
    run_ids: &[String],
) -> Result<HashMap<String, String>> {
    let ids: Vec<&str> = run_ids.iter().map(String::as_str).collect();
    let mut roots = roots_of(conn, &ids)?;
    for id in run_ids {
        roots.entry(id.clone()).or_insert_with(|| id.clone());
    }
    Ok(roots)
}

/// The person request for the gate `step`, in a run of `workflow_name`, asked of `subject`.
/// The gate's own run is the `asker` when it isn't the subject. `None` for a gate that waits
/// on a resource. A classification that fails is logged and gives
/// [`super::PersonRequestKind::Gate`], so one broken gate can't fail the source.
#[cfg(test)]
pub(super) fn gate_request(
    conn: &Connection,
    step: &WorkflowRunStep,
    workflow_name: &str,
    subject: Subject,
) -> Result<Option<PersonRequest>> {
    use super::gate_kind::person_kind_of_gate;
    // A person gate is never a resource wait; skip one rather than report it wrongly.
    let kind = person_kind_of_gate(conn, step, workflow_name);
    if kind.is_none() {
        return Ok(None);
    }
    let started = match &step.started_at {
        Some(_) => None,
        None => run_started_at(conn, &step.workflow_run_id)?,
    };
    Ok(request_of_gate(step, kind, subject, started))
}

/// The person request for the gate `step` of `kind` (`None`: it waits on a resource), asked of
/// `subject`, `run_started` the start of its run, for a step with no start of its own.
fn request_of_gate(
    step: &WorkflowRunStep,
    kind: Option<PersonRequestKind>,
    subject: Subject,
    run_started: Option<String>,
) -> Option<PersonRequest> {
    let kind = kind?;
    Some(gate_request_of(
        step,
        kind,
        subject,
        gate_since(step, run_started),
    ))
}

/// When the gate `step` started: its own start, else its run's, else empty.
fn gate_since(step: &WorkflowRunStep, run_started: Option<String>) -> String {
    match &step.started_at {
        Some(at) => at.clone(),
        None => run_started.unwrap_or_default(),
    }
}

/// [`gate_request`] of a gate whose kind and time are known: `since` is when the gate started,
/// else when its run did.
pub(super) fn gate_request_of(
    step: &WorkflowRunStep,
    kind: PersonRequestKind,
    subject: Subject,
    since: String,
) -> PersonRequest {
    let asker = match &subject {
        Subject::Run { id } if *id == step.workflow_run_id => None,
        _ => Some(Subject::Run {
            id: step.workflow_run_id.clone(),
        }),
    };
    let request = PersonRequest::new(
        kind,
        subject,
        asker,
        since,
        gate_actions(&step.workflow_run_id, &step.id),
        None,
    );
    request.with_gate(&step.workflow_run_id, &step.id)
}

/// The request for the waiting gate `gate`, read with [`crate::workflow::person_gates_in_trees`],
/// asked of `subject`, as [`gate_request`] gives it. `None` for a gate that waits on a resource.
pub(crate) fn tree_gate_request(
    gate: &crate::workflow::TreeGate,
    subject: Subject,
) -> Option<PersonRequest> {
    use super::gate_kind::{classify_with_preceding, GateWait};
    let GateWait::Person(kind) =
        classify_with_preceding(&gate.step, &gate.workflow_name, &gate.preceding)
    else {
        return None;
    };
    let since = gate_since(&gate.step, gate.run_started_at.clone());
    Some(gate_request_of(&gate.step, kind, subject, since))
}

#[cfg(test)]
fn run_started_at(conn: &Connection, run_id: &str) -> Result<Option<String>> {
    use rusqlite::{named_params, OptionalExtension};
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
            BranchSuitesFailed,
            ScriptWait,
            Permission,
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
                | Question
                | BranchSuitesFailed
                | ScriptWait
                | Permission => {}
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

    /// The gate step `id` of run `run_id` answered: the step completed, the run running again.
    pub fn answer_gate(conn: &Connection, id: &str, run_id: &str) {
        conn.execute(
            "UPDATE workflow_run_steps SET status = 'completed' WHERE id = ?1",
            [id],
        )
        .unwrap();
        conn.execute(
            "UPDATE workflow_runs SET status = 'running' WHERE id = ?1",
            [run_id],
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

    /// A queue item in `state` whose ticket run is `run_id` and merge run `merge_run_id`. Its ID
    /// is [`item_id`](crate::queue::item_id)`(label)`, and its ticket's number `label`.
    pub fn queue_item(
        conn: &Connection,
        label: &str,
        state: &str,
        run_id: Option<&str>,
        merge_run_id: Option<&str>,
    ) -> String {
        let id = crate::queue::insert_item(conn, "r1", label);
        crate::queue::edit_item(conn, &id, |item| {
            item.state = state.parse().unwrap();
            item.workflow_run_id = run_id.map(str::to_string);
            item.merge_run_id = merge_run_id.map(str::to_string);
        })
        .unwrap();
        id
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{gate, plan_step, queue_item, run};
    use super::*;
    use crate::test_helpers::create_test_conn;
    use crate::waits::{PersonRequestKind, RequestGate};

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
    fn a_gate_of_a_paused_tree_asks_no_person() {
        let conn = create_test_conn();
        run(&conn, "root", "ticket-to-pr", "waiting", None);
        run(&conn, "kid", "review", "waiting", Some("root"));
        gate(&conn, "g", "kid", "human_approval", "waiting");
        assert_eq!(requests(&conn).len(), 1, "asked before the pause");
        let paused = serde_json::json!({
            "type": "paused", "run_id": "kid", "by": "devin", "reason": null,
            "step": "human_approval", "since": "2026-12-24T10:00:00Z",
        })
        .to_string();
        conn.execute(
            "UPDATE workflow_runs SET blocked_on = ?1 WHERE id IN ('root', 'kid')",
            [paused],
        )
        .unwrap();
        assert_eq!(
            requests(&conn),
            [],
            "a paused tree isn't a person's to answer"
        );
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
        assert_eq!(
            got[0].gate,
            Some(RequestGate {
                run_id: "child".into(),
                step_id: "stop".into(),
            })
        );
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
        for (i, state) in ["merged", "closed"].iter().enumerate() {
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
        assert_eq!(subjects, ["done-0", "done-1"]);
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
    fn the_roots_of_several_runs_read_together_are_each_runs_root() {
        let conn = create_test_conn();
        run(&conn, "a", "wf", "running", None);
        run(&conn, "b", "wf", "running", Some("a"));
        run(&conn, "c", "wf", "running", Some("b"));
        run(&conn, "d", "wf", "running", Some("a"));
        run(&conn, "lone", "wf", "running", None);
        let ids: Vec<String> = ["c", "a", "missing", "d", "lone", "c"]
            .map(String::from)
            .to_vec();
        let roots = root_run_ids(&conn, &ids).unwrap();
        assert_eq!(roots.len(), 5, "{roots:?}");
        for id in &ids {
            assert_eq!(roots[id], root_run_id(&conn, id).unwrap(), "{id}");
        }
        assert_eq!(roots["c"], "a");
        assert_eq!(roots["d"], "a");
        assert_eq!(roots["missing"], "missing");
        assert!(root_run_ids(&conn, &[]).unwrap().is_empty());
    }
}
