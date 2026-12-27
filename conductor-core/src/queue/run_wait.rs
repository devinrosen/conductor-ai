//! What holds a run when nobody has to act (#3929): a free queue slot, another merge, or the
//! usage limit.
//!
//! The run's own `waiting_on` names only the pool it waits for a place in. What that means, and
//! which merge goes first, the queue knows: it is read with the same rules the queue item uses
//! ([`super::pool_wait`]), so a run and its item agree.
//!
//! [`RunWaits::wait`] is the one entry point for a run's wait. The web API and the MCP server
//! call it (or [`run_wait_for`] for one run) and assemble nothing themselves.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use runkon_ops::PoolView;
use rusqlite::{named_params, Connection};

use super::pool_wait::{held_merge, item_slot_wait, slot_wait};
use super::reads::QueueReads;
use super::{QueueItem, QueueState};
use crate::error::Result;
use crate::waits::{
    person_request_for_run, person_request_for_run_with, root_run_id, run_usage_limit, run_wait,
    ResourceWait, Wait,
};
use crate::workflow::{
    get_run_place, ConductorWorkflowRun, GateKind, WaitingOn, WorkflowRunStatus,
};

/// The live queue items, the pools, and the item each run in their trees belongs to.
#[derive(Debug, Default)]
struct QueueHolds {
    items: Vec<QueueItem>,
    pools: Vec<PoolView>,
    /// Run id to `(item id, the item's run it descends from)`, for every run in the tree of a
    /// live item's ticket run, `prepare-merge` run or merge run. The nearest such ancestor wins, then queue order,
    /// as in [`crate::waits::person_request_for_run`].
    owners: HashMap<String, (String, String)>,
}

impl QueueHolds {
    #[cfg(test)]
    fn read(conn: &Connection) -> Result<Self> {
        Self::read_with(conn, &QueueReads::now(conn))
    }

    /// The holds from the live items and the pools of `reads`. The trees of all the items' runs
    /// are read in one query.
    fn read_with(conn: &Connection, reads: &QueueReads<'_>) -> Result<Self> {
        let items = reads.items()?.to_vec();
        let pools = reads.views()?.to_vec();
        let mut roots: Vec<&str> = Vec::new();
        let mut seen = HashSet::new();
        for item in &items {
            let own = [
                &item.workflow_run_id,
                &item.prepare_run_id,
                &item.merge_run_id,
            ];
            for root in own.into_iter().flatten() {
                if seen.insert(root.as_str()) {
                    roots.push(root.as_str());
                }
            }
        }
        let trees = run_trees(conn, &roots)?;
        // The nearest ancestor wins, and on a tie the first item in queue order.
        let mut nearest: HashMap<String, (u32, String, String)> = HashMap::new();
        for item in &items {
            let own = [
                &item.workflow_run_id,
                &item.prepare_run_id,
                &item.merge_run_id,
            ];
            for root in own.into_iter().flatten() {
                for (run_id, depth) in trees.get(root).into_iter().flatten() {
                    if nearest.get(run_id).is_none_or(|(d, ..)| *depth < *d) {
                        nearest.insert(run_id.clone(), (*depth, item.id.clone(), root.clone()));
                    }
                }
            }
        }
        let owners = nearest
            .into_iter()
            .map(|(run_id, (_, item_id, root))| (run_id, (item_id, root)))
            .collect();
        Ok(Self {
            items,
            pools,
            owners,
        })
    }

    /// The slot or merge the queue holds `run_id` for.
    fn hold(&self, conn: &Connection, run_id: &str) -> Result<Option<ResourceWait>> {
        let Some((item_id, item_run)) = self.owners.get(run_id) else {
            return outside_hold(conn, run_id);
        };
        let Some(item) = self.items.iter().find(|i| i.id == *item_id) else {
            return Ok(None);
        };
        match item.state {
            QueueState::Running | QueueState::Gated | QueueState::Preparing
                if item.own_run_id() == Some(item_run.as_str()) =>
            {
                Ok(item_slot_wait(conn, item)?.as_ref().map(ResourceWait::from))
            }
            QueueState::Merging if item.merge_run_id.as_deref() == Some(item_run.as_str()) => {
                if let Some((_, ahead)) = held_merge(conn, &self.items, &self.pools, item)? {
                    return Ok(Some(ResourceWait::merge_of(ahead.label(), ahead.pr_number)));
                }
                Ok(item_slot_wait(conn, item)?.as_ref().map(ResourceWait::from))
            }
            _ => Ok(None),
        }
    }
}

