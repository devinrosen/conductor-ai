//! The readiness rule, shared by `conductor queue status` and the runner.
//!
//! An item is ready when every ticket that blocks it (a `blocks` edge, from any repo) is
//! done: the blocker's own queue item is `merged` (or `closed` as already fixed, #3891), or a PR
//! that closes it merged into the blocker's base branch, or the blocker's own PR (from its queue
//! item or worktree branch) merged into the base, for any tracker (#3880), or the blocker is
//! closed (as completed, for GitHub). Anything else, including a failed GitHub lookup, keeps the
//! item waiting.
//!
//! A blocker that the ticket sync couldn't resolve to a synced ticket (#4324) holds the item too,
//! unless it is closed as completed or a person started the ticket without it (`queue approve`):
//! see [`evaluate_unresolved`]. A reference that is probably a typo only gives a warning.
//!
//! An item that waits for another to merge after `queue retry --after` (#3877) stays `pending`
//! and isn't evaluated: the runner retries it once that item is done.
//!
//! [`refresh`] applies the rule to every item and stores the result. [`snapshot`] only reads the
//! database, for a caller that asks too often to wait for GitHub (#3817). It leaves out the
//! blockers that GitHub said were done when last asked, which the runner stores at every poll and
//! `refresh` stores too (`done_blockers`, #4399).

use std::cell::RefCell;
use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rusqlite::{named_params, Connection, OptionalExtension};

use super::ops::{read_evaluated, read_queue_at, ItemFilter, QueueRead};
use super::person::{person_request_with_script_wait, NeedsPerson};
use super::pool_wait::{item_slot_wait_with, KnownFacts, WaitingForSlot};
use super::retry::{retry_plans, RetryPlan};
use super::store::{Row, Stores, TicketItems};
use super::watch::KnownGateReasons;
use super::{
    live_item_for_ticket, park_kind_at, worktree_branch, LiveItem, ParkKind, QueueItem, QueueState,
    QueueStatusAfter,
};
use crate::config::Config;
use crate::db::query_collect;
use crate::error::{ConductorError, Result};
use crate::github_deps::{IssueKey, IssueState};
use crate::repo::{Repo, RepoManager};
use crate::tickets::{
    find_repo_by_remote, unresolved_blockers, BlockerRef, UnresolvedBlocker, UnresolvedCause,
};
use crate::waits::gate_kind::classify_with_preceding;
use crate::waits::{
    run_usage_limit, GateWait, PersonRequest, PersonRequestKind, ResourceWait, Wait,
};
use crate::workflow::step_delay::{
    running_steps_in_trees, RunningStep, StepDelay, StepDelays, StepLimits,
};
use crate::workflow::stuck_signs::StuckSignSeen;
use crate::workflow::{
    waiting_gates_in_tree, waiting_gates_in_trees, GateType, WaitGateSummary, WorkflowRun,
    WorkflowRunStatus,
};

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

    /// The state of an issue in any repo, registered or not (#4324). An unreadable one is an error.
    /// `None` when GitHub isn't asked: the state stored by the last sync counts.
    fn issue_state(&self, _issue: &IssueKey) -> Result<Option<IssueState>> {
        Ok(None)
    }

    /// Ask GitHub for the state of all `issues` at once, so that the [`Self::issue_state`] calls
    /// of this tick find them. A lookup that doesn't ask GitHub ignores it.
    fn prefetch_issue_states(&self, _issues: &[IssueKey]) {}

    /// The labels, author and text of issue `ticket_source_id` of `repo` as GitHub has them now
    /// (#4600), for a person's `queue approve` of a ticket held before it starts. `None` when
    /// GitHub isn't asked.
    fn issue_start_facts(
        &self,
        _repo: &Repo,
        _ticket_source_id: &str,
    ) -> Result<Option<crate::github::IssueStartFacts>> {
        Ok(None)
    }

    /// Drop any remembered answers, so the next question asks GitHub again. The runner calls
    /// it once per tick: a merge made outside the queue must show up (#3880).
    fn forget(&self) {}

    /// Whether the blockers that GitHub said were done when last asked
    /// ([`QueueItem::done_blockers`]) count as done without asking (#4399). Only a lookup that
    /// asks GitHub nothing says so; one that asks refreshes them instead.
    fn uses_stored_answers(&self) -> bool {
        false
    }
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
    /// The state of each issue asked about, or the message of the failed lookup.
    issues: RefCell<HashMap<IssueKey, std::result::Result<IssueState, String>>>,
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
            issues: RefCell::default(),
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

    fn prefetch_issue_states(&self, issues: &[IssueKey]) {
        let missing: Vec<IssueKey> = {
            let known = self.issues.borrow();
            issues
                .iter()
                .filter(|key| !known.contains_key(*key))
                .cloned()
                .collect()
        };
        if missing.is_empty() {
            return;
        }
        self.issues
            .borrow_mut()
            .extend(crate::github_deps::issue_states(&missing));
    }

    fn forget(&self) {
        self.merged.borrow_mut().clear();
        self.closed.borrow_mut().clear();
        self.issues.borrow_mut().clear();
    }

    fn issue_state(&self, issue: &IssueKey) -> Result<Option<IssueState>> {
        let known = self.issues.borrow().get(issue).cloned();
        let answer = known.unwrap_or_else(|| {
            let asked = crate::github_deps::issue_state(&issue.owner, &issue.name, issue.number);
            let answer = asked.map_err(ConductorError::into_lookup_message);
            self.issues
                .borrow_mut()
                .insert(issue.clone(), answer.clone());
            answer
        });
        answer.map(Some).map_err(ConductorError::TicketSync)
    }

    fn issue_start_facts(
        &self,
        repo: &Repo,
        ticket_source_id: &str,
    ) -> Result<Option<crate::github::IssueStartFacts>> {
        // Asked once per approval: no cache, so the text is the one GitHub has now.
        crate::queue::start_hold::github_start_facts(repo, ticket_source_id).map(Some)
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
/// through its own merged queue item, or when GitHub said it was done when last asked
/// ([`QueueItem::done_blockers`], #4399).
pub(super) struct StoredLookup;

impl MergeLookup for StoredLookup {
    fn uses_stored_answers(&self) -> bool {
        true
    }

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
    /// `None` for a blocker that isn't a synced ticket (#4324).
    pub ticket_id: Option<String>,
    /// The repo's slug, or `owner/name` (empty when unknown) for one that isn't a synced ticket.
    pub repo_slug: String,
    pub source_id: String,
    pub title: String,
    /// The branch a PR for the blocker has to merge into. Empty when its repo isn't registered.
    pub base_branch: String,
    /// `not_merged`, or `lookup_failed: <message>` when GitHub couldn't be asked. For a blocker
    /// that isn't a synced ticket, its state and why it isn't one, in words.
    pub reason: String,
    /// Where the dependency edge came from: `declared`, `github_relation` or `github_body`.
    pub origin: String,
}

impl WaitingOn {
    /// `repo#n`. For a blocker that isn't a synced ticket, the reference it is stored under
    /// ([`BlockerRef`]).
    pub fn label(&self) -> String {
        if self.repo_slug.is_empty() {
            self.source_id.clone()
        } else {
            format!("{}#{}", self.repo_slug, self.source_id)
        }
    }

    /// Whether it isn't a synced ticket, so that `queue approve` can start the ticket without it.
    pub fn is_unresolved(&self) -> bool {
        self.ticket_id.is_none()
    }

    /// Whether its reason already names the blocker: a blocker that isn't a synced ticket, whose
    /// state could be read.
    pub fn reason_names_it(&self) -> bool {
        self.is_unresolved() && self.lookup_failed_message().is_none()
    }

    /// The blocker and why it holds the ticket, in one phrase.
    pub fn describe(&self) -> String {
        if self.reason_names_it() {
            // It names the blocker itself.
            self.reason.clone()
        } else {
            format!("{} [{}]", self.label(), self.reason)
        }
    }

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
    /// References that don't hold the item, but are probably a typo (#4324).
    pub warnings: Vec<String>,
    /// Blockers that a person started the ticket without (`queue approve`).
    pub passed_over: Vec<WaitingOn>,
    /// What the lookup answered for each blocker it judged, by the key of
    /// [`QueueItem::done_blockers`] (#4399). Passed-over blockers and warnings aren't in it, nor
    /// those left out as stored done.
    pub(super) answers: Vec<(String, BlockerAnswer)>,
}

/// What a lookup answered about one blocker (#4399).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BlockerAnswer {
    Done,
    NotDone,
    /// It couldn't be asked: what was stored stays.
    Failed,
}

