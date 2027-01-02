//! The acceptance tests of the queue on runkon-queue (#4021): the runner `conductor queue run`
//! starts, on a database file with the real stores, beside engines that a [`World`] plays.
//!
//! [`Engines`] does to the stores what the engines of a queue's runs do: it takes and renews
//! leases and pool places, opens gates, suspends a run that finds its pool full, and dies. Only
//! the work of the steps, git and GitHub are left out.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Duration, Utc};
use runkon_flow::traits::persistence::{
    GateStepInfo, LeaseStore as _, NewStep, RunStatusWrite, RunStore as _, StepStore as _,
    StepUpdate,
};
use runkon_flow::types::{GatePlace, NO_AGENT_POOL};
use runkon_pool::{Holder, Place, PoolCapacity, PoolKey, PoolStatus, PoolStore as _};
use runkon_queue::{ResumeReason, RunResume, RunStart, RunnerStore as _};
use rusqlite::{named_params, Connection};

use super::super::item::{merge_pool, AGENT_POOL, CHECK_POOL, COMPUTE_POOL, EXTERNAL_POOL};
use super::super::pool_store::RunPoolStore;
use super::super::run_loop::{self, Started};
use super::super::{DriverReport, QueueDriver, QueueLauncher, RunRequest};
use super::{decision, FakeBaseCheck, FakeLookup, GitHub};
use crate::agent::AgentManager;
use crate::config::Config;
use crate::db::{open_database, query_collect};
use crate::error::{ConductorError, Result};
use crate::needs_you::needs_you;
use crate::queue::follow_up::{CheckOutcome, PendingCheck};
use crate::queue::ops::{ItemFilter, SettledQueue};
use crate::queue::pools;
use crate::queue::runner::{clear_holds, runner_status, MERGE_WORKFLOW};
use crate::queue::store::Stores;
use crate::queue::{
    add_items_checked, answer_gate, find_repo, get_item, insert_item_in_state, list_items,
    move_items_to, run_wait_for, snapshot, wait_for_queue, AfterAnswer, GateAnswer, QueueItem,
    QueuePlace, QueueState, QueueWaitOptions, QueueWaitOutcome, StatusEntry, DEFAULT_WORKFLOW,
};
use crate::repo::Repo;
use crate::test_helpers::{
    insert_blocks_edge, insert_test_repo, insert_test_step_output, insert_test_worktree,
    make_ticket, open_test_db_file, seed_workflow_run_on_worktree,
};
use crate::tickets::{Ticket, TicketSyncer};
use crate::usage::admission::AdmissionDecision;
use crate::waits::{ResourceWait, Subject, Wait};
use crate::workflow::engine_store::ConductorPersistence;
use crate::workflow::{
    get_workflow_run, ConductorWorkflowRun, GateKind, GateWait, WaitingOn, WorkflowRunStatus,
    WorkflowStepStatus,
};
use crate::worktree::{MergedWorktreeCleanup, Worktree, WorktreeManager};

mod assigned_pools;
mod priority;

/// An engine's lease on its run, as in [`runkon_flow::types::WorkflowExecConfig`].
const LEASE_SECS: i64 = 30;

/// A `verify-and-merge` whose runs give their place up at a gate: it has the step that brings a
/// moved base in afterwards.
const MERGE_DEF: &str = r#"workflow verify-and-merge {
  meta {
    description = "test"
    trigger = "manual"
    targets = ["worktree"]
  }
  inputs {
    sign_off default = "false"
  }
  script check {
    run = "true.sh"
  }
  script sync-base {
    run = "true.sh"
  }
}
"#;

// ---------------------------------------------------------------------------------------
// The engines
// ---------------------------------------------------------------------------------------

/// What a run is started or resumed with about the pools. The default is that of a run outside
/// the queue, which takes no place.
#[derive(Debug, Clone, Default)]
struct Places {
    start: Option<Place>,
    gate: Option<GatePlace>,
    agent_pool: Option<PoolKey>,
    priority: i64,
}

/// The engine that has a run.
struct Engine {
    token: String,
    generation: i64,
    parent: Option<String>,
    places: Places,
    /// The run's own place.
    place: Option<Place>,
}

#[derive(Default)]
struct EngineState {
    now: DateTime<Utc>,
    live: HashMap<String, Engine>,
    tokens: u32,
    steps: i64,
    /// The last gate of each run.
    gates: HashMap<String, GateWait>,
    /// Each run created: the item, the workflow and the run.
    created: Vec<(String, String, String)>,
    /// Each run started.
    started: Vec<String>,
    resumes: Vec<(String, RunResume)>,
    /// The process of the next start dies before it takes the run.
    lose_start: bool,
    /// Resumed runs get no engine until [`Engines::arrive`].
    slow: bool,
    /// No process can be started for a resume.
    refuse_resumes: bool,
    on_their_way: Vec<(String, RunResume)>,
    /// Usage refuses every start until then.
    refused_until: Option<DateTime<Utc>>,
    /// How often usage was asked.
    asked: usize,
}

struct Engines {
    store: ConductorPersistence,
    pools: RunPoolStore,
    /// [`MERGE_DEF`] as a run stores it.
    merge_snapshot: String,
    state: Mutex<EngineState>,
    /// What the merged cleanup's thread calls before it returns ([`World::on_clean`]). Apart from
    /// `state`, so that a hook that blocks never holds the lock the test's polls need.
    on_clean: Mutex<Option<CleanHook>>,
}

/// A hook of [`Engines::on_clean`].
type CleanHook = Arc<dyn Fn() + Send + Sync>;

fn place_lease() -> Duration {
    Duration::seconds(LEASE_SECS)
}

