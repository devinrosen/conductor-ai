//! The pool each running step is in (#4189), so that a view drawn by pool can account for every
//! running ticket.
//!
//! A step's pool is found from the places runkon keeps, in this order:
//!
//! 1. a place its run holds or waits for: the engine keeps at most one place of its own per run,
//!    named by the step that uses it ([`runkon_flow`]'s step boundary);
//! 2. a place an ancestor run holds, for its `call workflow` or `foreach` step, which the child
//!    uses as it is;
//! 3. the place the run tree works under: a queue item's place for its phase, such as a merge
//!    run's `merge:{repo}/{base}` or a ready check's `check`;
//! 4. else none.
//!
//! A merge run's step that holds `compute` is in `compute` here, while the item still holds its
//! `merge:*` place: the pool list shows the item there, and a client chooses how to show both.
//!
//! [`unpooled_steps`] lists the running steps in no pool, also those of runs started outside the
//! queue. A step that waits (at a gate, for the usage limit, for a merge ahead) isn't running, and
//! keeps its own wait reason.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

use chrono::{DateTime, Utc};
use runkon_ops::PoolView;
use runkon_pool::Holder;
use rusqlite::{named_params, Connection};
use serde::{Deserialize, Serialize};

use super::reads::QueueReads;
use super::runkon::item::{CHECK_PHASE, HANDOFF_PHASE, MERGE_PHASE, PREPARE_PHASE, RUN_PHASE};
use super::store::{find_item, list_live_items, Stores};
use super::QueueItem;
use crate::config::Config;
use crate::error::Result;
use crate::needs_you::runs_about;

/// A running step that holds no place and works under none: `none` in a pool view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct UnpooledStep {
    /// The repo's slug. `null` for a run with no repo.
    pub repo: Option<String>,
    /// The ticket's number or key in its tracker. `null` for a run without a ticket.
    pub ticket: Option<String>,
    /// The workflow at the root of the run's tree, such as `ticket-to-pr`.
    pub workflow: String,
    /// The run the step is in: the root run, or a child run of it.
    pub run_id: String,
    /// The step's name.
    pub step: String,
    /// When the step started (RFC 3339, as stored).
    pub since: String,
}

impl UnpooledStep {
    /// The run as a person names it, the way a pool's holder is named: `alpha#41 (ticket-to-pr)`.
    /// Empty when nothing is known about the run.
    pub fn label(&self) -> String {
        let workflow = Some(self.workflow.as_str()).filter(|w| !w.is_empty());
        super::pools::run_label(self.repo.as_deref(), self.ticket.as_deref(), workflow)
            .unwrap_or_default()
    }
}

/// The places of the pools, read once, to find the pool of many steps.
#[derive(Debug, Default)]
pub struct StepPools {
    /// The pool of each run and step that holds a place or waits for one.
    own: HashMap<(String, String), String>,
    /// The pool of each run that holds a place or waits for one, at any step.
    of_run: HashMap<String, String>,
    /// The pool of each run that holds a place, which its child runs use.
    held: HashMap<String, String>,
    /// The pool of each run tree that works under a queue item's place, by its root run.
    trees: HashMap<String, String>,
    /// The ancestry of each run asked about, the run first and its root last, so that a run with
    /// many steps is looked up once.
    ancestry: Mutex<HashMap<String, Vec<String>>>,
}

impl StepPools {
    /// The places in `views`. A queue item's place counts for the run of its phase: the item's
    /// ready check, ticket run or merge run. The live items are read once, and only when a queue
    /// item has a place.
    pub fn read(conn: &Connection, views: &[PoolView]) -> Result<Self> {
        let items = if has_item_holder(views) {
            list_live_items(conn)?
        } else {
            Vec::new()
        };
        Self::read_with(conn, views, &items)
    }

    /// [`Self::read`] with the pools and the live items of `reads`, which are read at the first
    /// use and shared with the other readers of one request.
    pub fn of_reads(conn: &Connection, reads: &QueueReads<'_>) -> Result<Self> {
        let views = reads.views()?;
        let items: &[QueueItem] = if has_item_holder(views) {
            reads.items()?
        } else {
            &[]
        };
        Self::read_with(conn, views, items)
    }

