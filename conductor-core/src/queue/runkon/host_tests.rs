//! runkon's runner with conductor's host (#4020), driven through [`QueueDriver`] with the queue,
//! the pools and the runs in a scratch database, and a fake launcher.
//!
//! [`scenarios`] lists every scenario of conductor's own runner, which this one replaced (#4021):
//! the test that covers it, or why there is none.
//!
//! A poll starts work before it records the runs that ended, so what follows an ending starts one
//! poll later. [`Fixture::settle`] polls until nothing moves.

mod acceptance;
mod answer;
mod branch_builds;
mod branch_suites;
mod checks;
mod commands;
mod conflict_waits;
mod cost_cap;
mod disk_hold;
mod failures;
mod finished_run;
mod handoffs;
mod held_runs;
mod holds;
mod merged_cleanup;
mod merges;
mod notices;
mod prepared_base;
mod prepares;
mod queued_releases;
mod releases;
mod resumed_runs;
mod retries;
mod scenarios;
mod start_holds;
mod ticket_runs;
mod transient;
mod turn_limit;
mod wake;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use chrono::{DateTime, Duration, Utc};
use runkon_flow::types::GatePlace;
use runkon_pool::{Holder, Place, PoolKey, PoolStore, SqlitePoolStore, SqliteWakeSignal};
use runkon_queue::{
    AfterTarget, ItemId, NewItem, ParkReason, PhaseState, QueueError, QueueEvent, QueueStore,
    ResumeReason, RetryOption, RunResume, RunStart, Runner, RunnerConfig, RunnerStores,
    SqliteQueueStore,
};
use rusqlite::{named_params, Connection};

use super::item::{AGENT_POOL, MAX_ATTEMPTS};
use super::launcher::{BranchSuitesRequest, BranchSuitesStart, ReleaseStart, ReleaseStartRequest};
use super::mapping::RunkonItem;
use super::*;
use crate::config::{Config, HookConfig};
use crate::error::{ConductorError, Result, SubprocessFailure};
use crate::queue::check;
use crate::queue::conflict_wait::TrialMerge;
use crate::queue::follow_up::{CheckOutcome, PendingCheck};
use crate::queue::release_wait::{BaseNeeds, BranchOutcome, Milestone, ReleasePr};
use crate::queue::runner::{runner_info, MERGE_WORKFLOW};
use crate::queue::{
    find_repo, merge_def, park_kind, suspend_for_place_at, AfterAnswer, CheckState, GateAnswer,
    ItemHold, MergeLookup, ParkKind, ParkedFrom, QueueItem, QueueState, SignOff, CHECK_WORKFLOW,
    DEFAULT_WORKFLOW,
};
use crate::repo::Repo;
use crate::test_helpers::{
    insert_blocks_edge, insert_test_agent_run_with, insert_test_repo, insert_test_wf_step,
    insert_test_worktree, make_ticket, open_test_db_file, seed_workflow_run_on_worktree,
    write_merge_def, TestAgentRun,
};
use crate::tickets::TicketSyncer;
use crate::usage::admission::{
    AdmissionDecision, AdmissionReason, RunSize, RunSizeSource, WindowCheck,
};
use crate::workflow::engine_store::ConductorPersistence;
use crate::workflow::{ConductorWorkflowRun, GateKind, GateWait, WaitingOn, WorkflowRunStatus};
use crate::worktree::{MergedWorktreeCleanup, Worktree, WorktreeManager};

/// What `refuse` is keyed by for a resume.
const RESUME: &str = "resume";

/// A run the launcher created.
#[derive(Debug, Clone)]
struct Launch {
    item: String,
    workflow: String,
    run: String,
    inputs: HashMap<String, String>,
}

/// What the launcher was asked, and what it answers next.
#[derive(Default)]
struct Fake {
    launches: Vec<Launch>,
    /// Each resume: the run and the step.
    resumes: Vec<(String, Option<String>)>,
    /// What the last resume was told.
    last_resume: Option<RunResume>,
    /// The workflows admission was asked about.
    admitted: Vec<String>,
    /// Workflows admission refuses, with the window's reset.
    refuse: HashMap<String, Option<DateTime<Utc>>>,
    /// The refusals are by the 7-day window, with no 5-hour reading.
    seven_day_only: bool,
    missing_workflows: HashSet<String>,
    /// How many of the next calls fail.
    create_failures: u32,
    busy_creates: u32,
    /// How many of the next calls fail as `gh` does while the network is down.
    offline_creates: u32,
    start_failures: u32,
    worktree_failures: u32,
    fingerprints: HashMap<String, String>,
    fingerprint_fails: bool,
    /// How often a ticket was read.
    reads: usize,
    /// Each base fetch, with the reads before it.
    base_fetches: Vec<(String, usize)>,
    base_fetch_fails: bool,
    /// Per checkout sync, the runs created before it.
    checkout_syncs: Vec<usize>,
    /// The items whose worktree got a new base before a retry.
    base_merges: Vec<String>,
    base_merge_fails: Option<String>,
    base_checks: Vec<String>,
    /// The head of each base on `origin`, by base; a base missing here has no branch there.
    remote_heads: HashMap<String, String>,
    /// Each read of a base's head on `origin`, by base.
    remote_head_reads: Vec<String>,
    remote_head_fails: bool,
    /// The worktrees whose cleanup was asked for after a merge, once per attempt.
    cleaned: Vec<String>,
    /// The release PR of each version (#3819); one missing here has none.
    release_prs: HashMap<String, ReleasePr>,
    /// The releases origin has neither the branch nor the tag of (#4742); any other is known.
    unknown_releases: HashSet<String>,
    /// The versions the release watch asked origin about (#4742), in order.
    known_probes: Vec<String>,
    /// The tags on a commit of the default branch, with that commit.
    tags_on_default: HashMap<String, String>,
    /// The branches that exist already, and what making sure of them finds; any other is created.
    existing_branches: HashMap<String, BranchOutcome>,
    /// Each branch the runner made sure of, in order.
    ensured: Vec<String>,
    /// The GitHub milestones by title; one missing here doesn't exist.
    milestones: HashMap<String, Milestone>,
    /// Each call of the release watch (#4478): `release_pr <version>`, `tag_on_default <tag>`
    /// and `milestone <title>`, in order.
    release_calls: Vec<String>,
    /// The pipeline base that every branch pins, and the conductor it needs.
    base_needs: Option<BaseNeeds>,
    /// How many times the pipeline base was read.
    base_needs_reads: usize,
    /// Reading the pipeline base fails.
    base_needs_fails: bool,
    /// The PR head of each branch, by repo slug and branch (#4587); a branch missing here has
    /// none.
    heads: HashMap<(String, String), String>,
    /// The pairs of heads whose trial merge conflicts, in either order.
    conflicts: HashSet<(String, String)>,
    /// Every trial merge fails.
    trial_fails: bool,
    /// Each trial merge, with the two heads in the order asked.
    trial_calls: Vec<(String, String)>,
    /// How many PR heads were read from git.
    head_reads: usize,
    /// The head of each base and the build its `verify.toml` asks for (#4752); a base missing
    /// here has no branch on origin.
    build_heads: HashMap<String, crate::queue::branch_build::BaseHead>,
    /// How many times a base's head was read from origin.
    build_head_reads: usize,
    /// The files changed between two commits, by (from, to); a pair missing here fails.
    changed_files: HashMap<(String, String), Vec<String>>,
    /// Each build started: its base, commit and spec.
    builds: Vec<(String, String, crate::queue::branch_build::BuildSpec)>,
    /// The builds kept on disk, by base: their commit and binary.
    disk_builds: HashMap<String, (String, PathBuf)>,
    /// Each prune: the base and what it kept.
    prunes: Vec<(String, HashSet<PathBuf>)>,
    /// The build each run was started or resumed with, in order.
    run_builds: Vec<(String, Option<PathBuf>)>,
    /// Each queued release started (#4454): its version and run, in order.
    release_starts: Vec<(String, String)>,
    /// How often `start_release` was called, also by a call still held at its gate.
    release_start_calls: usize,
    /// Why the worktree of the next queued release can't be used; `None` starts it.
    release_refusal: Option<String>,
    /// How often a queued release's worktree was refused.
    release_refusals: usize,
}

