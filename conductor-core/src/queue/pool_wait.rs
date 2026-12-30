//! What the pools make the queue's runs wait for, read from the runs and the pools.
//!
//! A ticket run needs a place in the `agent` pool for each agent step, and a merge run one in
//! its `merge:{repo}/{base}` pool, which it gives back while a person is asked something. An
//! assignment can give either another pool ([`super::assignments`]). Either
//! also needs one in the pool that its repo's `[step_pools]` name for a script step (#4094). A run
//! that finds its pool full suspends: it is `waiting`, and its `waiting_on` names the pool. The
//! queue runner resumes it once it has a place. The item of such a run isn't told apart in
//! runkon-queue, so the readers ask here.

use std::collections::HashMap;

use runkon_ops::PoolView;
use runkon_pool::{Holder, PoolKey};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::readiness::try_waiting_gate;
use super::runkon::item::MERGE_POOL;
use super::{QueueItem, QueueState};
use crate::error::Result;
use crate::waits::{named_pool, ResourceWait};
use crate::workflow::helpers::person_gate_sql;
use crate::workflow::{get_run_place, get_workflow_run, WaitingOn, WorkflowRunStatus};

/// The step that merges a moved base into the branch after a gate: `merge-prepared` has it, and
/// a `verify-and-merge` older than 2.0.0 had it itself. A workflow without it would merge on a
/// base it never saw, so its runs keep their merge place while they wait for a person.
pub(crate) const BASE_SYNC_STEP: &str = "sync-base";

/// The workflow that brings in the latest base before the merge (#4216). `verify-and-merge` 2.0.0
/// calls it after `prepare-merge`, whose gate comes first, so the wrapper's own definition holds
/// the call and not the [`BASE_SYNC_STEP`] step.
pub(crate) use super::runner::MERGE_PREPARED_WORKFLOW;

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
    /// The pool it waits for a place in: `agent`, or one that `[step_pools]` names.
    pub pool: String,
    /// The step that waits for the place.
    pub step: String,
    /// The gate a person answered, when the run has done nothing since.
    pub answered_gate: Option<String>,
}

impl WaitingForSlot {
    /// The wait as `queue status` says it: `waiting for simulator (verify)`, or
    /// `answered at gate <gate>; waiting for a free slot` when a gate was answered.
    pub fn describe(&self) -> String {
        let WaitingForSlot { pool, step, .. } = self;
        match (&self.answered_gate, named_pool(pool)) {
            (Some(gate), None) => format!("answered at gate {gate}; waiting for a free slot"),
            (Some(gate), Some(pool)) => {
                format!("answered at gate {gate}; waiting for {pool} ({step})")
            }
            (None, None) => format!("waiting for a free slot ({step})"),
            (None, Some(pool)) => format!("waiting for {pool} ({step})"),
        }
    }
}

impl From<&WaitingForSlot> for ResourceWait {
    fn from(wait: &WaitingForSlot) -> Self {
        ResourceWait::Slot {
            after_step: wait.step_name.clone(),
            pool: wait.pool.clone(),
            step: wait.step.clone(),
            answered_gate: wait.answered_gate.clone(),
        }
    }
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
    Ok(pool_wait_of(&run))
}

/// What the run `run` (a row in hand) is suspended for, as [`pool_wait`] reads it.
pub(crate) fn pool_wait_of(run: &crate::workflow::WorkflowRun) -> Option<PoolWait> {
    if run.status != WorkflowRunStatus::Waiting {
        return None;
    }
    match run.waiting_on.clone() {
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
    }
}

/// [`WaitingForSlot`] of the wait `wait`, given the gate a person answered last in its run
/// ([`last_answer`]).
pub(crate) fn slot_wait_of(wait: PoolWait, answer: Option<(String, String)>) -> WaitingForSlot {
    let answered_gate = answer.as_ref().map(|(gate, _)| gate.clone());
    let (step_name, answered_at) = answer.unwrap_or((wait.step.clone(), wait.since));
    WaitingForSlot {
        run_id: wait.run_id,
        step_name,
        answered_at,
        pool: wait.pool.as_str().to_string(),
        step: wait.step,
        answered_gate,
    }
}