    /// [`Self::of_reads`] when `any_active`, else no places, as [`Self::at_if`].
    pub fn of_reads_if(
        conn: &Connection,
        reads: &QueueReads<'_>,
        any_active: bool,
    ) -> Result<Self> {
        if any_active {
            Self::of_reads(conn, reads)
        } else {
            Ok(Self::default())
        }
    }

    /// [`Self::read_with`] for a list that knows the ancestry of its runs already (#4495), the
    /// run first and its root last, which [`Self::pool_of`] then reads instead of the database.
    pub(crate) fn read_with_items(
        conn: &Connection,
        views: &[PoolView],
        items: &[QueueItem],
        ancestry: HashMap<String, Vec<String>>,
    ) -> Result<Self> {
        let pools = Self::read_with(conn, views, items)?;
        *pools
            .ancestry
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = ancestry;
        Ok(pools)
    }

    /// [`Self::read`], with a queue item's place found among the live `items`. An item that isn't
    /// among them, such as one that has finished since, is read on its own.
    pub fn read_with(conn: &Connection, views: &[PoolView], items: &[QueueItem]) -> Result<Self> {
        let live: HashMap<&str, &QueueItem> =
            items.iter().map(|item| (item.id.as_str(), item)).collect();
        let mut pools = Self::default();
        for view in views.iter().filter(|view| !view.is_pattern) {
            let pool = view.key.to_string();
            let held = view.holders.iter().map(|h| (&h.holder, true));
            let waits = view.waiters.iter().map(|h| (&h.holder, false));
            for (holder, holds) in held.chain(waits) {
                match holder {
                    Holder::Run { run_id, step } => {
                        pools
                            .own
                            .insert((run_id.clone(), step.clone()), pool.clone());
                        pools.of_run.insert(run_id.clone(), pool.clone());
                        if holds {
                            pools.held.insert(run_id.clone(), pool.clone());
                        }
                    }
                    Holder::QueueItem { item_id, phase } if holds => {
                        let run = match live.get(item_id.as_str()) {
                            Some(item) => phase_run_of(item, phase),
                            None => phase_run(conn, item_id, phase)?,
                        };
                        if let Some(root) = run {
                            pools.trees.insert(root, pool.clone());
                        }
                    }
                    // A process (`queue pool run`) is no step of a run.
                    Holder::QueueItem { .. } | Holder::Process { .. } => {}
                }
            }
        }
        Ok(pools)
    }

    /// [`Self::read`] with the pools as they are now. A database whose pools can't be read is an
    /// error: a step is then in an unknown pool, not in none.
    pub fn now(conn: &Connection) -> Result<Self> {
        Self::at(conn, Utc::now())
    }

    /// [`Self::now`] with the pools as they are at `now`.
    pub fn at(conn: &Connection, now: DateTime<Utc>) -> Result<Self> {
        Self::read(conn, &pool_views_at(conn, now)?)
    }

    /// [`Self::now`] when `any_active` (some step is running or waiting), else no places, without
    /// reading the pools: the one way a view reads the pools only when it needs them.
    pub fn now_if(conn: &Connection, any_active: bool) -> Result<Self> {
        Self::at_if(conn, any_active, Utc::now())
    }

    /// [`Self::now_if`] with the pools as they are at `now`.
    pub fn at_if(conn: &Connection, any_active: bool, now: DateTime<Utc>) -> Result<Self> {
        if any_active {
            Self::at(conn, now)
        } else {
            Ok(Self::default())
        }
    }

    /// The pool the step `step` of the run `run_id` is in, or `None`.
    pub fn pool_of(&self, conn: &Connection, run_id: &str, step: &str) -> Result<Option<String>> {
        let own = self.own.get(&(run_id.to_string(), step.to_string()));
        if let Some(pool) = own.or_else(|| self.of_run.get(run_id)) {
            return Ok(Some(pool.clone()));
        }
        if self.held.is_empty() && self.trees.is_empty() {
            return Ok(None);
        }
        // The run itself first, its root last.
        let up = self.ancestry(conn, run_id)?;
        let ancestor = up.iter().skip(1).find_map(|id| self.held.get(id));
        let root = up.last().map_or(run_id, String::as_str);
        Ok(ancestor.or_else(|| self.trees.get(root)).cloned())
    }