/// What GitHub says of an issue by an `OWNER`, with no labels: it starts.
pub(super) fn trusted_facts() -> crate::github::IssueStartFacts {
    crate::github::IssueStartFacts {
        title: "T".into(),
        body: "B".into(),
        labels: Vec::new(),
        author: Some("owner".into()),
        author_association: Some("OWNER".into()),
    }
}

/// What happens while a worktree is made.
type WorktreeHook = Box<dyn FnMut(&Connection) + Send>;

/// What the cleanup of a merged worktree does.
type CleanHook =
    Arc<dyn Fn(&Connection, &Config, &str) -> Result<MergedWorktreeCleanup> + Send + Sync>;

struct FakeLauncher {
    pools: Arc<SqlitePoolStore>,
    /// The fixture's time, which the runs start and take their places at.
    clock: Mutex<DateTime<Utc>>,
    fake: Mutex<Fake>,
    on_worktree: Mutex<Option<WorktreeHook>>,
    /// What every base check gives when polled; `None` keeps it running.
    base_check: Arc<Mutex<Option<CheckOutcome>>>,
    /// The worktrees of most tests have no folder, so without a hook there is nothing to clean.
    on_clean: Mutex<Option<CleanHook>>,
    /// While closed (`true`), `release_pr` waits for it to open, without holding `fake`: a slow
    /// GitHub (#4478).
    release_gate: Arc<(Mutex<bool>, Condvar)>,
    /// While closed (`true`), `start_release` waits for it to open, without holding `fake`: a
    /// slow fetch of origin (#4454).
    start_gate: Arc<(Mutex<bool>, Condvar)>,
    /// How the builds of conductor end (#4752).
    build_ends: BuildEnds,
}

/// Close or open a gate.
fn set_gate(gate: &(Mutex<bool>, Condvar), closed: bool) {
    *gate.0.lock().unwrap_or_else(|e| e.into_inner()) = closed;
    gate.1.notify_all();
}

/// Wait while a gate is closed.
fn pass_gate(gate: &(Mutex<bool>, Condvar)) {
    let mut closed = gate.0.lock().unwrap_or_else(|e| e.into_inner());
    while *closed {
        closed = gate.1.wait(closed).unwrap_or_else(|e| e.into_inner());
    }
}

impl FakeLauncher {
    /// Close or open the gate that `release_pr` waits at.
    fn set_release_gate(&self, closed: bool) {
        set_gate(&self.release_gate, closed);
    }

    /// Close or open the gate that `start_release` waits at.
    fn set_start_gate(&self, closed: bool) {
        set_gate(&self.start_gate, closed);
    }
}

struct FakeBaseCheck(Arc<Mutex<Option<CheckOutcome>>>);

/// How each fake build ended, by commit; a commit missing here still builds (#4752).
type BuildEnds = Arc<Mutex<HashMap<String, crate::queue::branch_build::BuildOutcome>>>;

struct FakeBuild {
    sha: String,
    ends: BuildEnds,
}

impl crate::queue::branch_build::PendingBuild for FakeBuild {
    fn poll(&mut self) -> Option<crate::queue::branch_build::BuildOutcome> {
        self.ends.lock().unwrap().get(&self.sha).cloned()
    }
}

impl PendingCheck for FakeBaseCheck {
    fn poll(&mut self) -> Option<CheckOutcome> {
        self.0.lock().unwrap().clone()
    }
}

fn decision(workflow: &str, admitted: bool, resets_at: Option<DateTime<Utc>>) -> AdmissionDecision {
    AdmissionDecision {
        admitted,
        forced: false,
        reason: AdmissionReason::FiveHourOver,
        workflow: workflow.into(),
        repo_id: None,
        size: RunSize {
            cost_usd: 1.0,
            duration_secs: 60,
            samples: 0,
            source: RunSizeSource::Default,
        },
        five_hour: Some(WindowCheck {
            estimated_pct: 95.0,
            k: 1.0,
            projected_points: 5.0,
            projected_pct: 100.0,
            threshold_pct: 90.0,
            resets_at: resets_at.map(|t| t.to_rfc3339()),
            resets_at_local: None,
        }),
        seven_day: None,
        checked_at: crate::test_helpers::t0().to_rfc3339(),
        probed: false,
        probe_error: None,
        message: "over the 5-hour threshold".into(),
    }
}

/// [`decision`] for a refusal by the 7-day window, with no 5-hour reading.
fn seven_day_refusal(workflow: &str, resets_at: Option<DateTime<Utc>>) -> AdmissionDecision {
    AdmissionDecision {
        reason: AdmissionReason::SevenDayOver,
        five_hour: None,
        seven_day: Some(WindowCheck {
            estimated_pct: 96.0,
            k: 0.5,
            projected_points: 0.5,
            projected_pct: 96.5,
            threshold_pct: 95.0,
            resets_at: resets_at.map(|t| t.to_rfc3339()),
            resets_at_local: None,
        }),
        message: "over the 7-day threshold".into(),
        ..decision(workflow, false, None)
    }
}

/// Count `left` down. True while it lasts.
fn fails(left: &mut u32) -> bool {
    let fail = *left > 0;
    *left = left.saturating_sub(1);
    fail
}

impl FakeLauncher {
    fn fake(&self) -> MutexGuard<'_, Fake> {
        self.fake.lock().unwrap()
    }

    fn now(&self) -> DateTime<Utc> {
        *self.clock.lock().unwrap()
    }

    /// The run takes the item's place over, as its engine does.
    fn take_over(&self, place: Option<&Place>, run_id: &str) {
        let Some(place) = place else {
            return;
        };
        let taken = self
            .pools
            .transfer(
                place,
                &Holder::run(run_id, "start"),
                Duration::days(30),
                self.now(),
            )
            .unwrap();
        assert!(taken.is_applied(), "run {run_id}'s place was gone");
    }

    fn refused(&self, key: &str) -> Result<()> {
        let fake = self.fake();
        let Some(resets_at) = fake.refuse.get(key) else {
            return Ok(());
        };
        let refused = if fake.seven_day_only {
            seven_day_refusal(key, *resets_at)
        } else {
            decision(key, false, *resets_at)
        };
        Err(ConductorError::UsageAdmissionRefused(Box::new(refused)))
    }
}

impl QueueLauncher for FakeLauncher {
    fn admit(
        &self,
        _: &Connection,
        _: &Config,
        workflow: &str,
        _: &Repo,
    ) -> Result<AdmissionDecision> {
        {
            let mut fake = self.fake();
            fake.admitted.push(workflow.into());
            if fake.missing_workflows.contains(workflow) {
                return Err(ConductorError::Workflow(format!(
                    "Workflow '{workflow}' not found in any of the configured workflow directories"
                )));
            }
        }
        self.refused(workflow)?;
        Ok(decision(workflow, true, None))
    }

    fn admit_resume(
        &self,
        _: &Connection,
        _: &Config,
        _: &ConductorWorkflowRun,
    ) -> Result<Option<AdmissionDecision>> {
        self.refused(RESUME)?;
        Ok(None)
    }

    fn create_worktree(
        &self,
        conn: &Connection,
        config: &Config,
        item: &QueueItem,
    ) -> Result<Worktree> {
        if fails(&mut self.fake().worktree_failures) {
            return Err(ConductorError::Io(std::io::Error::other("transient")));
        }
        if let Some(hook) = self.on_worktree.lock().unwrap().as_mut() {
            hook(conn);
        }
        let id = format!("w-{}-{}", item.repo_slug, item.ticket_source_id);
        let manager = WorktreeManager::new(conn, config);
        if let Ok(worktree) = manager.get_by_id(&id) {
            return Ok(worktree);
        }
        insert_test_worktree(
            conn,
            &id,
            &item.repo_id,
            &format!("feat-{}", item.ticket_source_id),
            &format!("/tmp/queue-host-test/{id}"),
        );
        manager.get_by_id(&id)
    }