/// Whether the run tree of `root_run_id` is suspended until a pool has a free place.
pub(crate) fn waits_for_place(conn: &Connection, root_run_id: &str) -> Result<bool> {
    Ok(pool_wait(conn, root_run_id)?.is_some())
}

/// [`WaitingForSlot`] of the run `root_run_id`. Only the tests read a run's wait this way; the
/// queue reads it through [`item_slot_wait`].
#[cfg(test)]
pub(crate) fn slot_wait(conn: &Connection, root_run_id: &str) -> Result<Option<WaitingForSlot>> {
    let Some(wait) = pool_wait(conn, root_run_id)? else {
        return Ok(None);
    };
    let answer = last_answer(conn, &wait)?;
    Ok(Some(slot_wait_of(wait, answer)))
}

/// What the rules of a queue item's wait read of its runs: where the data comes from. One source
/// reads a run at a time from the database ([`DbFacts`]); another has a page of runs in hand
/// (`run_wait::RunPage`). The rules in [`item_slot_wait_with`] and [`held_merge_ahead`] are the
/// same for both.
pub(crate) trait RunWaitFacts {
    type Err;
    /// What the run `run_id` is suspended for.
    fn pool_wait(&mut self, run_id: &str) -> std::result::Result<Option<PoolWait>, Self::Err>;
    /// Whether the merge run `run_id` has its merge place in `pool` ([`is_own_merge_pool_of`]).
    fn is_own_merge_pool(
        &mut self,
        run_id: &str,
        pool: &PoolKey,
    ) -> std::result::Result<bool, Self::Err>;
    /// The gate a person answered last in the waiting run ([`last_answer`]).
    fn last_answer(
        &mut self,
        wait: &PoolWait,
    ) -> std::result::Result<Option<(String, String)>, Self::Err>;
}

/// [`RunWaitFacts`] read from the database, one run at a time.
pub(crate) struct DbFacts<'c>(pub(crate) &'c Connection);

impl RunWaitFacts for DbFacts<'_> {
    type Err = crate::error::ConductorError;

    fn pool_wait(&mut self, run_id: &str) -> Result<Option<PoolWait>> {
        pool_wait(self.0, run_id)
    }

    fn is_own_merge_pool(&mut self, run_id: &str, pool: &PoolKey) -> Result<bool> {
        is_own_merge_pool(self.0, run_id, pool)
    }

    fn last_answer(&mut self, wait: &PoolWait) -> Result<Option<(String, String)>> {
        last_answer(self.0, wait)
    }
}

/// [`RunWaitFacts`] of runs read already, with the last answers of their waits read in one
/// query ([`last_answers`]), for the facts of many queue items at once (#4562). `answers` is
/// `None` when that query failed: a wait that needs its answer then fails, as it does when the
/// answer is read from the database.
pub(crate) struct KnownFacts<'r> {
    pub(crate) rows: &'r HashMap<String, crate::workflow::AncestorRow>,
    pub(crate) answers: Option<&'r LastAnswers>,
}

/// The last answer of each wait, keyed by the run and the step it waits on (#4562).
pub(crate) type LastAnswers = HashMap<(String, String), (String, String)>;

impl RunWaitFacts for KnownFacts<'_> {
    type Err = String;

    fn pool_wait(&mut self, run_id: &str) -> std::result::Result<Option<PoolWait>, String> {
        Ok(self.rows.get(run_id).and_then(|row| pool_wait_of(&row.run)))
    }

    fn is_own_merge_pool(
        &mut self,
        run_id: &str,
        pool: &PoolKey,
    ) -> std::result::Result<bool, String> {
        Ok(self
            .rows
            .get(run_id)
            .is_some_and(|row| is_own_merge_pool_of(&row.place, pool)))
    }

    fn last_answer(
        &mut self,
        wait: &PoolWait,
    ) -> std::result::Result<Option<(String, String)>, String> {
        let answers = self
            .answers
            .ok_or_else(|| "the last answers of the waits could not be read".to_string())?;
        Ok(answers
            .get(&(wait.run_id.clone(), wait.step.clone()))
            .cloned())
    }
}