    /// Find the ancestry of each of `run_ids` that isn't known yet, in one query, so that
    /// [`Self::pool_of`] asks the database nothing for them.
    pub fn prefetch(&self, conn: &Connection, run_ids: &[&str]) -> Result<()> {
        if self.held.is_empty() && self.trees.is_empty() {
            // `pool_of` needs no ancestry then.
            return Ok(());
        }
        let missing: Vec<&str> = {
            let cache = self.ancestry.lock().unwrap_or_else(PoisonError::into_inner);
            run_ids
                .iter()
                .copied()
                .filter(|id| !cache.contains_key(*id))
                .collect()
        };
        if missing.is_empty() {
            return Ok(());
        }
        let found = ancestors_of_many(conn, &missing)?;
        self.ancestry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(found);
        Ok(())
    }

    /// [`ancestors`] of `run_id`, found once.
    fn ancestry(&self, conn: &Connection, run_id: &str) -> Result<Vec<String>> {
        let cache = || self.ancestry.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(up) = cache().get(run_id) {
            return Ok(up.clone());
        }
        let up = ancestors(conn, run_id)?;
        cache().insert(run_id.to_string(), up.clone());
        Ok(up)
    }
}

/// Whether a queue item has a place in one of `views`, so that the live items are needed.
fn has_item_holder(views: &[PoolView]) -> bool {
    views
        .iter()
        .filter(|view| !view.is_pattern)
        .flat_map(|view| &view.holders)
        .any(|held| matches!(held.holder, Holder::QueueItem { .. }))
}

/// The pools as they are at `now`.
fn pool_views_at(conn: &Connection, now: DateTime<Utc>) -> Result<Vec<PoolView>> {
    Stores::on(conn).and_then(|stores| stores.pool_views(now))
}

/// The pool of each running or waiting step of `steps`, by run id and step name, as
/// [`StepPools::pool_of`] finds it.
pub fn step_pools(
    conn: &Connection,
    views: &[PoolView],
    steps: &[(&str, &str)],
) -> Result<HashMap<(String, String), Option<String>>> {
    let pools = StepPools::read(conn, views)?;
    steps
        .iter()
        .map(|(run_id, step)| {
            let pool = pools.pool_of(conn, run_id, step)?;
            Ok(((run_id.to_string(), step.to_string()), pool))
        })
        .collect()
}

/// A running step in no pool: its run's id, its name and when it started.
pub type UnpooledKey = (String, String, String);

/// Every running step that is in no pool, of every run that hasn't ended (dry runs left out),
/// ordered by when it started, without who it is for. A `call workflow` or `foreach` step is
/// left out: its child runs' steps are the ones that run.
pub fn unpooled_keys(conn: &Connection, views: &[PoolView]) -> Result<Vec<UnpooledKey>> {
    let pools = StepPools::read(conn, views)?;
    unpooled_keys_in(conn, &pools)
}

/// [`unpooled_keys`] with the places of `pools`. The ancestry of every running run is read in
/// one query.
fn unpooled_keys_in(conn: &Connection, pools: &StepPools) -> Result<Vec<UnpooledKey>> {
    let mut stmt = conn.prepare(
        "SELECT s.workflow_run_id, s.step_name, COALESCE(s.started_at, r.started_at)
         FROM workflow_run_steps s JOIN workflow_runs r ON r.id = s.workflow_run_id
         WHERE s.status = 'running'
           AND r.status NOT IN ('completed', 'failed', 'cancelled', 'stopped')
           AND r.dry_run = 0
           AND s.role NOT IN ('workflow', 'foreach')
           AND s.child_run_id IS NULL
         ORDER BY 3, s.workflow_run_id, s.position",
    )?;
    let running = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let run_ids: Vec<&str> = running.iter().map(|key| key.0.as_str()).collect();
    pools.prefetch(conn, &run_ids)?;
    let mut out = Vec::new();
    for key in running {
        if pools.pool_of(conn, &key.0, &key.1)?.is_none() {
            out.push(key);
        }
    }
    Ok(out)
}

/// [`unpooled_keys`] with the pools as they are now, for a watcher that only compares them.
pub fn unpooled_keys_now(conn: &Connection) -> Result<Vec<UnpooledKey>> {
    unpooled_keys_at(conn, Utc::now())
}

/// [`unpooled_keys`] with the pools as they are at `now`.
pub fn unpooled_keys_at(conn: &Connection, now: DateTime<Utc>) -> Result<Vec<UnpooledKey>> {
    unpooled_keys(conn, &pool_views_at(conn, now)?)
}