    fn create_run(
        &self,
        conn: &Connection,
        config: &Config,
        request: &RunRequest<'_>,
    ) -> Result<String> {
        let mut fake = self.fake();
        if fails(&mut fake.busy_creates) {
            let busy = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY);
            return Err(rusqlite::Error::SqliteFailure(busy, None).into());
        }
        if fails(&mut fake.create_failures) {
            return Err(ConductorError::Workflow("spawn failed".into()));
        }
        if fails(&mut fake.offline_creates) {
            return Err(ConductorError::GhCli(SubprocessFailure::from_message(
                "gh issue view",
                "error connecting to api.github.com: dial tcp: lookup api.github.com: \
                 Temporary failure in name resolution"
                    .into(),
            )));
        }
        let run = match request.worktree {
            Some(worktree) => seed_workflow_run_on_worktree(
                conn,
                &worktree.id,
                request.workflow,
                WorkflowRunStatus::Pending,
                None,
                None,
            ),
            None => {
                let agent =
                    crate::agent::AgentManager::new(conn).create_run(None, "workflow", None)?;
                crate::workflow::create_workflow_run_with_targets(
                    conn,
                    request.workflow,
                    None,
                    Some(&request.item.ticket_id),
                    Some(&request.repo.id),
                    &agent.id,
                    false,
                    "manual",
                    None,
                    None,
                    None,
                )?
                .id
                .clone()
            }
        };
        set_started_at(conn, &run, self.now());
        // What tells a merge that gives its place up at a gate from one that keeps it.
        let merge = (request.workflow == MERGE_WORKFLOW)
            .then(|| merge_def(conn, config, request.item).ok())
            .flatten();
        if let Some(def) = merge {
            conn.execute(
                "UPDATE workflow_runs SET definition_snapshot = ?2 WHERE id = ?1",
                [&run, &serde_json::to_string(&def).unwrap()],
            )?;
        }
        fake.launches.push(Launch {
            item: request.item.id.clone(),
            workflow: request.workflow.into(),
            run: run.clone(),
            inputs: request.inputs.clone(),
        });
        Ok(run)
    }

    fn start_run(
        &self,
        conn: &Connection,
        run_id: &str,
        start: &RunStart,
        branch_build: Option<&Path>,
    ) -> Result<()> {
        if fails(&mut self.fake().start_failures) {
            return Err(ConductorError::Workflow("no process".into()));
        }
        self.fake()
            .run_builds
            .push((run_id.into(), branch_build.map(Path::to_path_buf)));
        self.take_over(start.start_place.as_ref(), run_id);
        set_status(conn, run_id, "running");
        Ok(())
    }

    fn resume_run(
        &self,
        conn: &Connection,
        run_id: &str,
        resume: &RunResume,
        branch_build: Option<&Path>,
    ) -> Result<()> {
        let step = match &resume.reason {
            ResumeReason::Retried { step } => step.clone(),
            _ => None,
        };
        {
            let mut fake = self.fake();
            fake.run_builds
                .push((run_id.into(), branch_build.map(Path::to_path_buf)));
            fake.resumes.push((run_id.into(), step));
            fake.last_resume = Some(resume.clone());
        }
        self.take_over(resume.start_place.as_ref(), run_id);
        conn.execute(
            "UPDATE workflow_runs SET owner_token = NULL, lease_until = NULL WHERE id = ?1",
            [run_id],
        )?;
        set_status(conn, run_id, "running");
        // The runner has the place already when it resumes a run because it got one.
        if let (Some(gate), ResumeReason::Died) = (&resume.gate_place, &resume.reason) {
            take_gate_place(conn, &self.pools, run_id, gate, self.now());
        }
        Ok(())
    }

    fn pr_number(&self, _: &Repo, _: &str) -> Option<i64> {
        Some(42)
    }

    fn ticket_fingerprint(&self, _: &Repo, item: &QueueItem) -> Result<String> {
        let mut fake = self.fake();
        fake.reads += 1;
        if fake.fingerprint_fails {
            return Err(ConductorError::TicketSync("gh unavailable".into()));
        }
        let known = fake.fingerprints.get(&item.ticket_source_id).cloned();
        Ok(known.unwrap_or_else(|| format!("fp-{}", item.ticket_source_id)))
    }

    fn fetch_base(&self, _: &Repo, branch: &str) -> Option<String> {
        let mut fake = self.fake();
        let reads = fake.reads;
        fake.base_fetches.push((branch.into(), reads));
        fake.base_fetch_fails
            .then(|| format!("could not fetch '{branch}' from origin: offline"))
    }

    fn sync_checkout(&self, _: &Repo) -> Vec<String> {
        let mut fake = self.fake();
        let launched = fake.launches.len();
        fake.checkout_syncs.push(launched);
        Vec::new()
    }

    fn merge_base(&self, item: &QueueItem, _: &Worktree) -> Result<()> {
        let mut fake = self.fake();
        if let Some(message) = fake.base_merge_fails.clone() {
            return Err(ConductorError::InvalidInput(message));
        }
        fake.base_merges.push(item.id.clone());
        Ok(())
    }

    fn start_base_check(&self, item: &QueueItem, _: &Worktree) -> Result<Box<dyn PendingCheck>> {
        self.fake().base_checks.push(item.id.clone());
        Ok(Box::new(FakeBaseCheck(self.base_check.clone())))
    }
    fn release_pr(&self, _: &Repo, version: &str) -> Result<ReleasePr> {
        self.fake()
            .release_calls
            .push(format!("release_pr {version}"));
        pass_gate(&self.release_gate);
        Ok(self
            .fake()
            .release_prs
            .get(version)
            .copied()
            .unwrap_or(ReleasePr::None))
    }

    fn release_known(&self, _: &Repo, version: &str) -> Result<bool> {
        let mut fake = self.fake();
        fake.known_probes.push(version.to_string());
        Ok(!fake.unknown_releases.contains(version))
    }

    fn tag_on_default(&self, _: &Repo, tag: &str) -> Result<Option<String>> {
        let mut fake = self.fake();
        fake.release_calls.push(format!("tag_on_default {tag}"));
        Ok(fake.tags_on_default.get(tag).cloned())
    }

    fn ensure_branch(&self, _: &Repo, branch: &str, _: &str) -> Result<BranchOutcome> {
        let mut fake = self.fake();
        fake.ensured.push(branch.into());
        let outcome = fake.existing_branches.get(branch).cloned();
        // Created once, it exists from then on.
        fake.existing_branches
            .entry(branch.into())
            .or_insert(BranchOutcome::Accepted);
        Ok(outcome.unwrap_or(BranchOutcome::Created))
    }

    fn milestone_issues(&self, _: &Repo, title: &str) -> Result<Option<Milestone>> {
        let mut fake = self.fake();
        fake.release_calls.push(format!("milestone {title}"));
        Ok(fake.milestones.get(title).cloned())
    }

    fn pipeline_min_conductor(&self, _: &Repo, _: &str) -> Result<Option<BaseNeeds>> {
        let mut fake = self.fake();
        fake.base_needs_reads += 1;
        if fake.base_needs_fails {
            return Err(ConductorError::InvalidInput("base unreachable".into()));
        }
        Ok(fake.base_needs.clone())
    }

    fn pr_head(&self, repo: &Repo, branch: &str) -> Result<Option<String>> {
        let key = (repo.slug.clone(), branch.to_string());
        let mut fake = self.fake();
        fake.head_reads += 1;
        Ok(fake.heads.get(&key).cloned())
    }

    fn trial_merge(&self, _: &Repo, a: &str, b: &str) -> Result<TrialMerge> {
        let mut fake = self.fake();
        fake.trial_calls.push((a.into(), b.into()));
        if fake.trial_fails {
            return Err(ConductorError::Git(SubprocessFailure::from_message(
                "git merge-tree",
                "git merge-tree has no --write-tree (git older than 2.38)".to_string(),
            )));
        }
        let conflicts = fake.conflicts.contains(&(a.into(), b.into()))
            || fake.conflicts.contains(&(b.into(), a.into()));
        Ok(if conflicts {
            TrialMerge::Conflicts
        } else {
            TrialMerge::Clean
        })
    }

    fn remote_head(&self, _: &Repo, base: &str) -> Result<Option<String>> {
        let mut fake = self.fake();
        fake.remote_head_reads.push(base.into());
        if fake.remote_head_fails {
            return Err(ConductorError::Git(SubprocessFailure::from_message(
                "git",
                format!("ls-remote origin refs/heads/{base}: offline"),
            )));
        }
        Ok(fake.remote_heads.get(base).cloned())
    }

    /// A `branch-suites` run on the base's worktree, `running`, on the commit `request.at`, else
    /// `remote_heads` of the base, else `<base>-head-<n>` for the n-th launch (#4491).
    fn start_branch_suites(
        &self,
        conn: &Connection,
        _: &Config,
        request: &BranchSuitesRequest<'_>,
    ) -> Result<BranchSuitesStart> {
        use crate::queue::branch_suites::{worktree_name, NO_GOOD_COMMIT, WORKFLOW};
        if self.fake().missing_workflows.contains(WORKFLOW) {
            return Err(ConductorError::Workflow(format!(
                "Workflow '{WORKFLOW}' not found in any of the configured workflow directories"
            )));
        }
        let worktree = format!("w-{}", worktree_name(request.base));
        let known: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM worktrees WHERE id = ?1)",
            [&worktree],
            |r| r.get(0),
        )?;
        if !known {
            insert_test_worktree(
                conn,
                &worktree,
                &request.repo.id,
                &worktree_name(request.base),
                &format!("/tmp/queue-host-test/{worktree}"),
            );
        }
        let run = seed_workflow_run_on_worktree(
            conn,
            &worktree,
            WORKFLOW,
            WorkflowRunStatus::Running,
            None,
            None,
        );
        let mut fake = self.fake();
        let n = fake.launches.len();
        let sha = request
            .at
            .map(str::to_string)
            .or_else(|| fake.remote_heads.get(request.base).cloned())
            .unwrap_or_else(|| format!("{}-head-{n}", request.base));
        let since = request.since.unwrap_or(NO_GOOD_COMMIT).to_string();
        fake.launches.push(Launch {
            item: String::new(),
            workflow: WORKFLOW.into(),
            run: run.clone(),
            inputs: HashMap::from([
                ("since".to_string(), since.clone()),
                ("base".to_string(), request.base.to_string()),
                ("at".to_string(), request.at.unwrap_or_default().to_string()),
                ("sha".to_string(), sha.clone()),
            ]),
        });
        Ok(BranchSuitesStart {
            run_id: run,
            sha,
            since,
        })
    }

    /// A `release` run, `running`, in the worktree `chore-release-<version>`, with the version as
    /// its input (#4454); or the refusal `release_refusal` says.
    fn start_release(
        &self,
        conn: &Connection,
        _: &Config,
        request: &ReleaseStartRequest<'_>,
    ) -> Result<ReleaseStart> {
        use crate::queue::release_queue::worktree_name;
        self.fake().release_start_calls += 1;
        pass_gate(&self.start_gate);
        if self.fake().missing_workflows.contains("release") {
            return Err(ConductorError::Workflow(
                "Workflow 'release' not found in any of the configured workflow directories".into(),
            ));
        }
        let refusal = self.fake().release_refusal.clone();
        if let Some(reason) = refusal {
            self.fake().release_refusals += 1;
            return Ok(ReleaseStart::Refused { reason });
        }
        let name = worktree_name(request.version);
        let worktree = format!("w-{name}");
        let known: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM worktrees WHERE id = ?1)",
            [&worktree],
            |r| r.get(0),
        )?;
        if !known {
            insert_test_worktree(
                conn,
                &worktree,
                &request.repo.id,
                &name,
                &format!("/tmp/queue-host-test/{worktree}"),
            );
        }
        let run = seed_workflow_run_on_worktree(
            conn,
            &worktree,
            "release",
            WorkflowRunStatus::Running,
            None,
            None,
        );
        let inputs = HashMap::from([("version".to_string(), request.version.to_string())]);
        crate::workflow::set_workflow_run_inputs(conn, &run, &inputs)?;
        set_started_at(conn, &run, self.now());
        self.fake()
            .release_starts
            .push((request.version.to_string(), run.clone()));
        Ok(ReleaseStart::Started { run_id: run })
    }

    fn branch_build_head(
        &self,
        _: &Repo,
        base: &str,
    ) -> Result<Option<crate::queue::branch_build::BaseHead>> {
        let mut fake = self.fake();
        fake.build_head_reads += 1;
        Ok(fake.build_heads.get(base).cloned())
    }

    fn changed_files(&self, _: &Repo, from: &str, to: &str) -> Result<Vec<String>> {
        let fake = self.fake();
        fake.changed_files
            .get(&(from.to_string(), to.to_string()))
            .cloned()
            .ok_or_else(|| ConductorError::InvalidInput(format!("no diff of {from}..{to}")))
    }

    fn start_branch_build(
        &self,
        _: &Connection,
        _: &Config,
        request: &crate::queue::branch_build::BuildRequest<'_>,
    ) -> Result<Box<dyn crate::queue::branch_build::PendingBuild>> {
        self.fake().builds.push((
            request.base.to_string(),
            request.sha.to_string(),
            request.spec.clone(),
        ));
        Ok(Box::new(FakeBuild {
            sha: request.sha.to_string(),
            ends: self.build_ends.clone(),
        }))
    }

    fn find_branch_build(&self, _: &Repo, base: &str) -> Option<(String, PathBuf)> {
        self.fake().disk_builds.get(base).cloned()
    }

    fn prune_branch_builds(&self, _: &Repo, base: &str, keep: &HashSet<PathBuf>) {
        self.fake().prunes.push((base.to_string(), keep.clone()));
    }

    fn clean_merged(
        &self,
        conn: &Connection,
        config: &Config,
        worktree_id: &str,
    ) -> Result<MergedWorktreeCleanup> {
        self.fake().cleaned.push(worktree_id.into());
        // No lock is held while it runs: it may block or panic.
        let hook = self.on_clean.lock().unwrap().clone();
        match hook {
            Some(hook) => hook(conn, config, worktree_id),
            None => Ok(MergedWorktreeCleanup::AlreadyGone),
        }
    }
}