/// The runs of the tree of each of `roots`, each with its depth under the root, in one query. A
/// root is in its own tree also when it has no row.
fn run_trees(conn: &Connection, roots: &[&str]) -> Result<HashMap<String, Vec<(String, u32)>>> {
    let mut trees: HashMap<String, Vec<(String, u32)>> = HashMap::new();
    if roots.is_empty() {
        return Ok(trees);
    }
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE down(root, run_id, depth) AS (
           SELECT j.value, j.value, 0 FROM json_each(:roots) j
           UNION ALL
           SELECT d.root, r.id, d.depth + 1
           FROM down d CROSS JOIN workflow_runs r ON r.parent_workflow_run_id = d.run_id
           WHERE d.depth < 64
         )
         SELECT root, run_id, depth FROM down",
    )?;
    let roots = serde_json::json!(roots).to_string();
    let rows = stmt.query_map(named_params! { ":roots": roots }, |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, u32>(2)?,
        ))
    })?;
    for row in rows {
        let (root, run_id, depth) = row?;
        trees.entry(root).or_default().push((run_id, depth));
    }
    Ok(trees)
}

/// The slot that a run started outside the queue waits for (#4086).
fn outside_hold(conn: &Connection, run_id: &str) -> Result<Option<ResourceWait>> {
    let Some(wait) = slot_wait(conn, run_id)? else {
        return Ok(None);
    };
    let place = get_run_place(conn, &root_run_id(conn, run_id)?)?;
    Ok(place.is_outside().then(|| ResourceWait::from(&wait)))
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
        self.holds
            .get_or_init(|| holds_or_empty(QueueHolds::read_with(conn, &QueueReads::now(conn))))
    }

    /// `run`'s one wait. A finished run can only wait for its usage limit (a failed run that
    /// resumes later). A live run waits for a person if one has to answer something about it;
    /// else for a slot when it is in the tree of a `gated` or `merging` item whose run waits for
    /// one, or of a run started outside the queue that does, or for another merge when the item
    /// is a held `merging` one; else for its usage
    /// limit, if it has one. A failed lookup is logged and leaves that part out.
    pub fn wait(&self, conn: &Connection, run: &ConductorWorkflowRun) -> Option<Wait> {
        wait_of(
            conn,
            run,
            || person_request_for_run(conn, &run.id),
            || self.holds(conn),
        )
    }
}

/// `run`'s one wait, as [`RunWaits::wait`] says, with its person request from `person` and the
/// queue's holds from `holds`, each asked for only when it is needed.
fn wait_of<'h>(
    conn: &Connection,
    run: &ConductorWorkflowRun,
    person: impl FnOnce() -> Result<Option<crate::waits::PersonRequest>>,
    holds: impl FnOnce() -> &'h QueueHolds,
) -> Option<Wait> {
    if run.status.is_terminal() {
        return run_wait(None, run_usage_limit(run));
    }
    // A paused tree (#3911) waits for its resume, not for a person: a gate it waits at
    // stays answerable, and its answer counts after the resume.
    if let Some(paused) = paused_wait(run) {
        return run_wait(None, Some(paused));
    }
    let person = person().unwrap_or_else(|e| {
        tracing::warn!(
            run_id = run.id.as_str(),
            "person_request_for_run failed: {e}"
        );
        None
    });
    if person.is_some() {
        return run_wait(person, None);
    }
    let hold = match holds().hold(conn, &run.id) {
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

/// The wait of a run whose tree is paused (#3911): `waiting` on `WaitingOn::Paused`, its own
/// pause or that of a run under it, which shows on its ancestors. `None` for any other run,
/// one whose pause was asked for but hasn't taken effect yet among them.
pub fn paused_wait(run: &crate::workflow::WorkflowRun) -> Option<ResourceWait> {
    if run.status != WorkflowRunStatus::Waiting {
        return None;
    }
    match run.waiting_on.as_ref()? {
        WaitingOn::Paused {
            by,
            reason,
            step,
            since,
            ..
        } => Some(ResourceWait::Paused {
            by: by.clone(),
            reason: reason.clone(),
            since: since.clone(),
            step: step.clone(),
        }),
        _ => None,
    }
}

/// The wait a `waiting` run's own `waiting_on` gives when nothing above applies: a PR gate,
/// which a resolver decides (`Automatic`), waits for the PR's checks or approvals. A child's
/// wait shows on its ancestors (runkon 0.16+), so a parent waits on the same PR.
///
/// A `Person` wait gives nothing here: the person request above comes from the gate rows,
/// which have the step ids an answer needs. A `Resource` wait is a queue hold, which
/// is read above.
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
        WaitingOn::Automatic(_)
        | WaitingOn::Person(_)
        | WaitingOn::Resource { .. }
        | WaitingOn::Paused { .. } => None,
    }
}

