//! The readiness rule, shared by `conductor queue status` and the runner.
//!
//! An item is ready when every ticket that blocks it (a `blocks` edge, from any repo) is
//! done: the blocker's own queue item is `merged` (or `closed` as already fixed, #3891), or a PR
//! that closes it merged into the blocker's base branch, or the blocker's own PR (from its queue
//! item or worktree branch) merged into the base, for any tracker (#3880), or the blocker is
//! closed (as completed, for GitHub). Anything else, including a failed GitHub lookup, keeps the
//! item waiting.
//!
//! An item that waits for another to merge after `queue retry --after` (#3877) stays `pending`
//! and isn't evaluated: the runner retries it once that item is done.
//!
//! [`refresh`] applies the rule to every item and stores the result. [`snapshot`] only reads the
//! database, for a caller that asks too often to wait for GitHub (#3817).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use runkon_queue::PhaseName;
use rusqlite::{named_params, Connection, OptionalExtension};

use super::after::waiting_after;
use super::item_wait::item_waits;
use super::person::{person_request, NeedsPerson};
use super::pool_wait::{held_merge, item_slot_wait, merge_at_gate, WaitingForSlot};
use super::pools::external_steps;
use super::retry::{retry_plan_or_none, RetryPlan};
use super::runner::runner_and_start_holds;
use super::store::{Row, Stores, TicketItems};
use super::{
    live_item_for_ticket, worktree_branch, LiveItem, QueueItem, QueueState, QueueStatusAfter,
};
use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::repo::{Repo, RepoManager};
use crate::waits::{
    classify_waiting_gate, run_usage_limit, GateWait, PersonRequest, PersonRequestKind,
    ResourceWait, Wait,
};
use crate::workflow::step_delay::{StepDelay, StepDelays, StepLimits};
use crate::workflow::{waiting_gates_in_tree, GateType, WaitGateSummary, WorkflowRunStatus};

/// The GitHub questions readiness asks. Behind a trait so tests answer from a fixture.
pub trait MergeLookup {
    /// The number of a PR merged into `base` in `repo` that closes issue `ticket_source_id`.
    fn merged_pr_into(
        &self,
        repo: &Repo,
        ticket_source_id: &str,
        base: &str,
    ) -> Result<Option<i64>>;

    /// Is issue `ticket_source_id` closed as completed (not "not planned")?
    fn closed_as_completed(&self, repo: &Repo, ticket_source_id: &str) -> Result<bool>;

    /// The number of PR `pr`, or of a PR from `branch`, if it merged into `base` in `repo`.
    /// With neither given the answer is `None`, without asking GitHub.
    fn merged_pr_of(
        &self,
        repo: &Repo,
        pr: Option<i64>,
        branch: Option<&str>,
        base: &str,
    ) -> Result<Option<i64>>;

    /// Was PR `pr` of `repo` closed without merging (#3920)? A held item whose PR closed leaves
    /// the hold as a failed merge. `false` when the lookup can't tell (no GitHub remote).
    fn closed_unmerged_pr(&self, _repo: &Repo, _pr: i64) -> Result<bool> {
        Ok(false)
    }

    /// Drop any remembered answers, so the next question asks GitHub again. The runner calls
    /// it once per tick: a merge made outside the queue must show up (#3880).
    fn forget(&self) {}
}

/// A repo's merged PRs for one base, or the message of the failed listing.
type MergedListing = std::result::Result<Vec<serde_json::Value>, String>;

/// [`MergeLookup`] backed by `gh`. Lists a repo's merged PRs once per base branch and matches
/// every ticket against that list, and remembers each closed-as-completed answer, so one
/// call asks `gh` once per (repo, base) and per issue; a failed listing is remembered too, so
/// a persistent `gh` failure costs one subprocess, not one per ticket.
pub struct GhMergeLookup {
    /// Lists a repo's merged PRs for (owner, repo, base); `gh` unless a test injects one.
    fetch: MergedFetch,
    /// The listing per (repo, base), or the error message of a failed listing.
    merged: RefCell<HashMap<(String, String), MergedListing>>,
    closed: RefCell<HashMap<(String, String), bool>>,
}

type MergedFetch = Box<dyn Fn(&str, &str, &str) -> Result<Vec<serde_json::Value>> + Send>;

impl Default for GhMergeLookup {
    fn default() -> Self {
        Self::with_fetch(Box::new(crate::github::list_merged_prs))
    }
}

impl GhMergeLookup {
    pub fn new() -> Self {
        Self::default()
    }

    /// Run `f` over the merged PRs into `base` in `repo`, listing them the first time.
    fn with_listing<T>(
        &self,
        repo: &Repo,
        base: &str,
        f: impl FnOnce(&[serde_json::Value]) -> Result<T>,
    ) -> Result<T> {
        let key = (repo.id.clone(), base.to_string());
        if !self.merged.borrow().contains_key(&key) {
            let listed = owner_repo(repo)
                .and_then(|(owner, name)| (self.fetch)(&owner, &name, base))
                .map_err(|e| e.to_string());
            self.merged.borrow_mut().insert(key.clone(), listed);
        }
        let merged = self.merged.borrow();
        let prs = merged[&key]
            .as_ref()
            .map_err(|e| ConductorError::TicketSync(e.clone()))?;
        f(prs)
    }

    /// A lookup that lists merged PRs through `fetch` instead of `gh`.
    pub(crate) fn with_fetch(fetch: MergedFetch) -> Self {
        Self {
            fetch,
            merged: RefCell::default(),
            closed: RefCell::default(),
        }
    }
}