/// The blockers stored as done after `answers` (#4399): one answered done is added, one answered
/// not done is taken out, so a reopened blocker is listed again, and one whose lookup failed keeps
/// what was stored. A key with no answer is no longer a blocker and is dropped. Sorted, so an
/// unchanged set compares equal.
pub(super) fn done_after(stored: &[String], answers: &[(String, BlockerAnswer)]) -> Vec<String> {
    let mut done: Vec<String> = answers
        .iter()
        .filter(|(key, answer)| match answer {
            BlockerAnswer::Done => true,
            BlockerAnswer::NotDone => false,
            BlockerAnswer::Failed => stored.contains(key),
        })
        .map(|(key, _)| key.clone())
        .collect();
    done.sort();
    done.dedup();
    done
}

/// [`done_after`], only when it differs from what is `stored`: the list to write, or `None` when
/// there is nothing to write.
pub(super) fn stored_done_after(
    stored: &[String],
    answers: &[(String, BlockerAnswer)],
) -> Option<Vec<String>> {
    let done = done_after(stored, answers);
    (done != stored).then_some(done)
}

/// Whether GitHub said the blocker `key` of `item` was done when last asked (#4399), for a read
/// that asks nothing of GitHub.
fn is_stored_done(lookup: &dyn MergeLookup, item: &QueueItem, key: &str) -> bool {
    lookup.uses_stored_answers() && item.done_blockers.iter().any(|done| done == key)
}

/// Whether `item` waits to start, so that its blockers are evaluated: one the ready check held as
/// not ready ([`is_held`]), or a `pending` or `ready` one that waits for no other item.
pub(super) fn waits_to_start(item: &QueueItem) -> bool {
    is_held(item)
        || (matches!(item.state, QueueState::Pending | QueueState::Ready) && item.after.is_none())
}

/// The merge an item waits for: a `ready` one before it starts (see [`merge_ahead_where`]), a
/// `merging` one whose gate was answered before it continues (#3855), or an `approved` one before
/// it prepares, when its PR conflicts with that item's (#4587).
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
/// and `ticket-to-pr` merges the newer base before its verify (#4188). An item that continues
/// its run ([`QueueItem::continues_run`]) waits for no merge either (#4792): it has its worktree
/// already, and like an item that never stopped, it gets the new base when its own merge is
/// prepared, and a PR of it that conflicts with one ahead waits before it prepares (#4587).
pub(super) fn start_held_by_merge<'a>(
    config: &Config,
    items: &'a [QueueItem],
    item: &QueueItem,
    at_gate: impl Fn(&str) -> bool,
) -> Option<&'a QueueItem> {
    if config.start_during_merges(&item.repo_slug) || item.continues_run() {
        return None;
    }
    merge_ahead_where(items, item, at_gate)
}

/// A queue item with what it waits on, as `queue status` shows it.
#[derive(Debug, Clone)]
pub struct StatusEntry {
    pub item: QueueItem,
    pub waiting_on: Vec<WaitingOn>,
    /// References in the ticket that hold nothing, but are probably a typo
    /// ([`Readiness::warnings`]).
    pub blocker_warnings: Vec<String>,
    /// The gate where the item's live run waits for a person, if any (#3778). Read from the
    /// run each time, never stored: the item's state stays `gated` or `merging`.
    pub waiting_gate: Option<WaitGateSummary>,
    /// The merge a `ready` item is held by (#3806), the one that a `merging` item whose gate
    /// was answered lets go first (#3855), or the item ahead whose PR conflicts with an
    /// `approved` item's, which the runner noted that it waits for before it prepares (#4587).
    /// Derived each time, never stored: the item's state stays `ready`, `merging` or `approved`.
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
    /// The signs that an agent step of one of the item's runs, or of a run below one, is stuck
    /// (#4090), the first seen first. Read each time; a sign only warns, so the item's state
    /// doesn't change.
    pub stuck_signs: Vec<StuckSignSeen>,
    /// The step at work in the item's own run or one below it, with what a script reports about
    /// itself (#4123). Of several at once, see [`shown_step`]. Read from the run each time, never
    /// stored.
    pub running_step: Option<RunningStep>,
    /// The step of the item's run, or of one below it, that has a place in an external pool: it
    /// waits on something outside, such as GitHub's CI (#4274). Only for an item whose run is
    /// under way. Read from the pools each time, never stored.
    pub waiting_external: Option<String>,
    /// What the item has cost so far (#3998): its ticket, `prepare-merge` and merge runs with
    /// their child runs, the sum `workflow run-stats` reports ([`super::cost::item_cost`]). Only
    /// for an item that is `running`, `gated`, `approved`, `preparing`, `prepared`, `merging` or
    /// `merged`, else `None`. Worked out each time, never stored.
    pub cost_usd: Option<f64>,
    /// What a `pending` item added with `queue add --after-release` waits for (#3819): the release
    /// to ship, with what the runner last found of it, such as `release/0.30.0 to ship: release
    /// PR #12 is open`. `None` once it shipped. Read from the item and the runner's notes.
    pub waiting_for_release: Option<String>,
    /// The conductor to install before the item starts, when its pipeline base needs a newer one
    /// than the runner (#3819): `install conductor 0.31.0, then `conductor queue run``. Read from
    /// the runner's notes.
    pub needs_conductor: Option<String>,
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
        self.needs_person_reason_at(Utc::now())
    }

    /// [`Self::needs_person`] at `now`.
    pub fn needs_person_at(&self, now: DateTime<Utc>) -> bool {
        self.needs_person_reason_at(now).is_some()
    }

    /// [`Self::needs_person_reason`] at `now`.
    pub fn needs_person_reason_at(&self, now: DateTime<Utc>) -> Option<NeedsPerson> {
        self.person_request
            .as_ref()
            .and_then(|request| NeedsPerson::of_request(request, self.waiting_gate.is_some(), now))
    }

    /// The state in the word people read (#3867): a `gated` item whose run only waits for a
    /// place in a pool shows as `ready`; anything else as [`QueueItem::shown_state`]. Only an
    /// item read between a gate's answer and the runner's next poll is so: that poll makes it
    /// `running`, with `waiting_for_slot` still set.
    pub fn shown_state(&self) -> &'static str {
        self.shown_state_at(Utc::now())
    }

    /// [`Self::shown_state`] at `now`.
    pub fn shown_state_at(&self, now: DateTime<Utc>) -> &'static str {
        shown_state_at(
            &self.item,
            self.waiting_gate.is_some(),
            self.waiting_for_slot.is_some(),
            now,
        )
    }
}

/// The rule of [`StatusEntry::shown_state`], for an `item` whose run waits at a gate (`at_gate`)
/// or for a place in a pool (`for_slot`).
pub(super) fn shown_state(item: &QueueItem, at_gate: bool, for_slot: bool) -> &'static str {
    shown_state_at(item, at_gate, for_slot, Utc::now())
}

/// [`shown_state`] at `now`.
fn shown_state_at(
    item: &QueueItem,
    at_gate: bool,
    for_slot: bool,
    now: DateTime<Utc>,
) -> &'static str {
    shown_word(item.state, at_gate, for_slot, park_kind_at(item, now))
}

