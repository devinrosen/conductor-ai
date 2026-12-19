//! What conductor keeps in a runkon queue item, and the phases and pools the items go through.

use runkon_pool::{PoolKey, PoolSpec};
use runkon_queue::{ItemRef, PhaseDef, PhaseName, Phases};
use rusqlite::{named_params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::config::QueueConfig;
use crate::error::{ConductorError, Result};
use crate::queue::check::{CheckState, CHECK_WORKFLOW};
use crate::queue::runner::MERGE_WORKFLOW;
use crate::queue::{AlreadyFixed, ItemHold, SignOff, DEFAULT_WORKFLOW};

/// The phase that checks the ticket is ready. Its answers are remembered by ticket.
pub const CHECK_PHASE: &str = "check";
/// The phase of the ticket run.
pub const RUN_PHASE: &str = "run";
/// The phase that merges the PR.
pub const MERGE_PHASE: &str = "merge";

const CHECK_POOL: &str = "check";
const AGENT_POOL: &str = "agent";
const MERGE_POOL: &str = "merge";

/// How many failed or expired claims park an item for a person.
pub const MAX_ATTEMPTS: u32 = 3;

/// The kind of the [`ticket_blockers`] reference.
pub const TICKET_BLOCKERS: &str = "ticket_blockers";

/// The last run of each phase, for the phases whose run the item's
/// [`PhaseState`](runkon_queue::PhaseState) doesn't hold. Where the phase state holds one, that
/// one counts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseRuns {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<String>,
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
    /// The ticket of the item that runkon's `after` waits for (`queue retry --after`), which
    /// still names it once it left the queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_ticket_id: Option<String>,
    /// `queue hold --after`: the merge doesn't start until another item is done. Not runkon's
    /// `after`, which an item has one of and which holds whichever phase starts next.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<ItemHold>,
    /// Why a hold ended without the other item being done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_ended: Option<String>,
    /// The step a retry resumes the ticket run from, where no
    /// [`ResumeFrom`](runkon_queue::ResumeFrom) of the item carries it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_from_step: Option<String>,
}

/// Conductor's phases, the same for every item.
///
/// The `merge` phase's own pool is only a default that the host always overrides: each item
/// merges in [`item_merge_pool`], which the host gives from `QueueHost::pool`. No spec of
/// [`pool_specs`] sizes the default, so a host that forgets to gets an unknown-pool error
/// instead of one merge at a time across all repos.
pub fn phases() -> Phases {
    Phases::new(vec![
        PhaseDef::new(CHECK_PHASE, CHECK_WORKFLOW, CHECK_POOL)
            .running_agents()
            .optional()
            .remembered(),
        PhaseDef::new(RUN_PHASE, DEFAULT_WORKFLOW, AGENT_POOL).running_agents(),
        // Not `running_agents`: it keeps its place for the whole run, gates included.
        PhaseDef::new(MERGE_PHASE, MERGE_WORKFLOW, MERGE_POOL).finishing(),
    ])
    .expect("the phases are named, unique and have workflows")
}

/// The phases of an item whose ready check is in state `check`.
///
/// Only an item whose check is still to do, or gave an answer, has the `check` phase. Without it
/// no retry can send a ticket a person started anyway back to its remembered `not_ready`.
pub fn plan(check: Option<CheckState>) -> Vec<PhaseName> {
    let checked = matches!(
        check,
        Some(CheckState::Due | CheckState::Checking | CheckState::Passed | CheckState::Held)
    );
    let skip = if checked {
        Vec::new()
    } else {
        vec![PhaseName::new(CHECK_PHASE)]
    };
    phases()
        .plan(&skip)
        .expect("the check phase exists and is optional")
}

/// The size of each pool: one check at a time, `max_concurrent` ticket runs, and one merge at a
/// time per repo and base branch.
pub fn pool_specs(config: &QueueConfig) -> Vec<PoolSpec> {
    vec![
        PoolSpec::new(CHECK_POOL, 1),
        PoolSpec::new(AGENT_POOL, config.max_concurrent.max(1)),
        PoolSpec::new(PoolKey::scoped(MERGE_POOL, "*"), 1),
    ]
}

/// The pool of the merges into `base_branch` of the repo with slug `repo_slug`:
/// `merge:{repo}/{base}`.
pub fn merge_pool(repo_slug: &str, base_branch: &str) -> PoolKey {
    PoolKey::scoped(MERGE_POOL, format!("{repo_slug}/{base_branch}"))
}

/// [`merge_pool`] for `item`: what a host's `QueueHost::pool` answers for the `merge` phase.
pub fn item_merge_pool(conn: &Connection, item: &ConductorItem) -> Result<PoolKey> {
    let slug: Option<String> = conn
        .query_row(
            "SELECT slug FROM repos WHERE id = :id",
            named_params! { ":id": item.repo_id },
            |r| r.get(0),
        )
        .optional()?;
    let slug = slug.ok_or_else(|| ConductorError::RepoNotFound {
        slug: item.repo_id.clone(),
    })?;
    Ok(merge_pool(&slug, &item.base_branch))
}

/// What an item depends on: the tickets that block `ticket_id`, as one reference the host
/// resolves with the readiness rule ([`evaluate`](crate::queue::evaluate)).
///
/// Not a reference per blocking item: the `blocks` edges change after a ticket is queued, and
/// runkon counts an item that left the queue as done where conductor waits for its merge.
pub fn ticket_blockers(ticket_id: &str) -> ItemRef {
    ItemRef::external(TICKET_BLOCKERS, ticket_id)
}