/// Answer the gate that [`Fixture::open_gate`] opened in `run_id`.
fn answer_open_gate(conn: &Connection, run_id: &str, approve: bool) -> AfterAnswer {
    let answer = if approve {
        GateAnswer::Approve {
            feedback: None,
            selections: None,
        }
    } else {
        GateAnswer::Reject {
            feedback: Some("not yet"),
        }
    };
    let step = format!("{run_id}-gate");
    crate::queue::answer_gate(
        conn,
        run_id,
        Some(&step),
        "test",
        answer,
        crate::queue::Actor::Person,
    )
    .unwrap()
    .after
}

/// What GitHub says about PRs. Only the issues in `closed_completed` are closed.
#[derive(Default)]
struct GitHub {
    merged_prs: HashSet<i64>,
    merged_branches: HashSet<String>,
    closed_prs: HashSet<i64>,
    fails: bool,
    /// The issues, by number, closed as completed (#4399).
    closed_completed: HashSet<String>,
    /// The issues, by number, whose state can't be read: asking fails.
    failing_closed: HashSet<String>,
    /// `(pr, branch, base)` of each question whether an item's own PR merged.
    asked: Vec<(Option<i64>, Option<String>, String)>,
    forgets: u32,
    /// The questions that reach GitHub: `GhMergeLookup` answers the others from what it
    /// remembers since the last forget.
    fetches: usize,
    remembered: HashSet<(String, String)>,
    /// What GitHub says of each issue's labels and author (#4600), by its number; one missing
    /// here is by an `OWNER`, with no labels.
    start_facts: HashMap<String, crate::github::IssueStartFacts>,
    /// The issues whose labels and author can't be read.
    start_facts_fail: HashSet<String>,
    /// How often an issue's labels and author were read.
    start_reads: usize,
}

impl GitHub {
    /// Count a fetch unless `what` of `repo` is remembered.
    fn fetch(&mut self, repo: &Repo, what: String) {
        if self.remembered.insert((repo.id.clone(), what)) {
            self.fetches += 1;
        }
    }
}

struct FakeLookup(Arc<Mutex<GitHub>>);