/// The rule of [`StatusEntry::shown_state`] over plain facts, `kind` being why it is parked.
pub(super) fn shown_word(
    state: QueueState,
    at_gate: bool,
    for_slot: bool,
    kind: Option<ParkKind>,
) -> &'static str {
    if state == QueueState::Gated && !at_gate && for_slot {
        QueueState::Ready.as_str()
    } else {
        super::shown_word(state, kind)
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
    let mut answers = Vec::new();
    for blocker in &blockers {
        let own = live(&blocker.id)?;
        // Merged, or closed as already fixed (#3891): either way it is done.
        if own.as_ref().is_some_and(|own| own.state.is_done()) {
            answers.push((blocker.id.clone(), BlockerAnswer::Done));
            continue;
        }
        // GitHub said it was done when last asked (#4399).
        if is_stored_done(lookup, item, &blocker.id) {
            continue;
        }
        let blocker_repo = repos.get_by_id(&blocker.repo_id)?;
        let base = dependency_base(own.as_ref(), item, blocker, &blocker_repo);
        let own_pr = blocker_pr(conn, blocker, own.as_ref())?;
        let done = if blocker.source_type == "github" {
            github_done(lookup, &blocker_repo, &blocker.source_id, &own_pr, &base)
        } else if blocker.state == "closed" {
            // Jira and upserted tickets: the tracker's own state, when conductor knows it.
            Ok(true)
        } else {
            // Or its own PR merged, which a person may have done outside the queue (#3880).
            own_pr_merged(lookup, &blocker_repo, &own_pr, &base)
        };
        let (answer, reason) = match done {
            Ok(true) => (BlockerAnswer::Done, None),
            Ok(false) => (BlockerAnswer::NotDone, Some(REASON_NOT_MERGED.to_string())),
            Err(e) => (
                BlockerAnswer::Failed,
                Some(format!("{REASON_LOOKUP_FAILED_PREFIX}{e}")),
            ),
        };
        answers.push((blocker.id.clone(), answer));
        let Some(reason) = reason else {
            continue;
        };
        waiting_on.push(WaitingOn {
            ticket_id: Some(blocker.id.clone()),
            repo_slug: blocker_repo.slug.clone(),
            source_id: blocker.source_id.clone(),
            title: blocker.title.clone(),
            base_branch: base,
            reason,
            origin: blocker.origin.clone(),
        });
    }
    let mut readiness = Readiness {
        waiting_on,
        answers,
        ..Readiness::default()
    };
    evaluate_unresolved(conn, config, item, lookup, &mut readiness)?;
    readiness.ready = readiness.waiting_on.is_empty();
    Ok(readiness)
}

/// Add to `out` the blockers of `item`'s ticket that the sync couldn't resolve to a synced ticket
/// (#4324):
///
/// - Closed as completed: nothing.
/// - Open, or closed for another reason: it holds the item. In a registered repo a PR that closes
///   it and merged into the base an ordinary blocker would have counts as done, too.
/// - Its state can't be read: it holds the item, as any failed lookup does. A link that GitHub
///   knows no issue for is one of these.
/// - A reference in the body that is no issue, or a `part k` with no match: a warning.
/// - One that a person started the ticket without: it is in `passed_over`.
///
/// A stored state is asked about again with `lookup`, except a completed one and a reference that
/// is no issue: those change only with a sync. A lookup that asks GitHub nothing counts one that
/// GitHub said was done when last asked as done ([`MergeLookup::uses_stored_answers`], #4399).
pub(super) fn evaluate_unresolved(
    conn: &Connection,
    config: &Config,
    item: &QueueItem,
    lookup: &dyn MergeLookup,
    out: &mut Readiness,
) -> Result<()> {
    for blocker in unresolved_blockers(conn, &item.ticket_id)? {
        let Some(issue) = blocker.issue() else {
            match &blocker.reference {
                BlockerRef::Part(part) => out.warnings.push(part_warning(*part, blocker.cause)),
                _ => {
                    let reason = lookup_failed(blocker.info.error.as_deref());
                    let waiting = unresolved_wait(&blocker, None, String::new(), reason);
                    push_unresolved(out, &blocker, waiting);
                }
            }
            continue;
        };
        let repo = match find_repo_by_remote(conn, &issue.owner, &issue.name)? {
            Some(id) => Some(RepoManager::new(conn, config).get_by_id(&id)?),
            None => None,
        };
        let base = match &repo {
            Some(repo) if repo.id == item.repo_id => item.base_branch.clone(),
            Some(repo) => repo.default_branch.clone(),
            None => String::new(),
        };
        let key = issue.to_string();
        // GitHub said it was done when last asked (#4399). A person's answer stands anyway.
        if !blocker.passed_over && is_stored_done(lookup, item, &key) {
            continue;
        }
        // What the lookup said of it, for the blockers stored as done. A passed-over one isn't
        // judged.
        let mut answer = |given: BlockerAnswer| {
            if !blocker.passed_over {
                out.answers.push((key.clone(), given));
            }
        };
        let stored = blocker.info.state;
        let settled = matches!(stored, IssueState::Completed | IssueState::NotAnIssue);
        // A person's answer stands whatever GitHub says now.
        let asked = if settled || blocker.passed_over {
            Ok(None)
        } else {
            lookup
                .issue_state(issue)
                .map_err(ConductorError::into_lookup_message)
        };
        let state = asked.map(|state| state.unwrap_or(stored));
        let registered = repo.is_some();
        let reason = match state {
            Ok(IssueState::Completed) => {
                answer(BlockerAnswer::Done);
                continue;
            }
            Ok(IssueState::NotAnIssue) if !blocker.is_link() => {
                out.warnings.push(format!(
                    "{issue} in the ticket's text is no such issue, or not readable; it doesn't \
                     hold the ticket"
                ));
                continue;
            }
            Ok(IssueState::NotAnIssue) => {
                answer(BlockerAnswer::NotDone);
                lookup_failed(Some("GitHub finds no such issue, or it isn't readable"))
            }
            Ok(IssueState::Unknown) => {
                answer(BlockerAnswer::Failed);
                lookup_failed(blocker.info.error.as_deref())
            }
            Err(message) => {
                answer(BlockerAnswer::Failed);
                lookup_failed(Some(&message))
            }
            Ok(state @ (IssueState::Open | IssueState::NotPlanned)) => {
                let merged = match &repo {
                    Some(repo) if !blocker.passed_over => {
                        lookup.merged_pr_into(repo, &issue.number.to_string(), &base)
                    }
                    _ => Ok(None),
                };
                match merged {
                    Ok(Some(_)) => {
                        answer(BlockerAnswer::Done);
                        continue;
                    }
                    Ok(None) => {
                        answer(BlockerAnswer::NotDone);
                        open_reason(issue, state, registered)
                    }
                    Err(e) => {
                        answer(BlockerAnswer::Failed);
                        lookup_failed(Some(&e.into_lookup_message()))
                    }
                }
            }
        };
        let waiting = unresolved_wait(&blocker, Some(issue), base, reason);
        push_unresolved(out, &blocker, waiting);
    }
    Ok(())
}

fn push_unresolved(out: &mut Readiness, blocker: &UnresolvedBlocker, waiting: WaitingOn) {
    if blocker.passed_over {
        out.passed_over.push(waiting);
    } else {
        out.waiting_on.push(waiting);
    }
}