fn owner_repo(repo: &Repo) -> Result<(String, String)> {
    crate::github::parse_github_remote(&repo.remote_url)
        .ok_or_else(|| ConductorError::InvalidInput(format!("{} has no GitHub remote", repo.slug)))
}

fn issue_number(source_id: &str) -> Result<i64> {
    source_id.parse().map_err(|_| {
        ConductorError::InvalidInput(format!("'{source_id}' is not a GitHub issue number"))
    })
}

impl MergeLookup for GhMergeLookup {
    fn merged_pr_into(
        &self,
        repo: &Repo,
        ticket_source_id: &str,
        base: &str,
    ) -> Result<Option<i64>> {
        let issue = issue_number(ticket_source_id)?;
        self.with_listing(repo, base, |prs| {
            let found = crate::github::pr_closing_issue(prs, issue);
            if found.is_none() && prs.len() >= crate::github::MERGED_PR_LIMIT {
                return Err(ConductorError::TicketSync(format!(
                    "{} merged PRs into {base} were listed, the most gh returns, so an older PR \
                     closing #{ticket_source_id} may be missing",
                    prs.len()
                )));
            }
            Ok(found)
        })
    }

    fn merged_pr_of(
        &self,
        repo: &Repo,
        pr: Option<i64>,
        branch: Option<&str>,
        base: &str,
    ) -> Result<Option<i64>> {
        if pr.is_none() && branch.is_none() {
            return Ok(None);
        }
        self.with_listing(repo, base, |prs| {
            let found = crate::github::merged_pr_matching(prs, pr, branch);
            if found.is_none() && prs.len() >= crate::github::MERGED_PR_LIMIT {
                let what = match (pr, branch) {
                    (Some(n), _) => format!("#{n}"),
                    (None, Some(b)) => format!("the PR from {b}"),
                    (None, None) => unreachable!("checked above"),
                };
                return Err(ConductorError::TicketSync(format!(
                    "{} merged PRs into {base} were listed, the most gh returns, so {what} \
                     may be missing",
                    prs.len()
                )));
            }
            Ok(found)
        })
    }

    fn forget(&self) {
        self.merged.borrow_mut().clear();
        self.closed.borrow_mut().clear();
    }

    fn closed_unmerged_pr(&self, repo: &Repo, pr: i64) -> Result<bool> {
        // Asked only about held items, and spaced like the other lookups: no cache.
        match crate::github::parse_github_remote(&repo.remote_url) {
            Some((owner, name)) => crate::github::pr_closed_unmerged(&owner, &name, pr),
            None => Ok(false),
        }
    }

    fn closed_as_completed(&self, repo: &Repo, ticket_source_id: &str) -> Result<bool> {
        let key = (repo.id.clone(), ticket_source_id.to_string());
        if let Some(hit) = self.closed.borrow().get(&key) {
            return Ok(*hit);
        }
        let (owner, name) = owner_repo(repo)?;
        let closed = crate::github::issue_closed_as_completed(
            &owner,
            &name,
            issue_number(ticket_source_id)?,
        )?;
        self.closed.borrow_mut().insert(key, closed);
        Ok(closed)
    }
}

/// [`MergeLookup`] for [`snapshot`]: no answer from GitHub, so a GitHub blocker counts as done
/// only through its own merged queue item.
pub(super) struct StoredLookup;

impl MergeLookup for StoredLookup {
    fn merged_pr_into(&self, _: &Repo, _: &str, _: &str) -> Result<Option<i64>> {
        Ok(None)
    }

    fn closed_as_completed(&self, _: &Repo, _: &str) -> Result<bool> {
        Ok(false)
    }

    fn merged_pr_of(
        &self,
        _: &Repo,
        _: Option<i64>,
        _: Option<&str>,
        _: &str,
    ) -> Result<Option<i64>> {
        Ok(None)
    }
}

/// `WaitingOn::reason` of a blocker whose merge hasn't happened yet.
pub const REASON_NOT_MERGED: &str = "not_merged";
/// Prefix of `WaitingOn::reason` when GitHub couldn't be asked; the error message follows.
pub const REASON_LOOKUP_FAILED_PREFIX: &str = "lookup_failed: ";
/// `WaitingOn::origin` of a dependency declared in conductor.
pub const ORIGIN_DECLARED: &str = "declared";
/// `WaitingOn::origin` of a GitHub blocked-by relation.
pub const ORIGIN_GITHUB_RELATION: &str = "github_relation";
/// `WaitingOn::origin` of a link in the ticket's body.
pub const ORIGIN_GITHUB_BODY: &str = "github_body";

/// A blocker that isn't done yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingOn {
    pub ticket_id: String,
    pub repo_slug: String,
    pub source_id: String,
    pub title: String,
    /// The branch a PR for the blocker has to merge into.
    pub base_branch: String,
    /// `not_merged`, or `lookup_failed: <message>` when GitHub couldn't be asked.
    pub reason: String,
    /// Where the dependency edge came from: `declared`, `github_relation` or `github_body`.
    pub origin: String,
}

impl WaitingOn {
    /// Whether the blocker is simply not merged yet (rather than a failed lookup).
    pub fn is_not_merged(&self) -> bool {
        self.reason == REASON_NOT_MERGED
    }

    /// The error message when GitHub couldn't be asked whether the blocker merged.
    pub fn lookup_failed_message(&self) -> Option<&str> {
        self.reason.strip_prefix(REASON_LOOKUP_FAILED_PREFIX)
    }
}

/// Whether an item can start, and what it waits on if not.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Readiness {
    pub ready: bool,
    pub waiting_on: Vec<WaitingOn>,
}