/// [`unpooled_keys`], each with the repo, ticket and workflow it is for.
pub fn unpooled_steps(conn: &Connection, views: &[PoolView]) -> Result<Vec<UnpooledStep>> {
    let pools = StepPools::read(conn, views)?;
    unpooled_steps_in(conn, &pools)
}

/// [`unpooled_steps`] with the pools and the live items of `reads`, shared with the other
/// readers of one request.
pub fn unpooled_steps_with(conn: &Connection, reads: &QueueReads<'_>) -> Result<Vec<UnpooledStep>> {
    let pools = StepPools::of_reads(conn, reads)?;
    unpooled_steps_in(conn, &pools)
}

/// [`unpooled_steps`] with the places of `pools`. The roots of the steps' runs and what each
/// root is about are read once for all of them.
fn unpooled_steps_in(conn: &Connection, pools: &StepPools) -> Result<Vec<UnpooledStep>> {
    let keys = unpooled_keys_in(conn, pools)?;
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let run_ids: Vec<&str> = keys.iter().map(|key| key.0.as_str()).collect();
    let ancestry = ancestors_of_many(conn, &run_ids)?;
    let root_of = |run_id: &str| root_of_ancestry(run_id, ancestry.get(run_id));
    let mut roots: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for key in &keys {
        let root = root_of(&key.0);
        if seen.insert(root.clone()) {
            roots.push(root);
        }
    }
    let root_ids: Vec<&str> = roots.iter().map(String::as_str).collect();
    let about = runs_about(conn, &Config::default(), &root_ids);
    Ok(keys
        .into_iter()
        .map(|(run_id, step, since)| {
            let root = root_of(&run_id);
            let about = about.get(&root).cloned().unwrap_or_default();
            UnpooledStep {
                repo: about.repo,
                ticket: about.ticket,
                workflow: about.workflow.unwrap_or_default(),
                run_id,
                step,
                since,
            }
        })
        .collect())
}

/// [`unpooled_steps`] with the pools as they are now. A database whose pools can't be read is
/// an error, not every step in none.
pub fn unpooled_steps_now(conn: &Connection) -> Result<Vec<UnpooledStep>> {
    unpooled_steps_at(conn, Utc::now())
}

/// [`unpooled_steps`] with the pools as they are at `now`.
pub fn unpooled_steps_at(conn: &Connection, now: DateTime<Utc>) -> Result<Vec<UnpooledStep>> {
    unpooled_steps(conn, &pool_views_at(conn, now)?)
}

/// `run_id` and its ancestors, the root last: [`ancestors_of_many`] of the one run.
pub(super) fn ancestors(conn: &Connection, run_id: &str) -> Result<Vec<String>> {
    Ok(ancestors_of_many(conn, &[run_id])?
        .remove(run_id)
        .unwrap_or_default())
}

/// A run's root, given its `ancestry` as [`ancestors_of_many`] finds it: the last of it, else the
/// run itself (one with no row).
pub fn root_of_ancestry(run_id: &str, ancestry: Option<&Vec<String>>) -> String {
    ancestry
        .and_then(|up| up.last())
        .map_or_else(|| run_id.to_string(), String::clone)
}

/// The ancestry of each of `run_ids`, as [`ancestors`] finds it, in one query: the run first, its
/// root last. A run with no row has an empty one.
pub fn ancestors_of_many(
    conn: &Connection,
    run_ids: &[&str],
) -> Result<HashMap<String, Vec<String>>> {
    let mut found: HashMap<String, Vec<String>> = run_ids
        .iter()
        .map(|id| (id.to_string(), Vec::new()))
        .collect();
    if found.is_empty() {
        return Ok(found);
    }
    let ids: Vec<&str> = found.keys().map(String::as_str).collect();
    let ids = serde_json::json!(ids).to_string();
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE up(start, id, parent, depth) AS (
           SELECT j.value, r.id, r.parent_workflow_run_id, 0
           FROM json_each(:ids) j CROSS JOIN workflow_runs r ON r.id = j.value
           UNION ALL
           SELECT u.start, r.id, r.parent_workflow_run_id, u.depth + 1
           FROM up u CROSS JOIN workflow_runs r ON r.id = u.parent
           WHERE u.depth < 64
         )
         SELECT start, id FROM up ORDER BY start, depth",
    )?;
    let rows = stmt.query_map(named_params! { ":ids": ids }, |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (start, id) = row?;
        found.entry(start).or_default().push(id);
    }
    Ok(found)
}