/// The place that the run of a `running`, `gated`, `preparing` or `merging` `item` waits for. A
/// merge that waits for its own place waits for another merge instead ([`held_merge`]).
pub(crate) fn item_slot_wait(
    conn: &Connection,
    item: &QueueItem,
) -> Result<Option<WaitingForSlot>> {
    item_slot_wait_with(&mut DbFacts(conn), item)
}

/// [`item_slot_wait`] over any source of the facts.
pub(crate) fn item_slot_wait_with<F: RunWaitFacts>(
    facts: &mut F,
    item: &QueueItem,
) -> std::result::Result<Option<WaitingForSlot>, F::Err> {
    let Some(run_id) = item.own_run_id() else {
        return Ok(None);
    };
    let Some(wait) = facts.pool_wait(run_id)? else {
        return Ok(None);
    };
    if item.state == QueueState::Merging && facts.is_own_merge_pool(run_id, &wait.pool)? {
        return Ok(None);
    }
    let answer = facts.last_answer(&wait)?;
    Ok(Some(slot_wait_of(wait, answer)))
}

/// Whether the merge run `run_id` has its merge place in `pool`: the pool it started with, or for
/// one from before that was stored (#4086), a merge pool.
fn is_own_merge_pool(conn: &Connection, run_id: &str, pool: &PoolKey) -> Result<bool> {
    Ok(is_own_merge_pool_of(&get_run_place(conn, run_id)?, pool))
}

/// [`is_own_merge_pool`] of a merge run whose place is `place`.
pub(crate) fn is_own_merge_pool_of(place: &crate::workflow::RunPlace, pool: &PoolKey) -> bool {
    match &place.pool {
        Some(own) => own == pool,
        None => pool.name() == MERGE_POOL,
    }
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

/// [`last_answer`] of each of the waits `waits`, by the waiting run and the step that waits, in
/// one query (#4495). A wait without such an answer isn't in the map.
pub(crate) fn last_answers(
    conn: &Connection,
    waits: &[&PoolWait],
) -> Result<HashMap<(String, String), (String, String)>> {
    if waits.is_empty() {
        return Ok(HashMap::new());
    }
    let pairs: Vec<[&str; 2]> = waits
        .iter()
        .map(|wait| [wait.run_id.as_str(), wait.step.as_str()])
        .collect();
    let pairs = serde_json::json!(pairs).to_string();
    // The same rows and order as `last_answer`, the first of each wait.
    let sql = format!(
        "WITH w(run, step) AS (
           SELECT DISTINCT json_extract(value, '$[0]'), json_extract(value, '$[1]')
           FROM json_each(:waits)
         ),
         ranked AS (
           SELECT w.run AS wait_run, w.step AS wait_step, s.step_name, s.ended_at,
                  ROW_NUMBER() OVER (
                    PARTITION BY w.run, w.step
                    ORDER BY julianday(s.ended_at) DESC, s.id DESC
                  ) AS rn
           FROM w JOIN workflow_run_steps s ON s.workflow_run_id = w.run
           WHERE {person} AND s.ended_at IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM workflow_run_steps n
               WHERE n.workflow_run_id = s.workflow_run_id AND n.id != s.id
                 AND n.step_name != w.step
                 AND julianday(n.started_at) > julianday(s.ended_at))
         )
         SELECT wait_run, wait_step, step_name, ended_at FROM ranked WHERE rn = 1",
        person = person_gate_sql("+s"),
    );
    let rows: Vec<(String, String, String, String)> =
        crate::db::query_collect(conn, &sql, named_params! { ":waits": pairs }, |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
    Ok(rows
        .into_iter()
        .map(|(run, step, name, at)| ((run, step), (name, at)))
        .collect())
}

/// Whether the `merging` `item`'s run waits for a person and gave its place up meanwhile. Other
/// merges, and ready items of its base, pass it then. [`merge_at_gate_with`] read from the
/// database.
pub(crate) fn merge_at_gate(conn: &Connection, item: &QueueItem) -> Result<bool> {
    merge_at_gate_with(
        item,
        || -> Result<bool> { Ok(try_waiting_gate(conn, item)?.is_some()) },
        |run_id| can_yield(conn, run_id),
    )
}