/// The merge an item waits for: a `ready` one before it starts (see [`merge_ahead_where`]), or a
/// `merging` one whose gate was answered before it continues (#3855).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingForMerge {
    pub item_id: String,
    pub repo_slug: String,
    pub source_id: String,
    pub base_branch: String,
    /// `approved`, `preparing`, `prepared` or `merging`.
    pub state: QueueState,
    pub pr_number: Option<i64>,
    /// The gate the waiting `merging` item was answered at; `None` for a `ready` item.
    pub answered_step: Option<String>,
}

impl From<&QueueItem> for WaitingForMerge {
    fn from(item: &QueueItem) -> Self {
        WaitingForMerge {
            item_id: item.id.clone(),
            repo_slug: item.repo_slug.clone(),
            source_id: item.ticket_source_id.clone(),
            base_branch: item.base_branch.clone(),
            state: item.state,
            pr_number: item.pr_number,
            answered_step: None,
        }
    }
}

/// The item whose PR has to merge before `item` may start: another one with the same repo and
/// base branch that is `merging`, else the first `approved`, `preparing` or `prepared` one in
/// queue order (#3806, #4217). One `gated` during prepare waits for a person and holds nothing. A
/// worktree cut before that merge would lack its changes. Where the two are in the queue
/// doesn't matter. A merge that waits for a person (`at_gate`, given its item's ID) holds
/// nothing: that can take days (#3855). Nor does an `approved` item whose merge is held (`queue hold`, #3933): it
/// merges only after another item, which may be the one held here. A repo with
/// `start_during_merges` on holds nothing this way (#4188): ask [`start_held_by_merge`], which
/// the runner and `queue status` both use, so they agree.
pub(super) fn merge_ahead_where<'a>(
    items: &'a [QueueItem],
    item: &QueueItem,
    at_gate: impl Fn(&str) -> bool,
) -> Option<&'a QueueItem> {
    let in_state = |states: &[QueueState]| {
        items.iter().find(|i| {
            states.contains(&i.state)
                && i.id != item.id
                && i.repo_id == item.repo_id
                && i.base_branch == item.base_branch
                && !at_gate(&i.id)
                && i.may_finish()
        })
    };
    in_state(&[QueueState::Merging]).or_else(|| {
        in_state(&[
            QueueState::Approved,
            QueueState::Preparing,
            QueueState::Prepared,
        ])
    })
}

/// The merge a `ready` `item` waits for before it starts: [`merge_ahead_where`], unless its
/// repo has `[repos.<slug>] start_during_merges = true`. Then it starts from the base as it is,
/// and `ticket-to-pr` merges the newer base before its verify (#4188).
pub(super) fn start_held_by_merge<'a>(
    config: &Config,
    items: &'a [QueueItem],
    item: &QueueItem,
    at_gate: impl Fn(&str) -> bool,
) -> Option<&'a QueueItem> {
    if config.start_during_merges(&item.repo_slug) {
        return None;
    }
    merge_ahead_where(items, item, at_gate)
}

/// A queue item with what it waits on, as `queue status` shows it.
#[derive(Debug, Clone)]
pub struct StatusEntry {
    pub item: QueueItem,
    pub waiting_on: Vec<WaitingOn>,
    /// The gate where the item's live run waits for a person, if any (#3778). Read from the
    /// run each time, never stored: the item's state stays `gated` or `merging`.
    pub waiting_gate: Option<WaitGateSummary>,
    /// The merge a `ready` item is held by (#3806), or the one that a `merging` item whose gate
    /// was answered lets go first (#3855). Derived each time, never stored: the item's state
    /// stays `ready` or `merging`.
    pub waiting_for_merge: Option<WaitingForMerge>,
    /// The place that the run of a `gated` item waits for, if any (#3801), or the one that a
    /// `merging` item's run waits for in another pool than that of the merges (#4094). Read from
    /// the run each time, never stored: the item's state stays `gated` or `merging`.
    pub waiting_for_slot: Option<WaitingForSlot>,
    /// What a retry can do, for an item that failed (#3848). Worked out each time, never stored.
    pub retry: Option<RetryPlan>,
    /// The item a `pending` item waits for after `queue retry --after`, and the retry applied
    /// once it merges (#3877).
    pub waiting_after: Option<QueueStatusAfter>,
    /// The request a person has to answer for the item, if any (#3924): its open gate, with the
    /// gate's kind ([`crate::waits::classify_gate`]), or its park. A failed item marked as being
    /// fixed has a request with a claim, and needs no person until the mark runs out
    /// ([`PersonRequest::needs_person`]). Worked out each time, never stored.
    pub person_request: Option<PersonRequest>,
    /// The item's one wait (#3929): its `person_request` if any, else the resource it waits on
    /// ([`super::item_wait::resource_wait`]): a blocker, a merge, a slot, the runner, the usage
    /// hold, the runner's reason to hold its start or its place in line. `None` when it waits on nothing. Derived each time, never
    /// stored.
    pub wait: Option<Wait>,
    /// The status of the item's own run (its `verify-and-merge` run while `merging`) for a
    /// `running`, `merging` or `gated` item, else `None` (#3951). Read from the run each time,
    /// never stored: it can be ahead of the item's state, which only the runner writes.
    pub run_status: Option<WorkflowRunStatus>,
    /// The item's worst step past its usual time, in its own run or one below it (#4003). Worked
    /// out each time, whether or not `queue wait` reported it; the item's state doesn't change.
    pub delayed_step: Option<StepDelay>,
    /// The step of the item's run, or of one below it, that has a place in an external pool: it
    /// waits on something outside, such as GitHub's CI (#4274). Only for an item whose run is
    /// under way. Read from the pools each time, never stored.
    pub waiting_external: Option<String>,
    /// The phase the item works in next, as runkon's item says; `None` once it has none left.
    /// The runner records a held start under it.
    pub next_phase: Option<PhaseName>,
}