impl MergeLookup for FakeLookup {
    fn merged_pr_into(&self, repo: &Repo, _: &str, base: &str) -> Result<Option<i64>> {
        self.0.lock().unwrap().fetch(repo, format!("merged {base}"));
        Ok(None)
    }
    fn closed_as_completed(&self, repo: &Repo, source_id: &str) -> Result<bool> {
        let what = format!("closed {source_id}");
        let mut github = self.0.lock().unwrap();
        github.fetch(repo, what);
        if github.failing_closed.contains(source_id) {
            return Err(ConductorError::TicketSync("gh unavailable".into()));
        }
        Ok(github.closed_completed.contains(source_id))
    }
    fn merged_pr_of(
        &self,
        repo: &Repo,
        pr: Option<i64>,
        branch: Option<&str>,
        base: &str,
    ) -> Result<Option<i64>> {
        let mut github = self.0.lock().unwrap();
        github.fetch(repo, format!("merged {base}"));
        github
            .asked
            .push((pr, branch.map(str::to_string), base.to_string()));
        if github.fails {
            return Err(ConductorError::TicketSync("gh unavailable".into()));
        }
        if let Some(n) = pr.filter(|n| github.merged_prs.contains(n)) {
            return Ok(Some(n));
        }
        let by_branch = branch.is_some_and(|b| github.merged_branches.contains(b));
        Ok(by_branch.then(|| pr.unwrap_or(99)))
    }
    fn issue_start_facts(
        &self,
        _: &Repo,
        ticket_source_id: &str,
    ) -> Result<Option<crate::github::IssueStartFacts>> {
        let mut github = self.0.lock().unwrap();
        github.start_reads += 1;
        if github.start_facts_fail.contains(ticket_source_id) {
            return Err(ConductorError::TicketSync("gh unavailable".into()));
        }
        Ok(Some(
            github
                .start_facts
                .get(ticket_source_id)
                .cloned()
                .unwrap_or_else(trusted_facts),
        ))
    }
    fn closed_unmerged_pr(&self, _: &Repo, pr: i64) -> Result<bool> {
        let mut github = self.0.lock().unwrap();
        // Not remembered by `GhMergeLookup`: every question is a fetch.
        github.fetches += 1;
        Ok(github.closed_prs.contains(&pr))
    }
    fn forget(&self) {
        let mut github = self.0.lock().unwrap();
        github.forgets += 1;
        github.remembered.clear();
    }
}

fn set_status(conn: &Connection, run_id: &str, status: &str) {
    conn.execute(
        "UPDATE workflow_runs SET status = :s, blocked_on = NULL, \
         ended_at = CASE WHEN :s = 'running' THEN NULL ELSE ended_at END WHERE id = :id",
        named_params! { ":s": status, ":id": run_id },
    )
    .unwrap();
}

/// What the engine of `run_id` does past an answered gate: it takes the place it gave up again, or
/// suspends until the runner grants it.
fn take_gate_place(
    conn: &Connection,
    pools: &SqlitePoolStore,
    run_id: &str,
    gate: &GatePlace,
    now: DateTime<Utc>,
) {
    let place = pools
        .acquire(
            &gate.pool,
            &gate.holder,
            gate.priority,
            Duration::hours(4),
            now,
        )
        .unwrap();
    if place.is_none() {
        suspend_for_place_at(conn, run_id, &gate.pool, "sync-base", now);
    }
}

/// The run `run_id` started at `at`.
fn set_started_at(conn: &Connection, run_id: &str, at: DateTime<Utc>) {
    conn.execute(
        "UPDATE workflow_runs SET started_at = ?2 WHERE id = ?1",
        [run_id, &at.to_rfc3339()],
    )
    .unwrap();
}

/// Give `run_id` a completed `review-pr` child, started at `now`, whose aggregator says
/// `approved`.
fn write_review(conn: &Connection, run_id: &str, approved: bool, now: DateTime<Utc>) {
    let worktree: String = conn
        .query_row(
            "SELECT worktree_id FROM workflow_runs WHERE id = ?1",
            [run_id],
            |r| r.get(0),
        )
        .unwrap();
    let review = seed_workflow_run_on_worktree(
        conn,
        &worktree,
        "review-pr",
        WorkflowRunStatus::Completed,
        Some(run_id),
        None,
    );
    set_started_at(conn, &review, now);
    conn.execute(
        "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
         position, started_at, iteration, structured_output) \
         VALUES (?1, ?2, 'review-aggregator', 'actor', 'completed', 0, \
         '2026-01-01T00:00:00Z', 0, ?3)",
        rusqlite::params![
            format!("{review}-agg"),
            review,
            format!(r#"{{"markers":[],"context":"c","overall_approved":{approved}}}"#)
        ],
    )
    .unwrap();
}

/// A hook on every `queue.*` event that does nothing. Each notification leaves a row in
/// `notification_log`, which the tests count.
fn counting_config() -> Config {
    let mut config = Config::default();
    config.notify.hooks = vec![HookConfig {
        on: "queue.*".into(),
        run: Some("true".into()),
        ..Default::default()
    }];
    config
}

struct Fixture {
    dir: tempfile::TempDir,
    /// Alpha's checkout, with a `verify-and-merge` that has the `sign_off` input.
    alpha_dir: tempfile::TempDir,
    config: Config,
    conn: Connection,
    store: Arc<SqliteQueueStore>,
    pools: Arc<SqlitePoolStore>,
    launcher: Arc<FakeLauncher>,
    github: Arc<Mutex<GitHub>>,
    host: Arc<ConductorQueueHost>,
    driver: RefCell<QueueDriver>,
    /// The settings of the next runner [`Fixture::restart`] starts.
    runner: RunnerConfig,
    now: Cell<DateTime<Utc>>,
    /// What the passes around the polls reported as failed.
    errors: RefCell<Vec<String>>,
}

impl Drop for Fixture {
    /// The fields, `dir` with the database among them, are dropped only after this returns. A
    /// merged cleanup's thread that still has the database open would otherwise leave its
    /// `-wal` and `-shm` behind (#4461).
    fn drop(&mut self) {
        // A test that failed with the release gate closed would leave its lookup waiting.
        self.launcher.set_release_gate(false);
        self.launcher.set_start_gate(false);
        self.wait_for_cleanup();
    }
}

/// A host and a driver on a runner that was just started.
#[allow(clippy::too_many_arguments)]
fn start_driver(
    db: &Path,
    config: &Config,
    store: &Arc<SqliteQueueStore>,
    pools: &Arc<SqlitePoolStore>,
    launcher: &Arc<FakeLauncher>,
    github: &Arc<Mutex<GitHub>>,
    runner: &RunnerConfig,
    now: DateTime<Utc>,
) -> (Arc<ConductorQueueHost>, QueueDriver) {
    let host = Arc::new(ConductorQueueHost::new(
        db.to_path_buf(),
        config.clone(),
        store.clone(),
        launcher.clone(),
        Box::new(FakeLookup(github.clone())),
    ));
    let runs = crate::db::open_database(db).unwrap();
    let stores = RunnerStores {
        queue: store.clone(),
        runner: store.clone(),
        pools: pools.clone(),
        runs: Arc::new(ConductorPersistence::new(Arc::new(Mutex::new(runs)))),
    };
    let runner = Runner::start(
        stores,
        host.clone(),
        runner_info(std::process::id(), "test"),
        runner.clone(),
        now,
    )
    .unwrap()
    // As `run_loop` does: only `drive` waits on it (#4130).
    .watch(Arc::new(SqliteWakeSignal::open(db).unwrap()));
    // As `run_loop` does, so a restart keeps only what a real one does.
    let conn = crate::db::open_database(db).unwrap();
    let driver =
        super::run_loop::start_notes(&conn, QueueDriver::new(host.clone(), runner)).unwrap();
    (host, driver)
}

impl Fixture {
    /// Tickets 1 to `n` of `alpha` queued into `main`, unchecked.
    fn new(n: usize) -> Self {
        Self::with_slots(1, n)
    }

    /// [`Self::new`] with places for `slots` ticket runs.
    fn with_slots(slots: u32, n: usize) -> Self {
        let mut config = counting_config();
        config.queue.max_concurrent = slots;
        Self::with_config(config, n)
    }

    /// Tickets 1 to `n` of `alpha` queued into `main` under `config`.
    fn with_config(config: Config, n: usize) -> Self {
        let f = Self::build(config);
        for i in 1..=n {
            f.add("alpha", &i.to_string(), "main", None);
        }
        f
    }

    /// `sources` of `alpha` queued with their ready check due.
    fn checked(sources: &[&str]) -> Self {
        let f = Self::new(0);
        f.add_checked(sources);
        f
    }

    fn build(config: Config) -> Self {
        // One round per poll, as `runner_config` sets it: with more, the next merge can be
        // granted before the base check it waits for is queued.
        let runner = RunnerConfig {
            max_rounds: 1,
            ..RunnerConfig::default()
        };
        Self::build_on(config, runner, crate::test_helpers::t0())
    }

