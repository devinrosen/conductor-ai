//! What conductor keeps in a runkon queue item, and the phases and pools the items go through.

use runkon_pool::{PoolKey, PoolSpec};
use runkon_queue::{ItemRef, PhaseDef, PhaseName, Phases};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::config::QueueConfig;
use crate::error::Result;
use crate::queue::assignments::NO_POOL;
use crate::queue::check::{CheckState, CHECK_WORKFLOW};
use crate::queue::runner::{MERGE_PREPARED_WORKFLOW, PREPARE_WORKFLOW};
use crate::queue::{AlreadyFixed, FixFromNote, ItemHold, SignOff, DEFAULT_WORKFLOW};
use crate::repo::slug_by_id;

/// The phase that checks the ticket is ready. Its answers are remembered by ticket.
pub const CHECK_PHASE: &str = "check";
/// The phase of the ticket run.
pub const RUN_PHASE: &str = "run";
/// The phase that runs the `workflow` of the `[[queue.finish_on_approve]]` rule an approved item
/// matched, on its worktree, before the item is handed off (#4076). Only such an item has it in its
/// plan. The workflow is the rule's, kept in [`ConductorItem::handed_off`]; the phase's own is a
/// placeholder that is never launched.
pub const HANDOFF_PHASE: &str = "handoff";
/// The phase that gets the approved PR ready to merge with `prepare-merge`, off the merge lane
/// (#4217). An item stored before it, and one in a repo without `merge-prepared`, has no such
/// phase in its plan and merges with `verify-and-merge`.
pub const PREPARE_PHASE: &str = "prepare";
/// The phase that merges the PR: `merge-prepared`, or `verify-and-merge` for an item whose plan
/// has no [`PREPARE_PHASE`].
pub const MERGE_PHASE: &str = "merge";

/// The pool of the ready checks.
pub const CHECK_POOL: &str = "check";
/// The pool of the ticket runs' agent steps. Its size is `[queue] max_concurrent`.
pub const AGENT_POOL: &str = "agent";
/// The pools of the merges, one per repo and base branch ([`merge_pool`]).
pub(crate) const MERGE_POOL: &str = "merge";
/// The pool of the CPU-heavy script steps: builds and test suites (#4189). Its size is
/// `[queue.pools] compute`, else [`DEFAULT_COMPUTE_PLACES`]. Unlike the queue's own pools it isn't
/// reserved: `[queue.pools]` sizes it and `[step_pools]` may name it.
pub const COMPUTE_POOL: &str = "compute";
/// The places of the [`COMPUTE_POOL`] when `[queue.pools]` doesn't size it.
pub const DEFAULT_COMPUTE_PLACES: u32 = 2;
/// The pool of the script steps that wait on something outside, such as GitHub's CI (#4274). It
/// has no limit, so nobody waits for a place: it shows who waits on what. It is reserved, as
/// nothing sizes it, but `[step_pools]` may name it.
pub const EXTERNAL_POOL: &str = "external";

/// Whether `pool` is one of the queue's own pools, which `[queue.pools]` can't size.
pub(crate) fn is_reserved_pool(pool: &PoolKey) -> bool {
    matches!(
        pool.name(),
        AGENT_POOL | CHECK_POOL | MERGE_POOL | EXTERNAL_POOL
    )
}

/// Why a setting can't name a pool `name`, if it can't.
pub(crate) fn pool_name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("is empty")
    } else if name.chars().any(char::is_whitespace) {
        Some("has whitespace")
    } else if name.contains('*') {
        Some("has a `*`: name one pool, not a pattern")
    } else if name == NO_POOL {
        Some("stands for no pool")
    } else {
        None
    }
}

/// Why a step or a command can't take its place in the pool `name`, if it can't. `agent` is one of
/// the queue's own pools, which only a step may name (`agent_too`).
pub(crate) fn step_pool_problem(name: &str, agent_too: bool) -> Option<&'static str> {
    if name.contains("{{") {
        Some("has a `{{variable}}`: name one pool")
    } else if is_reserved_pool(&PoolKey::new(name))
        && !(agent_too && [AGENT_POOL, EXTERNAL_POOL].contains(&name))
    {
        Some("is the queue's own pool, which a step or command can't take a place in")
    } else {
        pool_name_problem(name)
    }
}

/// The kinds of run the queue starts, one per phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunKind {
    Check,
    Ticket,
    /// A `prepare-merge` run (#4217).
    Prepare,
    /// The run of a `[[queue.finish_on_approve]]` rule's workflow (#4076).
    Handoff,
    Merge,
}