/// The unfinished runs below `root`, each with its parent, a parent before its children.
fn nested_runs(conn: &Connection, root: &str) -> Vec<(String, String)> {
    query_collect(
        conn,
        "WITH RECURSIVE down(id, depth) AS (
           SELECT id, 1 FROM workflow_runs WHERE parent_workflow_run_id = :root
           UNION ALL
           SELECT r.id, d.depth + 1
           FROM workflow_runs r JOIN down d ON r.parent_workflow_run_id = d.id
         )
         SELECT r.id, r.parent_workflow_run_id FROM workflow_runs r JOIN down d ON d.id = r.id
         WHERE r.status NOT IN ('completed', 'failed', 'cancelled', 'stopped')
         ORDER BY d.depth",
        named_params! { ":root": root },
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

impl Engines {
    fn new(db: &Path) -> Self {
        let def = crate::workflow::parse_workflow_str(MERGE_DEF, "<test>").unwrap();
        Engines {
            store: ConductorPersistence::new(Arc::new(Mutex::new(open_database(db).unwrap()))),
            // As a run's engine opens it.
            pools: RunPoolStore::open(db, &Config::default().queue).unwrap(),
            merge_snapshot: serde_json::to_string(&def).unwrap(),
            // The real clock (#4448), as in [`World::with`]: the reapers the tests run read it.
            state: Mutex::new(EngineState {
                now: Utc::now(),
                ..EngineState::default()
            }),
            on_clean: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, EngineState> {
        self.state.lock().unwrap()
    }

    /// It is `now` for the engines.
    fn at(&self, now: DateTime<Utc>) {
        self.state().now = now;
    }

    /// An engine takes the run `run_id`, below `parent`.
    fn take(&self, run_id: &str, parent: Option<&str>, places: Places) {
        let mut state = self.state();
        state.tokens += 1;
        let (now, token) = (state.now, format!("engine-{}", state.tokens));
        let generation = self
            .store
            .acquire_lease(run_id, &token, LEASE_SECS, now)
            .unwrap()
            .unwrap_or_else(|| panic!("run {run_id} has an engine already"));
        let written = self
            .store
            .update_run_status_fenced(
                run_id,
                &token,
                generation,
                WorkflowRunStatus::Running,
                None,
                None,
                now,
            )
            .unwrap();
        assert_eq!(written, RunStatusWrite::Applied, "run {run_id}");
        let place = places.start.as_ref().map(|place| {
            self.pools
                .transfer(place, &Holder::run(run_id, "start"), place_lease(), now)
                .unwrap()
                .applied()
                .unwrap_or_else(|| panic!("run {run_id}'s place was gone"))
        });
        let engine = Engine {
            token,
            generation,
            parent: parent.map(str::to_string),
            places,
            place,
        };
        state.live.insert(run_id.to_string(), engine);
    }

    /// Renew what the live engines hold at `now`.
    fn renew(&self, now: DateTime<Utc>) {
        let mut state = self.state();
        state.now = now;
        for (run_id, engine) in &mut state.live {
            let renewed = self
                .store
                .acquire_lease(run_id, &engine.token, LEASE_SECS, now)
                .unwrap();
            assert_eq!(renewed, Some(engine.generation), "run {run_id}'s lease");
            if let Some(place) = engine.place.take() {
                let renewed = self.pools.renew(&place, place_lease(), now).unwrap();
                engine.place = renewed.applied();
                assert!(engine.place.is_some(), "run {run_id}'s place was reaped");
            }
        }
    }

    /// The process that has `runs` is killed.
    fn kill(&self, runs: &[&str]) {
        let mut state = self.state();
        for run in runs {
            assert!(state.live.remove(*run).is_some(), "run {run} has no engine");
        }
    }

    /// The engine of `run_id` gets to an agent step. False when its pool is full: the run tree is
    /// suspended then and has no engine left.
    fn enter(&self, run_id: &str, step: &str) -> bool {
        self.enter_pool(run_id, step, None)
    }

    /// [`Self::enter`] for a script step with a place in the pool `named`. A place of the run's
    /// own in another pool is given back first, as the engine does.
    fn enter_pool(&self, run_id: &str, step: &str, named: Option<&PoolKey>) -> bool {
        let mut state = self.state();
        let now = state.now;
        let engine = state
            .live
            .get_mut(run_id)
            .unwrap_or_else(|| panic!("run {run_id} has no engine"));
        let of_item = engine.places.gate.as_ref().filter(|_| named.is_none());
        // A merge's agent steps have no pool.
        let agent_pool = engine.places.agent_pool.as_ref();
        let agent_pool = agent_pool.filter(|pool| pool.as_str() != NO_AGENT_POOL);
        let (pool, holder, priority) = match (of_item, named.or(agent_pool)) {
            (Some(gate), _) => (gate.pool.clone(), gate.holder.clone(), gate.priority),
            (None, Some(pool)) => {
                let holder = Holder::run(run_id, step);
                (pool.clone(), holder, engine.places.priority)
            }
            (None, None) => return true,
        };
        let items = of_item.is_some();
        if engine.place.as_ref().is_some_and(|held| held.pool != pool) {
            let held = engine.place.take().unwrap();
            let released = self.pools.release(&held).unwrap();
            assert!(released.is_applied(), "run {run_id}'s place was gone");
        }
        let place = self
            .pools
            .acquire(&pool, &holder, priority, place_lease(), now)
            .unwrap();
        if place.is_some() {
            // The item's place is the runner's to renew.
            if !items {
                engine.place = place;
            }
            return true;
        }
        let wait = WaitingOn::Resource {
            run_id: run_id.to_string(),
            pool,
            step: step.to_string(),
            since: now.to_rfc3339(),
        };
        self.wait(engine, run_id, &wait);
        let mut next = Some(run_id.to_string());
        while let Some(id) = next {
            let engine = state.live.remove(&id).unwrap();
            assert!(engine.place.is_none(), "run {id} waits with a place");
            let released = self
                .store
                .release_lease(&id, &engine.token, engine.generation)
                .unwrap();
            assert!(released, "run {id}'s lease");
            next = engine.parent;
        }
        false
    }

    fn wait(&self, engine: &Engine, run_id: &str, wait: &WaitingOn) {
        let waits = self
            .store
            .set_run_waiting(run_id, &engine.token, engine.generation, wait)
            .unwrap();
        assert!(waits, "run {run_id} couldn't wait");
    }

    /// The engine of `run_id` ends its agent step and goes on to one that needs no place.
    fn leave(&self, run_id: &str) {
        let mut state = self.state();
        let engine = state.live.get_mut(run_id).unwrap();
        if let Some(place) = engine.place.take() {
            let released = self.pools.release(&place).unwrap();
            assert!(released.is_applied(), "run {run_id}'s place was gone");
        }
    }

    /// `run_id` gets to the gate `name`, which a person answers. Returns the gate's step.
    fn open_gate(&self, run_id: &str, name: &str) -> String {
        self.leave(run_id);
        let mut state = self.state();
        state.steps += 1;
        let (now, position) = (state.now, state.steps);
        let engine = &state.live[run_id];
        let step = NewStep {
            generation: engine.generation,
            workflow_run_id: run_id.to_string(),
            step_name: name.to_string(),
            role: "gate".to_string(),
            can_commit: false,
            position,
            iteration: 0,
            retry_count: Some(0),
            gate: Some(GateStepInfo {
                gate_type: GateKind::HumanApproval,
                prompt: None,
                timeout_secs: None,
                options: Vec::new(),
            }),
            script: None,
        };
        let step_id = self.store.insert_step(step, now).unwrap();
        let waits = StepUpdate {
            generation: engine.generation,
            status: WorkflowStepStatus::Waiting,
            child_run_id: None,
            result_text: None,
            context_out: None,
            markers_out: None,
            retry_count: None,
            structured_output: None,
            step_error: None,
            output_file: None,
            failure_cause: None,
        };
        self.store.update_step(&step_id, waits, now).unwrap();
        let gate = GateWait {
            run_id: run_id.to_string(),
            step_id: Some(step_id.clone()),
            gate_name: name.to_string(),
            kind: GateKind::HumanApproval,
            prompt: None,
            options: Vec::new(),
            approvals_needed: None,
            since: now.to_rfc3339(),
        };
        self.wait(engine, run_id, &WaitingOn::Person(gate.clone()));
        if let Some(item_place) = &engine.places.gate {
            let pool = self.pool_at(&item_place.pool, now);
            let held = pool.into_iter().flat_map(|pool| pool.places);
            for place in held.filter(|place| place.holder.same_as(&item_place.holder)) {
                assert!(self.pools.release(&place).unwrap().is_applied());
            }
        }
        state.gates.insert(run_id.to_string(), gate);
        step_id
    }

    /// The engine of `run_id` sees that its gate was answered.
    fn see_answer(&self, run_id: &str) {
        let state = self.state();
        let engine = &state.live[run_id];
        let goes_on = self
            .store
            .clear_run_waiting(run_id, &engine.token, engine.generation)
            .unwrap();
        assert!(goes_on, "run {run_id} wasn't waiting");
    }

    /// `run_id`, which was just taken again, waits at its gate once more if nobody answered that.
    fn back_at_gate(&self, run_id: &str) -> bool {
        let state = self.state();
        let Some(gate) = state.gates.get(run_id) else {
            return false;
        };
        let steps = self.store.get_steps(run_id).unwrap();
        let open = steps.iter().any(|step| {
            Some(&step.id) == gate.step_id.as_ref() && step.status == WorkflowStepStatus::Waiting
        });
        if open {
            let wait = WaitingOn::Person(gate.clone());
            self.wait(&state.live[run_id], run_id, &wait);
        }
        open
    }

    /// The engine of `run_id` ends it as completed.
    fn finish(&self, run_id: &str) {
        self.leave(run_id);
        let mut state = self.state();
        let now = state.now;
        let engine = state.live.remove(run_id).unwrap();
        let (token, generation) = (&engine.token, engine.generation);
        let written = self
            .store
            .update_run_status_fenced(
                run_id,
                token,
                generation,
                WorkflowRunStatus::Completed,
                None,
                None,
                now,
            )
            .unwrap();
        assert_eq!(written, RunStatusWrite::Applied, "run {run_id}");
        assert!(self.store.release_lease(run_id, token, generation).unwrap());
    }

    /// A new engine takes the run tree of `run_id` for `resume`, and goes on where it was.
    fn bring_back(&self, conn: &Connection, run_id: &str, resume: &RunResume) {
        let waited = match &run(conn, run_id).waiting_on {
            Some(WaitingOn::Resource {
                run_id, pool, step, ..
            }) => Some((run_id.clone(), step.clone(), pool.clone())),
            _ => None,
        };
        let places = Places {
            start: resume.start_place.clone(),
            gate: resume.gate_place.clone(),
            agent_pool: resume.agent_pool.clone(),
            priority: resume.pool_priority,
        };
        let mut tree = vec![run_id.to_string()];
        self.take(run_id, None, places.clone());
        for (nested, parent) in nested_runs(conn, run_id) {
            let places = Places {
                start: None,
                ..places.clone()
            };
            self.take(&nested, Some(&parent), places);
            tree.push(nested);
        }
        if tree.iter().any(|run| self.back_at_gate(run)) {
            // It has no place there.
            self.leave(run_id);
            return;
        }
        let went_on = match waited {
            Some((at, step, pool)) => {
                let own = resume.agent_pool.as_ref() == Some(&pool)
                    || resume.gate_place.as_ref().is_some_and(|g| g.pool == pool);
                self.enter_pool(&at, &step, (!own).then_some(&pool))
            }
            None => self.enter(&tree[tree.len() - 1], "again"),
        };
        assert!(
            went_on || resume.reason == ResumeReason::Died,
            "run {run_id} was resumed without its place"
        );
    }

    /// The engines of the runs resumed meanwhile get going.
    fn arrive(&self, conn: &Connection) {
        let resumed = std::mem::take(&mut self.state().on_their_way);
        for (run_id, resume) in resumed {
            self.bring_back(conn, &run_id, &resume);
        }
    }

    fn is_live(&self, run_id: &str) -> bool {
        self.state().live.contains_key(run_id)
    }

    /// Whether `run_id` is at an agent step, in a place of its own.
    fn has_place(&self, run_id: &str) -> bool {
        let state = self.state();
        state.live.get(run_id).is_some_and(|e| e.place.is_some())
    }

    fn resumes_of(&self, run_id: &str) -> Vec<ResumeReason> {
        let state = self.state();
        let of_run = state.resumes.iter().filter(|(run, _)| run == run_id);
        of_run.map(|(_, resume)| resume.reason.clone()).collect()
    }

    fn created_of(&self, workflow: &str) -> Vec<String> {
        let state = self.state();
        let of_workflow = state.created.iter().filter(|(_, w, _)| w == workflow);
        of_workflow.map(|(item, ..)| item.clone()).collect()
    }

    fn pool(&self, pool: &PoolKey) -> Option<PoolStatus> {
        let now = self.state().now;
        self.pool_at(pool, now)
    }

    /// [`Self::pool`] for a caller that has the state locked, at `now`.
    fn pool_at(&self, pool: &PoolKey, now: DateTime<Utc>) -> Option<PoolStatus> {
        let status = self.pools.status(now).unwrap();
        status.into_iter().find(|status| status.pool == *pool)
    }

    fn places(&self, pool: &PoolKey) -> Vec<Place> {
        let status = self.pool(pool);
        status.map_or_else(Vec::new, |status| status.places)
    }

    /// The ids of the runs and items with a place in `pool`.
    fn holders(&self, pool: &PoolKey) -> Vec<String> {
        let places = self.places(pool);
        places.iter().map(|p| p.holder.id().to_string()).collect()
    }
}

impl QueueLauncher for Engines {
    fn admit(
        &self,
        _: &Connection,
        _: &Config,
        workflow: &str,
        _: &Repo,
    ) -> Result<AdmissionDecision> {
        let mut state = self.state();
        state.asked += 1;
        match state.refused_until {
            Some(until) => Err(ConductorError::UsageAdmissionRefused(Box::new(decision(
                workflow,
                false,
                Some(until),
            )))),
            None => Ok(decision(workflow, true, None)),
        }
    }

    fn admit_resume(
        &self,
        _: &Connection,
        _: &Config,
        _: &ConductorWorkflowRun,
    ) -> Result<Option<AdmissionDecision>> {
        Ok(None)
    }

    fn create_worktree(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
    ) -> Result<Worktree> {
        let id = worktree(conn, &item.ticket_source_id);
        WorktreeManager::new(conn, config).get_by_id(&id)
    }

    fn create_run(
        &self,
        conn: &Connection,
        _: &Config,
        request: &RunRequest<'_>,
    ) -> Result<String> {
        let worktree = request.worktree.map(|w| w.id.as_str());
        let agent = AgentManager::new(conn).create_run(worktree, "workflow", None)?;
        let merges = request.workflow == MERGE_WORKFLOW;
        let run = crate::workflow::create_workflow_run_with_targets(
            conn,
            request.workflow,
            worktree,
            Some(&request.item.ticket_id),
            Some(&request.repo.id),
            &agent.id,
            false,
            "manual",
            merges.then_some(self.merge_snapshot.as_str()),
            None,
            None,
        )?
        .id
        .clone();
        self.state().created.push((
            request.item.id.clone(),
            request.workflow.to_string(),
            run.clone(),
        ));
        Ok(run)
    }

    fn start_run(
        &self,
        _: &Connection,
        run_id: &str,
        start: &RunStart,
        _: Option<&std::path::Path>,
    ) -> Result<()> {
        let lost = {
            let mut state = self.state();
            state.started.push(run_id.to_string());
            std::mem::take(&mut state.lose_start)
        };
        if lost {
            return Ok(());
        }
        let places = Places {
            start: start.start_place.clone(),
            gate: start.gate_place.clone(),
            agent_pool: start.agent_pool.clone(),
            priority: start.pool_priority,
        };
        self.take(run_id, None, places);
        self.enter(run_id, "start");
        Ok(())
    }

    fn resume_run(
        &self,
        conn: &Connection,
        run_id: &str,
        resume: &RunResume,
        _: Option<&std::path::Path>,
    ) -> Result<()> {
        let slow = {
            let mut state = self.state();
            if state.refuse_resumes {
                return Err(ConductorError::Workflow("no process".into()));
            }
            let resumed = (run_id.to_string(), resume.clone());
            state.resumes.push(resumed.clone());
            if state.slow {
                state.on_their_way.push(resumed);
            }
            state.slow
        };
        if !slow {
            self.bring_back(conn, run_id, resume);
        }
        Ok(())
    }

    fn pr_number(&self, _: &Repo, _: &str) -> Option<i64> {
        Some(42)
    }

    fn ticket_fingerprint(&self, _: &Repo, item: &QueueItem) -> Result<String> {
        Ok(format!("fp-{}", item.ticket_source_id))
    }

    fn fetch_base(&self, _: &Repo, _: &str) -> Option<String> {
        None
    }

    fn sync_checkout(&self, _: &Repo) -> Vec<String> {
        Vec::new()
    }

    fn merge_base(&self, _: &QueueItem, _: &Worktree) -> Result<()> {
        Ok(())
    }

    fn start_base_check(&self, _: &QueueItem, _: &Worktree) -> Result<Box<dyn PendingCheck>> {
        let passed = CheckOutcome::Passed { note: None };
        Ok(Box::new(FakeBaseCheck(Arc::new(Mutex::new(Some(passed))))))
    }

    /// The worktrees have no folders. Calls the hook of [`World::on_clean`] first, if one is set.
    fn clean_merged(&self, _: &Connection, _: &Config, _: &str) -> Result<MergedWorktreeCleanup> {
        let hook = self.on_clean.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook();
        }
        Ok(MergedWorktreeCleanup::AlreadyGone)
    }

    /// No `origin` to read: a base only changes through the queue's merges here.
    fn remote_head(&self, _: &Repo, _: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// No PR heads to try a merge with (#4587): nothing waits for a conflict here.
    fn pr_head(&self, _: &Repo, _: &str) -> Result<Option<String>> {
        Ok(None)
    }
}

// ---------------------------------------------------------------------------------------
// The world
// ---------------------------------------------------------------------------------------

/// The queue of the repo `alpha` with its runner and the engines of its runs.
struct World {
    dir: tempfile::TempDir,
    /// Alpha's checkout.
    _alpha: tempfile::TempDir,
    config: Config,
    conn: Connection,
    engines: Arc<Engines>,
    /// What the runner's lookup hears from GitHub.
    github: Arc<Mutex<GitHub>>,
    driver: RefCell<QueueDriver>,
    now: Cell<DateTime<Utc>>,
    /// The pools whose size goes below what is taken ([`World::expect_over`]), with how many
    /// places each may still have taken.
    over: RefCell<HashMap<PoolKey, usize>>,
}

impl Drop for World {
    /// The fields, `dir` with the database among them, are dropped only after this returns. A
    /// thread of the driver that still has the database open would otherwise leave its `-wal`
    /// and `-shm` behind (#4682, as #4461 for `Fixture`).
    fn drop(&mut self) {
        self.wait_for_threads();
    }
}

fn agent_pool() -> PoolKey {
    PoolKey::new(AGENT_POOL)
}

fn granted(pool: PoolKey) -> ResumeReason {
    ResumeReason::Granted { pool }
}

/// The ticket `n` of `alpha`, which is made when it doesn't exist.
fn ticket(conn: &Connection, n: &str) -> Ticket {
    let syncer = TicketSyncer::new(conn);
    syncer
        .upsert_tickets("r1", &[make_ticket(n, &format!("ticket {n}"))])
        .unwrap();
    syncer.get_by_source_id("r1", n).unwrap()
}

/// The worktree of ticket `n`, which is made when it doesn't exist.
fn worktree(conn: &Connection, n: &str) -> String {
    let id = format!("w-{n}");
    let known: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM worktrees WHERE id = ?1)",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    if !known {
        let path = format!("/tmp/queue-acceptance-test/{id}");
        insert_test_worktree(conn, &id, "r1", &format!("feat-{n}"), &path);
    }
    id
}

/// A run of `workflow` in ticket `n`'s worktree that no engine took yet.
fn new_run(conn: &Connection, n: &str, workflow: &str, parent: Option<&str>) -> String {
    let worktree = worktree(conn, n);
    seed_workflow_run_on_worktree(
        conn,
        &worktree,
        workflow,
        WorkflowRunStatus::Pending,
        parent,
        None,
    )
}

fn run(conn: &Connection, run_id: &str) -> ConductorWorkflowRun {
    get_workflow_run(conn, run_id).unwrap().unwrap()
}

/// Give `run_id` a `review-pr` child that approved its PR.
fn approve_review(conn: &Connection, worktree: &str, run_id: &str) {
    let review = seed_workflow_run_on_worktree(
        conn,
        worktree,
        "review-pr",
        WorkflowRunStatus::Completed,
        Some(run_id),
        None,
    );
    insert_test_step_output(
        conn,
        &format!("{review}-agg"),
        &review,
        "review-aggregator",
        "actor",
        0,
        "2026-01-01T00:00:00Z",
        "[]",
        r#"{"markers":[],"context":"c","overall_approved":true}"#,
    );
}

/// Start the queue runner of `conn`'s database, as `conductor queue run` does.
fn start_runner(conn: &Connection, config: &Config, engines: &Arc<Engines>) -> Started {
    start_runner_with(conn, config, engines, Arc::default())
}

/// [`start_runner`], with its lookup asking `github`.
fn start_runner_with(
    conn: &Connection,
    config: &Config,
    engines: &Arc<Engines>,
    github: Arc<Mutex<GitHub>>,
) -> Started {
    run_loop::start_driver(
        conn,
        config,
        engines.clone(),
        Box::new(FakeLookup(github)),
        std::process::id(),
        "test",
    )
    .unwrap()
}

impl World {
    /// An empty queue with places for `slots` ticket runs.
    fn new(slots: u32) -> Self {
        let mut config = Config::default();
        config.queue.max_concurrent = slots;
        Self::with(config, |_, _| {})
    }

    /// A runner started on the database that `seed` filled, once it was opened again.
    fn with(config: Config, seed: impl FnOnce(&Connection, &Engines)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("conductor.db");
        let alpha = tempfile::tempdir().unwrap();
        let workflows = alpha.path().join(".conductor").join("workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(workflows.join("verify-and-merge.wf"), MERGE_DEF).unwrap();

        let conn = open_test_db_file(&db);
        insert_test_repo(&conn, "r1", "alpha", alpha.path().to_str().unwrap());
        let engines = Arc::new(Engines::new(&db));
        seed(&conn, &engines);
        drop(conn);

        let conn = open_database(&db).unwrap();
        let github: Arc<Mutex<GitHub>> = Arc::default();
        let Started::Runner(driver) = start_runner_with(&conn, &config, &engines, github.clone())
        else {
            panic!("no runner is live yet");
        };
        // The real clock, read once per world (#4448): `reap` runs the product's reapers, which
        // read the machine's clock themselves. The polls go on from it at the world's own time,
        // which only runs ahead of it, and the reapers' limits are a minute or more, so a clock
        // set back by seconds makes the leases look fresher, never stale.
        let now = Utc::now();
        engines.at(now);
        World {
            dir,
            _alpha: alpha,
            config,
            conn,
            engines,
            github,
            driver: RefCell::new(*driver),
            now: Cell::new(now),
            over: RefCell::default(),
        }
    }

    /// Wait until the threads the driver started have ended, with their database connections,
    /// through the same wait as [`super::Fixture`]. Takes no result, so it doesn't move the queue
    /// on.
    fn wait_for_threads(&self) {
        self.driver.borrow().wait_for_threads();
    }

    /// Run `next` in place of the driver, once the old one's threads have ended: they aren't
    /// waited for once it is gone.
    fn replace_driver(&self, next: QueueDriver) {
        self.wait_for_threads();
        *self.driver.borrow_mut() = next;
    }

    /// Have the merged cleanup's thread call `hook` before it returns.
    fn on_clean(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.engines.on_clean.lock().unwrap() = Some(Arc::new(hook));
    }

    /// Queue ticket `n` into `main`. Returns its item.
    fn add(&self, n: &str) -> String {
        self.add_with(n, false)
    }

    /// [`Self::add`], with its ready check due when `check` says so.
    fn add_with(&self, n: &str, check: bool) -> String {
        let repo = find_repo(&self.conn, &self.config, "alpha").unwrap();
        let tickets = [ticket(&self.conn, n)];
        let workflow = DEFAULT_WORKFLOW;
        let report =
            add_items_checked(&self.conn, &repo, &tickets, "main", workflow, check).unwrap();
        report.added[0].id.clone()
    }

    /// One poll, a second after the last.
    fn poll(&self) -> DriverReport {
        self.poll_after(1)
    }

    /// One poll, `secs` after the last. The live engines renew their leases right before it.
    fn poll_after(&self, secs: i64) -> DriverReport {
        let now = self.now.get() + Duration::seconds(secs);
        self.now.set(now);
        self.engines.renew(now);
        let report = self.driver.borrow_mut().poll(now).unwrap();
        assert_eq!(report.errors, Vec::<String>::new());
        self.assert_pools_fit();
        report
    }

    /// Let `secs` pass, with polls often enough that no live lease runs out.
    fn wait(&self, secs: i64) {
        let mut left = secs;
        while left > 0 {
            let step = left.min(20);
            self.poll_after(step);
            left -= step;
        }
    }

    /// Poll until three polls in a row move nothing.
    fn settle(&self) {
        let mut quiet = 0;
        for _ in 0..40 {
            let report = self.poll();
            let poll = &report.poll;
            let moved = !poll.started.is_empty()
                || !poll.resumed.is_empty()
                || !poll.resumed_dead.is_empty()
                || poll.advanced > 0
                || !report.base_checks.is_empty();
            quiet = if moved { 0 } else { quiet + 1 };
            if quiet == 3 {
                return;
            }
        }
        panic!("the queue never settled");
    }

    /// What every `conductor` command and the app's server run now and then.
    fn reap(&self) {
        crate::workflow::run_workflow_maintenance(&self.conn);
        AgentManager::new(&self.conn).reap_orphaned_runs().unwrap();
        crate::workflow::reap_orphaned_workflow_runs(&self.conn).unwrap();
        crate::workflow::reap_stale_workflow_runs(&self.conn, 60).unwrap();
    }

    /// No pool has more places taken than it has. One from [`Self::expect_over`] may only have
    /// fewer taken from poll to poll until it fits again, and has to fit from then on.
    fn assert_pools_fit(&self) {
        let mut over = self.over.borrow_mut();
        for status in self.engines.pools.status(self.now.get()).unwrap() {
            // A pool with no limit fits any number.
            let Some(capacity) = pools::limit_of(&status.size) else {
                continue;
            };
            let capacity = usize::try_from(capacity).unwrap();
            let taken = status.places.len();
            let allowed = over.get(&status.pool).copied().unwrap_or(capacity);
            assert!(taken <= capacity.max(allowed), "{status:?}");
            if let Some(allowed) = over.get_mut(&status.pool) {
                *allowed = taken;
            }
        }
    }

    /// The size of `pool` is about to go below what is taken now, which its holders keep.
    fn expect_over(&self, pool: &PoolKey) {
        let taken = self.engines.places(pool).len();
        self.over.borrow_mut().insert(pool.clone(), taken);
    }

    /// `conductor queue pool set agent <capacity>`, with `--for`.
    fn set_agents(&self, capacity: u32, for_: Option<&str>) {
        let ops = pools::open_pools_of(&self.conn).unwrap();
        pools::set_pool_size(&ops, AGENT_POOL, capacity, for_, self.now.get()).unwrap();
    }

    /// `conductor queue pool reset agent`.
    fn reset_agents(&self) {
        let ops = pools::open_pools_of(&self.conn).unwrap();
        let reset = pools::reset_pool_size(&ops, AGENT_POOL, self.now.get()).unwrap();
        assert!(reset.had_override);
    }

    fn is_started(&self, id: &str) -> bool {
        self.item(id).workflow_run_id.is_some()
    }

    fn item(&self, id: &str) -> QueueItem {
        get_item(&self.conn, id).unwrap()
    }

    fn run_of(&self, id: &str) -> String {
        self.item(id).workflow_run_id.unwrap()
    }

    fn merge_run_of(&self, id: &str) -> String {
        self.item(id).merge_run_id.unwrap()
    }

    fn status(&self, run_id: &str) -> WorkflowRunStatus {
        run(&self.conn, run_id).status.clone()
    }

    /// The item as `queue status` shows it.
    fn entry(&self, id: &str) -> StatusEntry {
        let entries = snapshot(&self.conn, &self.config).unwrap();
        entries.into_iter().find(|e| e.item.id == id).unwrap()
    }

    /// How many resumes of `run_id` count towards the cap.
    fn counted_resumes(&self, run_id: &str) -> u32 {
        let stores = Stores::on(&self.conn).unwrap();
        stores.queue.run_resumes(run_id).unwrap()
    }

    /// A run `parent` starts with `call workflow`, for which it gives its own place back.
    fn start_child(&self, n: &str, parent: &str, workflow: &str) -> String {
        self.engines.leave(parent);
        let child = new_run(&self.conn, n, workflow, Some(parent));
        let places = Places {
            start: None,
            ..self.engines.state().live[parent].places.clone()
        };
        self.engines.take(&child, Some(parent), places);
        child
    }

    /// A person approves the gate `step` of `run_id`.
    fn answer(&self, run_id: &str, step: &str) -> AfterAnswer {
        let answer = GateAnswer::Approve {
            feedback: None,
            selections: None,
        };
        answer_gate(
            &self.conn,
            run_id,
            Some(step),
            "me",
            answer,
            crate::queue::Actor::Person,
        )
        .unwrap()
        .after
    }

    /// A person rejects the gate `step` of `run_id`, which starts another round.
    fn reject(&self, run_id: &str, step: &str) -> AfterAnswer {
        let answer = GateAnswer::Reject {
            feedback: Some("another round"),
        };
        answer_gate(
            &self.conn,
            run_id,
            Some(step),
            "me",
            answer,
            crate::queue::Actor::Person,
        )
        .unwrap()
        .after
    }

    /// The ticket run of `id` completes with an approved review.
    fn finish_run(&self, id: &str) {
        let item = self.item(id);
        let run_id = item.workflow_run_id.unwrap();
        approve_review(&self.conn, &item.worktree_id.unwrap(), &run_id);
        self.engines.finish(&run_id);
    }

    /// Let the engines of `ids` finish their runs as soon as they have them, until every one of
    /// the items is merged.
    fn merge_all(&self, ids: &[&String]) {
        for _ in 0..80 {
            let items: Vec<QueueItem> = ids.iter().map(|id| self.item(id)).collect();
            if items.iter().all(|item| item.state == QueueState::Merged) {
                return;
            }
            for item in items {
                let is_live = |run: &Option<String>| {
                    run.as_ref().is_some_and(|run| self.engines.is_live(run))
                };
                match item.state {
                    QueueState::Running if is_live(&item.workflow_run_id) => {
                        self.finish_run(&item.id);
                    }
                    QueueState::Merging if is_live(&item.merge_run_id) => {
                        self.engines.finish(&item.merge_run_id.unwrap());
                    }
                    _ => {}
                }
            }
            self.poll();
        }
        panic!("the items never merged");
    }

    /// Everything that can ask a person asks about the gate `step` of `run_id` for item `id`.
    fn assert_asks(&self, id: &str, run_id: &str, step: &str) {
        let entry = self.entry(id);
        let gate = entry.waiting_gate.as_ref().expect("no gate is shown");
        assert_eq!(
            (gate.run_id.as_str(), gate.step_id.as_str()),
            (run_id, step)
        );
        assert!(entry.needs_person());
        assert_eq!(entry.waiting_for_slot, None);

        let item = Subject::QueueItem { id: id.to_string() };
        let asker = Some(Subject::Run {
            id: run_id.to_string(),
        });
        let needs = needs_you(&self.conn, &self.config).unwrap();
        let asked = |request: &crate::waits::PersonRequest| {
            request.subject == item && request.asker == asker
        };
        assert!(
            needs.requests.iter().any(|e| asked(&e.request)),
            "{needs:?}"
        );

        let opts = QueueWaitOptions {
            timeout: Some(std::time::Duration::from_secs(5)),
            poll_interval: std::time::Duration::from_millis(10),
            ..QueueWaitOptions::default()
        };
        let waited = wait_for_queue(&self.conn, &self.config, &opts, &mut |_| {}).unwrap();
        assert_eq!(waited.outcome, QueueWaitOutcome::GateWaiting);
        let gates = waited.items.iter().filter(|i| i.item.id == id);
        let steps: Vec<&str> = gates
            .filter_map(|i| i.waiting_gate.as_ref())
            .map(|gate| gate.step_id.as_str())
            .collect();
        assert_eq!(steps, [step]);
    }
}

// ---------------------------------------------------------------------------------------
// The upgrade
// ---------------------------------------------------------------------------------------

/// A queue that the release before left behind goes on: its dead run is resumed, its gate still
/// takes an answer, its approved PR is merged, and nothing starts over.
#[test]
fn the_queue_of_the_release_before_goes_on_after_the_upgrade() {
    let mut runs = Vec::new();
    let mut items = Vec::new();
    let mut gate = String::new();
    let mut config = Config::default();
    config.queue.max_concurrent = 1;
    let w = World::with(config, |conn, engines| {
        engines.at(Utc::now() - Duration::hours(1));
        let mut queue = |n: &str, state: QueueState, run: Option<&str>| {
            let ticket = ticket(conn, n);
            let worktree = run.map(|_| worktree(conn, n));
            let id = crate::new_id();
            insert_item_in_state(conn, &id, "r1", &ticket.id, "main", |item| {
                item.state = state;
                item.workflow_run_id = run.map(str::to_string);
                item.worktree_id = worktree.clone();
                item.pr_number = (state == QueueState::Approved).then_some(42);
            })
            .unwrap();
            items.push(id);
        };

        let died = new_run(conn, "1", DEFAULT_WORKFLOW, None);
        engines.take(&died, None, Places::default());
        queue("1", QueueState::Running, Some(&died));

        let gated = new_run(conn, "2", DEFAULT_WORKFLOW, None);
        engines.take(&gated, None, Places::default());
        gate = engines.open_gate(&gated, "plan-approval");
        queue("2", QueueState::Gated, Some(&gated));

        let approved = new_run(conn, "3", DEFAULT_WORKFLOW, None);
        engines.take(&approved, None, Places::default());
        approve_review(conn, &worktree(conn, "3"), &approved);
        engines.finish(&approved);
        queue("3", QueueState::Approved, Some(&approved));

        queue("4", QueueState::Pending, None);
        // The machine restarted for the upgrade.
        engines.kill(&[&died, &gated]);
        runs = vec![died, gated];
    });
    let [died, gated] = &runs[..] else {
        panic!("{runs:?}");
    };
    let [one, two, three, four] = &items[..] else {
        panic!("{items:?}");
    };
    let kept = list_items(&w.conn).unwrap().into_iter();
    assert_eq!(kept.map(|i| i.id).collect::<Vec<_>>(), items);

    w.settle();

    assert_eq!(w.engines.resumes_of(died), [ResumeReason::Died]);
    assert_eq!(w.item(one).state, QueueState::Running);
    assert_eq!(w.engines.holders(&agent_pool()), [died.as_str()]);
    // Back at its gate, which isn't counted as a resume.
    assert_eq!(w.engines.resumes_of(gated), [ResumeReason::Died]);
    assert_eq!(w.item(two).state, QueueState::Gated);
    w.assert_asks(two, gated, &gate);
    assert_eq!((w.counted_resumes(died), w.counted_resumes(gated)), (1, 0));
    assert_eq!(w.item(three).state, QueueState::Merging);
    assert_eq!(w.engines.created_of(MERGE_WORKFLOW), [three.as_str()]);

    // The answered run waits for the place the first one has.
    assert_eq!(w.answer(gated, &gate), AfterAnswer::WaitsForSlot);
    w.engines.see_answer(gated);
    assert!(!w.engines.enter(gated, "implement"));
    w.settle();
    assert!(w.entry(two).waiting_for_slot.is_some());
    w.finish_run(one);
    w.settle();
    let resumes = w.engines.resumes_of(gated);
    assert_eq!(resumes, [ResumeReason::Died, granted(agent_pool())]);

    w.merge_all(&[one, two, three, four]);
    assert_eq!(w.engines.created_of(DEFAULT_WORKFLOW), [four.as_str()]);
    let mut merged = w.engines.created_of(MERGE_WORKFLOW);
    assert_eq!(merged.remove(0), *three);
    merged.sort();
    let mut rest = vec![one.clone(), two.clone(), four.clone()];
    rest.sort();
    assert_eq!(merged, rest);
}

// ---------------------------------------------------------------------------------------
// The pools
// ---------------------------------------------------------------------------------------

#[test]
fn a_check_runs_beside_the_agent_step_of_a_ticket_run() {
    let w = World::new(1);
    let runs = w.add("1");
    w.settle();
    let checked = w.add_with("2", true);
    w.settle();

    let ticket_run = w.run_of(&runs);
    let check_run = w.item(&checked).check.unwrap().run_id.unwrap();
    assert!(w.engines.is_live(&ticket_run) && w.engines.is_live(&check_run));
    assert_eq!(w.engines.holders(&agent_pool()), [ticket_run]);
    assert_eq!(w.engines.holders(&PoolKey::new(CHECK_POOL)), [check_run]);
}

/// Three ticket runs take turns at their agent steps, and each gets through.
#[test]
fn one_slot_means_one_agent_step_at_a_time() {
    let w = World::new(1);
    let ids = ["1", "2", "3"].map(|n| w.add(n));
    let mut steps: HashMap<String, u32> = HashMap::new();
    let mut under_way = 0;
    for _ in 0..200 {
        w.poll();
        let items: Vec<QueueItem> = ids.iter().map(|id| w.item(id)).collect();
        if items.iter().all(|item| item.state == QueueState::Merged) {
            break;
        }
        let started = items.iter().filter(|i| {
            let begun = matches!(i.state, QueueState::Running | QueueState::Gated);
            begun && i.workflow_run_id.is_some()
        });
        under_way = under_way.max(started.count());
        for item in items {
            let run = match item.state {
                QueueState::Merging => item.merge_run_id,
                _ => item.workflow_run_id,
            };
            let Some(run) = run.filter(|run| w.engines.is_live(run)) else {
                continue;
            };
            if item.state == QueueState::Merging {
                w.engines.finish(&run);
                continue;
            }
            if w.engines.has_place(&run) {
                // To a script step, say.
                w.engines.leave(&run);
                *steps.entry(run).or_default() += 1;
            } else if steps.get(&run).is_some_and(|done| *done >= 3) {
                w.finish_run(&item.id);
            } else {
                w.engines.enter(&run, "next");
            }
            assert!(w.engines.holders(&agent_pool()).len() <= 1);
        }
    }

    for id in &ids {
        assert_eq!(w.item(id).state, QueueState::Merged);
    }
    assert_eq!(steps.len(), 3);
    assert!(under_way > 1, "no two runs were under way at once");
    let state = w.engines.state();
    let waited = |(_, resume): &(String, RunResume)| resume.reason == granted(agent_pool());
    assert!(state.resumes.iter().any(waited), "no run had to wait");
    assert!(state.resumes.iter().all(waited));
}

/// One slot and three tickets, with a live size of two (`for_`) that lets the second one start.
/// Returns the items and the two runs at their agent steps.
fn two_at_once(for_: Option<&str>) -> (World, [String; 3], [String; 2]) {
    let w = World::new(1);
    let ids = ["1", "2", "3"].map(|n| w.add(n));
    w.settle();
    assert_eq!(w.engines.holders(&agent_pool()), [w.run_of(&ids[0])]);
    assert!(!w.is_started(&ids[1]));

    // The same runner goes on: nothing tells it.
    w.set_agents(2, for_);
    w.settle();
    let runs = [&ids[0], &ids[1]].map(|id| w.run_of(id));
    assert!(runs.iter().all(|run| w.engines.has_place(run)));
    assert!(!w.is_started(&ids[2]));
    (w, ids, runs)
}

/// The size of [`two_at_once`] is one again: both steps go on, and the third ticket starts only
/// once both are done.
fn assert_back_to_one(w: &World, ids: &[String; 3], runs: &[String; 2]) {
    w.settle();
    assert_eq!(w.engines.pool(&agent_pool()).unwrap().size.limit(), Some(1));
    assert!(runs.iter().all(|run| w.engines.has_place(run)));

    w.engines.leave(&runs[0]);
    w.settle();
    assert_eq!(w.engines.holders(&agent_pool()), [runs[1].as_str()]);
    assert!(!w.is_started(&ids[2]));

    w.engines.leave(&runs[1]);
    w.settle();
    assert_eq!(w.engines.holders(&agent_pool()), [w.run_of(&ids[2])]);
}

#[test]
fn a_live_size_starts_another_agent_step_until_it_is_reset() {
    let (w, ids, runs) = two_at_once(None);
    w.expect_over(&agent_pool());
    w.reset_agents();
    assert_back_to_one(&w, &ids, &runs);
}

#[test]
fn a_live_size_with_a_time_limit_ends_by_itself() {
    let (w, ids, runs) = two_at_once(Some("10m"));
    w.expect_over(&agent_pool());
    w.wait(600);
    assert_back_to_one(&w, &ids, &runs);
}

#[test]
fn a_live_size_of_zero_holds_the_pool_and_lets_its_holder_finish() {
    let w = World::new(1);
    let [one, two] = ["1", "2"].map(|n| w.add(n));
    w.settle();
    let run = w.run_of(&one);
    w.expect_over(&agent_pool());
    w.set_agents(0, None);
    w.settle();
    assert!(w.engines.has_place(&run));

    w.engines.leave(&run);
    w.finish_run(&one);
    w.settle();
    // Its merge ends too: until then the next ticket waits for it, whatever the pool's size.
    w.engines.finish(&w.merge_run_of(&one));
    w.settle();
    assert!(w.engines.holders(&agent_pool()).is_empty());
    assert!(!w.is_started(&two));

    w.reset_agents();
    w.settle();
    assert_eq!(w.engines.holders(&agent_pool()), [w.run_of(&two)]);
}

#[test]
fn the_runner_that_queue_run_starts_watches_the_wake_signal() {
    let mut config = Config::default();
    config.queue.poll_secs = 60;
    let w = World::with(config, |_, _| {});
    let driver = w.driver.borrow();
    let mark = driver.runner().wake_mark();
    crate::db::raise_wake(&w.conn).unwrap();

    let started = std::time::Instant::now();
    assert!(!driver.runner().wait_for_next_poll(&mark, started));
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(2), "waited {took:?}");
}

#[test]
fn a_live_size_outlasts_the_runner() {
    let w = World::new(1);
    w.set_agents(2, None);
    w.driver.borrow().runner().shutdown(w.now.get()).unwrap();
    let Started::Runner(next) = start_runner(&w.conn, &w.config, &w.engines) else {
        panic!("the first runner stopped");
    };
    w.replace_driver(*next);

    let ids = ["1", "2"].map(|n| w.add(n));
    w.settle();
    assert!(ids.iter().all(|id| w.engines.has_place(&w.run_of(id))));
    let pool = w.engines.pool(&agent_pool()).unwrap();
    assert_eq!(pool.size.default(), Some(1));
    assert_eq!(pool.size.live().map(|live| live.places), Some(2));
}

/// A run that finds its pool full is suspended: a hook on `run.suspended` hears of it, the run
/// says what it waits for, and it goes on once it has the place.
#[cfg(unix)]
#[test]
fn a_suspended_run_says_what_it_waits_for_and_goes_on_with_its_place() {
    let hook = crate::test_helpers::queue_fixture::HookCapture::new();
    let mut config = hook.config.clone();
    config.notify.hooks[0].on = "run.suspended".into();
    config.queue.max_concurrent = 1;
    let w = World::with(config, |_, _| {});
    let (first, second) = (w.add("1"), w.add("2"));
    w.settle();
    let waits = w.run_of(&first);
    // A script step, during which the other ticket's run takes the place.
    w.engines.leave(&waits);
    w.settle();
    let other = w.run_of(&second);

    assert!(!w.engines.enter(&waits, "review"));
    w.poll();

    let event = hook.take();
    let field = |name: &str| event[format!("RUNKON_NOTIFY_FIELD_{name}")].clone();
    assert_eq!(event["RUNKON_NOTIFY_KIND"], "run.suspended");
    assert_eq!(field("RUN_ID"), waits.as_str());
    assert_eq!(field("STEP"), "review");
    assert_eq!(field("POOL"), AGENT_POOL);
    assert_eq!(field("TICKET"), "1");
    let slot = Some(Wait::Resource(ResourceWait::Slot {
        after_step: "review".into(),
        pool: AGENT_POOL.into(),
        step: "review".into(),
        answered_gate: None,
    }));
    let suspended = run(&w.conn, &waits);
    assert_eq!(suspended.status, WorkflowRunStatus::Waiting);
    assert_eq!(run_wait_for(&w.conn, &suspended), slot);
    assert_eq!(w.entry(&first).wait, slot);
    assert_eq!(w.engines.holders(&agent_pool()), [other.as_str()]);

    w.engines.leave(&other);
    w.settle();
    assert_eq!(w.engines.resumes_of(&waits), [granted(agent_pool())]);
    assert_eq!(w.engines.holders(&agent_pool()), [waits.as_str()]);
    let resumed = run(&w.conn, &waits);
    assert_eq!(resumed.status, WorkflowRunStatus::Running);
    assert_eq!(run_wait_for(&w.conn, &resumed), None);
    assert_eq!(w.item(&first).state, QueueState::Running);
}

/// The pool that alpha's `[step_pools]` name for its tests (#4094). Nobody sized it.
fn simulator() -> PoolKey {
    PoolKey::new("simulator")
}

/// What `queue status` says the run of item `id` waits for.
fn waits_for(w: &World, id: &str) -> Option<String> {
    w.entry(id).waiting_for_slot.map(|wait| wait.describe())
}

/// One run tests and a second one waits for the simulator, without an engine, while a third has
/// the only agent place. A run has one place at a time: the simulator, the agent, the simulator.
#[test]
fn runs_take_turns_at_the_simulator_while_another_has_the_agent_place() {
    let w = World::new(1);
    let (simulator, agent) = (simulator(), agent_pool());
    let [first, second, third] = ["1", "2", "3"].map(|n| w.add(n));
    let holders = |pool: &PoolKey| w.engines.holders(pool);
    w.settle();
    let one = w.run_of(&first);
    assert!(w.engines.enter_pool(&one, "verify", Some(&simulator)));
    w.settle();
    let two = w.run_of(&second);
    assert!(!w.engines.enter_pool(&two, "verify", Some(&simulator)));
    w.settle();

    let three = w.run_of(&third);
    assert_eq!(holders(&simulator), [one.as_str()]);
    assert_eq!(holders(&agent), [three.as_str()]);
    assert!(!w.engines.is_live(&two), "nothing runs while it waits");
    assert_eq!(w.status(&two), WorkflowRunStatus::Waiting);
    let says = waits_for(&w, &second);
    assert_eq!(says.as_deref(), Some("waiting for simulator (verify)"));
    assert_eq!(w.entry(&second).shown_state(), "running");

    // The first one's tests failed: the simulator goes to the second, and the fix waits for the
    // third one's agent.
    assert!(!w.engines.enter(&one, "fix-verify"));
    w.settle();
    assert_eq!(w.engines.resumes_of(&two), [granted(simulator.clone())]);
    assert_eq!(holders(&simulator), [two.as_str()]);
    assert_eq!(holders(&agent), [three.as_str()]);
    let says = waits_for(&w, &first);
    assert_eq!(
        says.as_deref(),
        Some("waiting for a free slot (fix-verify)")
    );

    w.engines.leave(&three);
    w.settle();
    assert_eq!(holders(&agent), [one.as_str()]);
    assert_eq!(holders(&simulator), [two.as_str()]);
    assert!(!w.engines.enter_pool(&one, "verify", Some(&simulator)));
    assert_eq!(holders(&agent), Vec::<String>::new());
    w.engines.leave(&two);
    w.settle();
    assert_eq!(holders(&simulator), [one.as_str()]);
    assert_eq!(holders(&agent), Vec::<String>::new());
    assert_eq!(
        w.engines.resumes_of(&one),
        [granted(agent), granted(simulator)]
    );
    assert_eq!(waits_for(&w, &first), None);
}

/// The wait is in the database, not in the runner.
#[test]
fn a_run_that_waits_for_the_simulator_goes_on_with_the_next_runner() {
    let w = World::new(2);
    let simulator = simulator();
    let ids = ["1", "2"].map(|n| w.add(n));
    w.settle();
    let [one, two] = ids.each_ref().map(|id| w.run_of(id));
    assert!(w.engines.enter_pool(&one, "verify", Some(&simulator)));
    assert!(!w.engines.enter_pool(&two, "verify", Some(&simulator)));
    w.settle();

    w.driver.borrow().runner().shutdown(w.now.get()).unwrap();
    let Started::Runner(next) = start_runner(&w.conn, &w.config, &w.engines) else {
        panic!("the first runner stopped");
    };
    w.replace_driver(*next);
    w.settle();
    assert!(w.engines.resumes_of(&two).is_empty());
    assert_eq!(w.engines.holders(&simulator), [one.as_str()]);

    w.engines.leave(&one);
    w.settle();
    assert_eq!(w.engines.resumes_of(&two), [granted(simulator.clone())]);
    assert_eq!(w.engines.holders(&simulator), [two]);
}

/// A merge whose tests need the simulator waits for that, not for another merge, and keeps its
/// place among the merges.
#[test]
fn a_merge_that_waits_for_the_simulator_says_so_and_keeps_its_place() {
    let w = World::new(2);
    let simulator = simulator();
    let [merges, tests] = ["1", "2"].map(|n| w.add(n));
    w.settle();
    let testing = w.run_of(&tests);
    assert!(w.engines.enter_pool(&testing, "verify", Some(&simulator)));
    w.finish_run(&merges);
    w.settle();
    let merge = w.merge_run_of(&merges);
    let merge_agent_pool = w.engines.state().live[&merge].places.agent_pool.clone();
    assert_eq!(merge_agent_pool, Some(PoolKey::new(NO_AGENT_POOL)));
    assert!(!w
        .engines
        .enter_pool(&merge, "merged-suites", Some(&simulator)));
    w.settle();

    let entry = w.entry(&merges);
    assert_eq!(entry.item.state, QueueState::Merging);
    assert_eq!(entry.waiting_for_merge, None);
    let says = waits_for(&w, &merges);
    assert_eq!(
        says.as_deref(),
        Some("waiting for simulator (merged-suites)")
    );
    let merge_place = merge_pool("alpha", "main");
    assert_eq!(w.engines.holders(&merge_place), [merges.as_str()]);

    w.engines.leave(&testing);
    w.settle();
    assert_eq!(w.engines.resumes_of(&merge), [granted(simulator.clone())]);
    assert_eq!(w.engines.holders(&simulator), [merge.as_str()]);
    assert_eq!(waits_for(&w, &merges), None);
    w.engines.finish(&merge);
    w.settle();
    assert_eq!(w.item(&merges).state, QueueState::Merged);
}

/// The pool of the base's CPU-heavy script steps (#4189). Nobody sized it: it has 2 places.
fn compute() -> PoolKey {
    PoolKey::new(COMPUTE_POOL)
}

/// The holders of `pool`, in order of their ids.
fn sorted_holders(w: &World, pool: &PoolKey) -> Vec<String> {
    let mut holders = w.engines.holders(pool);
    holders.sort();
    holders
}

/// Two runs verify at once and a third one waits for a `compute` place, without an engine and
/// with no place of its own, until one of the first two's verify ends.
#[test]
fn a_third_verify_waits_for_a_compute_place() {
    let w = World::new(3);
    let compute = compute();
    let ids = ["1", "2", "3"].map(|n| w.add(n));
    w.settle();
    let [one, two, three] = ids.each_ref().map(|id| w.run_of(id));
    assert!(w.engines.enter_pool(&one, "verify", Some(&compute)));
    assert!(w.engines.enter_pool(&two, "verify", Some(&compute)));
    assert!(!w.engines.enter_pool(&three, "verify", Some(&compute)));
    w.settle();

    assert_eq!(w.engines.pool(&compute).unwrap().size.limit(), Some(2));
    let mut both = vec![one.clone(), two.clone()];
    both.sort();
    assert_eq!(sorted_holders(&w, &compute), both);
    assert!(!w.engines.is_live(&three), "nothing runs while it waits");
    assert_eq!(w.status(&three), WorkflowRunStatus::Waiting);
    let says = waits_for(&w, &ids[2]);
    assert_eq!(says.as_deref(), Some("waiting for compute (verify)"));
    // It gave its agent place back before it asked for `compute`.
    assert_eq!(w.engines.holders(&agent_pool()), Vec::<String>::new());

    w.engines.leave(&one);
    w.settle();
    assert_eq!(w.engines.resumes_of(&three), [granted(compute.clone())]);
    let mut now_both = vec![two, three];
    now_both.sort();
    assert_eq!(sorted_holders(&w, &compute), now_both);
    assert_eq!(waits_for(&w, &ids[2]), None);
}

/// No deadlock between `agent` and `compute` (#4189): a run has at most one place of its own and
/// gives it back before it asks for the next. One waiting for `compute` holds no `agent` place,
/// so another ticket's run takes that, and one waiting for `agent` holds no `compute` place.
#[test]
fn a_run_waiting_for_compute_holds_no_agent_place() {
    let w = World::new(1);
    let (compute, agent) = (compute(), agent_pool());
    let ids = ["1", "2", "3", "4"].map(|n| w.add(n));
    w.settle();
    let one = w.run_of(&ids[0]);
    assert!(w.engines.enter_pool(&one, "verify", Some(&compute)));
    w.settle();
    let two = w.run_of(&ids[1]);
    assert!(w.engines.enter_pool(&two, "verify", Some(&compute)));
    w.settle();
    let three = w.run_of(&ids[2]);
    assert_eq!(w.engines.holders(&agent), [three.as_str()]);

    // It leaves `implement` for `verify`: its agent place goes to the fourth ticket's run.
    assert!(!w.engines.enter_pool(&three, "verify", Some(&compute)));
    w.settle();
    let four = w.run_of(&ids[3]);
    assert_eq!(w.engines.holders(&agent), [four.as_str()]);
    assert!(!w.engines.has_place(&three));
    let says = waits_for(&w, &ids[2]);
    assert_eq!(says.as_deref(), Some("waiting for compute (verify)"));

    // A verify ends: the waiting one gets `compute`, and its fix then waits for `agent` with no
    // `compute` place, which the other verify's run can take.
    w.engines.leave(&one);
    w.settle();
    assert_eq!(w.engines.resumes_of(&three), [granted(compute.clone())]);
    assert!(!w.engines.enter(&three, "fix-verify"));
    w.settle();
    assert_eq!(w.engines.holders(&compute), [two.as_str()]);
    assert_eq!(w.engines.holders(&agent), [four.as_str()]);
    assert!(w.engines.enter_pool(&one, "verify", Some(&compute)));

    w.engines.leave(&four);
    w.settle();
    assert_eq!(
        w.engines.resumes_of(&three),
        [granted(compute.clone()), granted(agent.clone())]
    );
    assert_eq!(w.engines.holders(&agent), [three.as_str()]);
}

/// A merge holds its merge place, the one place held while waiting, and waits for `compute`
/// for its suites. No `compute` holder waits for a merge place, so a ticket run's verify ending
/// lets it go on.
#[test]
fn a_merge_that_waits_for_compute_goes_on_when_a_verify_ends() {
    let w = World::new(3);
    let compute = compute();
    let [merges, a, b] = ["1", "2", "3"].map(|n| w.add(n));
    w.settle();
    let [run_a, run_b] = [&a, &b].map(|id| w.run_of(id));
    assert!(w.engines.enter_pool(&run_a, "verify", Some(&compute)));
    assert!(w.engines.enter_pool(&run_b, "verify", Some(&compute)));
    w.finish_run(&merges);
    w.settle();
    let merge = w.merge_run_of(&merges);
    assert!(!w
        .engines
        .enter_pool(&merge, "merged-suites", Some(&compute)));
    w.settle();

    let merge_place = merge_pool("alpha", "main");
    assert_eq!(w.engines.holders(&merge_place), [merges.as_str()]);
    let says = waits_for(&w, &merges);
    assert_eq!(says.as_deref(), Some("waiting for compute (merged-suites)"));

    w.engines.leave(&run_a);
    w.settle();
    assert_eq!(w.engines.resumes_of(&merge), [granted(compute.clone())]);
    let mut holders = vec![merge.clone(), run_b];
    holders.sort();
    assert_eq!(sorted_holders(&w, &compute), holders);
    w.engines.finish(&merge);
    w.settle();
    assert_eq!(w.item(&merges).state, QueueState::Merged);
}

/// Five runs wait on GitHub at once, each with a place in the `external` pool (#4274): it has no
/// limit, so nobody waits for one. A merge there keeps its merge place.
#[test]
fn five_runs_hold_an_external_place_at_once() {
    let w = World::new(5);
    let external = PoolKey::new(EXTERNAL_POOL);
    let ids = ["1", "2", "3", "4", "5"].map(|n| w.add(n));
    w.settle();
    let mut runs = ids.each_ref().map(|id| w.run_of(id));
    for run in &runs {
        let entered = w
            .engines
            .enter_pool(run, "wait-for-pr-checks", Some(&external));
        assert!(entered, "{run}");
    }
    w.settle();

    let status = w.engines.pool(&external).unwrap();
    assert_eq!(status.size, PoolCapacity::External, "{status:?}");
    assert!(status.waiters.is_empty(), "{status:?}");
    runs.sort();
    assert_eq!(sorted_holders(&w, &external), runs);
    assert_eq!(w.engines.holders(&agent_pool()), Vec::<String>::new());
    let says = |id: &str| crate::queue::display::waits_on(&w.entry(id));
    for id in &ids {
        assert!(w.engines.is_live(&w.run_of(id)));
        let text = says(id);
        assert_eq!(
            text.as_deref(),
            Some("waiting on GitHub: wait-for-pr-checks")
        );
    }

    let merges = &ids[0];
    w.finish_run(merges);
    w.settle();
    let merge = w.merge_run_of(merges);
    assert!(w
        .engines
        .enter_pool(&merge, "wait-for-merged-checks", Some(&external)));
    w.settle();
    let lane = merge_pool("alpha", "main");
    assert_eq!(w.engines.holders(&lane), [merges.as_str()]);
    assert_eq!(w.engines.holders(&external).len(), 5);
    let text = says(merges);
    assert_eq!(
        text.as_deref(),
        Some("waiting on GitHub: wait-for-merged-checks")
    );
    w.engines.finish(&merge);
    w.settle();
    assert_eq!(w.item(merges).state, QueueState::Merged);
}

/// The pool the pipeline base gives the script step `step` of the workflow source `src`, as a
/// run's snapshot gets it: the base defaults, with no `[step_pools]` of a repo. `None`: no pool.
fn base_pool_in(src: &str, step: &str) -> Option<PoolKey> {
    use crate::pipeline::{apply_step_resources, effective_step_resources};
    use runkon_flow::dsl::WorkflowNode;

    fn find(nodes: &[WorkflowNode], step: &str) -> Option<Option<String>> {
        nodes.iter().find_map(|node| match node {
            WorkflowNode::Script(s) if s.name == step => Some(s.resource.clone()),
            _ => find(node.body().unwrap_or_default(), step),
        })
    }

    let mut def = runkon_flow::dsl::parse_workflow_str(src, "<test>").unwrap();
    let (repo, wt) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let resources = effective_step_resources(wt.path(), repo.path()).unwrap();
    apply_step_resources(&mut def, &resources);
    find(&def.body, step)
        .unwrap_or_else(|| panic!("{} has no script step {step}", def.name))
        .map(PoolKey::new)
}

/// The pool the pipeline base gives the script step `step` of the real
/// `.conductor/workflows/<wf>.wf`, as a run's snapshot gets it: the base defaults, with no
/// `[resources]` of a repo.
fn base_pool_of(wf: &str, step: &str) -> PoolKey {
    let src = std::fs::read_to_string(format!(
        "{}/../.conductor/workflows/{wf}.wf",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    base_pool_in(&src, step).unwrap_or_else(|| panic!("{wf}.wf's {step} has no pool"))
}

/// A step's wait for CI and its checks are two steps (#4400, #4617): a queued run at the wait
/// step holds an `external` place and no `compute` one, and at the checks step the other way
/// round. For prepare-merge's acceptance-checks, reverify-acceptance-fix's fixed-checks,
/// ci-at-approval's approval-checks and merge-prepared's merged-checks.
#[test]
fn a_run_waits_for_ci_in_external_and_runs_its_checks_in_compute() {
    let w = World::new(1);
    let (external, compute) = (PoolKey::new(EXTERNAL_POOL), compute());
    let id = w.add("1");
    w.settle();
    let run = w.run_of(&id);
    for (wf, wait, checks) in [
        (
            "prepare-merge",
            "wait-for-acceptance-checks",
            "acceptance-checks",
        ),
        (
            "reverify-acceptance-fix",
            "wait-for-fixed-checks",
            "fixed-checks",
        ),
        (
            "ci-at-approval",
            "wait-for-approval-results",
            "approval-checks",
        ),
        ("merge-prepared", "wait-for-merged-results", "merged-checks"),
    ] {
        let wait_pool = base_pool_of(wf, wait);
        let checks_pool = base_pool_of(wf, checks);
        assert_eq!(wait_pool, external, "{wf}: {wait}");
        assert_eq!(checks_pool, compute, "{wf}: {checks}");

        let entered = w.engines.enter_pool(&run, wait, Some(&wait_pool));
        assert!(entered, "{wait}");
        w.settle();
        assert_eq!(w.engines.holders(&external), [run.as_str()], "{wait}");
        assert!(w.engines.holders(&compute).is_empty(), "{wait}");
        let says = crate::queue::display::waits_on(&w.entry(&id));
        assert_eq!(says, Some(format!("waiting on GitHub: {wait}")));

        let entered = w.engines.enter_pool(&run, checks, Some(&checks_pool));
        assert!(entered, "{checks}");
        w.settle();
        assert_eq!(w.engines.holders(&compute), [run.as_str()], "{checks}");
        assert!(w.engines.holders(&external).is_empty(), "{checks}");

        w.engines.leave(&run);
        w.settle();
    }
}

/// merge-prepared's build and suites of the merged head never wait (#4617): a queued run at
/// either holds a `compute` place, and no `external` one.
#[test]
fn a_run_builds_and_tests_the_merged_head_in_compute() {
    let w = World::new(1);
    let (external, compute) = (PoolKey::new(EXTERNAL_POOL), compute());
    let id = w.add("1");
    w.settle();
    let run = w.run_of(&id);
    for step in ["merged-build", "merged-base-suites"] {
        let pool = base_pool_of("merge-prepared", step);
        assert_eq!(pool, compute, "{step}");
        assert!(w.engines.enter_pool(&run, step, Some(&pool)), "{step}");
        w.settle();
        assert_eq!(w.engines.holders(&compute), [run.as_str()], "{step}");
        assert!(w.engines.holders(&external).is_empty(), "{step}");
        w.engines.leave(&run);
        w.settle();
    }
}

/// The unsplit checks steps of the pipeline base of 0.48.0, which wait for CI's results in the
/// same step (no `SPLIT`): ci-at-approval's approval-checks and merge-prepared's merged-checks.
const UNSPLIT_CHECKS_0_48_0: &str = r#"workflow unsplit {
  meta { trigger = "manual" targets = ["worktree"] }
  script approval-checks {
    run     = ".conductor/scripts/acceptance-checks"
    env     = {
      PART        = "checks"
      HEAD_SHA    = "{{approval_head}}"
      MERGED_FROM = "{{approval_merged_from}}"
      PR_NUMBER   = "{{pr_number}}"
      BASE_BRANCH = "{{feature_base_branch}}"
      DRY_RUN     = "{{dry_run}}"
    }
    timeout = 9000
  }
  script merged-checks {
    run     = ".conductor/scripts/acceptance-checks"
    env     = { PART = "checks" MERGED_FROM = "{{synced_from}}" HEAD_SHA = "{{head_sha}}" PR_NUMBER = "{{pr_number}}" BASE_BRANCH = "{{base_branch}}" DRY_RUN = "{{dry_run}}" }
    timeout = 9000
  }
}
"#;

/// A step that waits holds no compute place (#4617): in a run's snapshot of an older base, the
/// unsplit approval-checks and merged-checks have no pool, so a queued run at either takes no
/// place in `compute` (a script step without a pool takes none), while the split steps of the
/// same names do.
#[test]
fn an_unsplit_checks_step_of_an_older_base_holds_no_compute_place() {
    for step in ["approval-checks", "merged-checks"] {
        assert_eq!(base_pool_in(UNSPLIT_CHECKS_0_48_0, step), None, "{step}");
    }
    assert_eq!(base_pool_of("ci-at-approval", "approval-checks"), compute());
    assert_eq!(base_pool_of("merge-prepared", "merged-checks"), compute());
}

/// A run started by hand neither waits for a slot nor takes one, also when the runner resumes it.
#[test]
fn a_run_outside_the_queue_takes_no_place_while_the_slots_are_full() {
    let w = World::new(1);
    let id = w.add("1");
    w.settle();
    let queued = w.run_of(&id);

    let outside = new_run(&w.conn, "9", DEFAULT_WORKFLOW, None);
    w.engines.take(&outside, None, Places::default());
    let gate = w.engines.open_gate(&outside, "plan-approval");
    w.settle();
    assert_eq!(w.answer(&outside, &gate), AfterAnswer::Continues);
    w.engines.see_answer(&outside);
    assert!(w.engines.enter(&outside, "implement"));

    w.engines.kill(&[&outside]);
    w.wait(60);

    assert_eq!(w.engines.resumes_of(&outside), [ResumeReason::Died]);
    assert!(w.engines.is_live(&outside) && w.engines.is_live(&queued));
    let resume = w.engines.state().resumes[0].1.clone();
    assert_eq!(resume.agent_pool, None);
    assert_eq!(resume.start_place, None);
    assert_eq!(resume.gate_place, None);
    assert_eq!(w.engines.holders(&agent_pool()), [queued]);
}

// ---------------------------------------------------------------------------------------
// Moves during polls
// ---------------------------------------------------------------------------------------

/// `queue move` from another process while the runner polls: the queue is always in the order
/// before a move or after it, and the line for the slot and the next start follow the last one.
#[test]
fn a_move_during_polls_is_seen_whole_or_not_at_all() {
    let w = World::new(1);
    let running = w.add("0");
    w.settle();
    let ids = ["1", "2", "3", "4", "5"].map(|n| w.add(n));
    w.settle();
    let order = |first: &[String], then: &[String]| [first, then].concat();
    let in_front = order(&ids[..2], &ids[2..]);
    let behind = order(&ids[2..], &ids[..2]);
    let waiting = || -> Vec<String> {
        let items = list_items(&w.conn).unwrap().into_iter();
        items.map(|i| i.id).filter(|id| *id != running).collect()
    };
    assert_eq!(waiting(), in_front);

    let stop = Arc::new(AtomicBool::new(false));
    let mover = {
        let (stop, block) = (stop.clone(), ids[..2].to_vec());
        let db = w.dir.path().join("conductor.db");
        std::thread::spawn(move || {
            let conn = open_database(&db).unwrap();
            let mut moves = 0;
            // Ends with the block behind the others.
            while !stop.load(Ordering::SeqCst) || moves % 2 == 0 {
                let place = match moves % 2 {
                    0 => QueuePlace::Last,
                    _ => QueuePlace::First,
                };
                move_items_to(&conn, &block, &place).unwrap();
                moves += 1;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        })
    };
    for _ in 0..25 {
        w.poll();
        let seen = waiting();
        assert!(seen == in_front || seen == behind, "{seen:?}");
    }
    stop.store(true, Ordering::SeqCst);
    mover.join().unwrap();

    w.settle();
    assert_eq!(waiting(), behind);
    let line = w.engines.pool(&agent_pool()).unwrap().waiters;
    let line: Vec<&str> = line.iter().map(|waiter| waiter.holder.id()).collect();
    assert_eq!(line, behind);
    w.merge_all(&[&running]);
    w.settle();
    let started = w.engines.created_of(DEFAULT_WORKFLOW);
    assert_eq!(started, [running.clone(), behind[0].clone()]);
}

// ---------------------------------------------------------------------------------------
// Dead engines
// ---------------------------------------------------------------------------------------

/// Also when the new engine takes a minute to get going, and with the reapers about.
#[test]
fn a_killed_engine_gives_one_resume() {
    for slow in [false, true] {
        let w = World::new(1);
        let id = w.add("1");
        w.settle();
        let killed = w.run_of(&id);
        w.engines.state().slow = slow;

        w.engines.kill(&[&killed]);
        for _ in 0..3 {
            w.wait(20);
            w.reap();
        }
        w.engines.arrive(&w.conn);
        for _ in 0..15 {
            w.wait(20);
            w.reap();
        }

        assert_eq!(w.engines.resumes_of(&killed), [ResumeReason::Died]);
        assert_eq!(w.counted_resumes(&killed), 1);
        assert_eq!(w.status(&killed), WorkflowRunStatus::Running);
        assert_eq!(w.item(&id).state, QueueState::Running);
        assert_eq!(w.engines.holders(&agent_pool()), [killed]);
        assert_eq!(w.engines.state().created.len(), 1);
    }
}

/// A machine restart (#4767): the shutdown's SIGTERM ends the check step first, and the engine
/// is stopped while it waits before recording that (runkon#527), so the step is left running. The
/// runner that starts again resumes the run once, the item stays running, and nothing else starts:
/// no fix run and no other item's run.
#[test]
fn a_check_step_and_its_engine_ended_by_a_signal_resume_at_the_step() {
    let w = World::new(1);
    let id = w.add("1");
    w.settle();
    let killed = w.run_of(&id);
    assert!(w.engines.enter(&killed, "check"));
    w.poll();

    // The engine and the runner both go with the machine; a new runner starts after it.
    w.engines.kill(&[&killed]);
    w.driver.borrow().runner().shutdown(w.now.get()).unwrap();
    let Started::Runner(next) = start_runner(&w.conn, &w.config, &w.engines) else {
        panic!("the first runner stopped");
    };
    w.replace_driver(*next);
    for _ in 0..10 {
        w.wait(20);
        w.reap();
    }

    assert_eq!(w.engines.resumes_of(&killed), [ResumeReason::Died]);
    assert_eq!(w.counted_resumes(&killed), 1);
    assert!(w.engines.is_live(&killed));
    assert_eq!(w.status(&killed), WorkflowRunStatus::Running);
    let item = w.item(&id);
    assert_eq!(item.state, QueueState::Running);
    assert_eq!(item.parked_reason, None);
    let created = w.engines.state().created.clone();
    assert_eq!(created.len(), 1, "only the item's own run: {created:?}");
    assert_eq!(w.engines.state().resumes.len(), 1);
}

/// When the engine dies more often than `[general] auto_resume_limit` allows, the item is parked
/// with a reason that says the run was interrupted (#4767), not as a failure of the ticket.
#[test]
fn an_item_whose_run_dies_past_the_limit_is_parked_as_interrupted() {
    let w = World::new(1);
    let id = w.add("1");
    w.settle();
    let run_id = w.run_of(&id);
    assert!(w.engines.enter(&run_id, "check"));
    let limit = w.config.general.auto_resume_limit;
    assert!(limit > 0);

    for death in 1..=limit {
        w.engines.kill(&[&run_id]);
        for _ in 0..10 {
            w.wait(20);
            w.reap();
            if w.engines.is_live(&run_id) {
                break;
            }
        }
        assert!(
            w.engines.is_live(&run_id),
            "not resumed after death {death}"
        );
        assert_eq!(w.item(&id).state, QueueState::Running, "death {death}");
    }
    assert_eq!(w.counted_resumes(&run_id), limit);

    w.engines.kill(&[&run_id]);
    for _ in 0..10 {
        w.wait(20);
        w.reap();
    }

    let resumes = usize::try_from(limit).unwrap();
    assert_eq!(w.engines.resumes_of(&run_id).len(), resumes);
    assert!(!w.engines.is_live(&run_id));
    let item = w.item(&id);
    assert_eq!(item.state, QueueState::Parked);
    let reason = format!("interrupted: run {run_id} died after {limit} resumes");
    assert_eq!(item.parked_reason.as_deref(), Some(reason.as_str()));
}

/// A person's cancel isn't an interruption (#4767): the run ends cancelled, the item is parked
/// with the cancel, and the runner never resumes it, also once its engine's lease ran out.
#[test]
fn a_persons_cancel_ends_the_run_and_is_not_resumed() {
    let w = World::new(1);
    let id = w.add("1");
    w.settle();
    let cancelled = w.run_of(&id);
    assert!(w.engines.enter(&cancelled, "check"));
    w.poll();

    let outcome = crate::workflow::cancel_run(&w.conn, &cancelled, "Cancelled by user").unwrap();
    assert_eq!(outcome, crate::workflow::CancelOutcome::Cancelled);
    // Its engine sees the cancel and ends, without a write of its own.
    w.engines.kill(&[&cancelled]);
    for _ in 0..10 {
        w.wait(20);
        w.reap();
    }

    assert!(w.engines.resumes_of(&cancelled).is_empty());
    assert_eq!(w.counted_resumes(&cancelled), 0);
    assert!(!w.engines.is_live(&cancelled));
    assert_eq!(w.status(&cancelled), WorkflowRunStatus::Cancelled);
    let item = w.item(&id);
    assert_eq!(item.state, QueueState::Parked);
    let reason = item.parked_reason.unwrap_or_default();
    assert!(reason.contains("cancelled"), "{reason}");
    assert!(!reason.starts_with("interrupted:"), "{reason}");
}

/// The runs of one process renew their leases one after the other, so after its death they run
/// out at different polls. That is still one death.
#[test]
fn a_killed_engine_with_nested_runs_gives_one_resume() {
    let w = World::new(1);
    let id = w.add("1");
    w.settle();
    let root = w.run_of(&id);
    let child = w.start_child("1", &root, "iterate-pr");
    let grandchild = w.start_child("1", &child, "review-pr");
    assert!(w.engines.enter(&grandchild, "review"));
    w.poll();

    // The root renewed its lease last ten seconds before the others.
    w.engines.kill(&[&root]);
    w.poll_after(10);
    w.engines.kill(&[&child, &grandchild]);
    w.poll_after(15);
    w.poll_after(10);
    assert!(w.engines.state().resumes.is_empty(), "two leases are live");
    w.poll_after(10);
    for _ in 0..15 {
        w.wait(20);
        w.reap();
    }

    let resumes: Vec<String> = {
        let state = w.engines.state();
        state.resumes.iter().map(|(run, _)| run.clone()).collect()
    };
    assert_eq!(resumes, [root.as_str()]);
    assert_eq!(w.counted_resumes(&root), 1);
    for run in [&root, &child, &grandchild] {
        assert!(w.engines.is_live(run));
        assert_eq!(w.status(run), WorkflowRunStatus::Running);
    }
    assert_eq!(w.item(&id).state, QueueState::Running);
}

/// With a runner, every run that lost its engine is resumed or ended, by it or by the reapers.
/// The only one it has an item for goes on undisturbed.
#[test]
fn no_kind_of_dead_run_is_left_to_nobody() {
    let w = World::new(1);
    let id = w.add("1");
    w.settle();
    let queued = w.run_of(&id);

    // The reapers go by the machine's clock.
    let past = Utc::now() - Duration::hours(1);
    w.engines.at(past);
    let idle = |parent: Option<&str>| new_run(&w.conn, "9", DEFAULT_WORKFLOW, parent);
    let dead = |parent: Option<&str>| {
        let run = idle(parent);
        w.engines.take(&run, None, Places::default());
        w.engines.kill(&[&run]);
        run
    };
    let set = |run: &str, status: WorkflowRunStatus| {
        let store = &w.engines.store;
        let written = store
            .update_run_status(run, status, None, None, past)
            .unwrap();
        assert_eq!(written, RunStatusWrite::Applied);
    };

    let running = dead(None);
    let flagged = idle(None);
    set(&flagged, WorkflowRunStatus::NeedsResume);
    let parent = dead(None);
    let below_dead = dead(Some(&parent));
    let at_gate = idle(None);
    w.engines.take(&at_gate, None, Places::default());
    w.engines.open_gate(&at_gate, "plan-approval");
    w.engines.kill(&[&at_gate]);
    // One nobody ever had, whose steps are over. The finalization reaper hands it to the runner.
    let never_owned = idle(None);
    w.conn
        .execute(
            "UPDATE workflow_runs SET status = 'running', started_at = ?2 WHERE id = ?1",
            [&never_owned, &past.to_rfc3339()],
        )
        .unwrap();

    let completed = dead(None);
    let below_completed = dead(Some(&completed));
    set(&completed, WorkflowRunStatus::Completed);
    let failed = dead(None);
    let below_failed = dead(Some(&failed));
    set(&failed, WorkflowRunStatus::Failed);
    let cancelling = dead(None);
    let below_cancelling = dead(Some(&cancelling));
    set(&cancelling, WorkflowRunStatus::Cancelling);
    let pending = idle(None);
    let agent = run(&w.conn, &pending).parent_run_id.clone();
    AgentManager::new(&w.conn)
        .update_run_failed(&agent, "its process is gone")
        .unwrap();

    w.engines.at(w.now.get());
    for _ in 0..10 {
        w.reap();
        w.wait(20);
    }

    for run in [&running, &flagged, &parent, &at_gate, &never_owned] {
        assert_eq!(w.engines.resumes_of(run), [ResumeReason::Died]);
        assert!(w.engines.is_live(run));
    }
    assert!(w.engines.is_live(&below_dead), "its parent brought it back");
    assert_eq!(w.engines.state().resumes.len(), 5);
    for (run, ended) in [
        (&below_completed, WorkflowRunStatus::Cancelled),
        (&below_failed, WorkflowRunStatus::Failed),
        (&cancelling, WorkflowRunStatus::Cancelled),
        (&below_cancelling, WorkflowRunStatus::Cancelled),
        (&pending, WorkflowRunStatus::Failed),
    ] {
        assert_eq!(w.status(run), ended);
    }
    assert!(w.engines.is_live(&queued));
    assert_eq!(w.engines.holders(&agent_pool()), [queued]);
}

/// The run of an item whose process died before it took it is started again, and not created
/// twice.
#[test]
fn a_queued_run_whose_process_never_came_is_started_again() {
    let w = World::new(1);
    w.engines.state().lose_start = true;
    let id = w.add("1");
    w.settle();
    let lost = w.run_of(&id);
    assert_eq!(w.status(&lost), WorkflowRunStatus::Pending);
    assert!(!w.engines.is_live(&lost));

    for _ in 0..8 {
        w.reap();
        w.wait(20);
    }

    assert_eq!(w.engines.state().started, [lost.as_str(), lost.as_str()]);
    assert_eq!(w.engines.state().created.len(), 1);
    assert!(w.engines.has_place(&lost));
    assert_eq!(w.item(&id).state, QueueState::Running);
}

/// Nobody is left to use the place it waits for, so it doesn't stay in line.
#[test]
fn a_suspended_run_below_an_ended_root_is_ended() {
    let w = World::new(1);
    let id = w.add("1");
    w.settle();
    assert!(w.engines.enter(&w.run_of(&id), "implement"));

    let root = new_run(&w.conn, "9", DEFAULT_WORKFLOW, None);
    let below = new_run(&w.conn, "9", "iterate-pr", Some(&root));
    crate::queue::suspend_for_place(&w.conn, &below, &agent_pool(), "fix");
    w.engines.take(&root, None, Places::default());
    w.engines.finish(&root);

    for _ in 0..10 {
        w.reap();
        w.wait(20);
    }

    assert_eq!(w.status(&below), WorkflowRunStatus::Cancelled);
}

/// Outside the queue, nobody starts such a run again, so it is ended. The same for one below a
/// root that ended.
#[test]
fn a_run_outside_the_queue_whose_process_never_came_is_ended() {
    let w = World::new(1);
    let pending = new_run(&w.conn, "8", DEFAULT_WORKFLOW, None);
    let root = new_run(&w.conn, "9", DEFAULT_WORKFLOW, None);
    let below = new_run(&w.conn, "9", "iterate-pr", Some(&root));
    w.engines.take(&root, None, Places::default());
    w.engines.finish(&root);
    // The reapers go by the machine's clock.
    let past = (Utc::now() - Duration::hours(1)).to_rfc3339();
    w.conn
        .execute(
            "UPDATE workflow_runs SET started_at = ?1 WHERE status = 'pending'",
            [&past],
        )
        .unwrap();

    for _ in 0..10 {
        w.reap();
        w.wait(20);
    }

    assert_eq!(w.status(&pending), WorkflowRunStatus::Failed);
    assert_eq!(w.status(&below), WorkflowRunStatus::Failed);
}

// ---------------------------------------------------------------------------------------
// A second gate (#4085)
// ---------------------------------------------------------------------------------------

/// The second gate is in a child run, and opens before the runner has seen the first one
/// answered.
#[test]
fn a_ticket_runs_second_gate_is_asked_and_its_slot_is_free() {
    let w = World::new(1);
    let (first, second) = (w.add("1"), w.add("2"));
    w.settle();
    let asks = w.run_of(&first);
    let plan = w.engines.open_gate(&asks, "plan-approval");
    w.settle();
    w.assert_asks(&first, &asks, &plan);
    let other = w.run_of(&second);
    w.engines.leave(&other);

    assert_eq!(w.answer(&asks, &plan), AfterAnswer::Continues);
    w.engines.see_answer(&asks);
    assert!(w.engines.enter(&asks, "implement"));
    let child = w.start_child("1", &asks, "iterate-pr");
    assert!(w.engines.enter(&child, "fix"));
    let stop = w.engines.open_gate(&child, "review-stop");
    w.poll();

    assert_eq!(w.item(&first).state, QueueState::Gated);
    w.assert_asks(&first, &child, &stop);
    assert_eq!(w.engines.holders(&agent_pool()), Vec::<String>::new());
    assert!(w.engines.enter(&other, "review"));

    // Answered while the slot is taken, it waits for that and asks nobody.
    let third = w.add("3");
    w.settle();
    assert_eq!(w.answer(&child, &stop), AfterAnswer::WaitsForSlot);
    w.engines.see_answer(&child);
    assert!(!w.engines.enter(&child, "fix-again"));
    w.settle();
    let held = w.entry(&first);
    assert_eq!(held.item.state, QueueState::Running);
    assert!(held.waiting_for_slot.is_some() && held.waiting_gate.is_none());
    assert!(!held.needs_person());
    assert!(w.engines.resumes_of(&asks).is_empty());

    // It goes on before the ticket that hasn't started.
    w.engines.leave(&other);
    w.settle();
    assert_eq!(w.engines.resumes_of(&asks), [granted(agent_pool())]);
    assert_eq!(w.engines.holders(&agent_pool()), [child]);
    assert_eq!(w.item(&first).state, QueueState::Running);
    assert_eq!(w.item(&third).workflow_run_id, None);
}

/// The same of a merge run, whose place is its item's.
#[test]
fn a_merge_runs_second_gate_is_asked_and_lets_other_merges_pass() {
    let w = World::new(2);
    let pool = merge_pool("alpha", "main");
    let (first, second) = (w.add("1"), w.add("2"));
    w.settle();
    w.finish_run(&first);
    w.finish_run(&second);
    w.settle();
    assert_eq!(w.item(&first).state, QueueState::Merging);
    assert_eq!(w.item(&second).state, QueueState::Approved);
    let asks = w.merge_run_of(&first);
    assert_eq!(w.engines.holders(&pool), [first.as_str()]);

    // The other PR passes it at its gate, and the answer waits for that merge.
    let sign_off = w.engines.open_gate(&asks, "sign-off");
    w.settle();
    w.assert_asks(&first, &asks, &sign_off);
    assert_eq!(w.item(&second).state, QueueState::Merging);
    assert_eq!(w.engines.holders(&pool), [second.as_str()]);
    assert_eq!(w.answer(&asks, &sign_off), AfterAnswer::WaitsForMerge);
    w.engines.see_answer(&asks);
    assert!(!w.engines.enter(&asks, "sync-base"));
    w.settle();
    let held = w.entry(&first);
    let ahead = held.waiting_for_merge.as_ref().expect("no merge is ahead");
    assert_eq!(ahead.item_id, second);
    assert!(!held.needs_person());
    assert!(w.engines.resumes_of(&asks).is_empty());
    w.engines.finish(&w.merge_run_of(&second));
    w.settle();
    assert_eq!(w.item(&second).state, QueueState::Merged);
    assert_eq!(w.engines.resumes_of(&asks), [granted(pool.clone())]);
    assert_eq!(w.engines.holders(&pool), [first.as_str()]);

    // Two more gates, the last one in a child run, with no poll between the answer and that.
    let again = w.engines.open_gate(&asks, "approve-merge");
    w.settle();
    w.assert_asks(&first, &asks, &again);
    assert_eq!(w.answer(&asks, &again), AfterAnswer::Continues);
    w.engines.see_answer(&asks);
    assert!(w.engines.enter(&asks, "fix"));
    let child = w.start_child("1", &asks, "fix-acceptance");
    assert!(w.engines.enter(&child, "fix"));
    let nested = w.engines.open_gate(&child, "review-stop");
    w.poll();
    w.assert_asks(&first, &child, &nested);
    assert_eq!(w.engines.holders(&pool), Vec::<String>::new());

    assert_eq!(w.answer(&child, &nested), AfterAnswer::Continues);
    w.engines.see_answer(&child);
    assert!(w.engines.enter(&child, "fix-again"));
    w.settle();
    assert_eq!(w.engines.holders(&pool), [first.as_str()]);
    w.engines.finish(&child);
    w.merge_all(&[&first]);
    assert_eq!(w.engines.resumes_of(&asks).len(), 1);
    assert_eq!(w.engines.holders(&pool), Vec::<String>::new());
}

// ---------------------------------------------------------------------------------------
// A gate answered (#4226)
// ---------------------------------------------------------------------------------------

/// The state of item `id` in `queue status --json`.
fn json_state(w: &World, id: &str) -> serde_json::Value {
    let status = crate::queue::QueueStatusItem::from(&w.entry(id));
    serde_json::to_value(status).unwrap()["state"].clone()
}

/// An approved plan gate whose run goes on at once: running at the runner's next poll.
#[test]
fn an_approved_gate_is_running_at_the_next_poll() {
    let w = World::new(1);
    let first = w.add("1");
    w.settle();
    let asks = w.run_of(&first);
    let plan = w.engines.open_gate(&asks, "plan-approval");
    w.settle();
    assert_eq!(w.item(&first).state, QueueState::Gated);
    w.assert_asks(&first, &asks, &plan);

    assert_eq!(w.answer(&asks, &plan), AfterAnswer::Continues);
    w.engines.see_answer(&asks);
    assert!(w.engines.enter(&asks, "implement"));
    w.poll();

    let entry = w.entry(&first);
    assert_eq!(entry.item.state, QueueState::Running);
    assert!(entry.waiting_gate.is_none());
    assert!(!entry.needs_person());
    assert_eq!(entry.shown_state(), "running");
}

/// An approved plan gate whose run then waits for the agent place another ticket has: running
/// at the next poll, with the place it waits for, and no person asked.
#[test]
fn an_approved_gate_waiting_for_a_slot_is_running_at_the_next_poll() {
    let w = World::new(1);
    let (first, second) = (w.add("1"), w.add("2"));
    w.settle();
    let asks = w.run_of(&first);
    let plan = w.engines.open_gate(&asks, "plan-approval");
    w.settle();
    w.assert_asks(&first, &asks, &plan);
    let other = w.run_of(&second);
    assert_eq!(w.engines.holders(&agent_pool()), [other.as_str()]);

    assert_eq!(w.answer(&asks, &plan), AfterAnswer::WaitsForSlot);
    w.engines.see_answer(&asks);
    assert!(!w.engines.enter(&asks, "implement"));
    w.poll();

    let held = w.entry(&first);
    assert_eq!(held.item.state, QueueState::Running);
    assert!(held.waiting_gate.is_none());
    let slot = held
        .waiting_for_slot
        .as_ref()
        .expect("no slot wait is shown");
    assert!(slot.answered_gate.is_some(), "{slot:?}");
    assert!(!held.needs_person());
    assert_eq!(held.shown_state(), "running");
    assert_eq!(json_state(&w, &first), "running");

    // The place comes free: the run goes on and the item stays running.
    w.engines.leave(&other);
    w.settle();
    assert_eq!(w.engines.resumes_of(&asks), [granted(agent_pool())]);
    assert_eq!(w.item(&first).state, QueueState::Running);
    assert_eq!(w.entry(&first).waiting_for_slot, None);
}

/// A ticket run at its own gate, and an `iterate-pr` it called at the child's gate.
fn at_child_gate(w: &World) -> (String, String, String) {
    let first = w.add("1");
    w.settle();
    let parent = w.run_of(&first);
    let child = w.start_child("1", &parent, "iterate-pr");
    assert!(w.engines.enter(&child, "fix"));
    let stop = w.engines.open_gate(&child, "review-stop");
    w.poll();
    assert_eq!(w.item(&first).state, QueueState::Gated);
    w.assert_asks(&first, &child, &stop);
    (first, child, stop)
}

/// The same of a gate in a called workflow, approved.
#[test]
fn an_approved_gate_in_a_called_workflow_is_running_at_the_next_poll() {
    let w = World::new(1);
    let (first, child, stop) = at_child_gate(&w);

    assert_eq!(w.answer(&child, &stop), AfterAnswer::Continues);
    w.engines.see_answer(&child);
    assert!(w.engines.enter(&child, "fix-again"));
    w.poll();

    let entry = w.entry(&first);
    assert_eq!(entry.item.state, QueueState::Running);
    assert!(entry.waiting_gate.is_none());
    assert!(!entry.needs_person());
}

/// A rejection that starts another round is an answer too.
#[test]
fn a_rejected_gate_that_starts_another_round_is_running_at_the_next_poll() {
    let w = World::new(1);
    let (first, child, stop) = at_child_gate(&w);

    assert_eq!(w.reject(&child, &stop), AfterAnswer::Continues);
    w.engines.see_answer(&child);
    assert!(w.engines.enter(&child, "address-reviews"));
    w.poll();

    let entry = w.entry(&first);
    assert_eq!(entry.item.state, QueueState::Running);
    assert!(entry.waiting_gate.is_none());
    assert!(!entry.needs_person());
}

/// A gate nobody answered keeps its item `gated`, its run's own and a called one's alike.
#[test]
fn an_unanswered_gate_stays_gated() {
    let w = World::new(2);
    let first = w.add("1");
    w.settle();
    let asks = w.run_of(&first);
    let plan = w.engines.open_gate(&asks, "plan-approval");
    w.settle();
    w.settle();
    assert_eq!(w.item(&first).state, QueueState::Gated);
    w.assert_asks(&first, &asks, &plan);

    let second = w.add("2");
    w.settle();
    let parent = w.run_of(&second);
    let child = w.start_child("2", &parent, "iterate-pr");
    assert!(w.engines.enter(&child, "fix"));
    let stop = w.engines.open_gate(&child, "review-stop");
    w.settle();
    w.settle();
    assert_eq!(w.item(&second).state, QueueState::Gated);
    w.assert_asks(&second, &child, &stop);
    assert_eq!(w.item(&first).state, QueueState::Gated);
}

/// The incident: a run that never had a gate waits for a place mid-run, for `compute` or for a
/// full `agent` pool. Its item stays `running`, with the place it waits for, and asks nobody.
#[test]
fn a_slot_wait_mid_run_is_not_a_gate() {
    let w = World::new(1);
    let (compute, agent) = (compute(), agent_pool());
    let ids = ["1", "2", "3", "4"].map(|n| w.add(n));
    w.settle();
    let one = w.run_of(&ids[0]);
    assert!(w.engines.enter_pool(&one, "verify", Some(&compute)));
    w.settle();
    let two = w.run_of(&ids[1]);
    assert!(w.engines.enter_pool(&two, "verify", Some(&compute)));
    w.settle();
    let three = w.run_of(&ids[2]);

    // Both `compute` places are taken: its verify waits.
    assert!(!w.engines.enter_pool(&three, "verify", Some(&compute)));
    w.settle();
    let waits = w.entry(&ids[2]);
    assert_eq!(waits.item.state, QueueState::Running);
    assert!(waits.waiting_gate.is_none());
    assert!(waits.waiting_for_slot.is_some());
    assert!(!waits.needs_person());
    assert_eq!(json_state(&w, &ids[2]), "running");
    let says = waits_for(&w, &ids[2]);
    assert_eq!(says.as_deref(), Some("waiting for compute (verify)"));

    // A verify ends: it gets `compute`, and its fix then waits for the agent place the fourth
    // ticket's run has.
    let four = w.run_of(&ids[3]);
    assert_eq!(w.engines.holders(&agent), [four.as_str()]);
    w.engines.leave(&one);
    w.settle();
    assert_eq!(w.engines.resumes_of(&three), [granted(compute.clone())]);
    assert!(!w.engines.enter(&three, "fix-verify"));
    w.settle();
    let waits = w.entry(&ids[2]);
    assert_eq!(waits.item.state, QueueState::Running);
    assert!(waits.waiting_for_slot.is_some());
    assert!(!waits.needs_person());
    assert_eq!(json_state(&w, &ids[2]), "running");
    let says = waits_for(&w, &ids[2]);
    assert_eq!(
        says.as_deref(),
        Some("waiting for a free slot (fix-verify)")
    );
}

// ---------------------------------------------------------------------------------------
// The runner and its notes
// ---------------------------------------------------------------------------------------

/// A usage refusal is noted for `queue status`, and usage isn't asked again until it runs out or
/// `queue run` clears it.
#[test]
fn a_usage_hold_is_noted_and_usage_is_asked_again_once_it_is_cleared() {
    let w = World::new(1);
    let until = w.now.get() + Duration::hours(2);
    w.engines.state().refused_until = Some(until);
    let id = w.add("1");
    w.settle();

    let hold = || runner_status(&w.conn).unwrap().admission_hold_until;
    let asked = || w.engines.state().asked;
    assert_eq!(hold(), Some(until.to_rfc3339()));
    let message = runner_status(&w.conn).unwrap().admission_message;
    assert_eq!(message.as_deref(), Some("over the 5-hour threshold"));
    assert!(w.engines.state().created.is_empty());
    let before = asked();
    w.settle();
    assert_eq!(asked(), before, "a hold in force asks nothing");

    assert!(clear_holds(&w.conn).unwrap());
    assert_eq!(hold(), None);
    w.poll();
    assert!(asked() > before);
    assert_eq!(hold(), Some(until.to_rfc3339()), "refused again");

    w.engines.state().refused_until = None;
    assert!(clear_holds(&w.conn).unwrap());
    w.settle();
    assert_eq!(w.item(&id).state, QueueState::Running);
    assert_eq!(hold(), None);
    assert!(!clear_holds(&w.conn).unwrap());
}

/// What the runner finds of a ticket's blockers is stored, for the readers that don't ask GitHub.
#[test]
fn the_runner_stores_whether_a_ticket_is_blocked() {
    let w = World::new(1);
    let blocker = w.add("1");
    let free = w.add("2");
    let blocked = w.add("3");
    let ticket_of = |id: &str| w.item(id).ticket_id;
    insert_blocks_edge(&w.conn, &ticket_of(&blocker), &ticket_of(&blocked));
    let unblocked = |id: &str| {
        let row = Stores::on(&w.conn).unwrap().row(&w.conn, id).unwrap();
        row.unwrap().item.payload.unblocked
    };
    assert!(!unblocked(&free) && !unblocked(&blocked));

    w.settle();
    assert!(unblocked(&free) && !unblocked(&blocked));
    assert_eq!(w.item(&free).state, QueueState::Ready);
    assert_eq!(w.item(&blocked).state, QueueState::Pending);

    // The free ticket has the slot now, so the other one is only ready.
    w.merge_all(&[&blocker]);
    w.settle();
    assert_eq!(w.item(&free).state, QueueState::Running);
    assert!(unblocked(&blocked));
    assert_eq!(w.item(&blocked).state, QueueState::Ready);
}

/// Ticket `n` of alpha, which isn't in the queue, blocks the item `id` (#4399).
fn block_from_outside(w: &World, id: &str, n: &str) {
    let blocker = ticket(&w.conn, n);
    insert_blocks_edge(&w.conn, &blocker.id, &w.item(id).ticket_id);
}

/// The blockers of `id` as a read that asks GitHub nothing lists them: `snapshot`, which the API,
/// the app and the live events go by.
fn stored_blockers(w: &World, id: &str) -> Vec<String> {
    let entry = w.entry(id);
    entry
        .waiting_on
        .iter()
        .map(|b| b.source_id.clone())
        .collect()
}

/// GitHub says issue `n` is closed as completed, or not.
fn close_completed(w: &World, n: &str, closed: bool) {
    let mut github = w.github.lock().unwrap();
    if closed {
        github.closed_completed.insert(n.to_string());
    } else {
        github.closed_completed.remove(n);
    }
}

/// `queue pause`.
fn pause(w: &World) {
    let request = crate::queue::PauseRequest {
        reason: Some("cutting a release".into()),
        ..Default::default()
    };
    crate::queue::pause_queue(&w.conn, &request, w.now.get()).unwrap();
}

/// The state of `id`'s ready check.
fn check_of(w: &World, id: &str) -> Option<crate::queue::CheckState> {
    w.item(id).check.map(|check| check.state)
}

/// `id` as the API's `GET /api/queue/items/{id}` answers: runkon's wait and conductor's detail,
/// in JSON.
fn api_item(w: &World, id: &str) -> (Option<runkon_queue::Wait>, serde_json::Value) {
    let db = w.dir.path().join("conductor.db");
    let queue = SettledQueue::open(&db, w.config.clone(), ItemFilter::Open).unwrap();
    let view = queue.ops().unwrap().get(id, w.now.get()).unwrap();
    (view.wait, serde_json::to_value(&view.detail).unwrap())
}

/// The ticket numbers in the `waiting_on` of a JSON item.
fn json_blockers(item: &serde_json::Value) -> Vec<String> {
    let listed = item["waiting_on"].as_array().unwrap();
    listed
        .iter()
        .map(|b| b["ticket"].as_str().unwrap().to_string())
        .collect()
}

/// A pending ticket whose check is due and that two GitHub tickets outside the queue block: once
/// GitHub says one is closed as completed, a runner pass stores that, and the stored read lists
/// only the other.
#[test]
fn a_due_check_keeps_which_blockers_github_says_are_done() {
    let w = World::new(1);
    let id = w.add_with("1", true);
    block_from_outside(&w, &id, "7");
    block_from_outside(&w, &id, "8");
    close_completed(&w, "7", true);
    assert_eq!(stored_blockers(&w, &id), ["7", "8"], "nothing asked yet");

    w.poll();
    assert_eq!(w.item(&id).state, QueueState::Pending);
    assert!(matches!(
        check_of(&w, &id),
        Some(crate::queue::CheckState::Due | crate::queue::CheckState::Checking)
    ));
    assert_eq!(stored_blockers(&w, &id), ["8"]);
}

/// The same while the queue is paused: the pass stores the answer and starts nothing.
#[test]
fn blocker_answers_are_kept_while_the_queue_is_paused() {
    let w = World::new(1);
    pause(&w);
    let id = w.add_with("1", true);
    block_from_outside(&w, &id, "7");
    block_from_outside(&w, &id, "8");
    close_completed(&w, "7", true);
    assert_eq!(stored_blockers(&w, &id), ["7", "8"]);

    w.poll();
    w.poll_after(61);
    assert_eq!(stored_blockers(&w, &id), ["8"]);
    assert!(
        w.engines.state().created.is_empty(),
        "a pause starts nothing"
    );
    assert_eq!(w.item(&id).state, QueueState::Pending);
    assert_eq!(check_of(&w, &id), Some(crate::queue::CheckState::Due));
}

/// With both blockers done, the item waits for its ready check and names no blocker: in the
/// stored read, in its wait and in the API's.
#[test]
fn with_every_blocker_done_the_wait_is_the_ready_check() {
    for paused in [false, true] {
        let w = World::new(1);
        if paused {
            pause(&w);
        }
        let id = w.add_with("1", true);
        block_from_outside(&w, &id, "7");
        block_from_outside(&w, &id, "8");
        close_completed(&w, "7", true);
        close_completed(&w, "8", true);
        w.poll();

        let entry = w.entry(&id);
        assert_eq!(entry.waiting_on, Vec::new(), "paused: {paused}");
        assert_eq!(entry.item.state, QueueState::Pending);
        let check = check_of(&w, &id);
        if paused {
            assert_eq!(check, Some(crate::queue::CheckState::Due));
            assert!(
                matches!(
                    entry.wait,
                    Some(Wait::Resource(ResourceWait::QueuePaused { .. }))
                ),
                "{:?}",
                entry.wait
            );
        } else {
            assert!(matches!(
                check,
                Some(crate::queue::CheckState::Due | crate::queue::CheckState::Checking)
            ));
            assert!(
                !matches!(
                    entry.wait,
                    Some(Wait::Resource(ResourceWait::Blocker { .. }))
                ),
                "{:?}",
                entry.wait
            );
        }

        let (wait, detail) = api_item(&w, &id);
        assert_eq!(json_blockers(&detail), Vec::<String>::new());
        match &wait {
            Some(runkon_queue::Wait::Blocker { .. }) => panic!("waits for a blocker: {wait:?}"),
            // Its check's place, when it waits for one.
            Some(runkon_queue::Wait::Slot { pool, .. }) => {
                assert_eq!(*pool, PoolKey::new(CHECK_POOL))
            }
            _ => {}
        }
        // The API's detail says the check is what is left.
        let shown = detail["check"]["state"].as_str().unwrap();
        if paused {
            assert_eq!(shown, "due");
        } else {
            assert!(["due", "checking"].contains(&shown), "{shown}");
        }
    }
}

/// A lookup that fails keeps what was stored, and a blocker that is reopened is listed again
/// after the next lookup.
#[test]
fn a_failed_lookup_keeps_what_was_stored_and_a_reopened_blocker_comes_back() {
    let w = World::new(1);
    let id = w.add_with("1", true);
    block_from_outside(&w, &id, "7");
    block_from_outside(&w, &id, "8");
    close_completed(&w, "7", true);
    w.poll();
    assert_eq!(stored_blockers(&w, &id), ["8"]);

    w.github.lock().unwrap().failing_closed.insert("7".into());
    w.poll_after(61);
    assert_eq!(
        stored_blockers(&w, &id),
        ["8"],
        "kept after a failed lookup"
    );

    w.github.lock().unwrap().failing_closed.clear();
    close_completed(&w, "7", false);
    w.poll_after(61);
    assert_eq!(stored_blockers(&w, &id), ["7", "8"], "reopened");
}

/// A runner started at a login before the network is up (#4597): the lookups of its first poll
/// fail, nothing is parked, and the next poll looks again.
#[test]
fn a_failed_lookup_at_the_first_poll_parks_nothing_and_the_next_poll_looks_again() {
    let w = World::new(1);
    let id = w.add_with("1", true);
    block_from_outside(&w, &id, "7");
    close_completed(&w, "7", true);
    w.github.lock().unwrap().failing_closed.insert("7".into());
    w.poll();
    assert_ne!(w.item(&id).state, QueueState::Parked, "{:?}", w.item(&id));

    w.github.lock().unwrap().failing_closed.clear();
    w.poll_after(61);
    assert_eq!(stored_blockers(&w, &id), Vec::<String>::new());
    assert_ne!(w.item(&id).state, QueueState::Parked, "{:?}", w.item(&id));
}

/// After a pass, the API's answer and `conductor queue status`, which asks GitHub itself, list the
/// same blockers.
#[test]
fn queue_status_and_the_api_list_the_same_blockers() {
    let w = World::new(1);
    let id = w.add_with("1", true);
    block_from_outside(&w, &id, "7");
    block_from_outside(&w, &id, "8");
    close_completed(&w, "7", true);
    w.poll();

    let (wait, detail) = api_item(&w, &id);
    let api = json_blockers(&detail);

    // What `conductor queue status --json` runs, with the runner's GitHub.
    let lookup = FakeLookup(w.github.clone());
    let read = crate::queue::refresh_queue(&w.conn, &w.config, &lookup).unwrap();
    let status = crate::queue::status_json(&read.entries, &read.runner.unwrap());
    let item = status["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id.as_str())
        .unwrap();
    assert_eq!(json_blockers(item), ["8"]);
    assert_eq!(api, json_blockers(item));
    // And runkon's wait of the API names that one only.
    let label = w.entry(&id).waiting_on[0].label();
    match wait {
        Some(runkon_queue::Wait::Blocker { blockers }) => {
            let labels: Vec<String> = blockers.into_iter().map(|b| b.label).collect();
            assert_eq!(labels, [label]);
        }
        // Its check runs: runkon says nothing of an item it works on.
        None => {}
        other => panic!("waits for {other:?}"),
    }
}

#[test]
fn a_second_runner_is_refused_until_the_first_one_stops() {
    let w = World::new(1);
    w.engines.state().refused_until = Some(w.now.get() + Duration::hours(2));
    let id = w.add("1");
    w.settle();

    let Started::AlreadyRunning { pid } = start_runner(&w.conn, &w.config, &w.engines) else {
        panic!("two runners at once");
    };
    assert_eq!(pid, Some(std::process::id()));
    // The refused one changed nothing: the first goes on, and its notes stand.
    let status = runner_status(&w.conn).unwrap();
    assert!(status.running && status.admission_hold_until.is_some());
    w.engines.state().refused_until = None;
    clear_holds(&w.conn).unwrap();
    w.settle();
    assert_eq!(w.item(&id).state, QueueState::Running);

    w.driver.borrow().runner().shutdown(w.now.get()).unwrap();
    let next = start_runner(&w.conn, &w.config, &w.engines);
    let Started::Runner(next) = next else {
        panic!("the stopped runner still refuses");
    };
    next.wait_for_threads();
}

#[test]
fn the_world_waits_for_a_cleanup_held_back_at_the_end_of_a_test() {
    let w = World::new(1);
    let returned = Arc::new(AtomicBool::new(false));
    let seen = returned.clone();
    // After `w`, so that a failing assertion drops it first and the hook's `recv` returns.
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    w.on_clean(move || {
        let _ = wait.lock().unwrap().recv();
        seen.store(true, Ordering::SeqCst);
    });

    let id = w.add("1");
    w.settle();
    w.finish_run(&id);
    w.settle();
    assert_eq!(w.item(&id).state, QueueState::Merging);
    w.engines.finish(&w.merge_run_of(&id));
    // Polled until the cleanup's thread has started, and no more: the hook holds it back.
    let mut polls = 0;
    while w.driver.borrow().merged_cleanup_thread_finished() != Some(false) {
        polls += 1;
        assert!(polls <= 40, "no cleanup started after the merge");
        w.poll();
    }

    // The item is merged, and the thread, with its connection, is still there.
    assert_eq!(w.item(&id).state, QueueState::Merged);
    assert_eq!(
        w.driver.borrow().merged_cleanup_thread_finished(),
        Some(false)
    );
    assert!(!returned.load(Ordering::SeqCst));

    release.send(()).unwrap();
    // What the world's `Drop` calls.
    w.wait_for_threads();

    assert!(returned.load(Ordering::SeqCst));
    assert_eq!(
        w.driver.borrow().merged_cleanup_thread_finished(),
        Some(true)
    );
}