    /// [`Self::build`] with the runner's settings `runner`, its clock starting at `now`.
    fn build_on(config: Config, runner: RunnerConfig, now: DateTime<Utc>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let conn = open_test_db_file(&dir.path().join("conductor.db"));
        let alpha_dir = tempfile::tempdir().unwrap();
        write_merge_def(alpha_dir.path(), true);
        insert_test_repo(&conn, "r1", "alpha", alpha_dir.path().to_str().unwrap());

        let db = dir.path().join("conductor.db");
        let store = Arc::new(SqliteQueueStore::open(&db).unwrap());
        let pools = Arc::new(SqlitePoolStore::open(&db, pool_specs(&config.queue)).unwrap());
        let launcher = Arc::new(FakeLauncher {
            pools: pools.clone(),
            clock: Mutex::new(now),
            fake: Mutex::default(),
            on_worktree: Mutex::default(),
            base_check: Arc::new(Mutex::new(Some(CheckOutcome::Passed { note: None }))),
            on_clean: Mutex::default(),
            release_gate: Arc::default(),
            start_gate: Arc::default(),
            build_ends: Arc::default(),
        });
        let github = Arc::default();
        let (host, driver) = start_driver(
            &db, &config, &store, &pools, &launcher, &github, &runner, now,
        );
        Fixture {
            dir,
            alpha_dir,
            config,
            conn,
            store,
            pools,
            launcher,
            github,
            host,
            driver: RefCell::new(driver),
            runner,
            now: Cell::new(now),
            errors: RefCell::default(),
        }
    }

    /// Wait until the driver's threads have ended, through the wait `World` uses too. Takes no
    /// result, so it doesn't move the queue on.
    fn wait_for_cleanup(&self) {
        self.driver.borrow().wait_for_threads();
    }

    fn db(&self) -> PathBuf {
        self.dir.path().join("conductor.db")
    }

    /// Stop the runner and start another, which knows only what is stored.
    fn restart(&mut self) {
        // The old driver's cleanup and release lookups aren't waited for once the driver is
        // replaced.
        self.wait_for_cleanup();
        let now = self.now.get();
        self.driver.borrow().runner().shutdown(now).unwrap();
        let (host, driver) = start_driver(
            &self.db(),
            &self.config,
            &self.store,
            &self.pools,
            &self.launcher,
            &self.github,
            &self.runner,
            now,
        );
        self.host = host;
        self.driver = RefCell::new(driver);
    }

    fn add(&self, repo: &str, source: &str, base: &str, check: Option<CheckState>) {
        let repo = find_repo(&self.conn, &self.config, repo).unwrap();
        let syncer = TicketSyncer::new(&self.conn);
        syncer
            .upsert_tickets(
                &repo.id,
                &[make_ticket(source, &format!("ticket {source}"))],
            )
            .unwrap();
        let ticket = syncer.get_by_source_id(&repo.id, source).unwrap();
        let payload = ConductorItem::new(&repo.id, &ticket.id, base, DEFAULT_WORKFLOW);
        let item = NewItem::new(payload, plan(check))
            .depending_on(vec![ticket_blockers(&ticket.id)])
            .with_max_attempts(MAX_ATTEMPTS)
            .with_unique_key(&ticket.id)
            .encode()
            .unwrap();
        self.store.enqueue(item, self.now.get()).unwrap();
    }

    fn add_checked(&self, sources: &[&str]) {
        for source in sources {
            self.add("alpha", source, "main", Some(CheckState::Due));
        }
    }

    /// Queue ticket 1 of a second repo, `beta`.
    fn add_beta(&self) {
        insert_test_repo(&self.conn, "r2", "beta", "/tmp/queue-host-beta");
        self.add("beta", "1", "main", None);
    }

    // ---------------------------------------------------------------------------------
    // The clock
    // ---------------------------------------------------------------------------------

    fn set_now(&self, now: DateTime<Utc>) {
        self.now.set(now);
        *self.launcher.clock.lock().unwrap() = now;
    }

    fn advance(&self, secs: i64) {
        self.set_now(self.now.get() + Duration::seconds(secs));
    }

    fn advance_ms(&self, ms: i64) {
        self.set_now(self.now.get() + Duration::milliseconds(ms));
    }

    /// One poll, a second after the last.
    fn poll(&self) -> DriverReport {
        self.free_ended_places();
        self.advance(1);
        let report = self.driver.borrow_mut().poll(self.now.get()).unwrap();
        self.errors.borrow_mut().extend(report.errors.clone());
        report
    }

    /// Poll until three polls in a row move nothing.
    fn settle(&self) {
        let mut quiet = 0;
        for _ in 0..40 {
            let report = self.poll();
            let moved = !report.poll.started.is_empty()
                || !report.poll.resumed.is_empty()
                || report.poll.advanced > 0
                || !report.base_checks.is_empty();
            quiet = if moved { 0 } else { quiet + 1 };
            if quiet == 3 {
                return;
            }
        }
        panic!("the queue never settled");
    }

    /// Let `secs` pass with polls often enough that no lease runs out, as a runner that doesn't
    /// sleep does.
    fn wait(&self, secs: i64) {
        let mut left = secs;
        while left > 0 {
            let step = left.min(50);
            self.advance(step - 1);
            self.poll();
            left -= step;
        }
    }

    /// An engine gives its agent place back when its run ends or waits for a person.
    fn free_ended_places(&self) {
        for pool in self.pools.status(self.now.get()).unwrap() {
            for place in &pool.places {
                let Holder::Run { run_id, .. } = &place.holder else {
                    continue;
                };
                let working = matches!(
                    self.run_status(run_id).as_deref(),
                    Some("pending" | "running")
                );
                if !working {
                    let _ = self.pools.release(place).unwrap();
                }
            }
        }
    }

    // ---------------------------------------------------------------------------------
    // Items
    // ---------------------------------------------------------------------------------

    fn find(&self, label: &str) -> Option<QueueItem> {
        self.store.list().unwrap().iter().find_map(|stored| {
            let view = self
                .host
                .view(&self.conn, &stored.decode().unwrap())
                .unwrap();
            (view.label() == label).then_some(view)
        })
    }

    fn item_of(&self, label: &str) -> QueueItem {
        self.find(label)
            .unwrap_or_else(|| panic!("{label} isn't queued"))
    }

    fn item(&self, n: usize) -> QueueItem {
        self.item_of(&format!("alpha#{n}"))
    }

    fn state(&self, n: usize) -> QueueState {
        self.item(n).state
    }

    fn reason(&self, n: usize) -> String {
        let item = self.item(n);
        assert_eq!(item.state, QueueState::Parked, "{item:?}");
        item.parked_reason.unwrap()
    }

    fn check_state(&self, n: usize) -> Option<CheckState> {
        self.item(n).check_state()
    }

    fn id(&self, n: usize) -> ItemId {
        self.item(n).id.parse().unwrap()
    }

    fn raw(&self, n: usize) -> RunkonItem {
        self.host.get(&self.id(n)).unwrap().unwrap()
    }

    /// Change item `n` as a command on the queue does.
    fn change(
        &self,
        n: usize,
        change: impl Fn(&mut RunkonItem) -> std::result::Result<Vec<QueueEvent>, QueueError>,
    ) {
        self.host
            .update(&self.id(n), change)
            .unwrap()
            .expect("the item is queued");
    }

    fn edit(&self, n: usize, change: impl Fn(&mut ConductorItem)) {
        self.host.edit(&self.id(n), change).unwrap();
    }

    fn retry(&self, n: usize, option: RetryOption) {
        let now = self.now.get();
        self.change(n, |item| item.retry(option.clone(), now));
    }

    fn resume_from(&self, n: usize, step: &str) -> RetryOption {
        RetryOption::ResumeFrom {
            run_id: self.run_of(n),
            step: Some(step.into()),
        }
    }

    /// `queue retry <n> --after <other>`.
    fn retry_after(&self, n: usize, option: RetryOption, other: usize) {
        let now = self.now.get();
        let (target, ticket) = (self.id(other), self.item(other).ticket_id);
        self.change(n, |item| {
            let events = item.retry_after(
                option.clone(),
                target,
                |id| Ok(self.host.get(id)?.map(|other| AfterTarget::of(&other))),
                now,
            )?;
            item.payload.after_ticket_id = Some(ticket.clone());
            Ok(events)
        });
    }