/// [`merge_at_gate`] with what it reads given: `at_gate`, whether the item's run waits at a gate
/// for a person ([`try_waiting_gate`]), and `can_yield` of its merge run ([`can_yield_of`]). Each
/// is asked only of a `merging` item with a merge run, so that `queue status` can answer from what
/// it read of all its items at once (#4666).
pub(crate) fn merge_at_gate_with<E>(
    item: &QueueItem,
    at_gate: impl FnOnce() -> std::result::Result<bool, E>,
    can_yield: impl FnOnce(&str) -> std::result::Result<bool, E>,
) -> std::result::Result<bool, E> {
    if item.state != QueueState::Merging {
        return Ok(false);
    }
    let Some(run_id) = item.merge_run_id.as_deref() else {
        return Ok(false);
    };
    Ok(at_gate()? && can_yield(run_id)?)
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
    Ok(can_yield_of(snapshot.flatten().as_deref()))
}

/// [`can_yield`] of a run whose stored definition is `snapshot`.
pub(crate) fn can_yield_of(snapshot: Option<&str>) -> bool {
    snapshot.is_some_and(names_base_sync)
}

/// Whether `def` brings a moved base into the branch after its gate, itself or by calling
/// [`MERGE_PREPARED_WORKFLOW`], so that its runs can give their merge place up while they wait
/// for a person.
pub(crate) fn syncs_base(def: &runkon_flow::dsl::WorkflowDef) -> bool {
    serde_json::to_string(def).is_ok_and(|json| names_base_sync(&json))
}

/// Whether the definition in `json` has the step [`BASE_SYNC_STEP`] or calls
/// [`MERGE_PREPARED_WORKFLOW`].
fn names_base_sync(json: &str) -> bool {
    json.contains(&format!("\"{BASE_SYNC_STEP}\""))
        || json.contains(&format!("\"{MERGE_PREPARED_WORKFLOW}\""))
}

/// The merge that `item` lets go first: the one with the place in `pool`, else the first in the
/// pool's line ahead of it. `None` when its turn has come.
pub(crate) fn merge_ahead_in_pool<'a>(
    items: &'a [QueueItem],
    pools: &[PoolView],
    pool: &PoolKey,
    item: &QueueItem,
) -> Option<&'a QueueItem> {
    let pool = pools.iter().find(|view| view.key == *pool)?;
    let of = |holder: &Holder| match holder {
        Holder::QueueItem { item_id, .. } => items.iter().find(|i| i.id == *item_id),
        Holder::Run { run_id, .. } => items
            .iter()
            .find(|i| i.merge_run_id.as_deref() == Some(run_id.as_str())),
        Holder::Process { .. } => None,
    };
    pool.holders
        .iter()
        .filter_map(|held| of(&held.holder))
        .find(|other| other.id != item.id)
        .or_else(|| {
            pool.waiters
                .iter()
                .filter_map(|waiter| of(&waiter.holder))
                .next()
                .filter(|first| first.id != item.id)
        })
}

/// The step that the suspended merge of `item` goes on with, and the merge it lets go first.
/// `None` when the item isn't merging, doesn't wait for its merge place, or is next.
pub(crate) fn held_merge<'a>(
    conn: &Connection,
    items: &'a [QueueItem],
    pools: &[PoolView],
    item: &QueueItem,
) -> Result<Option<(String, &'a QueueItem)>> {
    held_merge_with(&mut DbFacts(conn), items, pools, item)
}

/// [`held_merge`] over any source of the facts: `queue status` answers it from the runs of its
/// items read at once (#4666).
pub(crate) fn held_merge_with<'a, F: RunWaitFacts>(
    facts: &mut F,
    items: &'a [QueueItem],
    pools: &[PoolView],
    item: &QueueItem,
) -> std::result::Result<Option<(String, &'a QueueItem)>, F::Err> {
    let Some((wait, ahead)) = held_merge_ahead(facts, items, pools, item)? else {
        return Ok(None);
    };
    let step = match facts.last_answer(&wait)? {
        Some((step, _)) => step,
        None => wait.step,
    };
    Ok(Some((step, ahead)))
}

