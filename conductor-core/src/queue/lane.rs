//! The merge lane: which `merging` item may move its PR now (#3855).
//!
//! One merge runs at a time, machine-wide, so each sees the base the previous one left. A merge
//! whose run waits for a person at a gate gives the lane up, and other merges pass it. After
//! the answer it needs the lane again and is *held* until no other merge uses it.
//!
//! Nothing stores any of this. The item stays `merging`, and [`Lanes`] reads the rest from its
//! run. A merge starts through [`claim_merge`] and continues through [`super::slots::gate_hold`];
//! an answer is written in an immediate transaction, like the claim, so the two can't both win.
//!
//! Only a run whose workflow brings a moved base in after the gate gives the lane up
//! ([`BASE_SYNC_STEP`]). An older one would merge on a base it never saw.

use rusqlite::{named_params, Connection, OptionalExtension};

use super::runner::UNRECORDED_RUN_GRACE_SECS;
use super::slots::{held_answer, WaitingForSlot};
use super::{list_items, set_merge_run, set_state, QueueItem, QueueState};
use crate::db::immediate;
use crate::error::Result;
use crate::usage::parse_time;
use crate::workflow::helpers::{person_gate_sql, takes_answer_sql};
use crate::workflow::manager::takeover::{
    claimed_by_takeover, failed_by_dead_engine, unfinished_sql, DEAD_PARENT_MSG,
};
use crate::workflow::{classify_run, RunClass, RUN_TREE_CTE};

/// The step of `verify-and-merge` that merges a moved base into the branch after a gate.
pub(crate) const BASE_SYNC_STEP: &str = "sync-base";

/// Where a `merging` item stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lane {
    /// Its run waits for a person. Other merges, and ready items of its base, pass it.
    AtGate,
    /// A person answered, and the run hasn't acted on it yet: it continues at its turn.
    Held(WaitingForSlot),
    /// It uses the lane: its run is running, is about to start, or will be resumed.
    Active,
    /// Its run is over, and the runner hasn't moved the item yet.
    Finished,
}

/// The `merging` items, in queue order, with where each stands.
#[derive(Debug, Default)]
pub(crate) struct Lanes(Vec<(QueueItem, Lane)>);

impl Lanes {
    /// `no_runner`: no queue runner is live. A merge with no recorded run then stops counting
    /// after a moment, because nobody is about to record one.
    pub(crate) fn read(conn: &Connection, items: &[QueueItem], no_runner: bool) -> Result<Self> {
        items
            .iter()
            .filter(|i| i.state == QueueState::Merging)
            .map(|i| Ok((i.clone(), lane_of(conn, i, no_runner)?)))
            .collect::<Result<_>>()
            .map(Lanes)
    }

    pub(crate) fn get(&self, item_id: &str) -> Option<&Lane> {
        self.0
            .iter()
            .find(|(i, _)| i.id == item_id)
            .map(|(_, lane)| lane)
    }

    /// Does this item's run wait for a person?
    pub(crate) fn is_at_gate(&self, item_id: &str) -> bool {
        self.get(item_id) == Some(&Lane::AtGate)
    }

    pub(crate) fn is_held(&self, item_id: &str) -> bool {
        matches!(self.get(item_id), Some(Lane::Held(_)))
    }

    /// The merge that `item_id` has to let go first, or `None` when it may use the lane. That
    /// is one that uses it now, else an answered one: the first answered goes first (then queue
    /// order), and a merge that isn't answered, such as a new one, goes after all of them.
    pub(crate) fn blocker(&self, item_id: &str) -> Option<&QueueItem> {
        let others = || self.0.iter().filter(|(i, _)| i.id != item_id);
        if let Some((active, _)) = others().find(|(_, lane)| *lane == Lane::Active) {
            return Some(active);
        }
        // `min_by_key` keeps the first of equal times, which is queue order.
        let (first, _) = self
            .0
            .iter()
            .filter_map(|(item, lane)| match lane {
                Lane::Held(answer) => Some((item, parse_time(&answer.answered_at))),
                _ => None,
            })
            .min_by_key(|(_, answered_at)| *answered_at)?;
        (first.id != item_id).then_some(first)
    }
}

