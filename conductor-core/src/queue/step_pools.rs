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

use std::collections::HashMap;

use chrono::Utc;
use runkon_ops::PoolView;
use runkon_pool::Holder;
use rusqlite::{named_params, Connection};
use serde::{Deserialize, Serialize};

use super::runkon::item::{CHECK_PHASE, MERGE_PHASE, RUN_PHASE};
use super::store::{find_item, Stores};
use crate::config::Config;
use crate::error::Result;
use crate::needs_you::run_about;
use crate::workflow::ANCESTORS_CTE;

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
}

impl StepPools {
    /// The places in `views`. A queue item's place counts for the run of its phase: the item's
    /// ready check, ticket run or merge run.
    pub fn read(conn: &Connection, views: &[PoolView]) -> Result<Self> {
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
                        if let Some(root) = phase_run(conn, item_id, phase)? {
                            pools.trees.insert(root, pool.clone());
                        }
                    }
                    Holder::QueueItem { .. } => {}
                }
            }
        }
        Ok(pools)
    }

    /// [`Self::read`] with the pools as they are now. A database whose pools can't be read gives
    /// no places: every step is then in none.
    pub fn now(conn: &Connection) -> Self {
        let read = Stores::on(conn)
            .and_then(|stores| stores.pool_views(Utc::now()))
            .and_then(|views| Self::read(conn, &views));
        read.unwrap_or_else(|e| {
            tracing::warn!("step pools: reading the pools failed: {e}");
            Self::default()
        })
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
        let up = ancestors(conn, run_id)?;
        let ancestor = up.iter().skip(1).find_map(|id| self.held.get(id));
        let root = up.last().map_or(run_id, String::as_str);
        Ok(ancestor.or_else(|| self.trees.get(root)).cloned())
    }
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

/// Every running step that is in no pool, of every run that hasn't ended (dry runs left out),
/// ordered by when it started. A `call workflow` or `foreach` step is left out: its child runs'
/// steps are the ones that run.
pub fn unpooled_steps(conn: &Connection, views: &[PoolView]) -> Result<Vec<UnpooledStep>> {
    let pools = StepPools::read(conn, views)?;
    let config = Config::default();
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
    let mut out = Vec::new();
    for (run_id, step, since) in running {
        if pools.pool_of(conn, &run_id, &step)?.is_some() {
            continue;
        }
        let root = ancestors(conn, &run_id)?
            .pop()
            .unwrap_or_else(|| run_id.clone());
        let about = run_about(conn, &config, &root);
        out.push(UnpooledStep {
            repo: about.repo,
            ticket: about.ticket,
            workflow: about.workflow.unwrap_or_default(),
            run_id,
            step,
            since,
        });
    }
    Ok(out)
}

/// [`unpooled_steps`] with the pools as they are now. A database whose pools can't be read has
/// every running step in none.
pub fn unpooled_steps_now(conn: &Connection) -> Result<Vec<UnpooledStep>> {
    let views = Stores::on(conn)
        .and_then(|stores| stores.pool_views(Utc::now()))
        .unwrap_or_else(|e| {
            tracing::warn!("unpooled steps: reading the pools failed: {e}");
            Vec::new()
        });
    unpooled_steps(conn, &views)
}

/// `run_id` and its ancestors, the root last.
fn ancestors(conn: &Connection, run_id: &str) -> Result<Vec<String>> {
    let mut stmt =
        conn.prepare_cached(&format!("{ANCESTORS_CTE} SELECT id FROM up ORDER BY depth"))?;
    let ids = stmt
        .query_map(named_params! { ":id": run_id }, |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(ids)
}

/// The run of the item `item_id`'s phase `phase`, which works under the item's place.
fn phase_run(conn: &Connection, item_id: &str, phase: &str) -> Result<Option<String>> {
    let Some(item) = find_item(conn, item_id)? else {
        return Ok(None);
    };
    Ok(match phase {
        CHECK_PHASE => item.check.and_then(|check| check.run_id),
        RUN_PHASE => item.workflow_run_id,
        MERGE_PHASE => item.merge_run_id,
        _ => None,
    })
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
            let place = self.store.acquire(pool, &holder, 0, day, Utc::now());
            place.unwrap().is_some()
        }

        fn views(&self) -> Vec<PoolView> {
            Stores::on(&self.conn)
                .unwrap()
                .pool_views(Utc::now())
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
        assert_eq!(unpooled_steps_now(&db.conn).unwrap(), unpooled);

        // A step that ends leaves the list.
        db.conn
            .execute(
                "UPDATE workflow_run_steps SET status = 'completed' WHERE workflow_run_id = 'r2'",
                [],
            )
            .unwrap();
        assert_eq!(unpooled_steps(&db.conn, &db.views()).unwrap().len(), 1);
    }
}