/// `blocker` as something the item waits on. Its [`WaitingOn::label`] is its reference.
fn unresolved_wait(
    blocker: &UnresolvedBlocker,
    issue: Option<&IssueKey>,
    base_branch: String,
    reason: String,
) -> WaitingOn {
    let (repo_slug, source_id) = match issue {
        Some(key) => (
            format!("{}/{}", key.owner, key.name),
            key.number.to_string(),
        ),
        None => (String::new(), blocker.reference.to_string()),
    };
    WaitingOn {
        ticket_id: None,
        repo_slug,
        source_id,
        title: blocker.info.title.clone().unwrap_or_default(),
        base_branch,
        reason,
        origin: blocker.origin.clone(),
    }
}

fn lookup_failed(message: Option<&str>) -> String {
    let message = message.unwrap_or("its state couldn't be read");
    format!("{REASON_LOOKUP_FAILED_PREFIX}{message}")
}

/// Why an issue that isn't a synced ticket holds an item: `o/r#1 is open; that repo isn't
/// registered`.
fn open_reason(issue: &IssueKey, state: IssueState, registered: bool) -> String {
    let state = if state == IssueState::Open {
        "is open"
    } else {
        "was closed as not planned"
    };
    let why = if registered {
        "it was never synced"
    } else {
        "that repo isn't registered"
    };
    format!("{issue} {state}; {why}")
}