/// [`RunWaits::wait`] for one run.
pub fn run_wait_for(conn: &Connection, run: &ConductorWorkflowRun) -> Option<Wait> {
    RunWaits::new().wait(conn, run)
}

/// [`run_wait_for`] with the live items and the pools of `reads`, shared with the other readers
/// of one request.
pub fn run_wait_for_with(
    conn: &Connection,
    reads: &QueueReads<'_>,
    run: &ConductorWorkflowRun,
) -> Option<Wait> {
    let holds = OnceCell::new();
    wait_of(
        conn,
        run,
        || person_request_for_run_with(conn, reads, &run.id),
        || holds.get_or_init(|| holds_or_empty(QueueHolds::read_with(conn, reads))),
    )
}

/// `read`, or an empty queue when it failed, which is logged: runs then show no queue hold rather
/// than fail.
fn holds_or_empty(read: Result<QueueHolds>) -> QueueHolds {
    read.unwrap_or_else(|e| {
        tracing::warn!("queue lookup for run waits failed: {e}");
        QueueHolds::default()
    })
}

#[cfg(test)]
mod tests {
    use runkon_pool::{Holder, PoolKey};

    use super::*;
    use crate::config::Config;
    use crate::queue::runkon::item::{merge_pool, AGENT_POOL};
    use crate::queue::{fill_pool, inherit_wait, set_pr_number, suspend_for_place};
    use crate::test_helpers::setup_db;
    use crate::waits::test_support::{gate, queue_item, run};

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
        // A merge that has the place in its base's pool: no run recorded yet.
        let ahead = queue_item(&conn, "9", "merging", Some("old-9"), None);
        set_pr_number(&conn, &ahead, 77).unwrap();
        let pool = merge_pool("test-repo", "main");
        fill_pool(&conn, &pool, &Holder::queue_item(&ahead, "merge"));
        // A merge whose gate was answered: it gave its place up and waits for one.
        run(&conn, "m1", "verify-and-merge", "waiting", None);
        gate(&conn, "g1", "m1", "human_review", "waiting");
        answer(&conn, "g1");
        suspend_for_place(&conn, "m1", &pool, "merge");
        let held = queue_item(&conn, "5", "merging", Some("old-5"), Some("m1"));
        set_pr_number(&conn, &held, 55).unwrap();

