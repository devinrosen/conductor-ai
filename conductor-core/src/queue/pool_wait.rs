//! What the pools make the queue's runs wait for, read from the runs and the pools.
//!
//! A ticket run needs a place in the `agent` pool for each agent step, and a merge run one in
//! its `merge:{repo}/{base}` pool, which it gives back while a person is asked something. A run
//! that finds its pool full suspends: it is `waiting`, and its `waiting_on` names the pool. The
//! queue runner resumes it once it has a place. The item of such a run isn't told apart in
//! runkon-queue, so the readers ask here.

use runkon_pool::{Holder, PoolKey, PoolStatus};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::readiness::try_waiting_gate;
use super::{QueueItem, QueueState};
use crate::error::Result;
use crate::workflow::helpers::person_gate_sql;
use crate::workflow::{get_workflow_run, WaitingOn, WorkflowRunStatus};

/// The step of `verify-and-merge` that merges a moved base into the branch after a gate. A
/// workflow without it would merge on a base it never saw, so its runs keep their merge place
/// while they wait for a person.
pub(crate) const BASE_SYNC_STEP: &str = "sync-base";

/// A queue run that stopped until a place in its pool is free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingForSlot {
    /// The run that waits (a child's, maybe).
    pub run_id: String,
    /// The gate a person answered, when the run has done nothing since. Otherwise the step that
    /// waits for the place.
    pub step_name: String,
    /// When that gate was answered, or when the wait began.
    pub answered_at: String,
}

/// The place a suspended run waits for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PoolWait {
    /// The run in the tree that waits.
    pub(crate) run_id: String,
    pub(crate) pool: PoolKey,
    pub(crate) step: String,
    /// When the wait began.
    pub(crate) since: String,
}

/// What the run tree of `root_run_id` is suspended for, `None` when it isn't.
pub(crate) fn pool_wait(conn: &Connection, root_run_id: &str) -> Result<Option<PoolWait>> {
    let Some(run) = get_workflow_run(conn, root_run_id)? else {
        return Ok(None);
    };
    if run.status != WorkflowRunStatus::Waiting {
        return Ok(None);
    }
    Ok(match run.waiting_on.clone() {
        Some(WaitingOn::Resource {
            run_id,
            pool,
            step,
            since,
        }) => Some(PoolWait {
            run_id,
            pool,
            step,
            since,
        }),
        _ => None,
    })
}

/// Whether the run tree of `root_run_id` is suspended until a pool has a free place.
pub(crate) fn waits_for_place(conn: &Connection, root_run_id: &str) -> Result<bool> {
    Ok(pool_wait(conn, root_run_id)?.is_some())
}

/// [`WaitingForSlot`] of the ticket run `root_run_id`.
pub(crate) fn slot_wait(conn: &Connection, root_run_id: &str) -> Result<Option<WaitingForSlot>> {
    let Some(wait) = pool_wait(conn, root_run_id)? else {
        return Ok(None);
    };
    let (step_name, answered_at) =
        last_answer(conn, &wait)?.unwrap_or((wait.step.clone(), wait.since.clone()));
    Ok(Some(WaitingForSlot {
        run_id: wait.run_id,
        step_name,
        answered_at,
    }))
}

/// The step and time of the gate that a person answered last in the waiting run, when no other
/// step has started since.
fn last_answer(conn: &Connection, wait: &PoolWait) -> Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT s.step_name, s.ended_at FROM workflow_run_steps s \
                 WHERE s.workflow_run_id = :run AND {person} AND s.ended_at IS NOT NULL \
                   AND NOT EXISTS (SELECT 1 FROM workflow_run_steps n \
                     WHERE n.workflow_run_id = s.workflow_run_id AND n.id != s.id \
                       AND n.step_name != :step \
                       AND julianday(n.started_at) > julianday(s.ended_at)) \
                 ORDER BY julianday(s.ended_at) DESC, s.id DESC LIMIT 1",
                person = person_gate_sql("s"),
            ),
            named_params! { ":run": wait.run_id, ":step": wait.step },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Whether the `merging` `item`'s run waits for a person and gave its place up meanwhile. Other
/// merges, and ready items of its base, pass it then.
pub(crate) fn merge_at_gate(conn: &Connection, item: &QueueItem) -> Result<bool> {
    if item.state != QueueState::Merging {
        return Ok(false);
    }
    let Some(run_id) = item.merge_run_id.as_deref() else {
        return Ok(false);
    };
    Ok(try_waiting_gate(conn, item)?.is_some() && can_yield(conn, run_id)?)
}

/// Whether the run can handle a base that moved while it waited. Read from the workflow it
/// started with.
fn can_yield(conn: &Connection, run_id: &str) -> Result<bool> {
    let snapshot: Option<Option<String>> = conn
        .query_row(
            "SELECT definition_snapshot FROM workflow_runs WHERE id = :id",
            named_params! { ":id": run_id },
            |r| r.get(0),
        )
        .optional()?;
    Ok(snapshot.flatten().is_some_and(|s| names_base_sync(&s)))
}

/// Whether `def` brings a moved base into the branch after its gate, so that its runs can give
/// their merge place up while they wait for a person.
pub(crate) fn syncs_base(def: &runkon_flow::dsl::WorkflowDef) -> bool {
    serde_json::to_string(def).is_ok_and(|json| names_base_sync(&json))
}

/// Whether the definition in `json` has the step [`BASE_SYNC_STEP`].
fn names_base_sync(json: &str) -> bool {
    json.contains(&format!("\"{BASE_SYNC_STEP}\""))
}