impl StatusEntry {
    /// What the item's run did that its stored state doesn't show yet ([`run_lag`], #3951).
    pub fn run_lag(&self) -> Option<String> {
        item_run_lag(
            self.item.state,
            self.run_status.as_ref(),
            self.waiting_gate.as_ref(),
            self.waiting_for_slot.as_ref(),
        )
    }

    /// Whether the item needs a person now: its `person_request` needs one
    /// ([`PersonRequest::needs_person`]), which a claim holds off until it runs out.
    pub fn needs_person(&self) -> bool {
        self.needs_person_reason().is_some()
    }

    /// Why the item needs a person, if it does: derived from `person_request`, the one source.
    pub fn needs_person_reason(&self) -> Option<NeedsPerson> {
        self.person_request.as_ref().and_then(|request| {
            NeedsPerson::of_request(request, self.waiting_gate.is_some(), Utc::now())
        })
    }

    /// The state in the word people read (#3867): a `gated` item whose run only waits for a
    /// place in a pool shows as `ready`; anything else as [`QueueItem::shown_state`]. Only an
    /// item read between a gate's answer and the runner's next poll is so: that poll makes it
    /// `running`, with `waiting_for_slot` still set.
    pub fn shown_state(&self) -> &'static str {
        shown_state(
            &self.item,
            self.waiting_gate.is_some(),
            self.waiting_for_slot.is_some(),
        )
    }
}

/// The rule of [`StatusEntry::shown_state`], for an `item` whose run waits at a gate (`at_gate`)
/// or for a place in a pool (`for_slot`).
pub(super) fn shown_state(item: &QueueItem, at_gate: bool, for_slot: bool) -> &'static str {
    if item.state == QueueState::Gated && !at_gate && for_slot {
        QueueState::Ready.as_str()
    } else {
        item.shown_state()
    }
}

struct Blocker {
    id: String,
    repo_id: String,
    source_type: String,
    source_id: String,
    title: String,
    state: String,
    origin: String,
}

/// The branch a blocker's PR must merge into: the blocker's own queue item's base, else the
/// dependent's base when they share a repo, else the blocker repo's default branch (a PR in
/// another repo can't merge into a branch of this one).
fn dependency_base(
    own: Option<&LiveItem>,
    item: &QueueItem,
    blocker: &Blocker,
    blocker_repo: &Repo,
) -> String {
    match own {
        Some(own) => own.base_branch.clone(),
        None if blocker.repo_id == item.repo_id => item.base_branch.clone(),
        None => blocker_repo.default_branch.clone(),
    }
}

/// Evaluate one item against its `blocks` dependencies. Reads the database and asks
/// `lookup`; writes nothing.
pub fn evaluate(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    lookup: &dyn MergeLookup,
) -> Result<Readiness> {
    evaluate_with(conn, config, item, lookup, &|ticket_id| {
        live_item_for_ticket(conn, ticket_id)
    })
}

/// The live queue item of a ticket, from wherever the queue is kept.
pub(super) type LiveItems<'a> = dyn Fn(&str) -> Result<Option<LiveItem>> + 'a;

/// [`evaluate`], with the blockers' own queue items from `live`.
pub(super) fn evaluate_with(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    lookup: &dyn MergeLookup,
    live: &LiveItems<'_>,
) -> Result<Readiness> {
    let blockers = query_collect(
        conn,
        "SELECT t.id, t.repo_id, t.source_type, t.source_id, t.title, t.state, d.origin \
         FROM ticket_dependencies d JOIN tickets t ON t.id = d.from_ticket_id \
         WHERE d.to_ticket_id = :t AND d.dep_type = 'blocks' \
         ORDER BY t.repo_id, t.source_id",
        named_params! { ":t": item.ticket_id },
        |r| {
            Ok(Blocker {
                id: r.get("id")?,
                repo_id: r.get("repo_id")?,
                source_type: r.get("source_type")?,
                source_id: r.get("source_id")?,
                title: r.get("title")?,
                state: r.get("state")?,
                origin: r.get("origin")?,
            })
        },
    )?;
    let repos = RepoManager::new(conn, config);
    let mut waiting_on = Vec::new();
    for blocker in &blockers {
        let own = live(&blocker.id)?;
        // Merged, or closed as already fixed (#3891): either way it is done.
        if own.as_ref().is_some_and(|own| own.state.is_done()) {
            continue;
        }
        let blocker_repo = repos.get_by_id(&blocker.repo_id)?;
        let base = dependency_base(own.as_ref(), item, blocker, &blocker_repo);
        let own_pr = blocker_pr(conn, blocker, own.as_ref())?;
        let reason = if blocker.source_type == "github" {
            match github_done(lookup, &blocker_repo, &blocker.source_id, &own_pr, &base) {
                Ok(true) => continue,
                Ok(false) => REASON_NOT_MERGED.to_string(),
                Err(e) => format!("{REASON_LOOKUP_FAILED_PREFIX}{e}"),
            }
        } else if blocker.state == "closed" {
            // Jira and upserted tickets: the tracker's own state, when conductor knows it.
            continue;
        } else {
            // Or its own PR merged, which a person may have done outside the queue (#3880).
            match own_pr_merged(lookup, &blocker_repo, &own_pr, &base) {
                Ok(true) => continue,
                Ok(false) => REASON_NOT_MERGED.to_string(),
                Err(e) => format!("{REASON_LOOKUP_FAILED_PREFIX}{e}"),
            }
        };
        waiting_on.push(WaitingOn {
            ticket_id: blocker.id.clone(),
            repo_slug: blocker_repo.slug.clone(),
            source_id: blocker.source_id.clone(),
            title: blocker.title.clone(),
            base_branch: base,
            reason,
            origin: blocker.origin.clone(),
        });
    }
    Ok(Readiness {
        ready: waiting_on.is_empty(),
        waiting_on,
    })
}