    /// `queue approve <n>` of an item that needs a sign-off.
    fn approve(&self, n: usize) {
        let now = self.now.get();
        self.change(n, |item| {
            item.payload.sign_off = Some(SignOff::Given);
            item.retry(RetryOption::RunPhaseAgain, now)
        });
    }

    /// `queue hold <n> --after <other>`.
    /// `queue hold <n> --after <other>`: runkon's hold on item `n`'s merge phase.
    fn hold(&self, n: usize, other: usize) {
        let (item, after) = (format!("alpha#{n}"), format!("alpha#{other}"));
        crate::queue::hold_item_at(&self.conn, &item, &after, self.now.get()).unwrap();
    }

    /// `queue hold <n> --clear`.
    fn clear_hold(&self, n: usize) {
        crate::queue::clear_hold(&self.conn, &format!("alpha#{n}")).unwrap();
    }

    /// The hold `queue hold <n> --after <other>` stored with 0.43 and 0.44: in the payload, with
    /// no `after` in runkon.
    fn hold_as_before(&self, n: usize, other: usize) {
        let other = self.item(other);
        self.edit(n, |p| {
            p.hold = Some(ItemHold {
                item_id: other.id.clone(),
                ticket_id: other.ticket_id.clone(),
            });
        });
    }

    /// `queue fixing <n>` for four hours.
    fn mark_fixing(&self, n: usize, note: &str) {
        let now = self.now.get();
        self.change(n, |item| {
            item.mark_being_fixed(note, None, now + Duration::hours(4), now)?;
            Ok(Vec::new())
        });
    }

    /// Park item `n`, which hasn't started, as failed.
    fn fail_unstarted(&self, n: usize) {
        let now = self.now.get();
        self.change(n, |item| {
            let reason = ParkReason::Failed {
                phase: None,
                run_id: None,
                error: "failed at verify: boom".into(),
            };
            item.park(reason, now)
        });
    }

    fn remove(&self, n: usize) {
        assert!(self.store.remove(&self.id(n)).unwrap());
    }

    /// The item `from` blocks the item `to`.
    fn block(&self, from: &str, to: &str) {
        let (from, to) = (self.item_of(from), self.item_of(to));
        insert_blocks_edge(&self.conn, &from.ticket_id, &to.ticket_id);
    }

    // ---------------------------------------------------------------------------------
    // Launches and notices
    // ---------------------------------------------------------------------------------