/// The merge that holds `item_id`, a `merging` item whose gate was answered ([`Lane::Held`]),
/// with that answer: the one it lets go first ([`Lanes::blocker`]). `None` when it isn't held
/// or may use the lane. The item's `waiting_for_merge` and its run's wait (#3929) both ask this,
/// so they agree.
pub(crate) fn held_merge<'a>(
    lanes: &'a Lanes,
    item_id: &str,
) -> Option<(&'a WaitingForSlot, &'a QueueItem)> {
    match lanes.get(item_id) {
        Some(Lane::Held(answer)) => lanes.blocker(item_id).map(|ahead| (answer, ahead)),
        _ => None,
    }
}

fn lane_of(conn: &Connection, item: &QueueItem, no_runner: bool) -> Result<Lane> {
    let Some(run_id) = item.merge_run_id.as_deref() else {
        let fresh = parse_time(&item.updated_at)
            .is_some_and(|t| (chrono::Utc::now() - t).num_seconds() < UNRECORDED_RUN_GRACE_SECS);
        return Ok(if no_runner && !fresh {
            Lane::Finished
        } else {
            Lane::Active
        });
    };
    match classify_run(conn, run_id)? {
        RunClass::Live { .. } => {}
        // Its engine died: the run comes back, where it was.
        RunClass::Failed { .. } if failed_by_dead_engine(conn, run_id)? => {}
        RunClass::Failed {
            pending_resume: true,
            ..
        } => return Ok(Lane::Active),
        _ => return Ok(Lane::Finished),
    }
    // A claimed run had its turn when it was claimed, and is about to run.
    if claimed_by_takeover(conn, run_id)? || !can_yield(conn, run_id)? {
        return Ok(Lane::Active);
    }
    if let Some(answer) = held_answer(conn, run_id)? {
        return Ok(Lane::Held(answer));
    }
    Ok(if at_human_gate(conn, run_id)? {
        Lane::AtGate
    } else {
        Lane::Active
    })
}

/// Can the run handle a base that moved while it waited? Read from the workflow it started with.
fn can_yield(conn: &Connection, run_id: &str) -> Result<bool> {
    let snapshot: Option<Option<String>> = conn
        .query_row(
            "SELECT definition_snapshot FROM workflow_runs WHERE id = :id",
            named_params! { ":id": run_id },
            |r| r.get(0),
        )
        .optional()?;
    Ok(snapshot
        .flatten()
        .is_some_and(|s| s.contains(&format!("\"{BASE_SYNC_STEP}\""))))
}

/// Is a gate that a person decides open in `run_id`'s tree: a person gate that can still take
/// an answer, `running` or `waiting`? The other gate types are decided by a resolver inside
/// the engine, which doesn't ask for the lane before it goes on.
fn at_human_gate(conn: &Connection, run_id: &str) -> Result<bool> {
    let open: i64 = conn.query_row(
        &format!(
            "{RUN_TREE_CTE} SELECT COUNT(*) FROM workflow_run_steps s \
             JOIN workflow_runs r ON r.id = s.workflow_run_id \
             WHERE r.id IN (SELECT id FROM tree) AND {unfinished} \
               AND {open} AND {person}",
            unfinished = unfinished_sql(),
            open = takes_answer_sql("s"),
            person = person_gate_sql("s"),
        ),
        named_params! { ":root": run_id, ":dead_parent": DEAD_PARENT_MSG },
        |r| r.get(0),
    )?;
    Ok(open > 0)
}