/// The wait of the suspended merge of `item` and the merge it lets go first, over any source of
/// the facts. `None` when the item isn't merging, doesn't wait for its merge place, or is next.
pub(crate) fn held_merge_ahead<'a, F: RunWaitFacts>(
    facts: &mut F,
    items: &'a [QueueItem],
    pools: &[PoolView],
    item: &QueueItem,
) -> std::result::Result<Option<(PoolWait, &'a QueueItem)>, F::Err> {
    if item.state != QueueState::Merging {
        return Ok(None);
    }
    let Some(run_id) = item.merge_run_id.as_deref() else {
        return Ok(None);
    };
    let Some(wait) = facts.pool_wait(run_id)? else {
        return Ok(None);
    };
    if !facts.is_own_merge_pool(run_id, &wait.pool)? {
        return Ok(None);
    }
    let Some(ahead) = merge_ahead_in_pool(items, pools, &wait.pool, item) else {
        return Ok(None);
    };
    Ok(Some((wait, ahead)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::runkon::item::AGENT_POOL;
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

    fn def_of(body: &str) -> runkon_flow::dsl::WorkflowDef {
        const META: &str = r#"meta { trigger = "manual" targets = ["worktree"] }"#;
        let src = format!("workflow w {{\n  {META}\n  {body}\n}}");
        crate::workflow::parse_workflow_str(&src, "<test>").unwrap()
    }

    /// verify-and-merge 2.0.0 has no sync-base step of its own: it calls merge-prepared, which
    /// has it (#4216). A definition with neither keeps its place.
    #[test]
    fn a_definition_that_calls_merge_prepared_can_yield() {
        let calls = def_of("call workflow prepare-merge\n  call workflow merge-prepared");
        assert!(syncs_base(&calls));
        let syncs = def_of(r#"script sync-base { run = "x" }"#);
        assert!(syncs_base(&syncs));
        let neither = def_of("call workflow prepare-merge\n  script squash-merge { run = \"x\" }");
        assert!(!syncs_base(&neither));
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

    /// A wait that names no pool is the agent's, in `queue status` as in the waits API.
    #[test]
    fn a_wait_with_no_pool_reads_as_a_wait_for_a_slot() {
        let wait = WaitingForSlot {
            run_id: "run".to_string(),
            step_name: "review".to_string(),
            answered_at: "2026-12-16T12:00:00Z".to_string(),
            pool: String::new(),
            step: "review".to_string(),
            answered_gate: None,
        };
        assert_eq!(wait.describe(), "waiting for a free slot (review)");
        assert_eq!(
            ResourceWait::from(&wait).describe(),
            "Waiting for a free queue slot (review)"
        );
    }

    fn suspend(conn: &Connection, run: &str, step: &str) {
        suspend_in(conn, run, AGENT_POOL, step);
    }

    fn suspend_in(conn: &Connection, run: &str, pool: &str, step: &str) {
        set_waiting_on(
            conn,
            run,
            &WaitingOn::Resource {
                run_id: run.to_string(),
                pool: PoolKey::new(pool),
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
        assert_eq!(
            (wait.pool.as_str(), wait.step.as_str()),
            ("agent", "implement")
        );
        assert_eq!(wait.answered_gate.as_deref(), Some("the-gate"));
        assert_eq!(
            wait.describe(),
            "answered at gate the-gate; waiting for a free slot"
        );

        suspend_in(&conn, &run, "simulator", "verify");
        assert_eq!(
            slot_wait(&conn, &run).unwrap().unwrap().describe(),
            "answered at gate the-gate; waiting for simulator (verify)"
        );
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
        assert_eq!(wait.answered_gate, None);
        assert_eq!(wait.describe(), "waiting for a free slot (review)");

        suspend_in(&conn, &run, "simulator", "verify");
        assert_eq!(
            slot_wait(&conn, &run).unwrap().unwrap().describe(),
            "waiting for simulator (verify)"
        );
    }
}