/// The blocker's own PR as far as conductor knows it: the PR number of its live queue item, and
/// the branch of that item's worktree, else of the blocker's newest worktree in its repo.
pub(super) struct OwnPr {
    pub(super) pr: Option<i64>,
    pub(super) branch: Option<String>,
}

/// A queue item's PR number and the branch of its worktree, when it has one.
pub(super) fn own_pr_of(
    conn: &Connection,
    pr: Option<i64>,
    worktree_id: Option<&str>,
) -> Result<OwnPr> {
    let branch = match worktree_id {
        Some(wt) => worktree_branch(conn, wt)?,
        None => None,
    };
    Ok(OwnPr { pr, branch })
}

fn blocker_pr(conn: &Connection, blocker: &Blocker, own: Option<&LiveItem>) -> Result<OwnPr> {
    let mut found = own_pr_of(
        conn,
        own.and_then(|o| o.pr_number),
        own.and_then(|o| o.worktree_id.as_deref()),
    )?;
    if found.branch.is_none() {
        found.branch = conn
            .query_row(
                "SELECT branch FROM worktrees WHERE ticket_id = :t AND repo_id = :r \
                 ORDER BY created_at DESC LIMIT 1",
                named_params! { ":t": blocker.id, ":r": blocker.repo_id },
                |r| r.get(0),
            )
            .optional()?;
    }
    Ok(found)
}

/// The number of the PR that merged into `base` for this item, if one did. None without asking
/// when conductor knows no PR or branch for it, or its repo has no GitHub remote.
pub(super) fn merged_own_pr(
    lookup: &dyn MergeLookup,
    repo: &Repo,
    own: &OwnPr,
    base: &str,
) -> Result<Option<i64>> {
    if own.pr.is_none() && own.branch.is_none() {
        return Ok(None);
    }
    if crate::github::parse_github_remote(&repo.remote_url).is_none() {
        return Ok(None);
    }
    lookup.merged_pr_of(repo, own.pr, own.branch.as_deref(), base)
}

fn own_pr_merged(lookup: &dyn MergeLookup, repo: &Repo, own: &OwnPr, base: &str) -> Result<bool> {
    Ok(merged_own_pr(lookup, repo, own, base)?.is_some())
}

fn github_done(
    lookup: &dyn MergeLookup,
    repo: &Repo,
    source_id: &str,
    own: &OwnPr,
    base: &str,
) -> Result<bool> {
    if lookup.merged_pr_into(repo, source_id, base)?.is_some() {
        return Ok(true);
    }
    if own_pr_merged(lookup, repo, own, base)? {
        return Ok(true);
    }
    lookup.closed_as_completed(repo, source_id)
}

/// The oldest gate in the run of a `gated` or `merging` item that waits for a person. Gates
/// conductor decides itself (`pr_checks`, `quality_gate`) don't count.
pub(super) fn try_waiting_gate(
    conn: &Connection,
    item: &QueueItem,
) -> Result<Option<WaitGateSummary>> {
    let run_id = match item.state {
        QueueState::Merging | QueueState::Gated | QueueState::Preparing => item.own_run_id(),
        _ => None,
    };
    let Some(run_id) = run_id else {
        return Ok(None);
    };
    let gates = waiting_gates_in_tree(conn, run_id).map_err(|e| {
        ConductorError::Workflow(format!(
            "waiting gate lookup failed for queue item {} (run {run_id}): {e}",
            item.label()
        ))
    })?;
    Ok(gates.into_iter().find(|g| {
        !matches!(
            GateType::from(g.gate_type.as_str()),
            GateType::PrChecks | GateType::QualityGate
        )
    }))
}

/// [`try_waiting_gate`] for `queue status`, which a failed lookup must not fail: it is logged
/// and gives `None`.
fn waiting_gate(conn: &Connection, item: &QueueItem) -> Option<WaitGateSummary> {
    try_waiting_gate(conn, item).unwrap_or_else(|e| {
        tracing::warn!("{e}");
        None
    })
}

/// The place that the run of `item` waits for ([`item_slot_wait`]). A failed lookup is logged and
/// gives `None`, like [`waiting_gate`].
fn waiting_for_slot(conn: &Connection, item: &QueueItem) -> Option<WaitingForSlot> {
    item_slot_wait(conn, item).unwrap_or_else(|e| {
        tracing::warn!("slot wait lookup failed for {}: {e}", item.label());
        None
    })
}

/// The kind of the open person gate `gate`. A failed lookup is logged and, like a gate the
/// mapping says a resource decides (`pr_approval`, the only one that reaches here), gives a plain
/// [`PersonRequestKind::Gate`], so whether the item needs a person doesn't change.
fn gate_kind(conn: &Connection, gate: &WaitGateSummary) -> PersonRequestKind {
    let step = match crate::workflow::get_step_by_id(conn, &gate.step_id) {
        Ok(Some(step)) => step,
        Ok(None) => {
            tracing::warn!(step_id = gate.step_id.as_str(), "waiting gate step is gone");
            return PersonRequestKind::Gate;
        }
        Err(e) => {
            tracing::warn!(
                step_id = gate.step_id.as_str(),
                "waiting gate step lookup failed: {e}"
            );
            return PersonRequestKind::Gate;
        }
    };
    match classify_waiting_gate(conn, &step, &gate.workflow_name) {
        Ok(GateWait::Person(kind)) => kind,
        Ok(GateWait::Resource(_)) => PersonRequestKind::Gate,
        Err(e) => {
            tracing::warn!(
                step_id = gate.step_id.as_str(),
                "waiting gate classification failed: {e}"
            );
            PersonRequestKind::Gate
        }
    }
}