/// The warning for a `part k` that names no synced ticket.
fn part_warning(part: u32, cause: UnresolvedCause) -> String {
    let why = match cause {
        UnresolvedCause::NoPartHeader => "the ticket has no `Part k/M of #U` header",
        UnresolvedCause::RepoNotRegistered => "its umbrella's repo isn't registered",
        _ => {
            "no synced ticket is that part of the umbrella (one closed before conductor synced it \
             looks the same)"
        }
    };
    format!("part {part} in the ticket's text isn't known: {why}; it doesn't hold the ticket")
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

/// The oldest gate in the run of a `gated` or `merging` item that waits for a person
/// ([`waiting_person_gates`]).
pub(super) fn try_waiting_gate(
    conn: &Connection,
    item: &QueueItem,
) -> Result<Option<WaitGateSummary>> {
    Ok(waiting_person_gates(conn, item)?.into_iter().next())
}

/// Every gate in the run of a `gated` or `merging` item that waits for a person, oldest first.
/// Gates conductor decides itself (`pr_checks`, `quality_gate`) don't count.
pub(super) fn waiting_person_gates(
    conn: &Connection,
    item: &QueueItem,
) -> Result<Vec<WaitGateSummary>> {
    let Some(run_id) = gate_tree_run(item) else {
        return Ok(Vec::new());
    };
    let mut gates = waiting_gates_in_tree(conn, run_id).map_err(|e| {
        ConductorError::Workflow(format!(
            "waiting gate lookup failed for queue item {} (run {run_id}): {e}",
            item.label()
        ))
    })?;
    gates.retain(asks_a_person);
    Ok(gates)
}

/// The run whose tree a `gated`, `merging` or `preparing` item's gate waits in; `None` for an
/// item in any other state.
fn gate_tree_run(item: &QueueItem) -> Option<&str> {
    match item.state {
        QueueState::Merging | QueueState::Gated | QueueState::Preparing => item.own_run_id(),
        _ => None,
    }
}

/// Whether the waiting gate `g` is one a person answers: conductor decides `pr_checks` and
/// `quality_gate` itself.
fn asks_a_person(g: &WaitGateSummary) -> bool {
    !matches!(
        GateType::from(g.gate_type.as_str()),
        GateType::PrChecks | GateType::QualityGate
    )
}

/// [`try_waiting_gate`] for `queue status`, which a failed lookup must not fail: it is logged
/// and gives `None`.
#[cfg(any(test, feature = "test-helpers"))]
fn waiting_gate(conn: &Connection, item: &QueueItem) -> Option<WaitGateSummary> {
    try_waiting_gate(conn, item).unwrap_or_else(|e| {
        tracing::warn!("{e}");
        None
    })
}

/// The place that the run of `item` waits for ([`item_slot_wait`]). A failed lookup is logged and
/// gives `None`, like [`waiting_gate`].
#[cfg(any(test, feature = "test-helpers"))]
fn waiting_for_slot(conn: &Connection, item: &QueueItem) -> Option<WaitingForSlot> {
    super::pool_wait::item_slot_wait(conn, item).unwrap_or_else(|e| {
        tracing::warn!("slot wait lookup failed for {}: {e}", item.label());
        None
    })
}

/// The kind of the open person gate `gate`. A failed lookup is logged and, like a gate the
/// mapping says a resource decides (`pr_approval`, the only one that reaches here), gives a plain
/// [`PersonRequestKind::Gate`], so whether the item needs a person doesn't change.
#[cfg(any(test, feature = "test-helpers"))]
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
    match crate::waits::classify_waiting_gate(conn, &step, &gate.workflow_name) {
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
#[cfg(any(test, feature = "test-helpers"))]
pub(super) fn entry_person_request(
    conn: &Connection,
    item: &QueueItem,
    waiting_gate: Option<&WaitGateSummary>,
    retry: Option<&RetryPlan>,
    now: DateTime<Utc>,
) -> Option<PersonRequest> {
    let kind = waiting_gate.map(|g| gate_kind(conn, g));
    let script_wait = script_wait_of_item(conn, item);
    person_request_with_script_wait(item, waiting_gate, kind, retry, script_wait.as_ref(), now)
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
    /// What the person request's gate asks, by the gate's step ID, when the lookup of the gate
    /// read it with it (#4494).
    pub(super) gate_reasons: Option<(String, crate::waits::gate_kind::GateAsk)>,
    pub(super) run_status: Option<WorkflowRunStatus>,
    /// The oldest script step of the item's run that waits for a person (#4616), when the person
    /// request is of it.
    pub(super) script_wait: Option<crate::workflow::PersonScriptWait>,
}

/// The [`ItemFacts`] of `item` at `now`, worked out the same way for `queue status` and
/// `queue wait` (#3924); `policy` says what a failed gate lookup does. [`items_facts`] of the one
/// item.
pub(super) fn item_facts(
    conn: &Connection,
    item: &QueueItem,
    policy: GateLookup,
    now: DateTime<Utc>,
) -> Result<ItemFacts> {
    Ok(
        items_facts(conn, &[item], policy, GateLookup::Lenient, now)?
            .0
            .remove(&item.id)
            .unwrap_or_default(),
    )
}

/// [`item_facts`] as it was read before #4562, one query for each fact of the item. Kept so that
/// tests can show the batched reading gives the same answers.
#[cfg(any(test, feature = "test-helpers"))]
pub(super) fn item_facts_one_by_one(
    conn: &Connection,
    item: &QueueItem,
    policy: GateLookup,
    now: DateTime<Utc>,
) -> Result<ItemFacts> {
    let waiting_gate = match policy {
        GateLookup::Strict => try_waiting_gate(conn, item)?,
        GateLookup::Lenient => waiting_gate(conn, item),
    };
    let retry = super::retry::retry_plan_or_none(conn, item);
    let person_request =
        entry_person_request(conn, item, waiting_gate.as_ref(), retry.as_ref(), now);
    let script_wait =
        script_wait_of_request(person_request.as_ref(), script_wait_of_item(conn, item));
    Ok(ItemFacts {
        waiting_gate,
        waiting_for_slot: waiting_for_slot(conn, item),
        retry,
        person_request,
        gate_reasons: None,
        run_status: own_run_status(conn, item),
        script_wait,
    })
}

/// The runs that queue items are on ([`own_run_id`]), each with its place, read once for many
/// items (#4562): what their slot wait, run status and pause are worked out from.
#[derive(Debug, Default)]
pub(super) struct ItemRuns {
    rows: HashMap<String, crate::workflow::AncestorRow>,
    /// The last answers of the runs' pool waits, when [`items_facts`] read them; `None` until
    /// then, or when that read failed.
    answers: Option<super::pool_wait::LastAnswers>,
}

impl ItemRuns {
    /// The own runs of `items`, in a fixed number of queries however many items there are.
    pub(super) fn read(conn: &Connection, items: &[&QueueItem]) -> Result<Self> {
        let seeds: Vec<String> =
            crate::db::unique_ids(items.iter().filter_map(|item| own_run_id(item)))
                .into_iter()
                .map(String::from)
                .collect();
        let mut ancestry = crate::workflow::RunAncestry::read(conn, &seeds)?;
        // Only the items' own runs are asked about, not their ancestors.
        let rows = seeds
            .iter()
            .filter_map(|id| ancestry.rows.remove_entry(id))
            .collect();
        Ok(Self {
            rows,
            answers: None,
        })
    }

    /// [`Self::read`] for a status or a wait, which a failed read must not fail: it is logged
    /// and gives no runs, so no item has a slot wait or a run status, as when each lookup fails.
    pub(super) fn read_or_none(conn: &Connection, items: &[&QueueItem]) -> Self {
        Self::read(conn, items).unwrap_or_else(|e| {
            tracing::warn!("run lookup failed for the queue's items: {e}");
            Self::default()
        })
    }

    /// Whether the run `item` is on is paused (#3911): `waiting` on a pause of its tree, as
    /// [`super::wait::item_run_is_paused`] reads it.
    pub(super) fn is_paused(&self, item: &QueueItem) -> bool {
        own_run_id(item)
            .and_then(|run_id| self.rows.get(run_id))
            .is_some_and(|row| super::run_wait::paused_wait(&row.run).is_some())
    }

    /// The status of the run `item` is on, as [`own_run_status`] reads it.
    fn status(&self, item: &QueueItem) -> Option<WorkflowRunStatus> {
        own_run_id(item)
            .and_then(|run_id| self.rows.get(run_id))
            .map(|row| row.run.status.clone())
    }

    /// The row of the run `run_id`, when it is the own run of one of the items read.
    pub(super) fn row(&self, run_id: &str) -> Option<&crate::workflow::AncestorRow> {
        self.rows.get(run_id)
    }

    /// The runs read and the last answers of their waits, as the rules of a wait read them.
    pub(super) fn known(&self) -> KnownFacts<'_> {
        KnownFacts {
            rows: &self.rows,
            answers: self.answers.as_ref(),
        }
    }

    /// [`own_run_usage_limit`] of `item`, from its run read here. `None` too when its run wasn't.
    pub(super) fn usage_limit(&self, item: &QueueItem) -> Option<ResourceWait> {
        if !shows_usage_limit(item) {
            return None;
        }
        let run_id = own_run_id(item)?;
        self.rows
            .get(run_id)
            .and_then(|row| run_usage_limit(&row.run))
    }
}

/// The [`ItemFacts`] of each of `items` at `now`, as [`item_facts`] gives them, but in a fixed
/// number of queries however many items there are (#4562): item ID → facts, with the items' own
/// runs ([`ItemRuns`]) they were worked out from. With [`GateLookup::Strict`] as `policy` a
/// failed gate lookup fails them all; with it as `run_policy` a failed read of the runs does.
/// Otherwise a failed lookup is logged and leaves that fact out of every item.
pub(super) fn items_facts(
    conn: &Connection,
    items: &[&QueueItem],
    policy: GateLookup,
    run_policy: GateLookup,
    now: DateTime<Utc>,
) -> Result<(HashMap<String, ItemFacts>, ItemRuns)> {
    let runs = match run_policy {
        GateLookup::Strict => ItemRuns::read(conn, items)?,
        GateLookup::Lenient => ItemRuns::read_or_none(conn, items),
    };
    let mut facts = request_facts_with(conn, items, policy, now, None)?;
    let waits: Vec<super::pool_wait::PoolWait> = runs
        .rows
        .values()
        .filter_map(|row| super::pool_wait::pool_wait_of(&row.run))
        .collect();
    let mut runs = runs;
    runs.answers = super::pool_wait::last_answers(conn, &waits.iter().collect::<Vec<_>>())
        .map_err(|e| tracing::warn!("last answer lookup failed for the queue's items: {e}"))
        .ok();
    let mut known = runs.known();
    for item in items {
        let waiting_for_slot = item_slot_wait_with(&mut known, item).unwrap_or_else(|e| {
            tracing::warn!("slot wait lookup failed for {}: {e}", item.label());
            None
        });
        let entry = facts.entry(item.id.clone()).or_default();
        entry.waiting_for_slot = waiting_for_slot;
        entry.run_status = runs.status(item);
    }
    Ok((facts, runs))
}

/// The open gate, the retry plan and the person request of each of `items` at `now`, as
/// [`item_facts`] gives them with [`GateLookup::Lenient`], but in a fixed number of queries
/// however many items there are: item ID → facts. The slot and the run status, which only a
/// resource wait reads, are left out. A failed lookup is logged and leaves that fact out of
/// every item, as a failed lookup of one item does.
pub(super) fn request_facts(
    conn: &Connection,
    items: &[&QueueItem],
    now: DateTime<Utc>,
    known_runs: Option<&HashMap<String, crate::workflow::ConductorWorkflowRun>>,
) -> HashMap<String, ItemFacts> {
    // A lenient lookup logs its errors and returns none.
    request_facts_with(conn, items, GateLookup::Lenient, now, known_runs).unwrap_or_default()
}

/// [`request_facts`], with `policy` saying what a failed gate lookup does.
fn request_facts_with(
    conn: &Connection,
    items: &[&QueueItem],
    policy: GateLookup,
    now: DateTime<Utc>,
    known_runs: Option<&HashMap<String, crate::workflow::ConductorWorkflowRun>>,
) -> Result<HashMap<String, ItemFacts>> {
    let runs: Vec<&str> = items
        .iter()
        .filter_map(|item| gate_tree_run(item))
        .collect();
    let trees = match waiting_gates_in_trees(conn, &runs) {
        Ok(trees) => trees,
        Err(e) if policy == GateLookup::Strict => {
            let named: Vec<String> = items
                .iter()
                .filter_map(|item| {
                    gate_tree_run(item).map(|run| format!("{} (run {run})", item.label()))
                })
                .collect();
            return Err(ConductorError::Workflow(format!(
                "waiting gate lookup failed for queue items {}: {e}",
                named.join(", ")
            )));
        }
        Err(e) => {
            tracing::warn!("waiting gate lookup failed for the queue's items: {e}");
            HashMap::new()
        }
    };
    let mut plans = retry_plans(conn, items, known_runs).unwrap_or_else(|e| {
        tracing::warn!("retry lookup failed for the queue's items: {e}");
        HashMap::new()
    });
    let script_waits = items_script_waits(conn, items);
    Ok(items
        .iter()
        .map(|item| {
            let gate = gate_tree_run(item)
                .and_then(|run| trees.get(run))
                .and_then(|gates| gates.iter().find(|g| asks_a_person(&g.summary)));
            let kind = gate.map(|g| {
                match classify_with_preceding(&g.step, &g.summary.workflow_name, &g.preceding) {
                    GateWait::Person(kind) => kind,
                    GateWait::Resource(_) => PersonRequestKind::Gate,
                }
            });
            let waiting_gate = gate.map(|g| g.summary.clone());
            let retry = plans.remove(&item.id).flatten();
            let script_wait = oldest_script_wait(&script_waits, item);
            let person_request = person_request_with_script_wait(
                item,
                waiting_gate.as_ref(),
                kind,
                retry.as_ref(),
                script_wait.as_ref(),
                now,
            );
            // What an agent answering the gate has to give, read here with the gate, so the
            // handling of the request needn't read it again (#4494).
            let gate_reasons = match (gate, person_request.as_ref().and_then(|r| r.gate.as_ref())) {
                (Some(g), Some(_)) => Some((
                    g.step.id.clone(),
                    crate::waits::gate_kind::ask_with_preceding(
                        &g.step,
                        &g.summary.workflow_name,
                        &g.preceding,
                    ),
                )),
                _ => None,
            };
            let script_wait = script_wait_of_request(person_request.as_ref(), script_wait);
            let facts = ItemFacts {
                waiting_gate,
                retry,
                person_request,
                gate_reasons,
                script_wait,
                ..ItemFacts::default()
            };
            (item.id.clone(), facts)
        })
        .collect())
}

/// The script steps that wait for a person (#4616) in the trees of the own runs of `items`
/// ([`own_run_id`]), by run, the oldest first, in one query however many there are. A failed
/// lookup is logged and gives none.
fn items_script_waits(
    conn: &Connection,
    items: &[&QueueItem],
) -> HashMap<String, Vec<crate::workflow::PersonScriptWait>> {
    let roots: Vec<&str> = items.iter().filter_map(|item| own_run_id(item)).collect();
    crate::workflow::script_wait::person_script_waits_in_trees(conn, &roots).unwrap_or_else(|e| {
        tracing::warn!("lookup of the script waits failed for the queue's items: {e}");
        HashMap::new()
    })
}

/// The oldest of `item`'s script waits in `waits`, by run, as [`items_script_waits`] reads them.
fn oldest_script_wait(
    waits: &HashMap<String, Vec<crate::workflow::PersonScriptWait>>,
    item: &QueueItem,
) -> Option<crate::workflow::PersonScriptWait> {
    waits.get(own_run_id(item)?)?.first().cloned()
}

/// The oldest script wait of the one `item`, looked up alone.
fn script_wait_of_item(
    conn: &Connection,
    item: &QueueItem,
) -> Option<crate::workflow::PersonScriptWait> {
    oldest_script_wait(&items_script_waits(conn, &[item]), item)
}

/// `wait`, when `request` is of it.
fn script_wait_of_request(
    request: Option<&PersonRequest>,
    wait: Option<crate::workflow::PersonScriptWait>,
) -> Option<crate::workflow::PersonScriptWait> {
    wait.filter(|_| request.is_some_and(|r| r.kind == PersonRequestKind::ScriptWait))
}

/// The request a person has to answer for each of the open items `rows` at `now`, in queue
/// order: what [`snapshot_at`] gives as each entry's person `wait`, in a fixed number of queries
/// however many items there are. An item whose run is paused (#3911) asks nobody, by runkon's
/// own rule ([`runkon_queue::wait_for`]); one whose runs can't be read is shown as not paused,
/// as runkon shows it.
///
/// The reasons of the requests' gates are given too, as far as the lookup read them with the gates.
pub(crate) fn open_requests(
    conn: &Connection,
    rows: &[Row],
    now: DateTime<Utc>,
) -> (Vec<(String, PersonRequest)>, KnownGateReasons) {
    let (paused, runs) = paused_items(conn, rows, now);
    let items: Vec<&QueueItem> = rows.iter().map(|row| &row.view).collect();
    let mut facts = request_facts(conn, &items, now, runs.as_ref());
    let mut reasons = KnownGateReasons::new();
    let requests = rows
        .iter()
        .filter(|row| !paused.contains(row.view.id.as_str()))
        .filter_map(|row| {
            let facts = facts.remove(&row.view.id)?;
            reasons.extend(facts.gate_reasons);
            Some((row.view.id.clone(), facts.person_request?))
        })
        .collect();
    (requests, reasons)
}

/// The items of `rows` whose run of their current phase is paused at `now`, as runkon's list
/// works it out: one read of their runs. It also gives the runs it read, which are the runs of
/// the items' phases and their own, for what reads those next (#4494); `None` when they can't
/// be read.
fn paused_items<'r>(
    conn: &Connection,
    rows: &'r [Row],
    now: DateTime<Utc>,
) -> (
    std::collections::HashSet<&'r str>,
    Option<HashMap<String, crate::workflow::ConductorWorkflowRun>>,
) {
    let phase_run = |row: &'r Row| match &row.item.phase {
        runkon_queue::PhaseState::InPhase {
            run_id: Some(run_id),
            ..
        } => Some(run_id.as_str()),
        _ => None,
    };
    let run_ids = crate::db::unique_ids(
        rows.iter()
            .flat_map(|row| [phase_run(row), row.view.workflow_run_id.as_deref()])
            .flatten(),
    );
    if run_ids.is_empty() {
        return (Default::default(), None);
    }
    let runs = match crate::workflow::get_workflow_runs_unenriched(conn, &run_ids) {
        Ok(runs) => runs,
        Err(e) => {
            tracing::warn!("could not read the runs to see whether any is paused: {e}");
            return (Default::default(), None);
        }
    };
    let paused = rows
        .iter()
        .filter(|row| {
            let run_paused = phase_run(row)
                .and_then(|run_id| runs.get(run_id))
                .filter(|run| run.status == WorkflowRunStatus::Waiting)
                .and_then(|run| run.waiting_on.as_ref())
                .and_then(runkon_queue::RunPause::of);
            let facts = runkon_queue::WaitFacts {
                run_paused,
                ..Default::default()
            };
            matches!(
                runkon_queue::wait_for(&row.item, &facts, now),
                Some(runkon_queue::Wait::RunPaused(_))
            )
        })
        .map(|row| row.view.id.as_str())
        .collect();
    (paused, Some(runs))
}