    fn fake(&self) -> MutexGuard<'_, Fake> {
        self.launcher.fake()
    }

    fn launches_of(&self, workflow: &str) -> Vec<Launch> {
        let fake = self.fake();
        fake.launches
            .iter()
            .filter(|l| l.workflow == workflow)
            .cloned()
            .collect()
    }

    /// How many ticket runs were created.
    fn runs(&self) -> usize {
        self.launches_of(DEFAULT_WORKFLOW).len()
    }

    /// The items whose merge was started, in order.
    fn merges(&self) -> Vec<String> {
        let launches = self.launches_of(MERGE_WORKFLOW);
        launches.into_iter().map(|l| l.item).collect()
    }

    fn merge_input(&self, nth: usize, name: &str) -> Option<String> {
        self.launches_of(MERGE_WORKFLOW)[nth]
            .inputs
            .get(name)
            .cloned()
    }

    fn check_launches(&self) -> Vec<Launch> {
        self.launches_of(CHECK_WORKFLOW)
    }

    /// How often admission was asked about `workflow`.
    fn asked_about(&self, workflow: &str) -> usize {
        let fake = self.fake();
        fake.admitted.iter().filter(|w| *w == workflow).count()
    }

    /// Do `hook` whenever a worktree is made, in the middle of a poll.
    fn on_worktree(&self, hook: impl FnMut(&Connection) + Send + 'static) {
        *self.launcher.on_worktree.lock().unwrap() = Some(Box::new(hook));
    }

    /// The runs that were resumed, in order.
    fn resumed(&self) -> Vec<String> {
        let fake = self.fake();
        fake.resumes.iter().map(|(run, _)| run.clone()).collect()
    }

    fn set_base_check(&self, outcome: Option<CheckOutcome>) {
        *self.launcher.base_check.lock().unwrap() = outcome;
    }

    fn github(&self) -> MutexGuard<'_, GitHub> {
        self.github.lock().unwrap()
    }

    /// How many `event` notifications went out.
    fn notices(&self, event: &str) -> usize {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM notification_log WHERE event_type = ?1",
                [event],
                |r| r.get::<_, i64>(0),
            )
            .unwrap() as usize
    }

    /// How many `queue.item_parked` notifications were about item `n`.
    fn park_notices(&self, n: usize) -> usize {
        self.conn
            .query_row(
                "SELECT COUNT(*) FROM notification_log \
                 WHERE event_type = 'queue.item_parked' AND entity_id LIKE ?1 || ':%'",
                [self.item(n).id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap() as usize
    }

    // ---------------------------------------------------------------------------------
    // Runs
    // ---------------------------------------------------------------------------------

    fn run_of(&self, n: usize) -> String {
        self.item(n).workflow_run_id.unwrap()
    }

    fn merge_run_of(&self, n: usize) -> String {
        self.item(n).merge_run_id.unwrap()
    }

    fn run_status(&self, run_id: &str) -> Option<String> {
        use rusqlite::OptionalExtension as _;
        self.conn
            .query_row(
                "SELECT status FROM workflow_runs WHERE id = ?1",
                [run_id],
                |r| r.get(0),
            )
            .optional()
            .unwrap()
    }

    fn set_run_status(&self, run_id: &str, status: &str) {
        set_status(&self.conn, run_id, status);
    }

    fn delete_run(&self, run_id: &str) {
        self.conn
            .execute("DELETE FROM workflow_runs WHERE id = ?1", [run_id])
            .unwrap();
    }

    /// Give `run_id` a completed `review-pr` child whose aggregator says `approved`.
    fn review(&self, run_id: &str, approved: bool) {
        write_review(&self.conn, run_id, approved, self.now.get());
    }

    /// End item `n`'s ticket run as completed with an approved review.
    fn finish_approved(&self, n: usize) {
        let run = self.run_of(n);
        self.set_run_status(&run, "completed");
        self.review(&run, true);
    }

    /// Take item `n`, whose run goes on, to its merge. Returns the merge run.
    fn to_merging(&self, n: usize) -> String {
        self.settle();
        self.finish_approved(n);
        self.settle();
        assert_eq!(self.state(n), QueueState::Merging, "{:?}", self.item(n));
        self.merge_run_of(n)
    }

    fn finish_merge(&self, n: usize) {
        self.set_run_status(&self.merge_run_of(n), "completed");
        self.settle();
        assert_eq!(self.state(n), QueueState::Merged);
    }

    /// The merge place that `run_id` gives up at gates, when its item's phase says so.
    fn gate_place(&self, run_id: &str) -> Option<GatePlace> {
        let items = self.store.list().unwrap();
        let item = items.iter().find(|item| {
            matches!(&item.phase, PhaseState::InPhase { run_id: Some(id), .. } if id == run_id)
        })?;
        item.gate_place()
    }

    /// Whether item `n` has the place to merge in.
    fn has_merge_place(&self, n: usize) -> bool {
        let id = self.item(n).id;
        let pools = self.pools.status(self.now.get()).unwrap();
        let mut places = pools.iter().flat_map(|pool| &pool.places);
        places.any(|p| matches!(&p.holder, Holder::QueueItem { item_id, .. } if *item_id == id))
    }

    /// The run waits for a person at a gate. A merge that may gives its place up meanwhile.
    fn open_gate(&self, run_id: &str) {
        let step = format!("{run_id}-gate");
        self.conn
            .execute(
                "INSERT INTO workflow_run_steps (id, workflow_run_id, step_name, role, status, \
                 position, started_at, iteration, gate_type) \
                 VALUES (?1, ?2, 'plan-approval', 'gate', 'waiting', 0, \
                 '2026-01-01T00:00:00Z', 0, 'human_approval')",
                [step.as_str(), run_id],
            )
            .unwrap();
        let gate = GateWait {
            run_id: run_id.into(),
            step_id: Some(step),
            gate_name: "plan-approval".into(),
            kind: GateKind::HumanApproval,
            prompt: None,
            options: Vec::new(),
            approvals_needed: None,
            since: "2026-01-01T00:00:00Z".into(),
        };
        crate::workflow::set_waiting_on(&self.conn, run_id, &WaitingOn::Person(gate)).unwrap();
        let Some(given) = self.gate_place(run_id) else {
            return;
        };
        for pool in self.pools.status(self.now.get()).unwrap() {
            for place in pool.places.iter().filter(|p| p.holder == given.holder) {
                assert!(self.pools.release(place).unwrap().is_applied());
            }
        }
    }

    /// The gate is approved and the run goes on. A merge that gave its place up takes it again
    /// first, or is suspended until the runner grants it.
    fn answer_gate(&self, run_id: &str) {
        self.conn
            .execute(
                "UPDATE workflow_run_steps SET status = 'completed', \
                 gate_approved_at = '2026-01-01T00:05:00Z' WHERE id = ?1",
                [format!("{run_id}-gate")],
            )
            .unwrap();
        self.goes_on(run_id);
    }

    /// The live engine of `run_id` sees that its gate was answered.
    fn goes_on(&self, run_id: &str) {
        self.set_run_status(run_id, "running");
        if let Some(gate) = self.gate_place(run_id) {
            take_gate_place(&self.conn, &self.pools, run_id, &gate, self.now.get());
        }
    }

    /// A person answers the gate that [`Self::open_gate`] opened, as `conductor gate-approve` and
    /// `gate-reject` do. The run hasn't seen it yet.
    fn answers(&self, run_id: &str, approve: bool) -> AfterAnswer {
        answer_open_gate(&self.conn, run_id, approve)
    }

    /// The engine of the ticket run `run_id` finds no free place for its next agent step.
    fn suspend_for_agent(&self, run_id: &str) {
        suspend_for_place_at(
            &self.conn,
            run_id,
            &PoolKey::new(AGENT_POOL),
            "implement",
            self.now.get(),
        );
    }

    /// The process of `run_id` is gone, and its lease has run out.
    fn kill_engine(&self, run_id: &str) {
        self.conn
            .execute(
                "UPDATE workflow_runs SET owner_token = 'dead', \
                 lease_until = '2020-01-01T00:00:00Z' WHERE id = ?1",
                [run_id],
            )
            .unwrap();
    }

    fn end_run(&self, run_id: &str, status: &str, error: &str, ago_secs: i64) {
        let ended = self.now.get() - Duration::seconds(ago_secs);
        self.conn
            .execute(
                "UPDATE workflow_runs SET status = ?2, error = ?3, ended_at = ?4 WHERE id = ?1",
                rusqlite::params![run_id, status, error, ended.to_rfc3339()],
            )
            .unwrap();
    }

    fn ended_step(&self, run_id: &str, step: &str, status: &str, text: &str) {
        insert_test_wf_step(
            &self.conn,
            &format!("{run_id}-{step}"),
            run_id,
            step,
            "script",
            status,
            0,
            "2026-01-01T00:00:01Z",
            None,
            Some(text),
        );
    }

    /// End `run_id` as failed at step `step` with `text`, `ago_secs` seconds ago.
    fn fail_step(&self, run_id: &str, step: &str, text: &str, ago_secs: i64) {
        self.end_run(run_id, "failed", "Step failed", ago_secs);
        self.ended_step(run_id, step, "failed", text);
    }

    /// End `run_id` as the verify workflow does when it is out of fixes (#4513): a completed
    /// `verify` step that recorded `output`, then `fail-verify` failing with its context.
    fn fail_verify(&self, run_id: &str, output: &serde_json::Value) {
        crate::test_helpers::insert_test_step_output(
            &self.conn,
            &format!("{run_id}-verify"),
            run_id,
            "verify",
            "script",
            0,
            "2026-01-01T00:00:00Z",
            "[\"has_failures\"]",
            &output.to_string(),
        );
        let context = output["context"].as_str().unwrap();
        self.fail_step(
            run_id,
            "fail-verify",
            &format!("Script 'fail-verify' exited with code 1\n{context}"),
            0,
        );
    }

    /// Give `run_id` a failed agent run whose text says that a usage limit was hit, with a reset an
    /// hour away.
    fn agent_hits_a_usage_limit(&self, run_id: &str) {
        let (parent, started): (String, String) = self
            .conn
            .query_row(
                "SELECT parent_run_id, started_at FROM workflow_runs WHERE id = ?1",
                [run_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let reset = (self.now.get() + Duration::hours(1)).timestamp();
        let at = DateTime::parse_from_rfc3339(&started).unwrap() + Duration::seconds(1);
        insert_test_agent_run_with(
            &self.conn,
            &TestAgentRun {
                id: "limit-agent",
                worktree_id: None,
                session_id: None,
                status: "failed",
                runtime: "claude",
                parent_run_id: Some(&parent),
                started_at: &at.to_rfc3339(),
            },
        );
        self.conn
            .execute(
                "UPDATE agent_runs SET result_text = ?1 WHERE id = 'limit-agent'",
                [format!("Claude AI usage limit reached|{reset}")],
            )
            .unwrap();
    }

    /// Record on the failed run `run_id` what the engine does after a usage limit: the pause since
    /// the run's end and the time it can resume. No waiter is started.
    fn waits_for_usage_reset(&self, run_id: &str) {
        let ended: String = self
            .conn
            .query_row(
                "SELECT ended_at FROM workflow_runs WHERE id = ?1",
                [run_id],
                |r| r.get(0),
            )
            .unwrap();
        crate::workflow::run_figures::open_usage_wait(&self.conn, run_id, &ended).unwrap();
        self.conn
            .execute(
                "UPDATE workflow_runs SET resume_after = '2099-01-01T00:00:00Z' WHERE id = ?1",
                [run_id],
            )
            .unwrap();
    }

    /// [`Self::fail_step`], with a script log for the step whose stderr section is `stderr`, as
    /// runkon writes one and records it in the step's `output_file`.
    fn fail_step_logging(&self, run_id: &str, step: &str, text: &str, stderr: &str) {
        self.fail_step(run_id, step, text, 0);
        let log = self
            .dir
            .path()
            .join(format!("{run_id}-{step}-{}.log", crate::new_id()));
        std::fs::write(&log, format!("--- stderr ---\n{stderr}\n")).unwrap();
        self.conn
            .execute(
                "UPDATE workflow_run_steps SET output_file = ?2 WHERE id = ?1",
                rusqlite::params![
                    format!("{run_id}-{step}"),
                    log.to_string_lossy().into_owned()
                ],
            )
            .unwrap();
    }

    /// End `run_id` as stopped at step `step` for `reason`.
    fn stop_run(&self, run_id: &str, step: &str, reason: &str) {
        self.end_run(run_id, "stopped", reason, 0);
        self.ended_step(run_id, step, "stopped", reason);
    }

    /// Item `n`'s run fails at `verify`.
    fn run_fails(&self, n: usize, text: &str) {
        self.fail_step(&self.run_of(n), "verify", text, 0);
        self.settle();
        assert_eq!(self.state(n), QueueState::Parked);
    }

    /// Give alpha a `verify-and-merge` that brings a moved base in after its gate, so that its
    /// runs give their place up while a person is asked.
    fn merges_yield_at_gates(&self) {
        let path = ".conductor/workflows/verify-and-merge.wf";
        std::fs::write(
            self.alpha_dir.path().join(path),
            "workflow verify-and-merge {\n  meta {\n    description = \"test\"\n    \
             trigger = \"manual\"\n    targets = [\"worktree\"]\n  }\n  inputs {\n    \
             sign_off default = \"false\"\n  }\n  script sync-base {\n    \
             run = \"true.sh\"\n  }\n}\n",
        )
        .unwrap();
    }

    /// Write alpha's `.conductor/pipeline.toml` in its checkout.
    fn pipeline_toml(&self, text: &str) {
        let dir = self.alpha_dir.path().join(".conductor");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pipeline.toml"), text).unwrap();
    }
}

/// `pipeline.toml` with one rule that holds every GitHub ticket's PR into `main`.
const HOLD_MAIN: &str = "[[queue.hold_merge]]\nsource_type = \"github\"\nbase = \"ma*\"\n\
                         reason = \"QA merges this PR\"\n";

const PARKED: &str = "queue.item_parked";
const NOT_READY: &str = "queue.items_not_ready";
const EMPTY: &str = "queue.empty";