/// The person request of `item` at `now`, given its open gate and retry plan. The gate's kind is
/// classified here, so `queue status` and `queue wait` (#3924) ask the same question.
pub(super) fn entry_person_request(
    conn: &Connection,
    item: &QueueItem,
    waiting_gate: Option<&WaitGateSummary>,
    retry: Option<&RetryPlan>,
    now: DateTime<Utc>,
) -> Option<PersonRequest> {
    let kind = waiting_gate.map(|g| gate_kind(conn, g));
    person_request(item, waiting_gate, kind, retry, now)
}

/// How a failed gate lookup is handled by [`item_facts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GateLookup {
    /// Return the error: `queue wait` must not pass over a gate that may need a person.
    Strict,
    /// Log it and go on as if there were no gate: `queue status` must still show the queue.
    Lenient,
}

/// An item's open gate or held answer, what a retry of it can do, the request a person has to
/// answer, and its run's status.
#[derive(Default)]
pub(super) struct ItemFacts {
    pub(super) waiting_gate: Option<WaitGateSummary>,
    pub(super) waiting_for_slot: Option<WaitingForSlot>,
    pub(super) retry: Option<RetryPlan>,
    pub(super) person_request: Option<PersonRequest>,
    pub(super) run_status: Option<WorkflowRunStatus>,
}

/// The [`ItemFacts`] of `item` at `now`, worked out the same way for `queue status` and
/// `queue wait` (#3924); `policy` says what a failed gate lookup does.
pub(super) fn item_facts(
    conn: &Connection,
    item: &QueueItem,
    policy: GateLookup,
    now: DateTime<Utc>,
) -> Result<ItemFacts> {
    let waiting_gate = match policy {
        GateLookup::Strict => try_waiting_gate(conn, item)?,
        GateLookup::Lenient => waiting_gate(conn, item),
    };
    let retry = retry_plan_or_none(conn, item);
    let person_request =
        entry_person_request(conn, item, waiting_gate.as_ref(), retry.as_ref(), now);
    Ok(ItemFacts {
        waiting_gate,
        waiting_for_slot: waiting_for_slot(conn, item),
        retry,
        person_request,
        run_status: own_run_status(conn, item),
    })
}

/// The run a `running`, `merging`, `preparing` or `gated` item is on: its merge run while
/// `merging`, its `prepare-merge` run while `preparing` or gated during prepare, else its ticket
/// run. The same run the runner watches. `None` for any other state.
pub(super) fn own_run_id(item: &QueueItem) -> Option<&str> {
    item.own_run_id()
}

/// The steps past their limit in [`own_run_id`]'s run and the runs below it, the worst first
/// (#4003). A failed lookup is logged and gives none: it never fails `queue status` or
/// `queue wait`.
pub(super) fn delayed_steps(
    conn: &Connection,
    item: &QueueItem,
    delays: &mut StepDelays<'_>,
    now: DateTime<Utc>,
    awake: Option<std::time::Duration>,
) -> Vec<StepDelay> {
    let Some(run_id) = own_run_id(item) else {
        return Vec::new();
    };
    delays.of_run(conn, run_id, now, awake).unwrap_or_else(|e| {
        tracing::warn!(run_id, "lookup of slow and stalled steps failed: {e}");
        Vec::new()
    })
}

/// The status of [`own_run_id`]'s run (#3951). A failed lookup or an unknown status is logged
/// and gives `None`: it never fails `queue status` or `queue wait`.
fn own_run_status(conn: &Connection, item: &QueueItem) -> Option<WorkflowRunStatus> {
    let run_id = own_run_id(item)?;
    let status = match crate::workflow::get_workflow_run_status(conn, run_id) {
        Ok(status) => status?,
        Err(e) => {
            tracing::warn!(run_id, "run status lookup failed: {e}");
            return None;
        }
    };
    status
        .parse::<WorkflowRunStatus>()
        .map_err(|e| tracing::warn!(run_id, "{e}"))
        .ok()
}

/// What an item's run did that its stored `state` doesn't show yet, because only the runner
/// moves the item (#3951). `None` when they agree.
///
/// - A `running`, `preparing`, `merging` or `gated` item whose run has ended: `run <status>; …`.
/// - A `gated` item whose gate was answered and whose run went on (`running` or `pending`), unless
///   the item still `waits`: at an open gate (a child run's, while its parent runs) or with its
///   answer held for a free slot (that one shows as `ready` already).
pub fn run_lag(
    state: QueueState,
    run_status: Option<&WorkflowRunStatus>,
    waits: bool,
) -> Option<String> {
    let status = run_status?;
    let live = matches!(
        state,
        QueueState::Running | QueueState::Preparing | QueueState::Merging | QueueState::Gated
    );
    if live && status.is_terminal() {
        return Some(format!("run {status}; the runner will update it"));
    }
    if state == QueueState::Gated
        && !waits
        && matches!(
            status,
            WorkflowRunStatus::Running | WorkflowRunStatus::Pending
        )
    {
        return Some("gate answered and the run went on; the runner will update it".to_string());
    }
    None
}