/// The run a `running`, `merging`, `preparing` or `gated` item is on: its merge run while
/// `merging`, its `prepare-merge` run while `preparing` or gated during prepare, else its ticket
/// run. The same run the runner watches. `None` for any other state.
pub(super) fn own_run_id(item: &QueueItem) -> Option<&str> {
    item.own_run_id()
}

/// The steps past their limit in [`own_run_id`]'s run and the runs below it, the worst first
/// (#4003). A failed lookup is logged and gives none: it never fails `queue status` or
/// `queue wait`. [`items_delayed_steps`] of the one item.
pub(super) fn delayed_steps(
    conn: &Connection,
    item: &QueueItem,
    delays: &mut StepDelays<'_>,
    now: DateTime<Utc>,
    awake: Option<std::time::Duration>,
) -> Vec<StepDelay> {
    let steps = own_running_steps(conn, &[item]);
    items_delayed_steps(conn, &[item], &steps, delays, now, awake)
        .remove(&item.id)
        .unwrap_or_default()
}

/// The running steps in the trees of the own runs of `items` ([`own_run_id`]), by run, in one
/// query however many there are (#4666): what [`items_delayed_steps`] and [`items_running_steps`]
/// are worked out from. A failed lookup is logged and gives none.
pub(super) fn own_running_steps(
    conn: &Connection,
    items: &[&QueueItem],
) -> HashMap<String, Vec<RunningStep>> {
    let roots: Vec<&str> = items.iter().filter_map(|item| own_run_id(item)).collect();
    running_steps_in_trees(conn, &roots).unwrap_or_else(|e| {
        tracing::warn!("lookup of the running steps failed for the queue's items: {e}");
        HashMap::new()
    })
}

/// [`delayed_steps`] of each of `items`, by item ID, from the running steps of their own runs
/// (`steps`, [`own_running_steps`]): their working times and last changes in a fixed number of
/// queries (#4666). An item without delayed steps isn't in the map. A failed lookup is logged and
/// gives none.
pub(super) fn items_delayed_steps(
    conn: &Connection,
    items: &[&QueueItem],
    steps: &HashMap<String, Vec<RunningStep>>,
    delays: &mut StepDelays<'_>,
    now: DateTime<Utc>,
    awake: Option<std::time::Duration>,
) -> HashMap<String, Vec<StepDelay>> {
    let roots: std::collections::HashSet<&str> =
        items.iter().filter_map(|item| own_run_id(item)).collect();
    let steps: HashMap<String, Vec<RunningStep>> = steps
        .iter()
        .filter(|(root, _)| roots.contains(root.as_str()))
        .map(|(root, steps)| (root.clone(), steps.clone()))
        .collect();
    let by_root = delays
        .of_runs(conn, &steps, now, awake)
        .unwrap_or_else(|e| {
            tracing::warn!("lookup of slow and stalled steps failed for the queue's items: {e}");
            HashMap::new()
        });
    items
        .iter()
        .filter_map(|item| {
            let delays = by_root.get(own_run_id(item)?)?;
            Some((item.id.clone(), delays.clone()))
        })
        .collect()
}