/// How a run of the queue uses its place. Which pool that is in, an assignment says
/// ([`crate::queue::assignments`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunPool {
    /// The name of the pool without any assignment, or the first part of it for a merge, which
    /// has one pool per repo and base.
    pub name: &'static str,
    /// The place is for one agent step at a time, and given back in between. Otherwise the run
    /// has its place from its start to its end. It goes with the phase, whatever the pool.
    pub per_agent_step: bool,
}

/// How the queue's runs of `kind` use their place.
pub fn pool_of(kind: RunKind) -> RunPool {
    match kind {
        RunKind::Check => RunPool {
            name: CHECK_POOL,
            per_agent_step: true,
        },
        // `prepare-merge` takes an agent place only for each agent step, as a ticket run does,
        // and none of the merge lane (#4217). So does a hand-off's workflow (#4076), which is
        // admitted and counted against `max_concurrent` as a ticket run is.
        RunKind::Ticket | RunKind::Prepare | RunKind::Handoff => RunPool {
            name: AGENT_POOL,
            per_agent_step: true,
        },
        // Its agent steps take no `agent` place, so one can run beside a ticket run's.
        RunKind::Merge => RunPool {
            name: MERGE_POOL,
            per_agent_step: false,
        },
    }
}

/// The pool that `item`'s runs of `kind` had before pools could be assigned (#4086). A run that
/// started then has none stored, and is still in this one.
pub(crate) fn unassigned_pool(
    conn: &Connection,
    item: &ConductorItem,
    kind: RunKind,
) -> Result<PoolKey> {
    unassigned_pool_with(item, kind, |repo_id| slug_by_id(conn, repo_id))
}

/// [`unassigned_pool`], with the slug of the item's repo from `slug` (asked only for a merge).
pub(crate) fn unassigned_pool_with(
    item: &ConductorItem,
    kind: RunKind,
    slug: impl FnOnce(&str) -> Result<String>,
) -> Result<PoolKey> {
    match kind {
        RunKind::Merge => Ok(merge_pool(&slug(&item.repo_id)?, &item.base_branch)),
        _ => Ok(PoolKey::new(pool_of(kind).name)),
    }
}

/// The kind of run `phase` starts.
pub fn run_kind(phase: &PhaseName) -> RunKind {
    match phase.as_str() {
        CHECK_PHASE => RunKind::Check,
        PREPARE_PHASE => RunKind::Prepare,
        HANDOFF_PHASE => RunKind::Handoff,
        MERGE_PHASE => RunKind::Merge,
        _ => RunKind::Ticket,
    }
}

/// How many failed or expired claims park an item for a person.
pub const MAX_ATTEMPTS: u32 = 3;

/// How many times an item may be sent back to [`PREPARE_PHASE`], by a `merge-prepared` run (#4217)
/// or a failed base check (#4218), before the next send-back parks it for a person: each
/// preparation runs agents. runkon counts them since a person last retried the item (#4351).
pub const MAX_SEND_BACKS_TO_PREPARE: u32 = 3;

/// The kind of the [`ticket_blockers`] reference.
pub const TICKET_BLOCKERS: &str = "ticket_blockers";

/// The last run of each phase, for the phases whose run the item's
/// [`PhaseState`](runkon_queue::PhaseState) doesn't hold. Where the phase state holds one, that
/// one counts. The ticket run's copy (`run`) is kept even while the phase holds or resumes it:
/// a resumed run is never recorded again, and the item reads the copy once it leaves the phase.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseRuns {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepare: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<String>,
    /// The run of the hand-off's workflow (#4076).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<String>,
}

impl PhaseRuns {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// What the `check` phase can't say about an item's ready check.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRecord {
    /// The check's state where the item's phase doesn't give it: `failed`, `skipped` and
    /// `overridden`, and any state of a finished item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<CheckState>,
    /// Why a `failed` check didn't check the ticket, or why a held ticket couldn't be re-read.
    /// runkon's remembered result has no place for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The ticket's fingerprint when it was checked, once the item left the phase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// The check found the ticket ready, but it changed while it was checked, so it is held
    /// until one more check (#4005). Such a hold isn't announced as not ready.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub edited_during_check: bool,
    /// When the re-check of an item marked `edited_during_check` is due (RFC 3339, #4220).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settling_until: Option<String>,
}

/// The item this one is parked behind (a `dependency` park). runkon's item isn't parked: it
/// waits for its blockers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitsBehind {
    /// The parked item; `None` once it left the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// An approved item that a `[[queue.finish_on_approve]]` rule matched (#4076): the queue's work