/// [`run_lag`] for an item with these facts: it still waits while its gate is open or its
/// answer is held for a free slot. `queue status` and `queue wait` both ask through this.
pub(super) fn item_run_lag(
    state: QueueState,
    run_status: Option<&WorkflowRunStatus>,
    waiting_gate: Option<&WaitGateSummary>,
    waiting_for_slot: Option<&WaitingForSlot>,
) -> Option<String> {
    run_lag(
        state,
        run_status,
        waiting_gate.is_some() || waiting_for_slot.is_some(),
    )
}

/// The usage limit of the run a `running`, `preparing` or `merging` item is on, as a `Usage`
/// wait. A failed lookup is logged and gives `None`.
fn own_run_usage_limit(conn: &Connection, item: &QueueItem) -> Option<ResourceWait> {
    if !matches!(
        item.state,
        QueueState::Running | QueueState::Preparing | QueueState::Merging
    ) {
        return None;
    }
    let run_id = own_run_id(item)?;
    match crate::workflow::get_workflow_run(conn, run_id) {
        Ok(run) => run.as_ref().and_then(run_usage_limit),
        Err(e) => {
            tracing::warn!(run_id, "usage limit lookup failed: {e}");
            None
        }
    }
}

/// Whether `item` is parked because its ready check held it as not ready, with no `after`: it
/// gets its blockers listed as `waiting_on`, so a person can see what it will wait for once
/// started, but its state stays parked (#3979). So is one settling before its re-check (#4220).
fn is_held(item: &QueueItem) -> bool {
    item.after.is_none()
        && matches!(
            super::park_kind(item),
            Some(super::ParkKind::NotReady | super::ParkKind::Settling)
        )
}

/// Evaluate every item and return them in queue order. For an item that is `pending` or
/// `ready`, the stored state follows the result (`pending` <-> `ready`); every other state
/// belongs to the runner and is left alone, with no `gh` lookups made for it, except an item the
/// ready check held as not ready ([`is_held`]): it is evaluated for its `waiting_on` (held items
/// are few), and its state still isn't changed (#3979). A `gated` or
/// `merging` item also gets the gate its run waits at (a `gated` one, instead, the answered
/// gate whose run waits for a slot), and a `ready` or answered `merging` one the merge that
/// holds it ([`start_held_by_merge`], [`held_merge`]). An item whose check is due or in flight stays
/// `pending` until it passes ([`super::check`], #3872).
pub fn refresh(
    conn: &Connection,
    config: &Config,
    lookup: &dyn MergeLookup,
) -> Result<Vec<StatusEntry>> {
    let stores = Stores::on(conn)?;
    let tickets = TicketItems::new(conn, &stores);
    let live = |ticket_id: &str| tickets.get(ticket_id);
    let mut rows = stores.rows(conn)?;
    let mut blockers = Vec::with_capacity(rows.len());
    for Row { view: item, .. } in &mut rows {
        let mut waiting_on = Vec::new();
        if is_held(item) {
            waiting_on = evaluate_with(conn, config, item, lookup, &live)?.waiting_on;
        } else if matches!(item.state, QueueState::Pending | QueueState::Ready)
            && item.after.is_none()
        {
            let readiness = evaluate_with(conn, config, item, lookup, &live)?;
            // An item isn't ready before its check passes (#3872).
            let want = if readiness.ready && !super::check::awaits_check(item) {
                QueueState::Ready
            } else {
                QueueState::Pending
            };
            if want != item.state {
                note_unblocked(&stores, &item.id, readiness.ready)?;
                item.state = want;
            }
            waiting_on = readiness.waiting_on;
        }
        blockers.push(waiting_on);
    }
    Ok(status_entries(
        conn,
        config,
        rows,
        blockers,
        &mut StepLimits::default(),
    ))
}

/// Store whether what blocks the item's ticket is done, for the readers that may not ask GitHub.
pub(super) fn note_unblocked(stores: &Stores<'_>, item_id: &str, unblocked: bool) -> Result<()> {
    stores.update(item_id, Utc::now(), |item| {
        item.payload.unblocked = unblocked;
        Ok(())
    })
}

/// The unfinished items in queue order, as [`refresh`] returns them but from the database alone:
/// it never asks GitHub and writes nothing.
///
/// A stored `ready` is trusted, because whoever stored it had GitHub's answer. A `pending` item
/// is evaluated with what the database knows: a blocker is done when its own queue item is
/// `merged` or `closed`, or it is a closed ticket of another tracker. With no blocker left the entry says
/// `ready`, like `refresh`, but the stored state stays. A blocker that only GitHub knows is done
/// (a closing PR, or its own PR from its queue item or worktree branch, merged into the base) is
/// still listed, as `not_merged`. (A GitHub ticket that is `closed` in the database is too:
/// whether it was closed as completed isn't stored.) An item the ready check held as not ready
/// gets its `waiting_on` the same way, and stays parked (#3979).
pub fn snapshot(conn: &Connection, config: &Config) -> Result<Vec<StatusEntry>> {
    snapshot_with_limits(conn, config, &mut StepLimits::default())
}

/// [`snapshot`] for a caller that polls: it keeps `limits` between calls, so that the history of
/// a long-running step isn't read every time.
pub fn snapshot_with_limits(
    conn: &Connection,
    config: &Config,
    limits: &mut StepLimits,
) -> Result<Vec<StatusEntry>> {
    let stores = Stores::on(conn)?;
    let tickets = TicketItems::new(conn, &stores);
    let live = |ticket_id: &str| tickets.get(ticket_id);
    let mut rows = stores.open_rows(conn)?;
    let mut blockers = Vec::with_capacity(rows.len());
    for Row { view: item, .. } in &mut rows {
        let mut waiting_on = Vec::new();
        if is_held(item) {
            waiting_on = evaluate_with(conn, config, item, &StoredLookup, &live)?.waiting_on;
        } else if item.state == QueueState::Pending && item.after.is_none() {
            let readiness = evaluate_with(conn, config, item, &StoredLookup, &live)?;
            if readiness.ready && !super::check::awaits_check(item) {
                item.state = QueueState::Ready;
            }
            waiting_on = readiness.waiting_on;
        }
        blockers.push(waiting_on);
    }
    Ok(status_entries(conn, config, rows, blockers, limits))
}