/// The stuck signs seen in the item's runs and the runs below them (#4090), the first seen first.
/// A failed lookup is logged and gives none: it never fails `queue status`. [`items_stuck_signs`]
/// of the one item.
pub(super) fn stuck_signs(conn: &Connection, item: &QueueItem) -> Vec<StuckSignSeen> {
    items_stuck_signs(conn, &[item])
        .remove(&item.id)
        .unwrap_or_default()
}

/// [`stuck_signs`] of each of `items`, by item ID, in one query however many there are (#4666).
/// An item without signs isn't in the map. A failed lookup is logged and gives none.
pub(super) fn items_stuck_signs(
    conn: &Connection,
    items: &[&QueueItem],
) -> HashMap<String, Vec<StuckSignSeen>> {
    let runs: Vec<(&QueueItem, Vec<String>)> =
        items.iter().map(|item| (*item, item.run_ids())).collect();
    let roots: Vec<&str> = runs
        .iter()
        .flat_map(|(_, ids)| ids.iter().map(String::as_str))
        .collect();
    if roots.is_empty() {
        return HashMap::new();
    }
    let trees =
        crate::workflow::stuck_signs::signs_of_run_trees(conn, &roots).unwrap_or_else(|e| {
            tracing::warn!("reading the stuck signs failed for the queue's items: {e}");
            HashMap::new()
        });
    runs.into_iter()
        .filter_map(|(item, ids)| {
            let mut signs: Vec<StuckSignSeen> = ids
                .iter()
                .filter_map(|run| trees.get(run))
                .flatten()
                .cloned()
                .collect();
            signs.sort_by(|a, b| a.seen_at.cmp(&b.seen_at));
            (!signs.is_empty()).then(|| (item.id.clone(), signs))
        })
        .collect()
}

/// The step at work in [`own_run_id`]'s run and the runs below it (#4123): the one to show, when
/// there are several ([`shown_step`]). A failed lookup is logged and gives `None`.
/// [`items_running_steps`] of the one item.
pub(super) fn running_step(conn: &Connection, item: &QueueItem) -> Option<RunningStep> {
    let steps = own_running_steps(conn, &[item]);
    items_running_steps(&[item], &steps).remove(&item.id)
}

/// [`running_step`] of each of `items`, by item ID, from the running steps of their own runs
/// (`steps`, [`own_running_steps`]). An item without one isn't in the map.
pub(super) fn items_running_steps(
    items: &[&QueueItem],
    steps: &HashMap<String, Vec<RunningStep>>,
) -> HashMap<String, RunningStep> {
    items
        .iter()
        .filter_map(|item| {
            let steps = steps.get(own_run_id(item)?)?.clone();
            Some((item.id.clone(), shown_step(steps)?))
        })
        .collect()
}

/// Of steps that run in parallel, the one to show: one that reported progress before one that
/// didn't, then the latest started, then the highest ID.
fn shown_step(steps: Vec<RunningStep>) -> Option<RunningStep> {
    steps.into_iter().max_by_key(|step| {
        (
            step.progress.is_some(),
            WorkflowRun::parse_stored_time(&step.started_at),
            step.id.clone(),
        )
    })
}

/// The status of [`own_run_id`]'s run (#3951). A failed lookup or an unknown status is logged
/// and gives `None`: it never fails `queue status` or `queue wait`.
#[cfg(any(test, feature = "test-helpers"))]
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
/// wait. A failed lookup is logged and gives `None`. [`ItemRuns::usage_limit`] of the one item.
pub(super) fn own_run_usage_limit(conn: &Connection, item: &QueueItem) -> Option<ResourceWait> {
    if !shows_usage_limit(item) {
        return None;
    }
    let run_id = own_run_id(item)?;
    match ItemRuns::read(conn, &[item]) {
        Ok(runs) => runs.usage_limit(item),
        Err(e) => {
            tracing::warn!(run_id, "usage limit lookup failed: {e}");
            None
        }
    }
}

/// Whether the usage limit of `item`'s own run is shown: while a run works on it. The one
/// guard of [`own_run_usage_limit`] and [`ItemRuns::usage_limit`], so a read is skipped for an
/// item that shows none.
fn shows_usage_limit(item: &QueueItem) -> bool {
    matches!(
        item.state,
        QueueState::Running | QueueState::Preparing | QueueState::Merging
    )
}

/// Whether `item` is parked because its ready check held it as not ready, with no `after`: it
/// gets its blockers listed as `waiting_on`, so a person can see what it will wait for once
/// started, but its state stays parked (#3979). So is one settling before its re-check (#4220).
fn is_held(item: &QueueItem) -> bool {
    item.after.is_none()
        && matches!(
            super::park_kind(item),
            Some(
                super::ParkKind::NotReady | super::ParkKind::Settling | super::ParkKind::StartHeld
            )
        )
}

/// The items of a queue read, with their states settled, and the readiness of each (the default
/// for one that isn't evaluated).
pub(super) struct Evaluated {
    pub(super) rows: Vec<Row>,
    pub(super) readiness: Vec<Readiness>,
}

/// Evaluate every item and return them in queue order. For an item that is `pending` or
/// `ready`, the stored state follows the result (`pending` <-> `ready`); every other state
/// belongs to the runner and is left alone, with no `gh` lookups made for it, except an item the
/// ready check held as not ready ([`is_held`]): it is evaluated for its `waiting_on` (held items
/// are few), and its state still isn't changed (#3979). A `gated` or
/// `merging` item also gets the gate its run waits at (a `gated` one, instead, the answered
/// gate whose run waits for a slot), and a `ready` or answered `merging` one the merge that
/// holds it. An item whose check is due or in flight stays
/// `pending` until it passes ([`super::check`], #3872).
pub fn refresh(
    conn: &Connection,
    config: &Config,
    lookup: &dyn MergeLookup,
) -> Result<Vec<StatusEntry>> {
    Ok(refresh_queue(conn, config, lookup)?.entries)
}

/// [`refresh`], with the runner's state from the same read.
pub fn refresh_queue(
    conn: &Connection,
    config: &Config,
    lookup: &dyn MergeLookup,
) -> Result<QueueRead> {
    // GitHub is asked first, and what it says is stored, so that the read itself is local.
    let evaluated = evaluate_all(conn, config, lookup)?;
    read_evaluated(conn, config, evaluated)
}

/// Ask `lookup` about every item that waits to start, and store which of them are unblocked and
/// which of their blockers are done (#4399).
fn evaluate_all(conn: &Connection, config: &Config, lookup: &dyn MergeLookup) -> Result<Evaluated> {
    let stores = Stores::on(conn)?;
    let tickets = TicketItems::new(conn, &stores);
    let live = |ticket_id: &str| tickets.get(ticket_id);
    let mut rows = stores.rows(conn)?;
    prefetch_unresolved_states(conn, &rows, lookup)?;
    let mut evaluated = Vec::with_capacity(rows.len());
    for Row { view: item, .. } in &mut rows {
        let mut readiness = Readiness::default();
        if waits_to_start(item) {
            readiness = evaluate_with(conn, config, item, lookup, &live)?;
            let done = stored_done_after(&item.done_blockers, &readiness.answers);
            let mut unblocked = None;
            // A held item's state isn't changed (#3979).
            if !is_held(item) {
                // An item isn't ready before its check passes (#3872).
                let want = if readiness.ready && !super::check::awaits_check(item) {
                    QueueState::Ready
                } else {
                    QueueState::Pending
                };
                if want != item.state {
                    unblocked = Some(readiness.ready);
                    item.state = want;
                }
            }
            note_answers(&stores, &item.id, unblocked, done.as_deref())?;
            if let Some(done) = done {
                item.done_blockers = done;
            }
        }
        evaluated.push(readiness);
    }
    Ok(Evaluated {
        rows,
        readiness: evaluated,
    })
}