/// The run of the item `item_id`'s phase `phase`, which works under the item's place.
pub(super) fn phase_run(conn: &Connection, item_id: &str, phase: &str) -> Result<Option<String>> {
    let Some(item) = find_item(conn, item_id)? else {
        return Ok(None);
    };
    Ok(phase_run_of(&item, phase))
}

/// The run of `item`'s phase `phase`, which works under the item's place.
pub(super) fn phase_run_of(item: &QueueItem, phase: &str) -> Option<String> {
    match phase {
        CHECK_PHASE => item.check.as_ref().and_then(|check| check.run_id.clone()),
        // While the item is in the `handoff` phase (#4076), its run is the hand-off's workflow's.
        RUN_PHASE | HANDOFF_PHASE => item.workflow_run_id.clone(),
        PREPARE_PHASE => item.prepare_run_id.clone(),
        MERGE_PHASE => item.merge_run_id.clone(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use runkon_pool::{PoolKey, PoolSpec, PoolStore as _, SqlitePoolStore};

    use super::*;
    use crate::queue::runkon::item::{merge_pool, AGENT_POOL, COMPUTE_POOL};
    use crate::queue::test_setters::{insert_item, set_merge_run};
    use crate::test_helpers::{insert_test_wf_run, insert_test_wf_step, open_test_db_file};

    struct Db {
        _dir: tempfile::TempDir,
        conn: Connection,
        store: SqlitePoolStore,
    }

    fn db() -> Db {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conductor.db");
        let conn = open_test_db_file(&path);
        let specs = vec![
            PoolSpec::new(AGENT_POOL, 1),
            PoolSpec::new(COMPUTE_POOL, 1),
            PoolSpec::new("simulator", 1),
            PoolSpec::new("merge:*", 1),
        ];
        let store = SqlitePoolStore::open(&path, specs).unwrap();
        Db {
            _dir: dir,
            conn,
            store,
        }
    }

    impl Db {
        fn take(&self, pool: &PoolKey, holder: Holder) -> bool {
            let day = Duration::days(1);
            let place = self
                .store
                .acquire(pool, &holder, 0, day, crate::test_helpers::t0());
            place.unwrap().is_some()
        }

        fn views(&self) -> Vec<PoolView> {
            Stores::on(&self.conn)
                .unwrap()
                .pool_views(crate::test_helpers::t0())
                .unwrap()
        }

        /// A running step `step` of the run `run_id`, started at `since`.
        fn step(&self, run_id: &str, step: &str, since: &str) {
            self.step_with(run_id, step, since, "running", "script");
        }

        fn step_with(&self, run_id: &str, step: &str, since: &str, status: &str, role: &str) {
            let id = format!("{run_id}-{step}");
            insert_test_wf_step(
                &self.conn, &id, run_id, step, role, status, 0, since, None, None,
            );
        }

        fn running_run(&self, run_id: &str, workflow: &str, parent: Option<&str>) {
            insert_test_wf_run(&self.conn, run_id, workflow, "running", None);
            self.conn
                .execute(
                    "UPDATE workflow_runs SET parent_workflow_run_id = :parent WHERE id = :id",
                    named_params! { ":parent": parent, ":id": run_id },
                )
                .unwrap();
        }

        fn pool_of(&self, run_id: &str, step: &str) -> Option<String> {
            let found = step_pools(&self.conn, &self.views(), &[(run_id, step)]).unwrap();
            found[&(run_id.to_string(), step.to_string())].clone()
        }
    }

    #[test]
    fn a_step_is_in_the_pool_it_holds_or_waits_for() {
        let db = db();
        let compute = PoolKey::new(COMPUTE_POOL);
        db.running_run("r1", "ticket-to-pr", None);
        db.running_run("r2", "ticket-to-pr", None);
        db.running_run("r3", "ticket-to-pr", None);
        assert!(db.take(&compute, Holder::run("r1", "verify")));
        assert!(!db.take(&compute, Holder::run("r2", "verify")));
        assert!(db.take(&PoolKey::new(AGENT_POOL), Holder::run("r3", "implement")));

        assert_eq!(db.pool_of("r1", "verify").as_deref(), Some(COMPUTE_POOL));
        assert_eq!(db.pool_of("r2", "verify").as_deref(), Some(COMPUTE_POOL));
        assert_eq!(db.pool_of("r3", "implement").as_deref(), Some(AGENT_POOL));
    }

    #[test]
    fn a_child_uses_its_parents_place_and_a_merge_run_its_items() {
        let db = db();
        db.running_run("parent", "ticket-to-pr", None);
        db.running_run("child", "verify-loop", Some("parent"));
        assert!(db.take(&PoolKey::new("simulator"), Holder::run("parent", "tests")));
        assert_eq!(db.pool_of("child", "verify").as_deref(), Some("simulator"));

        // A merge run works under its item's merge place, but a step of it that holds
        // `compute` is in `compute`.
        let item = insert_item(&db.conn, "r1", "7");
        db.running_run("merge-run", "verify-and-merge", None);
        set_merge_run(&db.conn, &item, Some("merge-run")).unwrap();
        db.running_run("merge-child", "suites", Some("merge-run"));
        let merge = merge_pool("alpha", "main");
        assert!(db.take(&merge, Holder::queue_item(item, MERGE_PHASE)));
        assert_eq!(
            db.pool_of("merge-child", "push").as_deref(),
            Some("merge:alpha/main")
        );
        assert_eq!(
            db.pool_of("merge-run", "merged-suites").as_deref(),
            Some("merge:alpha/main")
        );
        assert!(db.take(
            &PoolKey::new(COMPUTE_POOL),
            Holder::run("merge-run", "merged-suites")
        ));
        assert_eq!(
            db.pool_of("merge-run", "merged-suites").as_deref(),
            Some(COMPUTE_POOL)
        );
    }

    #[test]
    fn running_steps_in_no_pool_are_listed_with_their_run() {
        let db = db();
        let compute = PoolKey::new(COMPUTE_POOL);
        db.running_run("r1", "ticket-to-pr", None);
        db.running_run("r2", "review-pr", None);
        db.running_run("r3", "ticket-to-pr", None);
        db.running_run("r3-child", "ticket-to-pr-verify", Some("r3"));
        assert!(db.take(&compute, Holder::run("r1", "verify")));
        db.step("r1", "verify", "2026-12-21T10:00:00Z");
        db.step("r2", "lint", "2026-12-21T10:02:00Z");
        db.step_with("r3", "gate", "2026-12-21T09:00:00Z", "waiting", "gate");
        db.step_with("r3", "sub", "2026-12-21T09:30:00Z", "running", "workflow");
        db.step("r3-child", "progress", "2026-12-21T10:01:00Z");

        let unpooled = unpooled_steps(&db.conn, &db.views()).unwrap();
        let listed: Vec<(&str, &str, &str, &str)> = unpooled
            .iter()
            .map(|s| {
                (
                    s.run_id.as_str(),
                    s.step.as_str(),
                    s.workflow.as_str(),
                    s.since.as_str(),
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                (
                    "r3-child",
                    "progress",
                    "ticket-to-pr",
                    "2026-12-21T10:01:00Z"
                ),
                ("r2", "lint", "review-pr", "2026-12-21T10:02:00Z"),
            ]
        );
        assert_eq!(
            unpooled_steps_at(&db.conn, crate::test_helpers::t0()).unwrap(),
            unpooled
        );

        // The keys-only list is the same steps, without who they are for.
        let keys: Vec<UnpooledKey> = unpooled
            .iter()
            .map(|s| (s.run_id.clone(), s.step.clone(), s.since.clone()))
            .collect();
        assert_eq!(
            unpooled_keys_at(&db.conn, crate::test_helpers::t0()).unwrap(),
            keys
        );
        assert_eq!(unpooled[1].label(), "review-pr");

        // A step that ends leaves the list.
        db.conn
            .execute(
                "UPDATE workflow_run_steps SET status = 'completed' WHERE workflow_run_id = 'r2'",
                [],
            )
            .unwrap();
        assert_eq!(unpooled_steps(&db.conn, &db.views()).unwrap().len(), 1);
    }

    #[test]
    fn pools_are_read_only_when_a_step_is_active() {
        let db = db();
        db.running_run("parent", "ticket-to-pr", None);
        assert!(db.take(&PoolKey::new("simulator"), Holder::run("parent", "tests")));
        let idle = StepPools::at_if(&db.conn, false, crate::test_helpers::t0()).unwrap();
        assert_eq!(idle.pool_of(&db.conn, "parent", "tests").unwrap(), None);
        let active = StepPools::at_if(&db.conn, true, crate::test_helpers::t0()).unwrap();
        assert_eq!(
            active
                .pool_of(&db.conn, "parent", "tests")
                .unwrap()
                .as_deref(),
            Some("simulator")
        );
    }

    #[test]
    fn the_ancestry_of_many_runs_is_that_of_each() {
        let db = db();
        db.running_run("a", "ticket-to-pr", None);
        db.running_run("b", "iterate-pr", Some("a"));
        db.running_run("c", "review-pr", Some("b"));
        db.running_run("d", "ticket-to-pr", None);
        // A child whose parent row is gone.
        db.running_run("orphan", "review-pr", Some("gone"));
        let ids = ["c", "b", "a", "d", "orphan", "missing", "c"];
        let many = ancestors_of_many(&db.conn, &ids).unwrap();
        assert_eq!(many.len(), 6);
        for id in ids {
            assert_eq!(many[id], ancestors(&db.conn, id).unwrap(), "{id}");
        }
        assert_eq!(many["c"], ["c", "b", "a"]);
        assert!(many["missing"].is_empty());
        assert!(ancestors_of_many(&db.conn, &[]).unwrap().is_empty());
    }

    /// The pool of each step, from the live items read once, is the pool found by reading each
    /// queue item's place on its own and each run's ancestry on its own.
    #[test]
    fn places_from_the_live_items_are_those_read_one_by_one() {
        let db = db();
        let agent = PoolKey::new(AGENT_POOL);
        // A queue item's ticket run, with a child, works under the item's agent place.
        let running = insert_item(&db.conn, "r1", "1");
        db.running_run("t1", "ticket-to-pr", None);
        db.running_run("t1c", "iterate-pr", Some("t1"));
        crate::queue::set_run(&db.conn, &running, "t1").unwrap();
        assert!(db.take(&agent, Holder::queue_item(&running, RUN_PHASE)));
        // A merge run under its item's merge place, and a step of it that holds `compute`.
        let merging = insert_item(&db.conn, "r1", "2");
        db.running_run("m1", "verify-and-merge", None);
        db.running_run("m1c", "suites", Some("m1"));
        set_merge_run(&db.conn, &merging, Some("m1")).unwrap();
        assert!(db.take(
            &merge_pool("alpha", "main"),
            Holder::queue_item(&merging, MERGE_PHASE)
        ));
        assert!(db.take(
            &PoolKey::new(COMPUTE_POOL),
            Holder::run("m1", "merged-suites")
        ));
        // A finished item that still has a place: it is read on its own.
        let merged = insert_item(&db.conn, "r1", "3");
        db.running_run("old", "ticket-to-pr", None);
        crate::queue::set_run(&db.conn, &merged, "old").unwrap();
        let lane = PoolKey::new("merge:gamma/main");
        assert!(db.take(&lane, Holder::queue_item(&merged, RUN_PHASE)));
        let state = crate::queue::QueueState::Merged;
        crate::queue::set_state(&db.conn, &merged, state, None).unwrap();
        // A place of an item that isn't queued at all.
        let gone = PoolKey::new("merge:beta/main");
        assert!(db.take(&gone, Holder::queue_item("01NOSUCHITEM", MERGE_PHASE)));
        // A run outside the queue, with a child.
        db.running_run("o1", "review-pr", None);
        db.running_run("o1c", "review-pr", Some("o1"));
        assert!(db.take(&PoolKey::new("simulator"), Holder::run("o1", "tests")));

        let views = db.views();
        let together = StepPools::read(&db.conn, &views).unwrap();
        let one_by_one = StepPools::read_with(&db.conn, &views, &[]).unwrap();
        let prefetched = StepPools::read(&db.conn, &views).unwrap();
        let runs = ["t1", "t1c", "m1", "m1c", "old", "o1", "o1c", "missing"];
        prefetched.prefetch(&db.conn, &runs).unwrap();
        for run in runs {
            for step in ["implement", "merged-suites", "tests", "other"] {
                let want = one_by_one.pool_of(&db.conn, run, step).unwrap();
                let got = together.pool_of(&db.conn, run, step).unwrap();
                assert_eq!(got, want, "{run} {step}");
                let got = prefetched.pool_of(&db.conn, run, step).unwrap();
                assert_eq!(got, want, "{run} {step}, prefetched");
            }
        }
        assert_eq!(
            together.pool_of(&db.conn, "t1c", "x").unwrap().as_deref(),
            Some(AGENT_POOL)
        );
        assert_eq!(
            together.pool_of(&db.conn, "old", "x").unwrap().as_deref(),
            Some("merge:gamma/main")
        );
    }

    /// The unpooled steps, with what each root run is about read for all of them, are those
    /// found by reading each step's root and what it is about on its own.
    #[test]
    fn unpooled_steps_are_those_read_one_by_one() {
        let db = db();
        let config = Config::default();
        db.conn
            .execute_batch(
                "INSERT INTO repos (id, slug, local_path, remote_url, workspace_dir, created_at) \
                 VALUES ('repo1', 'alpha', '/nonexistent', 'https://example.test', '/tmp', '2024-01-01');
                 INSERT INTO worktrees (id, repo_id, slug, branch, path, status, created_at) \
                 VALUES ('wt1', 'repo1', 'feat-1', 'feat/1', '/nonexistent/wt1', 'active', '2024-01-01');",
            )
            .unwrap();
        db.running_run("r1", "ticket-to-pr", None);
        db.running_run("r1c", "iterate-pr", Some("r1"));
        db.running_run("r1cc", "review-pr", Some("r1c"));
        db.running_run("r2", "review-pr", None);
        db.running_run("r3", "quick-fix", None);
        db.conn
            .execute_batch(
                "UPDATE workflow_runs SET worktree_id = 'wt1' WHERE id = 'r1';
                 UPDATE workflow_runs SET repo_id = 'repo1' WHERE id = 'r2';
                 UPDATE workflow_runs SET repo_id = 'gone' WHERE id = 'r3';",
            )
            .unwrap();
        db.step("r1", "plan", "2026-12-21T10:00:00Z");
        db.step("r1c", "fix", "2026-12-21T10:01:00Z");
        db.step("r1cc", "review", "2026-12-21T10:02:00Z");
        db.step("r2", "lint", "2026-12-21T10:03:00Z");
        db.step("r3", "build", "2026-12-21T10:04:00Z");
        // A child whose parent row is gone is its own root.
        db.running_run("orphan", "review-pr", Some("gone"));
        db.step("orphan", "check", "2026-12-21T10:05:00Z");
        assert!(db.take(&PoolKey::new("simulator"), Holder::run("r2", "tests")));

        let views = db.views();
        let got = unpooled_steps(&db.conn, &views).unwrap();
        let want: Vec<UnpooledStep> = unpooled_keys(&db.conn, &views)
            .unwrap()
            .into_iter()
            .map(|(run_id, step, since)| {
                let root = crate::waits::root_run_id(&db.conn, &run_id).unwrap();
                let about = crate::needs_you::run_about(&db.conn, &config, &root);
                UnpooledStep {
                    repo: about.repo,
                    ticket: about.ticket,
                    workflow: about.workflow.unwrap_or_default(),
                    run_id,
                    step,
                    since,
                }
            })
            .collect();
        assert_eq!(got, want);
        assert_eq!(got.len(), 5);
        assert_eq!(got[0].repo.as_deref(), Some("alpha"));
        assert_eq!(got[2].workflow, "ticket-to-pr");
        let reads = QueueReads::at(&db.conn, crate::test_helpers::t0());
        assert_eq!(unpooled_steps_with(&db.conn, &reads).unwrap(), got);
    }

    #[test]
    fn a_run_with_many_steps_is_looked_up_once() {
        let db = db();
        db.running_run("parent", "ticket-to-pr", None);
        db.running_run("child", "verify-loop", Some("parent"));
        assert!(db.take(&PoolKey::new("simulator"), Holder::run("parent", "tests")));
        let pools = StepPools::read(&db.conn, &db.views()).unwrap();
        assert_eq!(
            pools.pool_of(&db.conn, "child", "a").unwrap().as_deref(),
            Some("simulator")
        );
        // A second step of the run is answered without the database: the run row is gone.
        db.conn
            .execute("UPDATE workflow_runs SET parent_workflow_run_id = NULL", [])
            .unwrap();
        assert_eq!(
            pools.pool_of(&db.conn, "child", "b").unwrap().as_deref(),
            Some("simulator")
        );
    }
}