/// The merge that `item` lets go first: the one with the place in `pool`, else the first in the
/// pool's line ahead of it. `None` when its turn has come.
pub(crate) fn merge_ahead_in_pool<'a>(
    items: &'a [QueueItem],
    pools: &[PoolStatus],
    pool: &PoolKey,
    item: &QueueItem,
) -> Option<&'a QueueItem> {
    let status = pools.iter().find(|s| s.pool == *pool)?;
    let of = |holder: &Holder| match holder {
        Holder::QueueItem { item_id, .. } => items.iter().find(|i| i.id == *item_id),
        Holder::Run { run_id, .. } => items
            .iter()
            .find(|i| i.merge_run_id.as_deref() == Some(run_id.as_str())),
    };
    status
        .places
        .iter()
        .filter_map(|place| of(&place.holder))
        .find(|other| other.id != item.id)
        .or_else(|| {
            status
                .waiters
                .iter()
                .filter_map(|waiter| of(&waiter.holder))
                .next()
                .filter(|first| first.id != item.id)
        })
}

/// The step that the suspended merge of `item` goes on with, and the merge it lets go first.
/// `None` when the item isn't merging, doesn't wait for its place, or is next.
pub(crate) fn held_merge<'a>(
    conn: &Connection,
    items: &'a [QueueItem],
    pools: &[PoolStatus],
    item: &QueueItem,
) -> Result<Option<(String, &'a QueueItem)>> {
    if item.state != QueueState::Merging {
        return Ok(None);
    }
    let Some(run_id) = item.merge_run_id.as_deref() else {
        return Ok(None);
    };
    let Some(wait) = pool_wait(conn, run_id)? else {
        return Ok(None);
    };
    let Some(ahead) = merge_ahead_in_pool(items, pools, &wait.pool, item) else {
        return Ok(None);
    };
    let step = match last_answer(conn, &wait)? {
        Some((step, _)) => step,
        None => wait.step,
    };
    Ok(Some((step, ahead)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{
        create_test_conn, insert_test_repo, insert_test_worktree, seed_workflow_run_on_worktree,
    };
    use crate::workflow::set_waiting_on;

    fn merge_run(conn: &Connection) -> String {
        insert_test_repo(conn, "r1", "alpha", "/tmp/pool-wait-test");
        insert_test_worktree(conn, "w1", "r1", "feat-1", "/tmp/pool-wait-test/w1");
        seed_workflow_run_on_worktree(
            conn,
            "w1",
            "verify-and-merge",
            WorkflowRunStatus::Running,
            None,
            None,
        )
    }

    /// A merge gives its place up only when its stored definition has this step, so a rename in
    /// the template would quietly turn that off.
    #[test]
    fn a_run_of_the_template_can_yield() {
        let template = crate::workflow_template::get_embedded_template("verify-and-merge").unwrap();
        let def = crate::workflow::parse_workflow_str(&template.body, "<test>").unwrap();
        let snapshot = serde_json::to_string(&def).unwrap();

        let conn = create_test_conn();
        let run = merge_run(&conn);
        assert!(!can_yield(&conn, &run).unwrap());
        conn.execute(
            "UPDATE workflow_runs SET definition_snapshot = ?2 WHERE id = ?1",
            [&run, &snapshot],
        )
        .unwrap();
        assert!(can_yield(&conn, &run).unwrap());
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

    fn suspend(conn: &Connection, run: &str, step: &str) {
        set_waiting_on(
            conn,
            run,
            &WaitingOn::Resource {
                run_id: run.to_string(),
                pool: PoolKey::new("agent"),
                step: step.to_string(),
                since: "2026-12-16T12:00:00Z".to_string(),
            },
        )
        .unwrap();
    }

    fn step(conn: &Connection, run: &str, name: &str, gate: Option<&str>, started: &str) {
        conn.execute(
            "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
             position, started_at, ended_at, iteration, gate_type) \
             VALUES (?1, ?2, ?3, ?4, 'completed', 0, ?5, ?5, 0, ?6)",
            rusqlite::params![
                format!("{run}-{name}"),
                run,
                name,
                if gate.is_some() { "gate" } else { "actor" },
                started,
                gate
            ],
        )
        .unwrap();
    }

    #[test]
    fn a_run_that_waits_for_a_place_after_an_answer_names_the_gate() {
        let conn = create_test_conn();
        let run = merge_run(&conn);
        step(&conn, &run, "plan", None, "2026-12-16T10:00:00Z");
        step(
            &conn,
            &run,
            "the-gate",
            Some("human_approval"),
            "2026-12-16T11:00:00Z",
        );
        assert_eq!(slot_wait(&conn, &run).unwrap(), None);

        suspend(&conn, &run, "implement");
        let wait = slot_wait(&conn, &run).unwrap().unwrap();
        assert_eq!(wait.run_id, run);
        assert_eq!(wait.step_name, "the-gate");
        assert_eq!(wait.answered_at, "2026-12-16T11:00:00Z");
    }

    #[test]
    fn a_run_that_went_on_after_the_answer_names_the_step_that_waits() {
        let conn = create_test_conn();
        let run = merge_run(&conn);
        step(
            &conn,
            &run,
            "the-gate",
            Some("human_approval"),
            "2026-12-16T11:00:00Z",
        );
        step(&conn, &run, "implement", None, "2026-12-16T11:30:00Z");
        suspend(&conn, &run, "review");
        let wait = slot_wait(&conn, &run).unwrap().unwrap();
        assert_eq!(wait.step_name, "review");
        assert_eq!(wait.answered_at, "2026-12-16T12:00:00Z");
    }
}