/// Ask GitHub once for the state of every unresolved blocker that [`evaluate_unresolved`] will ask
/// about for these rows, instead of once per blocker.
fn prefetch_unresolved_states(
    conn: &Connection,
    rows: &[Row],
    lookup: &dyn MergeLookup,
) -> Result<()> {
    prefetch_states_of(conn, rows.iter().map(|row| &row.view), lookup)
}

/// [`prefetch_unresolved_states`] for these items, of which those that wait to start count.
pub(super) fn prefetch_states_of<'a>(
    conn: &Connection,
    items: impl IntoIterator<Item = &'a QueueItem>,
    lookup: &dyn MergeLookup,
) -> Result<()> {
    let mut keys: Vec<IssueKey> = Vec::new();
    for item in items {
        if !waits_to_start(item) {
            continue;
        }
        for blocker in unresolved_blockers(conn, &item.ticket_id)? {
            let settled = matches!(
                blocker.info.state,
                IssueState::Completed | IssueState::NotAnIssue
            );
            if let Some(issue) = blocker.issue() {
                if !settled && !blocker.passed_over && !keys.contains(issue) {
                    keys.push(issue.clone());
                }
            }
        }
    }
    if !keys.is_empty() {
        lookup.prefetch_issue_states(&keys);
    }
    Ok(())
}

/// Store whether what blocks the item's ticket is done, and which of its blockers are (#4399), for
/// the readers that may not ask GitHub. `None` leaves that one as it is; with both `None` nothing
/// is written.
fn note_answers(
    stores: &Stores<'_>,
    item_id: &str,
    unblocked: Option<bool>,
    done_blockers: Option<&[String]>,
) -> Result<()> {
    if unblocked.is_none() && done_blockers.is_none() {
        return Ok(());
    }
    stores.update(item_id, Utc::now(), |item| {
        if let Some(unblocked) = unblocked {
            item.payload.unblocked = unblocked;
        }
        if let Some(done) = done_blockers {
            item.payload.done_blockers = done.to_vec();
        }
        Ok(())
    })
}

/// The unfinished items in queue order, as [`refresh`] returns them but from the database alone:
/// it never asks GitHub and writes nothing. [`read_queue`] also gives the runner's state.
///
/// A stored `ready` is trusted, because whoever stored it had GitHub's answer. A `pending` item
/// is evaluated with what the database knows: a blocker is done when its own queue item is
/// `merged` or `closed`, or it is a closed ticket of another tracker, or GitHub said it was done
/// when last asked (#4399). The runner asks that at every poll for each item that waits to start,
/// also while its check is due and while the queue is paused, and `refresh` asks it too
/// ([`QueueItem::done_blockers`]). With no blocker left the entry says `ready`, like `refresh`,
/// but the stored state stays. A blocker that only GitHub knows is done (a closing PR, or its own
/// PR from its queue item or worktree branch, merged into the base, or a GitHub ticket closed as
/// completed) is still listed, as `not_merged`, until one of them has asked. A blocker that isn't
/// a synced ticket counts with the state the last sync of the blocked ticket stored, or the stored
/// answer (#4324). An item the ready check held as not ready gets its `waiting_on` the same way,
/// and stays parked (#3979).
pub fn snapshot(conn: &Connection, config: &Config) -> Result<Vec<StatusEntry>> {
    snapshot_at(conn, config, Utc::now())
}

/// [`snapshot`] at `now`.
pub fn snapshot_at(
    conn: &Connection,
    config: &Config,
    now: DateTime<Utc>,
) -> Result<Vec<StatusEntry>> {
    let limits = &mut StepLimits::default();
    Ok(read_queue_at(conn, config, ItemFilter::Open, limits, now)?.entries)
}

/// `rows`, read through `stores`, evaluated with what the database knows, as [`snapshot`] says.
pub(super) fn evaluate_stored(
    conn: &Connection,
    config: &Config,
    stores: &Stores<'_>,
    mut rows: Vec<Row>,
) -> Result<Evaluated> {
    let tickets = TicketItems::new(conn, stores);
    let live = |ticket_id: &str| tickets.get(ticket_id);
    let mut evaluated = Vec::with_capacity(rows.len());
    for Row { view: item, .. } in &mut rows {
        let mut readiness = Readiness::default();
        if is_held(item) {
            readiness = evaluate_with(conn, config, item, &StoredLookup, &live)?;
        } else if item.state == QueueState::Pending && item.after.is_none() {
            readiness = evaluate_with(conn, config, item, &StoredLookup, &live)?;
            if readiness.ready && !super::check::awaits_check(item) {
                item.state = QueueState::Ready;
            }
        } else if item.state == QueueState::Ready {
            // Its stored state is trusted. A typo in its ticket is still worth a warning.
            let mut stored = Readiness::default();
            evaluate_unresolved(conn, config, item, &StoredLookup, &mut stored)?;
            readiness.warnings = stored.warnings;
        }
        evaluated.push(readiness);
    }
    Ok(Evaluated {
        rows,
        readiness: evaluated,
    })
}

#[cfg(test)]
mod waiting_on_reason_tests {
    use super::*;

    fn waiting(reason: &str) -> WaitingOn {
        WaitingOn {
            ticket_id: Some("t".into()),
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

#[cfg(test)]
mod done_after_tests {
    use super::*;

    fn answers(given: &[(&str, BlockerAnswer)]) -> Vec<(String, BlockerAnswer)> {
        given.iter().map(|(k, a)| (k.to_string(), *a)).collect()
    }

    fn keys(given: &[&str]) -> Vec<String> {
        given.iter().map(|k| k.to_string()).collect()
    }

    #[test]
    fn stored_done_after_is_none_until_the_list_changes() {
        let stored = keys(&["a"]);
        let same = answers(&[("a", BlockerAnswer::Done)]);
        assert_eq!(stored_done_after(&stored, &same), None);
        let reopened = answers(&[("a", BlockerAnswer::NotDone)]);
        assert_eq!(stored_done_after(&stored, &reopened), Some(vec![]));
    }

    #[test]
    fn an_answer_done_adds_its_blocker() {
        let got = done_after(&[], &answers(&[("b", BlockerAnswer::Done)]));
        assert_eq!(got, keys(&["b"]));
    }

    #[test]
    fn an_answer_not_done_takes_it_out() {
        let stored = keys(&["a", "b"]);
        let given = answers(&[("a", BlockerAnswer::Done), ("b", BlockerAnswer::NotDone)]);
        assert_eq!(done_after(&stored, &given), keys(&["a"]));
    }

    #[test]
    fn a_failed_lookup_keeps_what_was_stored() {
        let stored = keys(&["a"]);
        let given = answers(&[("a", BlockerAnswer::Failed), ("b", BlockerAnswer::Failed)]);
        assert_eq!(done_after(&stored, &given), keys(&["a"]));
    }

    #[test]
    fn a_key_that_is_no_longer_a_blocker_is_dropped() {
        let stored = keys(&["gone", "o/r#3"]);
        let given = answers(&[
            ("o/r#3", BlockerAnswer::Done),
            ("c", BlockerAnswer::Done),
            ("c", BlockerAnswer::Done),
        ]);
        assert_eq!(done_after(&stored, &given), keys(&["c", "o/r#3"]));
    }
}