        let want = Wait::Resource(ResourceWait::Merge {
            ticket: "test-repo#9".into(),
            pr: Some(77),
        });
        assert_eq!(wait_of(&conn, "m1"), Some(want.clone()));
        assert_eq!(item_wait(&conn, &held), Some(want));
    }

    /// A merge whose script waits for a pool of its repo's (#4094) waits for no merge, also while
    /// another has a place in that pool.
    #[test]
    fn a_merge_that_waits_for_another_pool_names_that_pool() {
        let conn = setup_db();
        let simulator = PoolKey::new("simulator");
        run(&conn, "m1", "verify-and-merge", "waiting", None);
        run(&conn, "m2", "verify-and-merge", "running", None);
        fill_pool(&conn, &simulator, &Holder::run("m2", "merged-suites"));
        suspend_for_place(&conn, "m1", &simulator, "merged-suites");
        queue_item(&conn, "9", "merging", Some("old-9"), Some("m2"));
        let waits = queue_item(&conn, "5", "merging", Some("old-5"), Some("m1"));

        let want = Wait::Resource(ResourceWait::Slot {
            after_step: "merged-suites".into(),
            pool: "simulator".into(),
            step: "merged-suites".into(),
            answered_gate: None,
        });
        assert_eq!(wait_of(&conn, "m1"), Some(want.clone()));
        assert_eq!(item_wait(&conn, &waits), Some(want));
        assert_eq!(wait_of(&conn, "m2"), None);
    }

    #[test]
    fn an_answered_gate_waiting_for_a_slot_holds_every_run_in_the_tree() {
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "waiting", None);
        run(&conn, "t1c", "iterate-pr", "waiting", Some("t1"));
        gate(&conn, "g1", "t1c", "human_approval", "waiting");
        answer(&conn, "g1");
        suspend_for_place(&conn, "t1c", &PoolKey::new(AGENT_POOL), "implement");
        inherit_wait(&conn, "t1", "t1c");
        let gated = queue_item(&conn, "1", "gated", Some("t1"), None);

        let want = Wait::Resource(ResourceWait::Slot {
            after_step: "human_approval".into(),
            pool: AGENT_POOL.into(),
            step: "implement".into(),
            answered_gate: Some("human_approval".into()),
        });
        for id in ["t1", "t1c"] {
            assert_eq!(wait_of(&conn, id), Some(want.clone()), "{id}");
        }
        assert_eq!(item_wait(&conn, &gated), Some(want));
    }

    #[test]
    fn a_completed_ticket_run_of_a_merging_item_waits_on_nothing() {
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "completed", None);
        queue_item(&conn, "1", "merging", Some("t1"), None);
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
        queue_item(&conn, "1", "gated", Some("t1"), None);
        // A finished item's tree belongs to nothing.
        run(&conn, "old", "ticket-to-pr", "completed", None);
        run(&conn, "oldc", "iterate-pr", "completed", Some("old"));
        queue_item(&conn, "2", "merged", Some("old"), None);
        // A nested item run: the nearest item run above a run wins.
        run(&conn, "n1", "ticket-to-pr", "running", None);
        run(&conn, "n1c", "ticket-to-pr", "running", Some("n1"));
        run(&conn, "n1cc", "review-pr", "running", Some("n1c"));
        queue_item(&conn, "3", "running", Some("n1"), None);
        let inner = queue_item(&conn, "4", "running", Some("n1c"), None);

        let holds = QueueHolds::read(&conn).unwrap();
        assert!(holds.items.iter().all(|i| !i.state.is_finished()));
        for id in ["t1", "t1c", "t1cc", "old", "oldc", "n1", "n1c", "n1cc"] {
            let want = live_queue_item_of(&conn, id).unwrap();
            assert_eq!(holds.owners.get(id).cloned(), want, "{id}");
        }
        assert_eq!(holds.owners["n1cc"].0, inner);
    }

    /// The owner of each run as the trees were read before (#4498): one query per root of each
    /// live item, the nearest root winning, then the first item in queue order.
    fn owners_one_root_at_a_time(conn: &Connection) -> HashMap<String, (String, String)> {
        let items = crate::queue::list_live_items(conn).unwrap();
        let mut tree = conn
            .prepare(
                "WITH RECURSIVE down(run_id, depth) AS (
                   SELECT :root, 0
                   UNION ALL
                   SELECT r.id, d.depth + 1
                   FROM workflow_runs r JOIN down d ON r.parent_workflow_run_id = d.run_id
                   WHERE d.depth < 64
                 )
                 SELECT run_id, depth FROM down",
            )
            .unwrap();
        let mut nearest: HashMap<String, (u32, String, String)> = HashMap::new();
        for item in &items {
            let roots = [
                &item.workflow_run_id,
                &item.prepare_run_id,
                &item.merge_run_id,
            ];
            for root in roots.into_iter().flatten() {
                let runs = tree
                    .query_map(named_params! { ":root": root }, |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?))
                    })
                    .unwrap();
                for run in runs {
                    let (run_id, depth) = run.unwrap();
                    if nearest.get(&run_id).is_none_or(|(d, ..)| depth < *d) {
                        nearest.insert(run_id, (depth, item.id.clone(), root.clone()));
                    }
                }
            }
        }
        nearest
            .into_iter()
            .map(|(run_id, (_, item_id, root))| (run_id, (item_id, root)))
            .collect()
    }

    #[test]
    fn the_trees_read_together_give_the_owners_read_one_root_at_a_time() {
        use crate::queue::set_prepare_run;
        let conn = setup_db();
        // Two items whose trees overlap: the second's run is in the first's tree.
        run(&conn, "a", "ticket-to-pr", "running", None);
        run(&conn, "a1", "iterate-pr", "running", Some("a"));
        run(&conn, "a11", "review-pr", "running", Some("a1"));
        run(&conn, "a111", "review-pr", "running", Some("a11"));
        let outer = queue_item(&conn, "1", "running", Some("a"), None);
        queue_item(&conn, "2", "running", Some("a1"), None);
        // Two items with the same run: the first in queue order wins the tie.
        run(&conn, "shared", "ticket-to-pr", "running", None);
        run(&conn, "shared-c", "iterate-pr", "running", Some("shared"));
        let first = queue_item(&conn, "3", "gated", Some("shared"), None);
        queue_item(&conn, "4", "gated", Some("shared"), None);
        // An item with a ticket run, a prepare run and a merge run, and runs under each.
        run(&conn, "t", "ticket-to-pr", "completed", None);
        run(&conn, "tc", "iterate-pr", "completed", Some("t"));
        run(&conn, "p", "prepare-merge", "running", None);
        run(&conn, "pc", "rebase", "running", Some("p"));
        run(&conn, "m", "verify-and-merge", "running", None);
        run(&conn, "mc", "suites", "running", Some("m"));
        let merging = queue_item(&conn, "5", "merging", Some("t"), Some("m"));
        set_prepare_run(&conn, &merging, Some("p")).unwrap();
        // An item whose merge run has no row yet, and a finished item.
        queue_item(&conn, "6", "merging", Some("no-row"), Some("no-merge-row"));
        run(&conn, "done", "ticket-to-pr", "completed", None);
        queue_item(&conn, "7", "merged", Some("done"), None);

        let want = owners_one_root_at_a_time(&conn);
        let holds = QueueHolds::read(&conn).unwrap();
        assert_eq!(holds.owners, want);
        assert_eq!(holds.owners["a"], (outer, "a".to_string()));
        assert_eq!(holds.owners["a111"].1, "a1");
        assert_eq!(holds.owners["shared-c"], (first, "shared".to_string()));
        assert_eq!(holds.owners["pc"], (merging.clone(), "p".to_string()));
        assert_eq!(holds.owners["mc"], (merging, "m".to_string()));
        assert!(holds.owners.contains_key("no-merge-row"));
        assert!(!holds.owners.contains_key("done"));

        // Every run waits on the same with the reads shared as on their own.
        let reads = QueueReads::now(&conn);
        for id in ["a", "a1", "a111", "shared-c", "t", "pc", "mc", "done"] {
            let run = get(&conn, id);
            assert_eq!(
                run_wait_for_with(&conn, &reads, &run),
                run_wait_for(&conn, &run),
                "{id}"
            );
        }
    }

    #[test]
    fn a_person_request_beats_a_slot_hold_and_a_finished_run_skips_the_queue() {
        let conn = setup_db();
        run(&conn, "t1", "ticket-to-pr", "waiting", None);
        gate(&conn, "g1", "t1", "human_approval", "waiting");
        answer(&conn, "g1");
        suspend_for_place(&conn, "t1", &PoolKey::new(AGENT_POOL), "implement");
        queue_item(&conn, "1", "gated", Some("t1"), None);
        run(&conn, "t1c", "iterate-pr", "waiting", Some("t1"));
        gate(&conn, "g2", "t1c", "human_approval", "waiting");
        assert!(matches!(wait_of(&conn, "t1c"), Some(Wait::Person(_))));

        let waits = RunWaits::new();
        run(&conn, "fin", "ticket-to-pr", "completed", None);
        assert_eq!(waits.wait(&conn, &get(&conn, "fin")), None);
        assert!(waits.holds.get().is_none(), "a finished run reads no queue");
    }
}