/// on it ends without a merge, and a person merges its PR.
///
/// The item waits in its `merge` phase, which the host never starts for it, as a held item does,
/// so that to runkon it isn't done: the items that wait for it, runkon's `after` included, wait
/// until its PR merges. Before that, when the rule has a `workflow`, it is in the `handoff` phase
/// ([`HANDOFF_PHASE`]) while that workflow runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandOff {
    /// The rule's `reason`: why a person merges the PR.
    pub reason: String,
    /// The rule's `workflow`, run in the `handoff` phase first. `None` for a rule without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    /// The hand-off is done: the workflow, if any, completed, and the item is `handed_off`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub finished: bool,
}

/// The release an item added with `queue add --after-release` waits for (#3819). Its base is the
/// next release's branch, which may not exist yet: the item doesn't start until the release
/// `version` has shipped and the runner has created or accepted that branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfterRelease {
    /// The release it waits for (`0.30.0`): its PR `release/<version>` into the default branch
    /// has to merge, and tag `v<version>` be on a commit of the default branch.
    pub version: String,
    /// The release shipped and the item's base branch was created or accepted: it starts as any
    /// other item.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shipped: bool,
    /// The milestone's issues that were still open when the release shipped, `#n title`. The
    /// warning of `queue.release_started` names them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_at_ship: Vec<String>,
    /// When the runner saw that the release had shipped and marked it `shipped` (#4700): the end
    /// of the item's wait, as the milestone report reads it. `None` until then, and for a release
    /// marked shipped before #4700.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shipped_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl AfterRelease {
    /// Whether the item still waits for the release: it didn't ship, and the item isn't over
    /// (`finished`). The one place that decides it.
    pub fn waiting(&self, finished: bool) -> bool {
        !self.shipped && !finished
    }
}

/// The payload of a runkon queue item: conductor's data that runkon has no field for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConductorItem {
    pub repo_id: String,
    pub ticket_id: String,
    pub base_branch: String,
    /// The workflow of the `run` phase.
    pub workflow: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub already_fixed: Option<AlreadyFixed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_off: Option<SignOff>,
    #[serde(default, skip_serializing_if = "PhaseRuns::is_empty")]
    pub runs: PhaseRuns,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<CheckRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_behind: Option<WaitsBehind>,
    /// The reason of the `[[queue.hold_merge]]` rule that leaves the merge to a person, without
    /// [`MERGE_HOLD_PREFIX`](crate::queue::MERGE_HOLD_PREFIX). The item waits in its `merge`
    /// phase, which the host doesn't start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_merge: Option<String>,
    /// The ticket of the item that runkon's `after` waits for (`queue retry --after`, or `queue
    /// hold --after`), which still names it once it left the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_ticket_id: Option<String>,
    /// runkon's `after` is a hold of the merge (`queue hold --after`), not a retry's wait, or its
    /// park is the end of one: the park's reason says that the merge waited.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merge_hold: bool,
    /// A merge hold stored by 0.43 and 0.44, before it was runkon's `after` on the merge phase.
    /// Read as a hold, and made runkon's at the runner's next poll; until then, and while the item
    /// has a `retry --after` too, which runkon can't hold beside it, it stays here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<ItemHold>,
    /// Why a hold stored by 0.43 and 0.44 ended without the other item being done. The runner
    /// parks the item with it once its merge is next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_ended: Option<String>,
    /// The step a retry resumes the ticket run from, where no
    /// [`ResumeFrom`](runkon_queue::ResumeFrom) of the item carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_from_step: Option<String>,
    /// What blocks the ticket was done when it was last looked at. GitHub has to be asked for
    /// that, so a reader that may not wait for it goes by this.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unblocked: bool,
    /// The blockers of the ticket that GitHub said were done when it was last asked (#4399): a
    /// synced blocker by its ticket ID, one that isn't a synced ticket by `owner/name#n`. A reader
    /// that doesn't ask GitHub leaves these out. Kept sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub done_blockers: Vec<String>,
    /// The PR's conflict with its base is its own `prepare-merge` run's to resolve (#4218): a base
    /// check or `merge-prepared` sent it back to prepare, or a person retried it from a park in
    /// the merge lane. No base check runs on it, or parks it, until that run completes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub base_to_prepare: bool,
    /// How many times the runner retried the merge itself after a run failed on a transient
    /// GitHub error (#4265), since a person last approved or retried the item. At
    /// [`MAX_TRANSIENT_RETRIES`](crate::queue::transient_retry::MAX_TRANSIENT_RETRIES) the next
    /// such failure parks for a person.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub transient_retries: u32,
    /// When the runner retries the merge of this failed item itself (RFC 3339, #4265). Set
    /// while it waits: the item is parked, but no person is asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transient_retry_at: Option<String>,
    /// A `queue retry --fix-from-note` (#4251): the next `prepare-merge` (or `verify-and-merge`)
    /// run fixes the PR from the rejected gate's note first. Cleared once that run is launched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_from_note: Option<FixFromNote>,
    /// Set once a `[[queue.finish_on_approve]]` rule matched the approved item (#4076).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handed_off: Option<HandOff>,
    /// Set by `queue add --after-release` (#3819): the item waits for that release to ship.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_release: Option<AfterRelease>,
    /// The milestone the ticket is in now, when that isn't the one of the item's `release/<v>`
    /// base (`none` for no milestone, #3819). The runner sets and clears it; the item still
    /// targets its base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub milestone_mismatch: Option<String>,
    /// The watch mode's cost cap, in cents, that parked the item last (#3999): the runner doesn't
    /// stop it again at a cap this high or lower. A retry that resumes keeps it; one that starts
    /// over forgets it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_capped_cents: Option<u64>,
    /// What the runner found of an item parked in its ticket run whose own run completed after
    /// the park (#4524): that run, and its PR, which was open at the runner's last look. A retry
    /// can then take the item on to its merge from that run's result (`use_finished_run`).
    /// Cleared when a retry or an approve takes the item out of its park.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_run: Option<FinishedRun>,
    /// Why the queue doesn't start the ticket yet (#4600): it has the label `needs-triage`, or
    /// its author isn't trusted, as the runner (or `queue add`) last read it, and a person's
    /// approval of its text. The host writes the holds; only a person's `queue approve` writes
    /// the approval. A command keeps both ([`crate::queue::store::remap`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_hold: Option<crate::queue::start_hold::StartHoldRecord>,
}