/// Join the items of `rows`, whose states are settled, with their `blockers` (one list per item) and the
/// gate, merge or slot each waits for, what a retry of a failed one can do, the request a
/// person has to answer, and the one wait that follows from all of it (#3929). The runner is
/// read once; a failed lookup is logged, and the waits that depend on it are left out.
fn status_entries(
    conn: &Connection,
    config: &Config,
    rows: Vec<Row>,
    blockers: Vec<Vec<WaitingOn>>,
    limits: &mut StepLimits,
) -> Vec<StatusEntry> {
    let now = Utc::now();
    let (items, next_phases): (Vec<QueueItem>, Vec<Option<PhaseName>>) = rows
        .into_iter()
        .map(|row| {
            let next_phase = row.item.next_phase().cloned();
            (row.view, next_phase)
        })
        .unzip();
    let pools = Stores::on(conn)
        .and_then(|stores| stores.pool_views(now))
        .unwrap_or_else(|e| {
            tracing::warn!("queue pool lookup failed: {e}");
            Vec::new()
        });
    let mut external = external_steps(conn, &items, &pools);
    let (runner, start_holds) =
        match runner_and_start_holds(conn, now, &crate::process_utils::pid_is_alive) {
            Ok((runner, start_holds)) => (Some(runner), start_holds),
            Err(e) => {
                tracing::warn!("queue runner lookup failed: {e}");
                (None, Vec::new())
            }
        };
    let at_gate: HashSet<&str> = items
        .iter()
        .filter(|item| {
            merge_at_gate(conn, item).unwrap_or_else(|e| {
                tracing::warn!("{e}");
                false
            })
        })
        .map(|item| item.id.as_str())
        .collect();
    let merges: Vec<Option<WaitingForMerge>> = items
        .iter()
        .map(|item| match item.state {
            QueueState::Merging => held_merge(conn, &items, &pools, item)
                .unwrap_or_else(|e| {
                    tracing::warn!("merge wait lookup failed for {}: {e}", item.label());
                    None
                })
                .map(|(step, ahead)| WaitingForMerge {
                    answered_step: Some(step),
                    ..WaitingForMerge::from(ahead)
                }),
            QueueState::Ready => {
                start_held_by_merge(config, &items, item, |id| at_gate.contains(id))
                    .map(WaitingForMerge::from)
            }
            _ => None,
        })
        .collect();
    let run_limits: Vec<Option<ResourceWait>> = items
        .iter()
        .map(|item| own_run_usage_limit(conn, item))
        .collect();
    let mut delays = StepDelays::new(&config.queue, limits);
    let awake = crate::process_utils::awake_for();
    let mut entries: Vec<StatusEntry> = items
        .into_iter()
        .zip(blockers)
        .zip(merges)
        .zip(next_phases)
        .map(|(((item, waiting_on), waiting_for_merge), next_phase)| {
            let ItemFacts {
                waiting_gate,
                waiting_for_slot,
                retry,
                person_request,
                run_status,
            } = item_facts(conn, &item, GateLookup::Lenient, now).unwrap_or_else(|e| {
                // Lenient lookups log their errors and don't return them; kept for safety.
                tracing::warn!("queue item {} lookup failed: {e}", item.label());
                ItemFacts::default()
            });
            let delayed_step = delayed_steps(conn, &item, &mut delays, now, awake)
                .into_iter()
                .next();
            // A run that died keeps its place until the lease ends: its item's own state counts.
            let under_way = matches!(
                item.state,
                QueueState::Running | QueueState::Preparing | QueueState::Merging
            );
            let waiting_external = external.remove(&item.id).filter(|_| under_way);
            StatusEntry {
                waiting_for_slot,
                waiting_after: waiting_after(conn, &item),
                waiting_gate,
                retry,
                person_request,
                item,
                waiting_on,
                waiting_for_merge,
                wait: None,
                run_status,
                delayed_step,
                waiting_external,
                next_phase,
            }
        })
        .collect();
    let waits = item_waits(&entries, runner.as_ref(), &start_holds, &run_limits, now);
    for (entry, wait) in entries.iter_mut().zip(waits) {
        entry.wait = wait;
    }
    entries
}

#[cfg(test)]
mod waiting_on_reason_tests {
    use super::*;

    fn waiting(reason: &str) -> WaitingOn {
        WaitingOn {
            ticket_id: "t".into(),
            repo_slug: "r".into(),
            source_id: "1".into(),
            title: "T".into(),
            base_branch: "main".into(),
            reason: reason.into(),
            origin: ORIGIN_DECLARED.into(),
        }
    }

    #[test]
    fn reason_helpers_follow_the_constants() {
        let merged = waiting(REASON_NOT_MERGED);
        assert!(merged.is_not_merged());
        assert_eq!(merged.lookup_failed_message(), None);

        let failed = waiting(&format!("{REASON_LOOKUP_FAILED_PREFIX}boom"));
        assert!(!failed.is_not_merged());
        assert_eq!(failed.lookup_failed_message(), Some("boom"));
    }
}