/// Mark an `approved` item `merging` if the lane is free. False when it isn't, or the item
/// moved on: a person can answer another merge's gate while this one is being admitted, or
/// hold its merge after another item (`queue hold`, #3933), which this transaction re-reads.
pub(super) fn claim_merge(conn: &Connection, item_id: &str) -> Result<bool> {
    let tx = immediate(conn)?;
    let items = list_items(&tx)?;
    let approved = items.iter().any(|i| {
        i.id == item_id
            && i.state == QueueState::Approved
            && super::hold::may_finish(i.hold.is_some(), i.hold_ended.is_some())
    });
    if !approved || Lanes::read(&tx, &items, false)?.blocker(item_id).is_some() {
        return Ok(false);
    }
    set_merge_run(&tx, item_id, None)?;
    set_state(&tx, item_id, QueueState::Merging, None)?;
    tx.commit()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{
        create_test_conn, insert_test_repo, insert_test_worktree, seed_workflow_run_on_worktree,
    };
    use crate::workflow::WorkflowRunStatus;

    /// A merge gives the lane up only when its stored definition has this step, so a rename in
    /// the template would quietly turn that off.
    #[test]
    fn a_run_of_the_template_can_yield() {
        let template = crate::workflow_template::get_embedded_template("verify-and-merge").unwrap();
        let def = crate::workflow::parse_workflow_str(&template.body, "<test>").unwrap();
        let snapshot = serde_json::to_string(&def).unwrap();

        let conn = create_test_conn();
        insert_test_repo(&conn, "r1", "alpha", "/tmp/lane-test");
        insert_test_worktree(&conn, "w1", "r1", "feat-1", "/tmp/lane-test/w1");
        let run = seed_workflow_run_on_worktree(
            &conn,
            "w1",
            "verify-and-merge",
            WorkflowRunStatus::Running,
            None,
            None,
        );
        assert!(!can_yield(&conn, &run).unwrap());
        conn.execute(
            "UPDATE workflow_runs SET definition_snapshot = ?2 WHERE id = ?1",
            [&run, &snapshot],
        )
        .unwrap();
        assert!(can_yield(&conn, &run).unwrap());
    }

    /// `at_human_gate` uses the shared "can still take an answer" and person-gate predicates
    /// (#3925): a waiting or running person gate counts, anywhere in the tree.
    #[test]
    fn at_human_gate_counts_open_person_gates_only() {
        let check = |gate_type: &str, status: &str, approved: bool, in_child: bool| {
            let conn = create_test_conn();
            insert_test_repo(&conn, "r1", "alpha", "/tmp/lane-test");
            insert_test_worktree(&conn, "w1", "r1", "feat-1", "/tmp/lane-test/w1");
            let run = seed_workflow_run_on_worktree(
                &conn,
                "w1",
                "verify-and-merge",
                WorkflowRunStatus::Waiting,
                None,
                None,
            );
            let owner = if in_child {
                seed_workflow_run_on_worktree(
                    &conn,
                    "w1",
                    "child",
                    WorkflowRunStatus::Waiting,
                    Some(&run),
                    None,
                )
            } else {
                run.clone()
            };
            conn.execute(
                "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
                 position, started_at, iteration, gate_type, gate_approved_at) \
                 VALUES ('g1', ?1, 'gate', 'gate', ?2, 0, '2026-12-16T10:00:00Z', 0, ?3, \
                 CASE WHEN ?4 THEN '2026-12-16T11:00:00Z' END)",
                rusqlite::params![owner, status, gate_type, approved],
            )
            .unwrap();
            at_human_gate(&conn, &run).unwrap()
        };
        assert!(check("human_approval", "waiting", false, false));
        assert!(check("human_approval", "running", false, false));
        assert!(check("human_review", "waiting", false, true));
        assert!(!check("human_approval", "waiting", true, false));
        assert!(!check("human_approval", "completed", false, false));
        assert!(!check("pr_checks", "waiting", false, false));
    }

    /// The runner passes these inputs by name, and `ask_sign_off` only when it is declared, so a
    /// rename in the template would quietly bring back the sign-off outside the gate.
    #[test]
    fn the_template_declares_the_sign_off_inputs() {
        let template = crate::workflow_template::get_embedded_template("verify-and-merge").unwrap();
        let def = crate::workflow::parse_workflow_str(&template.body, "<test>").unwrap();
        for name in ["sign_off", super::super::runner::ASK_SIGN_OFF_INPUT] {
            assert!(def.inputs.iter().any(|i| i.name == name), "{name}");
        }
    }
}