/// An item's own ticket run that completed after the item was parked in it, with its PR open,
/// as the runner found it (#4524).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishedRun {
    /// The completed run: the item's own ticket run.
    pub run_id: String,
    /// The PR of the item's branch, open when the runner last looked.
    pub pr: i64,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl ConductorItem {
    /// A ticket that is only queued: no run, worktree or PR yet.
    pub fn new(
        repo_id: impl Into<String>,
        ticket_id: impl Into<String>,
        base_branch: impl Into<String>,
        workflow: impl Into<String>,
    ) -> Self {
        ConductorItem {
            repo_id: repo_id.into(),
            ticket_id: ticket_id.into(),
            base_branch: base_branch.into(),
            workflow: workflow.into(),
            worktree_id: None,
            pr_number: None,
            already_fixed: None,
            sign_off: None,
            runs: PhaseRuns::default(),
            check: None,
            waits_behind: None,
            hold_merge: None,
            after_ticket_id: None,
            merge_hold: false,
            hold: None,
            hold_ended: None,
            resume_from_step: None,
            unblocked: false,
            done_blockers: Vec::new(),
            base_to_prepare: false,
            transient_retries: 0,
            transient_retry_at: None,
            fix_from_note: None,
            handed_off: None,
            after_release: None,
            milestone_mismatch: None,
            cost_capped_cents: None,
            finished_run: None,
            start_hold: None,
        }
    }

    /// The holds of the last evaluation of the ticket's start (#4600); empty when there are none.
    pub fn start_holds(&self) -> &[crate::queue::start_hold::TicketHold] {
        self.start_hold
            .as_ref()
            .map(|r| r.holds.as_slice())
            .unwrap_or_default()
    }
}

/// Conductor's phases, the same for every item.
///
/// The phases' own pools are only defaults that the host always overrides from
/// `QueueHost::pool`: a merge's is [`item_merge_pool`] unless another is assigned. No spec of
/// [`pool_specs`] sizes the `merge` default, so a host that forgets to gets an unknown-pool error
/// instead of one merge at a time across all repos.
pub fn phases() -> Phases {
    let phase = |name: &str, workflow: &str| {
        let pool = pool_of(run_kind(&name.into()));
        let def = PhaseDef::new(name, workflow, pool.name);
        if pool.per_agent_step {
            def.running_agents()
        } else {
            def
        }
    };
    Phases::new(vec![
        // Preparatory: a ticket that was only checked hasn't started, for `queue move --first`.
        phase(CHECK_PHASE, CHECK_WORKFLOW)
            .optional()
            .remembered()
            .preparatory(),
        phase(RUN_PHASE, DEFAULT_WORKFLOW),
        // Only in the plan of an item whose `[[queue.finish_on_approve]]` rule has a workflow
        // (#4076), which replaces the placeholder at the launch. Finishing: it is approved work.
        phase(HANDOFF_PHASE, HANDOFF_PHASE).optional().finishing(),
        // Optional: an item stored before it has a plan without it, and so does one whose repo
        // has no `merge-prepared` (#4217). Finishing: it is approved work, as the merge is.
        // The only phase an item is sent back to.
        phase(PREPARE_PHASE, PREPARE_WORKFLOW)
            .optional()
            .finishing()
            .with_max_send_backs(MAX_SEND_BACKS_TO_PREPARE),
        // It has its place for the whole run. A `verify-and-merge` run gives it up while a
        // person is asked something: other merges pass it then (#3855). A `merge-prepared` run
        // asks no person.
        phase(MERGE_PHASE, MERGE_PREPARED_WORKFLOW)
            .finishing()
            .yielding_at_gates(),
    ])
    .expect("the phases are named, unique and have workflows")
}

/// The phases of an item whose ready check is in state `check`.
///
/// Only an item whose check is still to do, or gave an answer, has the `check` phase. Without it
/// no retry can send a ticket a person started anyway back to its remembered `not_ready`. No item
/// starts with the `handoff` phase: it is added when a rule hands the approved item off (#4076).
pub fn plan(check: Option<CheckState>) -> Vec<PhaseName> {
    let checked = matches!(
        check,
        Some(CheckState::Due | CheckState::Checking | CheckState::Passed | CheckState::Held)
    );
    let mut skip = vec![PhaseName::new(HANDOFF_PHASE)];
    if !checked {
        skip.push(PhaseName::new(CHECK_PHASE));
    }
    phases()
        .plan(&skip)
        .expect("the check phase exists and is optional")
}

/// The size of each pool: one place for the checks unless it is set live, `max_concurrent`
/// ticket runs, one merge at a time per repo and base branch, the `compute` pool, the
/// `external` pool with no limit, and what `[queue.pools]` says.
pub fn pool_specs(config: &QueueConfig) -> Vec<PoolSpec> {
    let compute = PoolKey::new(COMPUTE_POOL);
    let mut specs = vec![
        PoolSpec::new(CHECK_POOL, 1),
        PoolSpec::new(AGENT_POOL, config.max_concurrent.max(1)),
        PoolSpec::new(PoolKey::scoped(MERGE_POOL, "*"), 1),
        PoolSpec::new(compute.clone(), pool_size(config, &compute)),
        PoolSpec::new(EXTERNAL_POOL, 0).external(),
    ];
    specs.extend(
        config
            .pools
            .keys()
            .filter(|name| name.as_str() != COMPUTE_POOL)
            .map(|name| {
                let pool = PoolKey::new(name.as_str());
                let size = pool_size(config, &pool);
                PoolSpec::new(pool, size)
            }),
    );
    specs
}

/// The size of a pool that isn't the queue's own: what `[queue.pools]` says, else
/// [`DEFAULT_COMPUTE_PLACES`] for the `compute` pool and one place for any other.
pub(crate) fn pool_size(config: &QueueConfig, pool: &PoolKey) -> u32 {
    let default = if pool.as_str() == COMPUTE_POOL {
        DEFAULT_COMPUTE_PLACES
    } else {
        1
    };
    config
        .pools
        .get(pool.as_str())
        .map_or(default, |size| (*size).max(1))
}

/// The `compute` pool's size from `config.toml` `[queue.pools]`, else [`DEFAULT_COMPUTE_PLACES`].
/// The live size `conductor queue pool set` keeps in the database isn't read.
pub fn compute_places(config: &crate::config::Config) -> u32 {
    pool_size(&config.queue, &PoolKey::new(COMPUTE_POOL))
}

/// The pool of the merges into `base_branch` of the repo with slug `repo_slug`:
/// `merge:{repo}/{base}`.
pub fn merge_pool(repo_slug: &str, base_branch: &str) -> PoolKey {
    PoolKey::scoped(MERGE_POOL, format!("{repo_slug}/{base_branch}"))
}

/// [`merge_pool`] for `item`: where it merges unless another pool is assigned.
pub fn item_merge_pool(conn: &Connection, item: &ConductorItem) -> Result<PoolKey> {
    unassigned_pool(conn, item, RunKind::Merge)
}

/// What an item depends on: the tickets that block `ticket_id`, as one reference the host
/// resolves with the readiness rule ([`evaluate`](crate::queue::evaluate)).
///
/// Not a reference per blocking item: the `blocks` edges change after a ticket is queued, and
/// runkon counts an item that left the queue as done where conductor waits for its merge.
pub fn ticket_blockers(ticket_id: &str) -> ItemRef {
    ItemRef::external(TICKET_BLOCKERS, ticket_id)
}
